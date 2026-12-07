use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("hymt-language-{}-{nonce}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir_all(root.join(".config/hymt")).unwrap();
        Self(root)
    }

    fn configure(&self, profile: &str, language: &str) {
        std::fs::write(
            self.0.join(".config/hymt/config.toml"),
            format!(
                "[endpoint]\nprofile = {profile:?}\nurl = 'offline'\n\
                 [translation]\nstrict_backend_preflight = true\n{language}"
            ),
        )
        .unwrap();
    }

    fn run(&self, args: &[&str], input: &[u8]) -> Output {
        let mut child = Command::new(env!("CARGO_BIN_EXE_hymt"))
            .args(args)
            .env_clear()
            .env("HOME", &self.0)
            .current_dir(&self.0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        if !input.is_empty() {
            child.stdin.take().unwrap().write_all(input).unwrap();
        }
        let output = child.wait_with_output().unwrap();
        assert!(
            !self.0.join(".cache").exists(),
            "offline command created a cache"
        );
        output
    }

    fn success(&self, args: &[&str], input: &[u8]) -> Value {
        let output = self.run(args, input);
        assert!(output.status.success(), "{output:?}");
        assert!(output.stderr.is_empty(), "{output:?}");
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn error(&self, args: &[&str], input: &[u8], code: &str) {
        let output = self.run(args, input);
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        let body: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(body["schema_version"], 1);
        assert_eq!(body["error"]["code"], code);
        let message = body["error"]["message"].as_str().unwrap();
        assert!(!message.is_empty());
        assert_eq!(
            String::from_utf8(output.stderr).unwrap(),
            format!("hymt: {message}\n")
        );
        assert!(!String::from_utf8(output.stdout)
            .unwrap()
            .contains("PRIVATE"));
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}

const RESOLVE: &[&str] = &["language", "resolve", "--json"];
const LIST: &[&str] = &["language", "list", "--json"];

#[test]
fn language_contract_resolves_stdin_file_and_positional_input() {
    let fixture = Fixture::new();
    fixture.configure("hy_mt2_7b", "");
    let english = fixture.success(RESOLVE, b"An English transcript");
    assert_eq!(
        english,
        json!({
            "schema_version": 1, "profile": "hy_mt2_7b", "primary": "zh", "secondary": "en",
            "target": {"code": "zh", "file_suffix": "zh-cn", "display_name": "Chinese"},
            "reason": "default_primary", "uncertain": false
        })
    );

    let chinese = "这是一段中文播客";
    std::fs::write(fixture.0.join("episode.txt"), chinese).unwrap();
    let from_file = fixture.success(&[RESOLVE, &["--file", "episode.txt"]].concat(), b"");
    assert_eq!(from_file, fixture.success(RESOLVE, chinese.as_bytes()));
    assert_eq!(
        from_file["target"],
        json!({
            "code": "en", "file_suffix": "en", "display_name": "English"
        })
    );
    assert_eq!(from_file["reason"], "cjk_secondary");
    assert_eq!(from_file["uncertain"], false);
    for literal in ["-l", "--help"] {
        assert_eq!(
            fixture.success(&[RESOLVE, &["--", literal]].concat(), b""),
            fixture.success(RESOLVE, literal.as_bytes()),
        );
    }

    for (args, code, reason) in [
        (["中文", "English"], "zh", "default_primary"),
        (["这是一段中文播客", "hi"], "en", "cjk_secondary"),
    ] {
        let mixed = fixture.success(&[RESOLVE, &args].concat(), b"");
        assert_eq!(mixed["target"]["code"], code);
        assert_eq!(mixed["reason"], reason);
        assert_eq!(mixed["uncertain"], true);
    }
    assert_eq!(fixture.success(RESOLVE, b" \n")["uncertain"], true);
}

#[test]
fn language_contract_reloads_defaults_and_profile_between_processes() {
    let fixture = Fixture::new();
    fixture.configure(
        "hy_mt2_7b",
        "[language]\nprimary = 'ZH_TW'\nsecondary = 'fr'\n",
    );
    let chinese = "这是一段中文播客".as_bytes();
    let first = fixture.success(RESOLVE, chinese);
    assert_eq!(first["primary"], "ZH_TW");
    assert_eq!(first["secondary"], "fr");
    assert_eq!(first["target"]["code"], "fr");
    let legacy = fixture.success(LIST, b"");
    assert_eq!(legacy["schema_version"], 1);
    assert_eq!(legacy["profile"], "hy_mt2_7b");
    assert_eq!(legacy["languages"].as_array().unwrap().len(), 38);
    let extended = [RESOLVE, &["-l", "kk_cyrl"]].concat();
    fixture.error(&extended, b"PRIVATE", "unsupported_language");

    fixture.configure(
        "hy_mt3_7b",
        "[language]\nprimary = 'fr'\nsecondary = 'yue'\n",
    );
    let latest = fixture.success(RESOLVE, chinese);
    assert_eq!(latest["primary"], "fr");
    assert_eq!(latest["secondary"], "yue");
    assert_eq!(latest["target"]["code"], "fr");
    assert_eq!(latest["reason"], "default_primary");
    assert_eq!(latest["uncertain"], true);

    let list = fixture.success(LIST, b"");
    assert_eq!(list, fixture.success(LIST, b""));
    assert_eq!(list["profile"], "hy_mt3_7b");
    assert_eq!(list["languages"].as_array().unwrap().len(), 102);
    for (alias, code, suffix, name) in [
        ("kk_cyrl", "kk-Cyrl", "kk-cyrl", "Cyrillic Kazakh"),
        ("ZH_TW", "zh-Hant", "zh-hant", "Traditional Chinese"),
        ("yue", "yue", "yue", "Cantonese"),
        ("ja_JP", "ja", "ja", "Japanese"),
    ] {
        let result = fixture.success(&[RESOLVE, &["-l", alias]].concat(), b"PRIVATE");
        let target = json!({"code": code, "file_suffix": suffix, "display_name": name});
        assert_eq!(result["target"], target);
        assert!(list["languages"].as_array().unwrap().contains(&target));
        assert_eq!(result["reason"], "explicit");
        assert_eq!(result["uncertain"], false);
    }
}

#[test]
fn language_contract_reports_errors_without_echoing_input_or_config() {
    let fixture = Fixture::new();
    fixture.configure("hy_mt2_7b", "");
    fixture.error(RESOLVE, b"PRIVATE\xff", "invalid_utf8");
    fixture.error(
        &[RESOLVE, &["--file", "PRIVATE"]].concat(),
        b"",
        "input_read_failed",
    );
    fixture.error(
        &[RESOLVE, &["--file", "."]].concat(),
        b"",
        "input_read_failed",
    );
    fixture.error(
        &[RESOLVE, &["--PRIVATE"]].concat(),
        b"",
        "invalid_arguments",
    );
    fixture.configure("PRIVATE", "");
    fixture.error(LIST, b"", "config_error");
}
