#![cfg(feature = "telegram")]

#[path = "../src/telegram/mod.rs"]
mod telegram;

use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use hymt_cache::history::HistoryDB;
use hymt_client::TranslationClient;
use hymt_core::config::HotConfig;
use hymt_core::model_profile::ModelProfile;
use hymt_core::runtime::BackendVerificationStatus;
use hymt_core::templates::{PromptOpts, TemplateType};
use hymt_segment::Segmenter;
use hymt_translate::{plan_translation, TokenCountingSource};
use serde_json::{json, Value};
use telegram::poll::{handle_update, TelegramDocumentApi, TelegramMessageApi, Update};

const SOURCE: &str =
    "FIRSTOWNER café apple.\r\n\r\n```txt\r\nraw 雪 & <tag>\r\n```\r\n\r\nSECONDOWNER omega.";
const LONG_SOURCE: &str = "LONGOWNER needs a document reply.";
const ERROR_SOURCE: &str = "ERROROWNER triggers a transport failure.";

struct Fixture {
    dir: PathBuf,
    server: Child,
}

struct ChildGuard {
    child: Child,
    complete: bool,
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if !self.complete {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

impl Fixture {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!(
            "hymt-parity-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
        let server = Command::new("python3")
            .arg(manifest.join("tests/support/parity_cache.py"))
            .arg(manifest.join("../../scripts/hymt-inference-cache.py"))
            .arg(&dir)
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .stdin(Stdio::null())
            .spawn()
            .unwrap();
        let mut fixture = Self { dir, server };
        let deadline = Instant::now() + Duration::from_secs(15);
        while !fixture.dir.join("port").exists() {
            assert!(
                fixture.server.try_wait().unwrap().is_none(),
                "fixture exited before readiness"
            );
            assert!(Instant::now() < deadline, "fixture did not become ready");
            std::thread::sleep(Duration::from_millis(20));
        }
        fixture
    }

    fn configure(&self) -> PathBuf {
        let home = self.dir.join("home");
        let config_dir = home.join(".config/hymt");
        std::fs::create_dir_all(&config_dir).unwrap();
        let port = std::fs::read_to_string(self.dir.join("port")).unwrap();
        let config = format!(
            "[endpoint]\nurl=\"http://127.0.0.1:{port}/v1\"\nbackend=\"llama_cpp\"\nmodel=\"Hy-MT2-7B\"\nprofile=\"generic\"\n\
             [backend]\ntotal_context=24576\nparallel_slots=3\nper_request_context=8192\n\
             [translation]\nmax_output_tokens=1024\nmax_source_tokens_per_segment=384\nconcurrency=1\ntimeout=10\nmax_retries=0\n\
             [completeness]\nmax_retries=0\n[cache]\nenabled=false\n\
             [telegram]\naccept_documents=true\nowners=[42]\nmode=\"owners\"\n"
        );
        std::fs::write(config_dir.join("config.toml"), config).unwrap();
        home
    }

    fn records(&self, name: &str) -> Vec<Value> {
        std::fs::read_to_string(self.dir.join(name))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if !matches!(self.server.try_wait(), Ok(Some(_))) {
            let _ = self.server.kill();
            let _ = self.server.wait();
        }
        if let Err(error) = std::fs::remove_dir_all(&self.dir) {
            if !std::thread::panicking() {
                panic!("remove parity fixture: {error}");
            }
        }
    }
}

#[derive(Clone)]
struct FakeBot {
    bytes: Arc<Vec<u8>>,
    calls: Arc<Mutex<Vec<(String, String)>>>,
}

impl FakeBot {
    fn new(source: &str) -> Self {
        Self {
            bytes: Arc::new(source.as_bytes().to_vec()),
            calls: Arc::default(),
        }
    }

    fn replies(&self) -> Vec<(String, String)> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(kind, _)| kind == "message" || kind.starts_with("document:"))
            .cloned()
            .collect()
    }
}

impl TelegramMessageApi for FakeBot {
    async fn send_chat_action(&self, _: i64, _: &str) -> anyhow::Result<()> {
        Ok(())
    }
    async fn send_message(&self, _: i64, text: &str) -> anyhow::Result<i64> {
        self.calls
            .lock()
            .unwrap()
            .push(("message".into(), text.into()));
        Ok(1)
    }
    async fn edit_message(&self, _: i64, _: i64, _: &str) -> anyhow::Result<()> {
        Ok(())
    }
}

