use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::time::SystemTime;

use serde_json::Value;

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let nonce = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("hymt-named-{}-{nonce}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir_all(root.join(".config/hymt")).unwrap();
        Self(root)
    }

    fn configure(&self, config: &str) {
        std::fs::write(self.0.join(".config/hymt/config.toml"), config).unwrap();
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_hymt"))
            .args(args)
            .env_clear()
            .env("HOME", &self.0)
            .current_dir(&self.0)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}

#[test]
fn named_plan_is_offline() {
    let fixture = Fixture::new();
    fixture.configure(
        r#"
[profiles.sol.endpoint]
backend = "openai"
model = "gpt-6.2-sol"

[profiles.sol.backend]
per_request_context = 32768

[profiles.sol.translation]
max_output_tokens = 8192
reasoning_reserve_tokens = 4096
strict_backend_preflight = true
"#,
    );
    let result = fixture.run(&["--profile", "sol", "--plan-json", "Private transcript."]);
    assert!(result.status.success(), "{result:?}");
    let plan: Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(plan["schema_version"], 1);
    assert_eq!(plan["profile"]["name"], "sol");
    assert_eq!(plan["profile"]["model"], "gpt-6.2-sol");
    assert!(plan["runtime"].is_null());
    assert!(!String::from_utf8(result.stdout)
        .unwrap()
        .contains("Private transcript"));
}

fn official_profile(model: &str, effort: &str) -> String {
    format!(
        r#"
[endpoint]
model = "usual-hy-mt"
profile = "hy_mt3_7b"
backend = "llama_cpp"
api_key = "BASE_KEY_MUST_NOT_LEAK"

[language]
primary = "ja"

[profiles.sol.endpoint]
backend = "openai"
model = "{model}"

[profiles.sol.backend]
per_request_context = 32768

[profiles.sol.translation]
max_output_tokens = 8192
reasoning_reserve_tokens = 4096

[profiles.sol.inference]
reasoning_effort = "{effort}"
"#
    )
}

#[test]
fn named_plan_hashes_bind_inputs_and_config_without_disclosing_them() {
    let fixture = Fixture::new();
    fixture.configure(&official_profile("gpt-6.2-astra", "low"));
    let run = |extra: &[&str]| {
        let mut args = vec!["--plan-json", "--profile", "sol", "Confidential input."];
        args.extend_from_slice(extra);
        let result = fixture.run(&args);
        assert!(result.status.success(), "{result:?}");
        let raw = std::str::from_utf8(&result.stdout).unwrap();
        for text in [
            "Confidential input.",
            "Private context",
            "Private glossary",
            "BASE_KEY_MUST_NOT_LEAK",
        ] {
            assert!(!raw.contains(text), "{raw}");
        }
        serde_json::from_str::<Value>(raw).unwrap()
    };
    let baseline = run(&[]);
    assert_eq!(baseline, run(&[]));
    assert_eq!(baseline, run(&["--no-cache"]));
    assert_eq!(baseline["target"], "ja");
    assert_eq!(baseline["budget"]["completion_tokens"], 8192);
    assert_eq!(baseline["budget"]["reasoning_reserve_tokens"], 4096);
    assert_eq!(baseline["budget"]["counting"], "approximate");
    for changed in [
        &["--context", "Private context"][..],
        &["--term", "example=Private glossary"][..],
        &["--force-translate-all"][..],
        &["more"][..],
    ] {
        assert_ne!(baseline["plan_sha256"], run(changed)["plan_sha256"]);
    }
    fixture.configure(&official_profile("gpt-6.2-sol", "low"));
    assert_ne!(baseline["inference_sha256"], run(&[])["inference_sha256"]);
    fixture.configure(&official_profile("gpt-6.2-astra", "medium"));
    assert_ne!(baseline["inference_sha256"], run(&[])["inference_sha256"]);

    let result = fixture.run(&["--profile", "sol", "language", "resolve", "--json", "text"]);
    assert!(result.status.success(), "{result:?}");
    assert_eq!(
        serde_json::from_slice::<Value>(&result.stdout).unwrap()["target"]["code"],
        "ja"
    );
    let usual = fixture.run(&["--plan-json", "ordinary input."]);
    assert!(usual.status.success(), "{usual:?}");
    let usual: Value = serde_json::from_slice(&usual.stdout).unwrap();
    assert!(usual["profile"]["name"].is_null());
    assert_eq!(usual["profile"]["model"], "usual-hy-mt");
}

