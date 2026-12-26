use std::cell::Cell;
use std::path::PathBuf;
use std::process::{ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hymt_cache::history::HistoryDB;
use hymt_client::{ClientError, TranslationClient};
use hymt_core::config::HotConfig;
use hymt_core::runtime::BackendVerificationStatus;
use hymt_core::templates::{PromptOpts, TemplateType};
use hymt_segment::Segmenter;
use hymt_translate::batch::{build_batch_plan, BatchPlanOpts};
use hymt_translate::doc_translate::{run_doc_translation, DocTranslationOpts};
use hymt_translate::translate::{translate_text, TranslationCtx};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::process::{Child, Command};

const SOURCE: &str = "This report explains reliable translation history and cache behavior.";
const REPLY: &str = "这份报告说明可靠的翻译历史记录和缓存行为为什么重要。";

struct Fixture {
    root: PathBuf,
    endpoint: String,
    requests: Arc<Mutex<Vec<String>>>,
    provider: tokio::task::JoinHandle<()>,
    retain: Cell<bool>,
}

impl Fixture {
    async fn new(props: Value) -> Self {
        Self::with_responder(move |request| {
            let body = if request.starts_with("GET /props ") {
                props.clone()
            } else {
                assert!(request.starts_with("POST /v1/chat/completions "));
                json!({"choices":[{"finish_reason":"stop","message":{"content":REPLY}}]})
            };
            (200, "", body)
        })
        .await
    }

    async fn with_responder(
        respond: impl Fn(&str) -> (u16, &'static str, Value) + Send + 'static,
    ) -> Self {
        let root = std::env::temp_dir().join(format!(
            "hymt-offline-preflight-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(root.join(".config/hymt")).unwrap();
        std::fs::create_dir(root.join("source")).unwrap();
        std::fs::write(root.join("source/input.txt"), SOURCE).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let observed = Arc::clone(&requests);
        let provider = tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut request = Vec::new();
                let mut buffer = [0; 1024];
                let header_end = loop {
                    let count = socket.read(&mut buffer).await.unwrap();
                    assert!(count > 0 && request.len() + count <= 32768);
                    request.extend_from_slice(&buffer[..count]);
                    if let Some(end) = request.windows(4).position(|bytes| bytes == b"\r\n\r\n") {
                        break end + 4;
                    }
                };
                let headers = String::from_utf8(request[..header_end].to_vec()).unwrap();
                let length = headers
                    .lines()
                    .find_map(|line| {
                        line.to_ascii_lowercase()
                            .strip_prefix("content-length: ")
                            .map(|value| value.parse::<usize>().unwrap())
                    })
                    .unwrap_or(0);
                while request.len() < header_end + length {
                    let count = socket.read(&mut buffer).await.unwrap();
                    assert!(count > 0 && request.len() + count <= 32768);
                    request.extend_from_slice(&buffer[..count]);
                }
                let request = String::from_utf8(request).unwrap();
                let (status, extra_headers, body) = respond(&request);
                let body = body.to_string();
                observed.lock().unwrap().push(request);
                let response = format!("HTTP/1.1 {status} Fixture\r\n{extra_headers}content-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len());
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        });
        Self {
            root,
            endpoint,
            requests,
            provider,
            retain: Cell::new(false),
        }
    }

    fn configure(&self, strict: bool, max_output: u32) {
        std::fs::write(self.root.join(".config/hymt/config.toml"), format!(
            "[endpoint]\nurl = \"{}\"\nbackend = \"llama_cpp\"\nmodel = \"test-model\"\n\
             [backend]\ntotal_context = 4096\nparallel_slots = 1\n\
             [translation]\nmax_retries = 0\nmax_output_tokens = {max_output}\nstrict_backend_preflight = {strict}\ntimeout = 2\n\
             [cache]\nenabled = true\n", self.endpoint)).unwrap();
    }

    fn configure_named(&self, model: &str, output: u32) {
        std::fs::write(
            self.root.join(".config/hymt/config.toml"),
            format!(
                r#"
[endpoint]
api_key = "synthetic-base-token"

[cache]
enabled = true

[profiles.local.endpoint]
url = "{}"
backend = "openai_compatible"
model = "{model}"

[profiles.local.backend]
per_request_context = 12000

[profiles.local.translation]
max_output_tokens = {output}
max_retries = 0
timeout = 2
strict_backend_preflight = true

[profiles.local.completeness]
max_retries = 1
"#,
                self.endpoint
            ),
        )
        .unwrap();
    }

    async fn run(&self, label: &str, args: &[&str]) -> (bool, String, String) {
        self.run_input(label, args, Stdio::null()).await
    }

    async fn run_input(&self, label: &str, args: &[&str], input: Stdio) -> (bool, String, String) {
        let stdout = self.root.join(format!("{label}.stdout"));
        let stderr = self.root.join(format!("{label}.stderr"));
        let mut child = Command::new(env!("CARGO_BIN_EXE_hymt"))
            .args(args)
            .env("HOME", &self.root)
            .env("OPENAI_API_KEY", "synthetic-openai-token")
            .current_dir(&self.root)
            .stdin(input)
            .stdout(std::fs::File::create_new(&stdout).unwrap())
            .stderr(std::fs::File::create_new(&stderr).unwrap())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let status = self
            .wait_for_child(label, &mut child, Duration::from_secs(15))
            .await
            .unwrap_or_else(|error| panic!("{error}"));
        (
            status.success(),
            std::fs::read_to_string(stdout).unwrap(),
            std::fs::read_to_string(stderr).unwrap(),
        )
    }

    async fn wait_for_child(
        &self,
        label: &str,
        child: &mut Child,
        deadline: Duration,
    ) -> Result<ExitStatus, String> {
        let pid = child.id().expect("spawned fixture child");
        let initial = child_snapshot(pid);
        let started = Instant::now();
        match tokio::time::timeout(deadline, child.wait()).await {
            Ok(status) => status.map_err(|error| error.to_string()),
            Err(error) => {
                self.retain.set(true);
                let before_kill = child_snapshot(pid);
                let elapsed = started.elapsed();
                let try_wait_before_kill = child.try_wait();
                let kill = child.start_kill();
                let reap = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
                let evidence = self.root.join(format!("{label}.timeout.json"));
                std::fs::write(
                    &evidence,
                    serde_json::to_vec_pretty(&json!({
                        "pid": pid,
                        "initial": initial,
                        "before_kill": before_kill,
                        "after_reap": child_snapshot(pid),
                        "wait_elapsed_ms": elapsed.as_millis(),
                        "try_wait_before_kill": format!("{try_wait_before_kill:?}"),
                        "kill": format!("{kill:?}"),
                        "reap": format!("{reap:?}"),
                        "try_wait_after_reap": format!("{:?}", child.try_wait()),
                        "stdout": self.root.join(format!("{label}.stdout")),
                        "stderr": self.root.join(format!("{label}.stderr")),
                        "requests": self.requests.lock().unwrap().len(),
                    }))
                    .unwrap(),
                )
                .unwrap();
                eprintln!("preflight timeout evidence: {}", evidence.display());
                kill.expect("timed out child must be killed");
                reap.expect("timed out child must be reaped").unwrap();
                Err(format!("{error}; evidence: {}", evidence.display()))
            }
        }
    }

    async fn stop(&mut self) {
        self.provider.abort();
        assert!(!(&mut self.provider)
            .await
            .is_err_and(|error| error.is_panic()));
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.provider.abort();
        if self.retain.get() || std::thread::panicking() {
            eprintln!("retained preflight fixture: {}", self.root.display());
        } else {
            std::fs::remove_dir_all(&self.root).expect("remove synthetic preflight fixture");
        }
    }
}

// Process metadata only: never collect environment variables or command arguments.
fn child_snapshot(pid: u32) -> Value {
    let root = PathBuf::from(format!("/proc/{pid}"));
    let stat = std::fs::read_to_string(root.join("stat")).ok();
    let start_ticks = stat.as_deref().and_then(|stat| {
        stat.rsplit_once(") ")?
            .1
            .split_whitespace()
            .nth(19)?
            .parse::<u64>()
            .ok()
    });
    json!({
        "start_ticks": start_ticks,
        "stat": stat,
        "status": std::fs::read_to_string(root.join("status")).ok(),
        "wchan": std::fs::read_to_string(root.join("wchan")).ok(),
    })
}

fn props(model: &str, cap: u32) -> Value {
    json!({"model":model,"n_ctx":4096,"n_ctx_per_seq":4096,
        "default_generation_settings":{"params":{"n_predict":cap,
            "temperature":0.7,"top_p":0.6,"top_k":20,"min_p":0.0,
            "repeat_penalty":1.05,"repeat_last_n":64}}})
}

#[tokio::test]
async fn batch_miss_preflights_before_runtime_dependent_plan() {
    let mut fixture = Fixture::new(props("test-model", 128)).await;
    fixture.configure(true, 4096);
    let (success, _, stderr) = fixture
        .run("batch", &["batch", "--lang", "zh", "source"])
        .await;
    fixture.stop().await;
    assert!(success, "{stderr}");
    assert!(
        stderr.contains("Batch translation complete: 1 files"),
        "{stderr}"
    );
    assert_eq!(
        std::fs::read_to_string(fixture.root.join("source/input.zh-cn.txt")).unwrap(),
        REPLY
    );
    let requests = fixture.requests.lock().unwrap();
    assert_eq!(requests.len(), 2, "one preflight and one translation");
    assert!(requests[0].starts_with("GET /props "));
    let payload: Value =
        serde_json::from_str(requests[1].split_once("\r\n\r\n").unwrap().1).unwrap();
    assert_eq!(payload["max_tokens"], 128);
}

#[tokio::test]
async fn batch_miss_cannot_skip_strict_offline_or_failed_live_plan() {
    for offline in [true, false] {
        let mut fixture = Fixture::new(props("test-model", 4096)).await;
        fixture.configure(true, 4096);
        if offline {
            fixture.stop().await;
        }
        let (success, stdout, stderr) = fixture
            .run("batch", &["batch", "--lang", "zh", "source"])
            .await;
        if !offline {
            fixture.stop().await;
        }
        assert!(
            !success,
            "failed batch must be nonzero; offline={offline}: {stderr}"
        );
        assert!(stdout.is_empty());
        let expected = if offline {
            "strict backend preflight"
        } else {
            "too small for complete final request"
        };
        assert!(stderr.contains(expected), "{stderr}");
        assert!(!fixture.root.join("source/input.zh-cn.txt").exists());
        assert_eq!(
            fixture.requests.lock().unwrap().len(),
            usize::from(!offline)
        );
    }
}

#[tokio::test]
async fn deferred_non_strict_preflight_delivers_warnings_once() {
    for (metadata, warning) in [
        (json!([]), "runtime preflight is unverified"),
        (props("different-model", 128), "profile/model mismatch"),
    ] {
        for batch in [false, true] {
            let mut fixture = Fixture::new(metadata.clone()).await;
            fixture.configure(false, 128);
            let args = if batch {
                vec!["batch", "--lang", "zh", "source"]
            } else {
                vec!["--no-stream", "--lang", "zh", SOURCE]
            };
            let (success, _, stderr) = fixture.run("warning", &args).await;
            fixture.stop().await;
            assert!(success, "{stderr}");
            assert_eq!(
                stderr.matches(warning).count(),
                1,
                "batch={batch}: {stderr}"
            );
            assert_eq!(fixture.requests.lock().unwrap().len(), 2);
        }
    }
}

#[tokio::test]
async fn reverse_memory_recovers_exact_file_and_piped_stdout_without_preflight() {
    let mut fixture = Fixture::new(props("test-model", 128)).await;
    fixture.configure(true, 128);
    let path = fixture.root.join(".config/hymt/config.toml");
    let config = std::fs::read_to_string(&path)
        .unwrap()
        .replace("enabled = true", "enabled = false\nreverse = true");
    std::fs::write(&path, &config).unwrap();
    let (success, stdout, stderr) = fixture.run("stream", &["source/input.txt"]).await;
    assert!(success, "{stderr}");
    assert_eq!(stdout, format!("{REPLY}\n"));
    assert_eq!(fixture.requests.lock().unwrap().len(), 2);

    std::fs::write(path, config.replace("test-model", "different-model")).unwrap();
    let input = std::fs::File::open(fixture.root.join("stream.stdout")).unwrap();
    let (success, stdout, stderr) = fixture
        .run_input("pipe", &["-o", "original.txt"], input.into())
        .await;
    assert!(success, "{stderr}");
    assert!(stdout.is_empty());
    assert_eq!(
        std::fs::read(fixture.root.join("original.txt")).unwrap(),
        SOURCE.as_bytes()
    );

    let (success, stdout, stderr) = fixture.run("file", &["stream.stdout"]).await;
    assert!(success, "{stderr}");
    assert_eq!(stdout, format!("{SOURCE}\n"));
    assert_eq!(fixture.requests.lock().unwrap().len(), 2);

    let (success, stdout, _) = fixture
        .run("bypassed", &["--no-cache", "stream.stdout"])
        .await;
    fixture.stop().await;
    assert!(!success && stdout.is_empty());
    assert_eq!(fixture.requests.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn complete_replay_does_not_probe_or_emit_live_warnings() {
    let mut fixture = Fixture::new(props("test-model", 128)).await;
    fixture.configure(true, 128);
    let args = ["--no-stream", "--lang", "zh", SOURCE];
    let (success, stdout, stderr) = fixture.run("warm", &args).await;
    assert!(success, "{stderr}");
    assert_eq!(stdout.trim(), REPLY);
    assert_eq!(fixture.requests.lock().unwrap().len(), 2);
    let (success, stdout, stderr) = fixture.run("replay", &args).await;
    fixture.stop().await;
    assert!(success, "{stderr}");
    assert_eq!(stdout.trim(), REPLY);
    assert!(stderr.contains("Application cache replay:"), "{stderr}");
    assert!(!stderr.contains("runtime preflight"), "{stderr}");
    assert!(!stderr.contains("mismatch"), "{stderr}");
    assert_eq!(
        fixture.requests.lock().unwrap().len(),
        2,
        "replay must not touch the live backend"
    );
}

#[tokio::test]
async fn failed_fixture_retains_evidence_and_successful_fixture_cleans_up() {
    let fixture = Fixture::new(json!([])).await;
    let root = fixture.root.clone();
    std::fs::write(root.join("failure.stderr"), "synthetic diagnostic").unwrap();
    let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        let _fixture = fixture;
        panic!("synthetic fixture assertion");
    }));
    assert!(panic.is_err());
    assert!(root.exists(), "failed fixture must preserve its evidence");
    assert_eq!(
        std::fs::read_to_string(root.join("failure.stderr")).unwrap(),
        "synthetic diagnostic"
    );
    std::fs::remove_dir_all(root).unwrap();

    let fixture = Fixture::new(json!([])).await;
    let root = fixture.root.clone();
    drop(fixture);
    assert!(!root.exists(), "successful fixture must be cleaned up");
}

#[tokio::test]
async fn timeout_retains_child_identity_outputs_and_reap_result() {
    let fixture = Fixture::new(json!([])).await;
    let root = fixture.root.clone();
    let stdout = root.join("timeout.stdout");
    let stderr = root.join("timeout.stderr");
    let mut child = Command::new("sh")
        .args([
            "-c",
            "read -r start; printf 'synthetic stdout' > \"$1\"; printf 'synthetic stderr' >&2; printf R; exec sleep 30",
            "synthetic-timeout",
        ])
        .arg(&stdout)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(std::fs::File::create_new(&stderr).unwrap())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    // Release the startup barrier, then wait for both diagnostic writes before timing out.
    let readiness = tokio::time::timeout(Duration::from_secs(15), async {
        child.stdin.take().unwrap().write_all(b"start\n").await?;
        child.stdout.take().unwrap().read_u8().await
    })
    .await;
    if !matches!(readiness, Ok(Ok(b'R'))) {
        let _ = fixture
            .wait_for_child("timeout", &mut child, Duration::ZERO)
            .await;
        panic!("synthetic child did not become ready: {readiness:?}");
    }
    let pid = child.id().unwrap();
    let result = fixture
        .wait_for_child("timeout", &mut child, Duration::from_millis(250))
        .await;
    assert!(result.is_err());
    let evidence: Value =
        serde_json::from_slice(&std::fs::read(root.join("timeout.timeout.json")).unwrap()).unwrap();
    assert_eq!(evidence["pid"], pid);
    assert!(evidence["initial"]["start_ticks"].as_u64().is_some());
    assert_eq!(
        evidence["initial"]["start_ticks"],
        evidence["before_kill"]["start_ticks"]
    );
    assert_eq!(evidence["try_wait_before_kill"], "Ok(None)");
    assert_eq!(evidence["kill"], "Ok(())");
    assert!(evidence["reap"].as_str().unwrap().starts_with("Ok(Ok("));
    assert!(!child.try_wait().unwrap().unwrap().success());
    assert!(evidence["after_reap"]["stat"].is_null());
    assert_eq!(evidence["stdout"], stdout.to_str().unwrap());
    assert_eq!(evidence["stderr"], stderr.to_str().unwrap());
    drop(fixture);
    assert_eq!(std::fs::read_to_string(stdout).unwrap(), "synthetic stdout");
    assert_eq!(std::fs::read_to_string(stderr).unwrap(), "synthetic stderr");
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn named_local_profile_isolates_requests_and_rejects_incomplete_responses() {
    let mut fixture = Fixture::with_responder(|request| {
        assert!(!request.to_ascii_lowercase().contains("authorization:"));
        if request.starts_with("GET /v1/models ") {
            return (
                200,
                "",
                json!({"data":[{"id":"unselected"},{"id":"local-a"},{"id":"local-b"}]}),
            );
        }
        assert!(request.starts_with("POST /v1/chat/completions "));
        let wire: Value = serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap();
        assert_eq!(wire["messages"][0]["role"], "system");
        assert_eq!(wire["messages"][1]["role"], "user");
        for name in [
            "stream",
            "temperature",
            "top_p",
            "top_k",
            "reasoning_effort",
            "max_completion_tokens",
            "tools",
        ] {
            assert!(wire.get(name).is_none(), "{wire}");
        }
        let prompt: Value =
            serde_json::from_str(wire["messages"][1]["content"].as_str().unwrap()).unwrap();
        let source = prompt["source_text"].as_str().unwrap();
        let (reason, message) = match source {
            "Truncate." => (json!("length"), json!({"content":"PRIVATE PARTIAL"})),
            "No status." => (Value::Null, json!({"content":"PRIVATE PARTIAL"})),
            "Refuse." => (
                json!("stop"),
                json!({"refusal":"PRIVATE REFUSAL","content":null}),
            ),
            "Tool call." => (
                json!("stop"),
                json!({"tool_calls":[{"type":"function"}],"content":"PRIVATE PARTIAL"}),
            ),
            "Other model." => return (
                200, "", json!({"model":"unselected","choices":[{"finish_reason":"stop","message":{"content":REPLY}}]})
            ),
            "Invalid option." => {
                return (
                    400,
                    "",
                    json!({"error":{"message":"PRIVATE ERROR","code":"unsupported_parameter"}}),
                )
            }
            "Redirect." => return (307, "location: /v1/chat/completions\r\n", json!({})),
            _ => {
                assert_eq!(source, SOURCE);
                assert_eq!(prompt["neighboring_context"], "READ ONLY");
                assert_eq!(prompt["glossary"], json!([["cache", "缓存"]]));
                (json!("stop"), json!({"content": REPLY}))
            }
        };
        (
            200,
            "",
            json!({"model":wire["model"],"choices":[{"finish_reason":reason,"message":message}]}),
        )
    })
    .await;
    let args = [
        "--profile",
        "local",
        "-l",
        "zh",
        "--context",
        "READ ONLY",
        "--term",
        "cache=缓存",
        SOURCE,
    ];
    fixture.configure_named("local-a", 5000);
    for label in ["initial", "replay"] {
        let (success, output, stderr) = fixture.run(label, &args).await;
        assert!(success, "{stderr}");
        assert_eq!(output.trim(), REPLY);
    }
    let posts = || {
        fixture
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|request| request.starts_with("POST"))
            .cloned()
            .collect::<Vec<_>>()
    };
    assert_eq!(
        fixture.requests.lock().unwrap().len(),
        2,
        "replay occurs before preflight"
    );
    assert_eq!(posts().len(), 1);
    for (label, model, output) in [
        ("output-cap", "local-a", 6000),
        ("model-change", "local-b", 6000),
    ] {
        fixture.configure_named(model, output);
        let (success, _, stderr) = fixture.run(label, &args).await;
        assert!(success, "{stderr}");
        let post = posts().last().unwrap().clone();
        let wire: Value = serde_json::from_str(post.split_once("\r\n\r\n").unwrap().1).unwrap();
        assert_eq!(wire["max_tokens"], output);
        assert_eq!(wire["model"], model);
    }
    assert_eq!(posts().len(), 3);

    for (label, source, error, requests) in [
        ("length", "Truncate.", "finish_reason_length", 2),
        ("incomplete", "No status.", "missing_terminal", 2),
        ("refused", "Refuse.", "refused", 1),
        ("tool-call", "Tool call.", "tool calls are unsupported", 1),
        (
            "other-model",
            "Other model.",
            "differs from the selected model",
            1,
        ),
        ("bad-option", "Invalid option.", "HTTP 400", 1),
        ("redirected", "Redirect.", "HTTP 307", 1),
        ("length-again", "Truncate.", "finish_reason_length", 2),
    ] {
        let before = posts().len();
        let (success, output, stderr) = fixture
            .run(label, &["--profile", "local", "-l", "zh", source])
            .await;
        assert!(!success, "{output:?} {stderr}");
        assert!(output.is_empty(), "{output}");
        assert!(stderr.contains(error), "{stderr}");
        assert!(!stderr.contains("PRIVATE"), "{stderr}");
        let observed = posts();
        assert_eq!(observed.len() - before, requests, "{label}");
        if requests == 2 {
            assert!(observed
                .last()
                .unwrap()
                .contains("previous_attempt_incomplete"));
        }
    }
    fixture.stop().await;
}

#[tokio::test]
async fn named_strict_snapshot_rejects_live_translation_and_planning_before_post() {
    let fixture = Fixture::with_responder(|request| {
        if request.starts_with("GET /v1/models ") {
            (200, "", json!({"data":[{"id":"other"}]}))
        } else {
            assert!(request.starts_with("POST /v1/chat/completions "));
            (200, "", json!({
                "model":"fixture",
                "choices":[{"finish_reason":"stop","message":{"role":"assistant","content":REPLY}}],
            }))
        }
    }).await;
    fixture.configure_named("fixture", 1024);
    let config =
        HotConfig::named_from_path(fixture.root.join(".config/hymt/config.toml"), "local").unwrap();
    let inspecting = TranslationClient::new(config.clone()).unwrap();
    let diagnostic = inspecting.inspect_backend().await.unwrap();
    assert_eq!(
        diagnostic.runtime.verification_status,
        BackendVerificationStatus::Unverified
    );
    let inspected = config.detached_snapshot();
    assert!(matches!(
        inspecting.preflight_backend().await,
        Err(ClientError::BackendPreflight(_))
    ));
    let rejected = config.detached_snapshot();
    let client = TranslationClient::new(inspected.clone()).unwrap();
    let history = HistoryDB::new(fixture.root.join("strict.db"));
    let segmenter = Segmenter::fallback();
    let template = TemplateType::Default;
    let prompt_opts = PromptOpts::default();
    let ctx = TranslationCtx {
        config: &inspected,
        client: &client,
        segmenter: &segmenter,
        history: &history,
        cache_enabled: false,
    };
    let text = translate_text(SOURCE, "zh", &template, &prompt_opts, &ctx).await;
    let batch = build_batch_plan(
        &fixture.root.join("source"),
        &rejected,
        &client,
        &segmenter,
        &history,
        &BatchPlanOpts {
            output_dir: None,
            target_lang: "zh",
            template: &template,
            prompt_opts: &prompt_opts,
            recursive: false,
            explicit_target: true,
            concurrency_override: None,
            no_cache: true,
        },
    )
    .await;
    let doc_input = fixture.root.join("input.md");
    let doc_output = fixture.root.join("output.md");
    std::fs::write(&doc_input, SOURCE).unwrap();
    let doc = run_doc_translation(
        &doc_input,
        &DocTranslationOpts {
            target_lang: "zh",
            config: &rejected,
            client: &client,
            segmenter: &segmenter,
            history: &history,
            output_path: Some(&doc_output),
            output_dir: None,
            recursive: false,
            template: &template,
            prompt_opts: &prompt_opts,
            explicit_target: true,
            cache_enabled: false,
        },
    )
    .await;
    let raw = client.translate_with_completion(SOURCE).await;
    let requests = fixture.requests.lock().unwrap();
    let methods = requests
        .iter()
        .map(|request| request.lines().next().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        methods,
        ["GET /v1/models HTTP/1.1"],
        "text={text:?}, batch accepted={}, document={doc:?}, raw accepted={}",
        batch.is_ok(),
        raw.is_ok()
    );
    let strict_failure = |error: &anyhow::Error| {
        matches!(
            error.downcast_ref::<ClientError>(),
            Some(ClientError::BackendPreflight(_))
        )
    };
    assert!(text.is_err_and(|err| strict_failure(&err)));
    assert!(batch.is_err_and(|err| strict_failure(&err)));
    assert!(doc.is_err_and(|err| strict_failure(&err)));
    assert!(matches!(raw, Err(ClientError::BackendPreflight(_))));
    assert!(!doc_output.exists());
}

#[tokio::test]
async fn named_strict_admissible_snapshot_reuses_inspection_without_extra_get() {
    let fixture = Fixture::with_responder(|request| {
        if request.starts_with("GET /v1/models ") {
            (200, "", json!({"data":[{"id":"fixture"}]}))
        } else {
            assert!(request.starts_with("POST /v1/chat/completions "));
            (200, "", json!({"model":"fixture","choices":[{"finish_reason":"stop","message":{"content":REPLY}}]}))
        }
    }).await;
    fixture.configure_named("fixture", 1024);
    let config =
        HotConfig::named_from_path(fixture.root.join(".config/hymt/config.toml"), "local").unwrap();
    TranslationClient::new(config.clone())
        .unwrap()
        .inspect_backend()
        .await
        .unwrap();
    let config = config.detached_snapshot();
    let client = TranslationClient::new(config.clone()).unwrap();
    let history = HistoryDB::new(fixture.root.join("strict.db"));
    let ctx = TranslationCtx {
        config: &config,
        client: &client,
        segmenter: &Segmenter::fallback(),
        history: &history,
        cache_enabled: false,
    };
    let output = translate_text(
        SOURCE,
        "zh",
        &TemplateType::Default,
        &PromptOpts::default(),
        &ctx,
    )
    .await
    .unwrap();
    assert_eq!(output.text, REPLY);
    let requests = fixture.requests.lock().unwrap();
    let methods = requests
        .iter()
        .map(|request| request.lines().next().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        methods,
        [
            "GET /v1/models HTTP/1.1",
            "POST /v1/chat/completions HTTP/1.1"
        ]
    );
}

#[tokio::test]
async fn named_estimate_uses_the_offline_plan_source_budget() {
    let fixture = Fixture::with_responder(|request| {
        assert!(request.starts_with("GET /v1/models "));
        (200, "", json!({"data":[{"id":"local-fixture"}]}))
    })
    .await;
    std::fs::write(
        fixture.root.join(".config/hymt/config.toml"),
        format!(
            r#"
[endpoint]
url = "{url}"
backend = "openai_compatible"
model = "local-fixture"

[backend]
per_request_context = 2066

[translation]
max_output_tokens = 1000
max_source_tokens_per_segment = 50

[profiles.local.endpoint]
url = "{url}"
backend = "openai_compatible"
model = "local-fixture"

[profiles.local.backend]
per_request_context = 2066

[profiles.local.translation]
max_output_tokens = 1000
"#,
            url = fixture.endpoint
        ),
    )
    .unwrap();
    let (ok, _, ordinary) = fixture
        .run("ordinary", &["estimate", "380", "-l", "zh"])
        .await;
    assert!(ok, "{ordinary}");
    assert!(
        ordinary.contains("estimated segments: 2, ~200 chars/segment"),
        "{ordinary}"
    );
    let (ok, _, named) = fixture
        .run(
            "named",
            &["estimate", "380", "--profile", "local", "-l", "zh"],
        )
        .await;
    assert!(ok, "{named}");
    let source = "a".repeat(380);
    let (ok, output, stderr) = fixture
        .run(
            "plan",
            &[
                "--plan-json",
                "--force-translate-all",
                "--profile",
                "local",
                "-l",
                "zh",
                &source,
            ],
        )
        .await;
    assert!(ok, "{stderr}");
    let plan: Value = serde_json::from_str(&output).unwrap();
    assert_eq!(plan["segments"], 4);
    assert_eq!(plan["budget"]["counting"], "approximate");
    assert_eq!(
        plan["budget"]["input_tokens"],
        json!([1066, 1066, 1066, 1066])
    );
    assert!(plan["runtime"].is_null());
    assert_eq!(fixture.requests.lock().unwrap().len(), 2);
    assert!(
        named.contains("estimated segments: 4, ~95 chars/segment"),
        "{named}"
    );
}