impl TelegramDocumentApi for FakeBot {
    async fn download_document(&self, file_id: &str, _: u64) -> anyhow::Result<Vec<u8>> {
        assert_eq!(file_id, "fixture-id");
        self.calls
            .lock()
            .unwrap()
            .push(("download".into(), file_id.into()));
        Ok(self.bytes.as_ref().clone())
    }
    async fn send_document(&self, _: i64, name: &str, text: &str) -> anyhow::Result<()> {
        self.calls
            .lock()
            .unwrap()
            .push((format!("document:{name}"), text.into()));
        Ok(())
    }
}

async fn bot(home: &Path, source: &str, filename: Option<&str>) -> (anyhow::Result<()>, FakeBot) {
    let config = HotConfig::from_path(home.join(".config/hymt/config.toml")).unwrap();
    let client = TranslationClient::new(config.clone()).unwrap();
    let segmenter = hymt_segment::create_segmenter(config.model_profile().unwrap()).unwrap();
    let history = HistoryDB::new(home.join("bot-history.db"));
    let api = FakeBot::new(source);
    let update: Update = serde_json::from_value(json!({
        "update_id": 1, "message": {"chat": {"id": 42, "type": "private"},
        "document": {"file_id": "fixture-id", "file_name": filename,
        "mime_type": filename.is_none().then_some("text/markdown"), "file_size": source.len()}}
    }))
    .unwrap();
    let result = handle_update(
        &config,
        &api,
        &client,
        &segmenter,
        &history,
        Some(7),
        update,
    )
    .await;
    (result, api)
}

async fn bot_text(
    home: &Path,
    source: &str,
    segmenter: &Segmenter,
) -> (anyhow::Result<()>, FakeBot) {
    let config = HotConfig::from_path(home.join(".config/hymt/config.toml")).unwrap();
    let client = TranslationClient::new(config.clone()).unwrap();
    let history = HistoryDB::new(home.join("bot-history.db"));
    let api = FakeBot::new(source);
    let update: Update = serde_json::from_value(json!({
        "update_id": 1, "message": {"chat": {"id": 42, "type": "private"}, "text": source}
    }))
    .unwrap();
    let result = handle_update(&config, &api, &client, segmenter, &history, Some(7), update).await;
    (result, api)
}