#[test]
fn named_openai_rejects_unsupported_options_and_missing_credentials() {
    let fixture = Fixture::new();
    let valid = official_profile("gpt-6.2-sol", "medium");
    for (config, expected) in [
        (official_profile("gpt-6.2-sol", "none"), "reasoning_effort"),
        (official_profile("unsupported-model", "medium"), "gpt-6.2"),
        (
            format!("{valid}\n[profiles.sol.inference.override]\ntemperature = 0.0\n"),
            "cannot represent",
        ),
        (
            format!("{valid}\n[profiles.sol.inference.override]\ntools = []\n"),
            "unsupported sampling option",
        ),
        (
            valid.replace(
                "backend = \"openai\"",
                "backend = \"openai\"\nurl = \"http://127.0.0.1:1/v1\"",
            ),
            "fixed official HTTPS",
        ),
        (
            valid.replace(
                "reasoning_reserve_tokens = 4096",
                "reasoning_reserve_tokens = 8192",
            ),
            "less than max_output_tokens",
        ),
        (
            valid.replace(
                "max_output_tokens = 8192",
                "max_output_tokens = 8192\nstrict_token_budget = true",
            ),
            "refuses approximate",
        ),
    ] {
        fixture.configure(&config);
        let result = fixture.run(&["--profile", "sol", "--plan-json", "Private input."]);
        assert!(!result.status.success(), "{result:?}");
        assert!(result.stdout.is_empty());
        assert!(
            String::from_utf8_lossy(&result.stderr).contains(expected),
            "{result:?}"
        );
    }
    fixture.configure(&valid);
    let result = fixture.run(&["--profile", "sol", "Private input."]);
    assert!(!result.status.success(), "{result:?}");
    assert!(result.stdout.is_empty());
    assert!(String::from_utf8_lossy(&result.stderr).contains("requires a valid OPENAI_API_KEY"));

    let result = fixture.run(&["--profile", "typo", "Private input."]);
    assert!(!result.status.success(), "{result:?}");
    assert!(String::from_utf8_lossy(&result.stderr).contains("profile is missing"));
}

#[test]
fn named_empty_stdin_plan_matches_empty_file() {
    let fixture = Fixture::new();
    fixture.configure(&official_profile("gpt-6.2-sol", "low"));
    std::fs::write(fixture.0.join("empty.txt"), "").unwrap();
    let stdin = fixture.run(&["--profile", "sol", "--plan-json", "-l", "zh"]);
    let file = fixture.run(&["--profile", "sol", "--plan-json", "-l", "zh", "empty.txt"]);
    assert!(stdin.status.success(), "{stdin:?}");
    assert!(file.status.success(), "{file:?}");
    let plan: Value = serde_json::from_slice(&stdin.stdout).unwrap();
    assert_eq!(plan, serde_json::from_slice::<Value>(&file.stdout).unwrap());
    assert_eq!(plan["schema_version"], 1);
    assert_eq!(plan["segments"], 0);
    assert_eq!(plan["budget"]["input_tokens"], serde_json::json!([]));
    assert!(plan["runtime"].is_null());
}

#[test]
fn named_general_plan_splits_source_within_final_budget() {
    let fixture = Fixture::new();
    fixture.configure(
        r#"
[profiles.local.endpoint]
backend = "openai_compatible"
url = "http://127.0.0.1:1/v1"
model = "local-fixture"

[profiles.local.backend]
per_request_context = 2066

[profiles.local.translation]
max_output_tokens = 1000
"#,
    );
    let source = "The morning train crossed the river shortly before the station opened. The evening train stopped outside the station just before it started raining.";
    let plan = |source| {
        let result = fixture.run(&[
            "--profile",
            "local",
            "--plan-json",
            "-l",
            "zh",
            "--force-translate-all",
            source,
        ]);
        assert!(result.status.success(), "{result:?}");
        serde_json::from_slice::<Value>(&result.stdout).unwrap()
    };
    let prose = plan(source);
    assert_eq!(prose["segments"], 2);
    let escaped = format!(r#"The fixture reads "{}"."#, r"\".repeat(60));
    let escaped = plan(&escaped);
    assert!(escaped["segments"].as_u64().unwrap() > 1);
    for plan in [prose, escaped] {
        let inputs = plan["budget"]["input_tokens"].as_array().unwrap();
        assert_eq!(inputs.len() as u64, plan["segments"].as_u64().unwrap());
        assert!(inputs.iter().all(|input| input.as_u64().unwrap() <= 1066));
    }
}

#[test]
fn named_malformed_endpoint_enums_do_not_echo_values() {
    let fixture = Fixture::new();
    let valid = official_profile("gpt-6.2-sol", "low");
    let mut leaked = Vec::new();
    for (key, config) in [
        (
            "backend",
            valid.replace(
                "backend = \"openai\"",
                r#"backend = { api_key = "SYNTHETIC_ONLY" }"#,
            ),
        ),
        (
            "profile",
            valid.replace(
                "backend = \"openai\"",
                "backend = \"openai\"\nprofile = { api_key = \"SYNTHETIC_ONLY\" }",
            ),
        ),
    ] {
        fixture.configure(&config);
        let result = fixture.run(&["--profile", "sol", "--plan-json", "Fixture."]);
        assert!(!result.status.success());
        assert!(result.stdout.is_empty());
        let stderr = String::from_utf8(result.stderr).unwrap();
        assert!(stderr.contains(&format!("endpoint.{key}")), "{stderr}");
        if stderr.contains("SYNTHETIC_ONLY") {
            leaked.push(key);
        }
    }
    assert!(leaked.is_empty(), "unredacted values for {leaked:?}");
}
