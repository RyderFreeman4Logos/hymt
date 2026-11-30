use std::path::PathBuf;
use std::process::{Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::process::Command;
use tokio::task::JoinHandle;
use tokio::time::timeout;

struct Request {
    headers: String,
    body: Value,
}

struct Fixture {
    home: PathBuf,
    requests: Arc<Mutex<Vec<Request>>>,
    provider: JoinHandle<()>,
}

impl Fixture {
    async fn new(reply: impl Fn(&str) -> &'static str + Send + 'static) -> Self {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let home = std::env::temp_dir().join(format!("hymt-toml-{}-{unique}", std::process::id()));
        std::fs::create_dir(&home).unwrap();
        let config = home.join(".config/hymt");
        std::fs::create_dir_all(&config).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        std::fs::write(
            config.join("config.toml"),
            format!(
                "[endpoint]\nurl = \"http://{address}/v1\"\nbackend = \"openai_compatible\"\nmodel = \"test-model\"\n\n[cache]\nenabled = true\n\n[translation]\ntimeout = 2\nmax_retries = 0\n"
            ),
        )
        .unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let observed = Arc::clone(&requests);
        let provider = tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut reader = BufReader::new(&mut socket);
                let mut headers = String::new();
                loop {
                    let mut line = String::new();
                    let size = reader.read_line(&mut line).await.unwrap();
                    assert_ne!(size, 0, "incomplete synthetic request");
                    if line == "\r\n" {
                        break;
                    }
                    headers.push_str(&line);
                }
                let length = headers
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().unwrap())
                    })
                    .unwrap_or_default();
                assert!(length <= 32768);
                let mut bytes = vec![0; length];
                reader.read_exact(&mut bytes).await.unwrap();
                let body = if bytes.is_empty() {
                    Value::Null
                } else {
                    serde_json::from_slice(&bytes).unwrap()
                };
                let response = if headers.starts_with("GET /v1/models ") {
                    json!({"data": [{"id": "test-model"}]})
                } else {
                    assert!(headers.starts_with("POST /v1/chat/completions "));
                    let input = body["messages"][0]["content"].as_str().unwrap();
                    let content = reply(input);
                    json!({"choices": [{"finish_reason": "stop", "message": {"content": content}}]})
                };
                observed.lock().unwrap().push(Request { headers, body });
                let body = response.to_string();
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        });
        Self {
            home,
            requests,
            provider,
        }
    }

    async fn run(&self, arguments: &[&str]) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_hymt"));
        command
            .args(arguments)
            .current_dir(&self.home)
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", self.home.join(".config"))
            .env("XDG_CACHE_HOME", self.home.join(".cache"))
            .env("XDG_DATA_HOME", self.home.join(".local/share"))
            .env("NO_PROXY", "127.0.0.1")
            .stdin(Stdio::null())
            .kill_on_drop(true);
        timeout(Duration::from_secs(15), command.output())
            .await
            .expect("hymt translate-config timed out")
            .expect("run hymt translate-config")
    }

    async fn stop(&mut self) {
        self.provider.abort();
        let error = (&mut self.provider).await.unwrap_err();
        assert!(error.is_cancelled(), "mock provider failed: {error}");
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.provider.abort();
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

#[tokio::test]
async fn translate_config_updates_only_selected_toml_values() {
    let mut fixture = Fixture::new(|source| {
        if source.contains("Welcome to the portal") {
            "Bienvenue sur le portail"
        } else {
            assert!(source.contains("Manage your account"), "{source}");
            "Gérez votre compte"
        }
    })
    .await;
    let source = concat!(
        "# synthetic configuration\r\n",
        "[server]\r\n",
        "message  = \"Welcome to the portal\" # selected\r\n",
        "port = 0x1_F90\r\n",
        "secret = \"SOURCE_ONLY_SENTINEL\"\r\n",
        "\r\n",
        "[[pages]]\r\n",
        "title = \"Manage your account\""
    );
    let path = fixture.home.join("input.toml");
    std::fs::write(&path, source).unwrap();
    let expected = source
        .replace("Welcome to the portal", "Bienvenue sur le portail")
        .replace("Manage your account", "Gérez votre compte");
    let output = fixture
        .run(&[
            "-l",
            "fr",
            "translate-config",
            "input.toml",
            "--field",
            "/server/message",
            "--field",
            "/pages/0/title",
        ])
        .await;
    fixture.stop().await;

    assert!(
        output.status.success(),
        "{:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, expected.as_bytes());
    assert_eq!(std::fs::read_to_string(path).unwrap(), source);
    let requests = fixture.requests.lock().unwrap();
    let posts: Vec<_> = requests
        .iter()
        .filter(|request| request.headers.starts_with("POST "))
        .collect();
    assert_eq!(posts.len(), 2);
    for request in posts {
        let headers = request.headers.to_ascii_lowercase();
        assert!(headers.lines().any(|line| line == "x-hymt-cache-bypass: 1"));
        assert!(!request.body.to_string().contains("SOURCE_ONLY_SENTINEL"));
    }
}

#[tokio::test]
async fn translate_config_without_fields_validates_and_passes_through_without_backend() {
    let mut fixture =
        Fixture::new(|_| panic!("empty selection must never ask for a translation")).await;
    std::fs::write(fixture.home.join(".config/hymt/config.toml"), "[broken").unwrap();
    let source = "# comment\r\n[server]\r\nmessage = 'écho'";
    let path = fixture.home.join("input.toml");
    std::fs::write(&path, source).unwrap();
    let output = fixture.run(&["translate-config", "input.toml"]).await;
    assert!(
        output.status.success(),
        "{:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, source.as_bytes());

    let output = fixture
        .run(&["translate-config", "input.toml", "--output", "out.toml"])
        .await;
    assert!(
        output.status.success(),
        "{:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stdout.is_empty());
    let destination = fixture.home.join("out.toml");
    assert_eq!(std::fs::read(&destination).unwrap(), source.as_bytes());
    assert_eq!(std::fs::read(&path).unwrap(), source.as_bytes());

    std::fs::write(path, "[server").unwrap();
    let output = fixture
        .run(&["translate-config", "input.toml", "--output", "out.toml"])
        .await;
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert_eq!(std::fs::read(destination).unwrap(), source.as_bytes());
    fixture.stop().await;
    assert!(fixture.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn translate_config_rejects_invalid_fields_and_placeholder_changes_atomically() {
    let mut fixture = Fixture::new(|prompt| {
        if prompt.contains("Welcome to the portal") {
            "Bienvenue sur le portail"
        } else {
            assert!(prompt.contains("Welcome to our site"), "{prompt}");
            "Bonjour {user} {user} {introduced}"
        }
    })
    .await;
    let source = concat!(
        "[server]\nmessage = \"Welcome to the portal\"\n",
        "banner = \"Welcome to our site, {user}! View your dashboard.\"\n",
    );
    let path = fixture.home.join("input.toml");
    let destination = fixture.home.join("out.toml");
    std::fs::write(&path, source).unwrap();
    std::fs::write(&destination, "previous contents").unwrap();
    for flags in [
        ["--field", "/server/missing"].as_slice(),
        &["--field", "/server/message", "--field", "/server/message"],
        &["--field", "/server/message", "--refresh-app-cache"],
        &["--field", "/server/message", "--plan"],
    ] {
        let output = fixture
            .run(
                &[
                    ["translate-config", "input.toml", "--output", "out.toml"].as_slice(),
                    flags,
                ]
                .concat(),
            )
            .await;
        assert!(!output.status.success(), "{flags:?}");
        assert!(output.stdout.is_empty(), "{flags:?}");
        assert_eq!(
            std::fs::read_to_string(&destination).unwrap(),
            "previous contents"
        );
        assert!(fixture.requests.lock().unwrap().is_empty(), "{flags:?}");
    }

    let output = fixture
        .run(&[
            "translate-config",
            "input.toml",
            "-l",
            "fr",
            "--field",
            "/server/message",
            "--field",
            "/server/banner",
            "--output",
            "out.toml",
        ])
        .await;
    fixture.stop().await;
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("placeholder") && stderr.contains("/server/banner"),
        "{stderr}"
    );
    assert_eq!(std::fs::read_to_string(path).unwrap(), source);
    assert_eq!(
        std::fs::read_to_string(destination).unwrap(),
        "previous contents"
    );
    assert!(!fixture.home.join(".local/share/hymt/history.db").exists());
    let requests = fixture.requests.lock().unwrap();
    let posts: Vec<_> = requests
        .iter()
        .filter(|request| request.headers.starts_with("POST "))
        .map(|request| request.body["messages"][0]["content"].as_str().unwrap())
        .collect();
    assert_eq!(posts.len(), 2, "{posts:?}");
    assert!(posts[0].contains("Welcome to the portal"), "{posts:?}");
    assert!(
        posts[1].contains("Welcome to our site, {user}! View your dashboard."),
        "{posts:?}"
    );
}

#[tokio::test]
async fn translate_config_preserves_punctuation_inside_markdown_destinations() {
    let mut fixture = Fixture::new(|prompt| {
        if prompt.contains("Current alerts") {
            "Lire les [alertes](https://example.test/alerts) maintenant."
        } else {
            assert!(prompt.contains("Recent alerts"), "{prompt}");
            "Lire les [alertes](https://example.test/alerts!) maintenant !"
        }
    })
    .await;
    let input = fixture.home.join("input.toml");
    let output = fixture.home.join("out.toml");
    let command = [
        "-l",
        "fr",
        "translate-config",
        "input.toml",
        "--field",
        "/message",
        "--output",
        "out.toml",
    ];
    std::fs::write(&output, "previous contents").unwrap();
    std::fs::write(
        &input,
        "message = 'Current alerts: read [alerts](https://example.test/alerts!) now.'",
    )
    .unwrap();
    let failed = fixture.run(&command).await;
    assert!(!failed.status.success());
    assert!(failed.stdout.is_empty());
    assert!(String::from_utf8_lossy(&failed.stderr).contains("protected URLs"));
    assert_eq!(
        std::fs::read_to_string(&output).unwrap(),
        "previous contents"
    );

    std::fs::write(
        input,
        "message = 'Recent alerts: read [alerts](https://example.test/alerts!) now.'",
    )
    .unwrap();
    let succeeded = fixture.run(&command).await;
    fixture.stop().await;
    assert!(
        succeeded.status.success(),
        "{}",
        String::from_utf8_lossy(&succeeded.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(output).unwrap(),
        "message = \"Lire les [alertes](https://example.test/alerts!) maintenant !\""
    );
}

#[tokio::test]
async fn translate_config_readable_localizes_keys_and_values_in_three_formats() {
    let mut fixture = Fixture::new(|prompt| {
        for (source, translated) in [
            ("Heading", "Titre"),
            ("Title", "Titre"),
            ("Enabled", "Actif"),
            ("Welcome", "Bienvenue"),
            ("Ready", "Prêt"),
        ] {
            if prompt.ends_with(source) {
                return translated;
            }
        }
        panic!("unexpected readable preview request: {prompt}");
    })
    .await;
    for (filename, source) in [
        (
            "input.json",
            r#"{"Heading":"Welcome","Title":"Ready","Enabled":true}"#,
        ),
        (
            "input.yml",
            "Heading: Welcome\nTitle: Ready\nEnabled: true\n",
        ),
        (
            "input.toml",
            "Heading = 'Welcome'\nTitle = 'Ready'\nEnabled = true\n",
        ),
    ] {
        let input = fixture.home.join(filename);
        std::fs::write(&input, source).unwrap();
        let output = fixture
            .run(&["-l", "fr", "translate-config", filename, "--readable"])
            .await;
        assert!(
            output.status.success(),
            "{filename}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let rendered = String::from_utf8(output.stdout).unwrap();
        for expected in [
            "Titre",
            "Titre (Title)",
            "Actif",
            "Bienvenue",
            "Prêt",
            "true",
        ] {
            assert!(rendered.contains(expected), "{filename}: {rendered}");
        }
        if filename.ends_with(".json") {
            assert_eq!(
                serde_json::from_str::<Value>(&rendered).unwrap(),
                json!({"Titre": "Bienvenue", "Titre (Title)": "Prêt", "Actif": true})
            );
        }
        assert_eq!(std::fs::read_to_string(input).unwrap(), source);
    }
    fixture.stop().await;
    let requests = fixture.requests.lock().unwrap();
    let posts: Vec<_> = requests
        .iter()
        .filter(|request| request.headers.starts_with("POST "))
        .collect();
    assert_eq!(posts.len(), 15);
}

#[tokio::test]
async fn translate_config_readable_rejects_invalid_documents_before_inference() {
    let mut fixture = Fixture::new(|_| panic!("input must be validated before inference")).await;
    std::fs::write(fixture.home.join(".config/hymt/config.toml"), "[broken").unwrap();
    std::fs::write(fixture.home.join("out.json"), "previous contents").unwrap();
    for (filename, source, expected) in [
        ("input.yml", "message: [", "invalid YAML"),
        (
            "input.yml",
            "title: Welcome\npayload: !!binary SGVsbG8=\n",
            "cannot preserve explicit YAML type tag",
        ),
        (
            "input.yml",
            "title: Welcome\npayload: 1000000000000000000000000000000000000001\n",
            "YAML integer is out of range",
        ),
        ("input.toml", "message = {", "invalid TOML"),
        (
            "input.json",
            r#"{"title":"First","title":"Second"}"#,
            "invalid JSON",
        ),
        ("input.conf", "message: Welcome", "requires a .json"),
    ] {
        std::fs::write(fixture.home.join(filename), source).unwrap();
        let result = fixture
            .run(&[
                "translate-config",
                filename,
                "--readable",
                "--output",
                "out.json",
            ])
            .await;
        assert!(!result.status.success());
        let stderr = String::from_utf8_lossy(&result.stderr);
        assert!(stderr.contains(expected), "{filename}: {stderr}");
        assert!(result.stdout.is_empty());
        assert_eq!(
            std::fs::read_to_string(fixture.home.join("out.json")).unwrap(),
            "previous contents"
        );
    }

    let source = "[null, 42, true]";
    std::fs::write(fixture.home.join("input.json"), source).unwrap();
    let result = fixture
        .run(&["translate-config", "input.json", "--readable"])
        .await;
    assert!(result.status.success());
    assert_eq!(result.stdout, source.as_bytes());
    let result = fixture
        .run(&[
            "translate-config",
            "input.json",
            "--readable",
            "--field",
            "/0",
        ])
        .await;
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("cannot be used with"));

    fixture.stop().await;
    assert!(fixture.requests.lock().unwrap().is_empty());
}