#[tokio::test]
async fn telegram_mt3_strict_text_preflights_on_miss_and_replays_offline() {
    // The regular gate checks preflight ordering without downloading any assets.
    // A deployment run can also prove replay using the exact upstream assets.
    let assets = std::env::var_os("HYMT_TELEGRAM_PARITY_MT3_ASSETS").map(PathBuf::from);
    let template = assets
        .as_ref()
        .map(|dir| std::fs::read_to_string(dir.join("chat_template.jinja")).unwrap())
        .unwrap_or_else(|| "<|eos|>".to_owned());
    let profile = ModelProfile::HyMt3_7b;
    let alias = profile.gguf_aliases()[0];
    let segmenter = Segmenter::new(assets.as_ref().map(|dir| dir.join("tokenizer.json"))).unwrap();
    if assets.is_some() {
        assert!(profile.matches_chat_template(&template));
        assert_eq!(segmenter.tokenizer_identity(), profile.tokenizer_sha256());
    }
    for stream in [false, true] {
        let mut fixture = Fixture::new();
        let home = fixture.configure();
        let path = home.join(".config/hymt/config.toml");
        let config = std::fs::read_to_string(&path)
            .unwrap()
            .replace("Hy-MT2-7B", alias)
            .replace(
                "profile=\"generic\"",
                &format!("profile=\"{}\"", profile.id()),
            )
            .replace("total_context=24576", "total_context=8192")
            .replace("parallel_slots=3", "parallel_slots=1")
            .replace(
                "[translation]",
                "[translation]\nstrict_token_budget=true\nstrict_backend_preflight=true",
            )
            .replace("[cache]\nenabled=false", "[cache]\nenabled=true")
            .replace("[telegram]", &format!("[telegram]\nstream={stream}"));
        std::fs::write(&path, &config).unwrap();
        std::fs::write(
            fixture.dir.join("mt3-props.json"),
            serde_json::to_vec(&json!({
                "model_alias": alias, "eos_token": "<|eos|>", "chat_template": template,
                "model_path": "/synthetic/Hy-MT3-7B-Q6_K.gguf", "build_info": "b1-074f1f3",
                "n_ctx": 8192, "n_parallel": 1,
            }))
            .unwrap(),
        )
        .unwrap();

        let source = "FIRSTOWNER café apple.";
        let (result, api) = bot_text(&home, source, &segmenter).await;
        assert_eq!(
            fixture.records("props.jsonl"),
            [json!("/props")],
            "{result:?}"
        );
        if assets.is_none() {
            let error = format!("{:#}", result.unwrap_err());
            assert!(error.contains("strict backend preflight"), "{error}");
            assert!(api.replies().is_empty());
            assert!(fixture.records("requests.jsonl").is_empty());
            continue;
        }
        result.unwrap();
        assert_eq!(api.replies(), [("message".into(), "FIRSTRESULT".into())]);
        assert_eq!(fixture.records("upstream.jsonl").len(), 1);

        // The shared cache retains /props even if the origin can still serve a
        // cache miss. Strict token budgeting needs a fresh template observation.
        std::fs::write(fixture.dir.join("props-unavailable"), []).unwrap();
        let strict_budget_config = config.replace(
            "strict_backend_preflight=true",
            "strict_backend_preflight=false",
        );
        std::fs::write(&path, &strict_budget_config).unwrap();
        let strict_budget = HotConfig::from_path(&path).unwrap();
        let runtime = TranslationClient::new(strict_budget)
            .unwrap()
            .preflight_backend()
            .await
            .unwrap()
            .runtime;
        assert_eq!(
            runtime.verification_status,
            BackendVerificationStatus::Historical
        );
        let uncached_source = "SECONDOWNER omega.";
        let (result, api) = bot_text(&home, uncached_source, &segmenter).await;
        let error = format!("{:#}", result.unwrap_err());
        assert!(
            error.contains("strict_token_budget=true refuses approximate"),
            "{error}"
        );
        assert!(api.replies().is_empty());
        assert_eq!(fixture.records("requests.jsonl").len(), 1);
        assert_eq!(fixture.records("upstream.jsonl").len(), 1);

        std::fs::write(
            &path,
            strict_budget_config.replace("strict_token_budget=true", "strict_token_budget=false"),
        )
        .unwrap();
        let approximate = HotConfig::from_path(&path).unwrap();
        approximate.set_backend_runtime_info(runtime);
        let plan = plan_translation(
            uncached_source,
            "zh",
            &approximate,
            &segmenter,
            &TemplateType::Default,
            &PromptOpts::default(),
        )
        .unwrap();
        assert_eq!(
            plan.token_budget.counting_source,
            TokenCountingSource::Approximate
        );
        let (result, api) = bot_text(&home, uncached_source, &segmenter).await;
        result.unwrap();
        assert_eq!(api.replies(), [("message".into(), "SECONDRESULT".into())]);
        assert_eq!(fixture.records("upstream.jsonl").len(), 2);

        std::fs::write(&path, config).unwrap();
        fixture.server.kill().unwrap();
        fixture.server.wait().unwrap();

        let (result, api) = bot_text(&home, source, &segmenter).await;
        result.unwrap();
        assert_eq!(api.replies(), [("message".into(), "FIRSTRESULT".into())]);
        let latest = HistoryDB::new(home.join("bot-history.db"))
            .fetch_recent(Some(1))
            .unwrap();
        assert_eq!(latest.len(), 1);
        assert!(latest[0]
            .inference_fingerprint
            .starts_with("historical-replay:"));
    }
}

#[tokio::test]
async fn telegram_opt_in_preserves_code_only_text_as_one_reply() {
    let fixture = Fixture::new();
    let home = fixture.configure();
    let source = "```txt\nraw 雪 & <tag>\n```";
    let (result, api) = bot_text(&home, source, &Segmenter::fallback()).await;
    result.unwrap();
    assert_eq!(api.replies(), [("message".into(), source.into())]);
    assert!(fixture.records("requests.jsonl").is_empty());
}

fn cli(home: &Path, source: &str, file_output: bool) -> std::process::Output {
    let source_path = home.join("source.md");
    std::fs::write(&source_path, source).unwrap();
    let binary = std::env::var_os("HYMT_PARITY_TEST_BINARY")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_hymt").into());
    let mut command = Command::new(binary);
    command
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .env("XDG_STATE_HOME", home.join(".local/state"))
        .args(["--no-progress", "-y"]);
    if file_output {
        command.arg("-o").arg(home.join("output.md"));
    }
    let stdout = home.join("cli-stdout");
    let stderr = home.join("cli-stderr");
    let child = command
        .arg(source_path)
        .stdin(Stdio::null())
        .stdout(std::fs::File::create(&stdout).unwrap())
        .stderr(std::fs::File::create(&stderr).unwrap())
        .spawn()
        .unwrap();
    let mut child = ChildGuard {
        child,
        complete: false,
    };
    let deadline = Instant::now() + Duration::from_secs(30);
    let status = loop {
        if let Some(status) = child.child.try_wait().unwrap() {
            child.complete = true;
            break status;
        }
        assert!(Instant::now() < deadline, "CLI exceeded its deadline");
        std::thread::sleep(Duration::from_millis(20));
    };
    std::process::Output {
        status,
        stdout: std::fs::read(stdout).unwrap(),
        stderr: std::fs::read(stderr).unwrap(),
    }
}

fn request_batch(fixture: &Fixture, start: usize) -> Vec<String> {
    let records = fixture.records("requests.jsonl");
    let batch = &records[start..];
    assert_eq!(batch.len(), 2, "unexpected requests: {records:?}");
    let mut bodies: Vec<String> = batch
        .iter()
        .map(|record| {
            assert_eq!(record["status"], 200);
            record["body"].as_str().unwrap().to_owned()
        })
        .collect();
    // Requests may reach the server in either order. Compare complete bodies in
    // source order and verify the reconstructed input separately below.
    bodies.sort_by_key(|body| {
        let payload: Value = serde_json::from_str(body).unwrap();
        let prompt = payload["messages"][0]["content"].as_str().unwrap();
        let part = prompt.split_once("\n\n").unwrap().1;
        SOURCE
            .find(part)
            .expect("request source missing from input")
    });
    bodies
}

#[tokio::test]
async fn telegram_translates_japanese_around_inline_images() {
    let fixture = Fixture::new();
    let home = fixture.configure();
    let japanese = "FIRSTOWNER 国際機関の設立計画について説明します。";
    let image = format!("![](data:image/png;base64,{})", "AAAA".repeat(1100));
    let source = format!("{japanese}\n\n{image}\n\n原有中文保持不变。");
    let (result, api) = bot(&home, &source, Some("example.md")).await;
    assert!(result.is_ok(), "{result:?}");
    let requests = fixture.records("upstream.jsonl");
    assert_eq!(requests.len(), 1);
    let prompt = requests[0]["messages"][0]["content"].as_str().unwrap();
    assert!(prompt.ends_with(japanese));
    assert!(!prompt.contains("base64"));
    assert_eq!(
        api.replies(),
        [(
            "document:example.zh-cn.md".into(),
            source.replace(japanese, "FIRSTRESULT")
        )]
    );
}

#[tokio::test]
async fn cli_and_telegram_document_share_requests_cache_and_output() {
    let _ = telegram::run_telegram_bot;
    for bot_first in [true, false] {
        let fixture = Fixture::new();
        let home = fixture.configure();
        let (bot_result, bot_api, file_output, bodies);
        if bot_first {
            (bot_result, bot_api) = bot(&home, SOURCE, Some("source.md")).await;
            assert!(bot_result.is_ok(), "{bot_result:?}");
            bodies = request_batch(&fixture, 0);
            file_output = cli(&home, SOURCE, true);
            assert!(
                file_output.status.success(),
                "{}",
                String::from_utf8_lossy(&file_output.stderr)
            );
            assert_eq!(request_batch(&fixture, 2), bodies);
        } else {
            file_output = cli(&home, SOURCE, true);
            assert!(
                file_output.status.success(),
                "{}",
                String::from_utf8_lossy(&file_output.stderr)
            );
            bodies = request_batch(&fixture, 0);
            (bot_result, bot_api) = bot(&home, SOURCE, Some("source.txt")).await;
            assert!(bot_result.is_ok(), "{bot_result:?}");
            assert_eq!(request_batch(&fixture, 2), bodies);
        }
        assert_eq!(fixture.records("upstream.jsonl").len(), 2);
        let source_parts: Vec<String> = bodies
            .iter()
            .map(|body| {
                let payload: Value = serde_json::from_str(body).unwrap();
                assert_eq!(payload["stream"], true);
                assert_eq!(payload["logit_bias"], serde_json::json!({"3": -100}));
                assert_eq!(payload["max_tokens"], 512);
                payload["messages"][0]["content"]
                    .as_str()
                    .unwrap()
                    .split_once("\n\n")
                    .unwrap()
                    .1
                    .to_owned()
            })
            .collect();
        assert_eq!(
            source_parts,
            ["FIRSTOWNER café apple.", "SECONDOWNER omega."]
        );
        assert_eq!(
            format!(
                "{}\r\n\r\n```txt\r\nraw 雪 & <tag>\r\n```\r\n\r\n{}",
                source_parts[0], source_parts[1]
            ),
            SOURCE
        );
        let file = std::fs::read(home.join("output.md")).unwrap();
        assert_eq!(
            file,
            "FIRSTRESULT\r\n\r\n```txt\r\nraw 雪 & <tag>\r\n```\r\n\r\nSECONDRESULT".as_bytes()
        );
        let replies = bot_api.replies();
        assert!(bot_api
            .calls
            .lock()
            .unwrap()
            .contains(&("download".into(), "fixture-id".into())));
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0].0, "message");
        assert_eq!(replies[0].1.as_bytes(), file);
        assert!(String::from_utf8_lossy(&file).contains("```txt\r\nraw 雪 & <tag>\r\n```"));
        let stdout = cli(&home, SOURCE, false);
        assert!(
            stdout.status.success(),
            "{}",
            String::from_utf8_lossy(&stdout.stderr)
        );
        assert_eq!(request_batch(&fixture, 4), bodies);
        assert_eq!(stdout.stdout, [file.as_slice(), b"\n"].concat());
        assert_eq!(fixture.records("upstream.jsonl").len(), 2);
        assert_eq!(
            fixture
                .records("requests.jsonl")
                .iter()
                .map(|request| request["cache"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["MISS", "MISS", "HIT", "HIT", "HIT", "HIT"]
        );
    }
}

#[tokio::test]
async fn telegram_cache_controls_apply_only_to_the_current_text_document_or_reply() {
    let fixture = Fixture::new();
    let home = fixture.configure();
    let path = home.join(".config/hymt/config.toml");
    let config = std::fs::read_to_string(&path)
        .unwrap()
        .replace("[cache]", "[cache]\nreverse=true")
        .replace(
            "mode=\"owners\"",
            "mode=\"groups\"\ngroups=[-100,-101]\nstream=false",
        );
    std::fs::write(&path, config).unwrap();
    let config = HotConfig::from_path(path).unwrap();
    let client = TranslationClient::new(config.clone()).unwrap();
    let history = HistoryDB::new(home.join("bot-history.db"));
    let segmenter = Segmenter::fallback();
    let source = "MEMORYOWNER preserves this exact English paragraph.";
    let translated = "翻译测试保留了原始段落及其格式。";
    let fresh = "A fresh translation.";
    let chat = json!({"id": -100, "type": "supergroup"});
    let document = json!({"file_id": "fixture-id", "file_name": "sample.txt"});
    let reply = json!({"chat": chat, "from": {"id": 42}, "document": document});
    let mut requests = 0;
    for (mut message, payload, expected, provenance) in [
        (json!({"document": document}), source, translated, "MISS"),
        (json!({"text": translated}), "", source, ""),
        (
            json!({"text": format!("/nocache {translated}")}),
            "",
            fresh,
            "BYPASS",
        ),
        (json!({"text": translated}), "", source, ""),
        (
            json!({"caption": "/refreshcache", "document": document}),
            source,
            translated,
            "MISS",
        ),
        (
            json!({"text": "/nocache@Bot", "reply_to_message": reply}),
            translated,
            fresh,
            "BYPASS",
        ),
        (json!({"document": document}), translated, source, ""),
        (
            json!({"text": format!("/refreshcache {source}")}),
            "",
            translated,
            "MISS",
        ),
        (
            json!({"caption": "/nocache", "document": document}),
            source,
            translated,
            "BYPASS",
        ),
        (json!({"text": source}), "", translated, "HIT"),
        (
            json!({"text": "/nocache MEMORYOWNER a different original."}),
            "",
            translated,
            "BYPASS",
        ),
        (json!({"text": translated}), "", source, ""),
    ] {
        message["chat"] = chat.clone();
        message["from"] = json!({"id": 42});
        let update = serde_json::from_value(json!({"update_id": 1, "message": message})).unwrap();
        let api = FakeBot::new(payload);
        handle_update(
            &config,
            &api,
            &client,
            &segmenter,
            &history,
            Some(7),
            update,
        )
        .await
        .unwrap();
        assert_eq!(api.replies(), [("message".into(), expected.into())]);
        let records = fixture.records("requests.jsonl");
        if !provenance.is_empty() {
            assert_eq!(records[requests]["cache"], provenance);
            requests += 1;
        }
        assert_eq!(records.len(), requests);
    }
    assert_eq!(fixture.records("upstream.jsonl").len(), requests - 1);

    let update = serde_json::from_value(json!({
        "update_id": 2, "message": {
            "chat": chat, "from": {"id": 42}, "text": format!("/refreshcache {source}")
        }
    }))
    .unwrap();
    let api = FakeBot::new("");
    handle_update(
        &config,
        &api,
        &client.with_cache_bypass(true),
        &segmenter,
        &history,
        Some(7),
        update,
    )
    .await
    .unwrap();
    assert_eq!(
        fixture.records("requests.jsonl")[requests]["cache"],
        "BYPASS"
    );

    for (bot, chat, sender, anonymous) in [
        (8, -100, Some(42), false),
        (7, -101, Some(42), false),
        (7, -100, Some(43), false),
        (7, -100, None, false),
        (7, -100, Some(42), true),
    ] {
        let update = serde_json::from_value(json!({
            "update_id": 2, "message": {
                "chat": {"type": "supergroup", "id": chat},
                "from": sender.map(|id| json!({"id": id})),
                "sender_chat": anonymous.then(|| json!({"id": chat})),
                "text": translated
            }
        }))
        .unwrap();
        let api = FakeBot::new("");
        handle_update(
            &config,
            &api,
            &client,
            &segmenter,
            &history,
            Some(bot),
            update,
        )
        .await
        .unwrap();
        assert_eq!(api.replies(), [("message".into(), fresh.into())]);
    }
}

#[tokio::test]
async fn telegram_cache_commands_cannot_claim_access_or_download_another_users_reply() {
    let fixture = Fixture::new();
    let home = fixture.configure();
    let path = home.join(".config/hymt/config.toml");
    let config = std::fs::read_to_string(&path)
        .unwrap()
        .replace("[telegram]", "[telegram]\nclaim_password=\"test-only\"");
    std::fs::write(&path, config).unwrap();
    let config = HotConfig::from_path(path).unwrap();
    let client = TranslationClient::new(config.clone()).unwrap();
    let history = HistoryDB::new(home.join("bot-history.db"));
    let segmenter = Segmenter::fallback();
    let document = json!({"file_id": "fixture-id", "file_name": "sample.txt"});
    let unauthorized = json!({"id": 43, "type": "private"});
    let owner = json!({"id": 42, "type": "private"});
    for message in [
        json!({"chat": {"id":-444,"type":"supergroup"}, "text": "/nocache"}),
        json!({"chat": {"id":-444,"type":"channel"}, "caption": "/refreshcache"}),
        json!({"chat": unauthorized, "text": "/refreshcache"}),
        json!({"chat": unauthorized, "text": "/nocache /claim test-only"}),
        json!({"chat": unauthorized, "text": "/refreshcache FIRSTOWNER"}),
        json!({"chat": unauthorized, "caption": "/nocache", "document": document}),
        json!({"chat": owner, "from": {"id": 42}, "text": "/refreshcache",
            "reply_to_message": {"chat": owner, "from": {"id": 43}, "document": document}}),
        json!({"chat": owner, "text": "/nocache", "reply_to_message": {"chat": owner, "document": document}}),
    ] {
        let chat_id = message["chat"]["id"].as_i64().unwrap();
        let update = serde_json::from_value(json!({"update_id": 1, "message": message})).unwrap();
        let api = FakeBot::new("FIRSTOWNER");
        handle_update(
            &config,
            &api,
            &client,
            &segmenter,
            &history,
            Some(7),
            update,
        )
        .await
        .unwrap();
        if chat_id < 0 {
            assert!(api.replies().is_empty());
        } else if chat_id == 43 {
            assert!(api.replies()[0].1.starts_with("Unauthorized."));
        }
        assert!(api
            .calls
            .lock()
            .unwrap()
            .iter()
            .all(|(kind, _)| kind == "message"));
        assert_eq!(config.telegram_owners(), [42]);
    }
    assert!(fixture.records("requests.jsonl").is_empty());
}

#[tokio::test]
async fn telegram_long_text_returns_complete_attachment_in_both_modes() {
    let fixture = Fixture::new();
    let home = fixture.configure();
    let path = home.join(".config/hymt/config.toml");
    let config = std::fs::read_to_string(&path).unwrap();
    for stream in [true, false] {
        std::fs::write(
            &path,
            config.replace("[telegram]", &format!("[telegram]\nstream={stream}")),
        )
        .unwrap();
        let (result, api) = bot_text(&home, LONG_SOURCE, &Segmenter::fallback()).await;
        result.unwrap();
        assert_eq!(
            api.replies(),
            [("document:translated.zh-cn.txt".into(), "L".repeat(4100))]
        );
    }
}

#[tokio::test]
async fn telegram_upload_and_runtime_failure_follow_real_handler() {
    let fixture = Fixture::new();
    let home = fixture.configure();
    let (result, api) = bot(&home, LONG_SOURCE, Some("folder/原稿.TXT")).await;
    assert!(result.is_ok(), "{result:?}");
    let requests = fixture.records("requests.jsonl");
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["cache"], "MISS");
    let cli_output = cli(&home, LONG_SOURCE, true);
    assert!(
        cli_output.status.success(),
        "{}",
        String::from_utf8_lossy(&cli_output.stderr)
    );
    let file = std::fs::read(home.join("output.md")).unwrap();
    let replies = api.replies();
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0].0, "document:原稿.zh-cn.TXT");
    assert_eq!(replies[0].1.as_bytes(), file);

    let long_ascii = format!("{}.md", "x".repeat(252));
    let long_unicode = format!("{}xy.TXT", "雨".repeat(83));
    for (name, expected) in [
        (None, "translated.zh-cn.md".into()),
        (
            Some(long_ascii.as_str()),
            format!("{}.zh-cn.md", "x".repeat(246)),
        ),
        (
            Some(long_unicode.as_str()),
            format!("{}.zh-cn.TXT", "雨".repeat(81)),
        ),
    ] {
        let (result, api) = bot(&home, LONG_SOURCE, name).await;
        assert!(result.is_ok(), "{result:?}");
        let replies = api.replies();
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0].0, format!("document:{expected}"));
        assert_eq!(replies[0].1.as_bytes(), file);
    }
    let requests = fixture.records("requests.jsonl");
    assert_eq!(requests.len(), 5);
    for request in &requests[1..] {
        assert_eq!(request["cache"], "HIT");
        assert_eq!(request["body"], requests[0]["body"]);
    }
    assert_eq!(fixture.records("upstream.jsonl").len(), 1);
    let (result, api) = bot(&home, ERROR_SOURCE, Some("source.txt")).await;
    assert!(result.is_err());
    assert!(api.replies().is_empty());
    let cli_error = cli(&home, ERROR_SOURCE, false);
    assert!(!cli_error.status.success());
    assert!(cli_error.stdout.is_empty());
}
