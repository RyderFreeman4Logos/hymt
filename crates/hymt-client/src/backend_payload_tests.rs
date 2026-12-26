use std::fs;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::ChatPayload;
use hymt_core::config::{GenerationBackend, GenerationSettings, HotConfig, Setting};

static NEXT_CONFIG_ID: AtomicUsize = AtomicUsize::new(0);

fn settings() -> GenerationSettings {
    GenerationSettings {
        temperature: Setting::Value(0.7),
        top_p: Setting::Value(0.6),
        top_k: Setting::Disabled,
        repetition_penalty: Setting::Value(1.05),
        min_p: Setting::Disabled,
        repeat_last_n: Setting::Disabled,
    }
}

fn payload(backend: GenerationBackend, stream: bool) -> serde_json::Value {
    serde_json::to_value(ChatPayload::from_generation_settings(
        "translate this",
        128,
        "hy-mt2".to_owned(),
        stream,
        &settings(),
        backend,
    ))
    .expect("payload must serialize")
}

fn payload_from_config(contents: &str) -> serde_json::Value {
    let id = NEXT_CONFIG_ID.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!(
        "hymt-client-payload-{}-{id}.toml",
        std::process::id()
    ));
    fs::write(&path, contents).expect("write config fixture");

    let result = {
        let config = HotConfig::from_path(&path).expect("load config fixture");
        let settings = config.generation_settings().expect("generation settings");
        let backend = config.generation_backend().expect("generation backend");
        serde_json::to_value(ChatPayload::from_generation_settings(
            "translate this",
            128,
            "hy-mt2".to_owned(),
            false,
            &settings,
            backend,
        ))
        .expect("payload must serialize")
    };

    fs::remove_file(path).expect("remove config fixture");
    result
}

#[test]
fn hy_mt2_7b_profile_omits_sampling_without_explicit_override() {
    let object =
        payload_from_config("[endpoint]\nprofile = \"hy_mt2_7b\"\nbackend = \"llama_cpp\"\n");

    assert_eq!(object["max_tokens"], 128);
    for key in [
        "temperature",
        "top_p",
        "top_k",
        "repeat_penalty",
        "repetition_penalty",
        "min_p",
        "repeat_last_n",
    ] {
        assert!(
            object.get(key).is_none(),
            "profiled server-default request must omit {key}"
        );
    }
}

#[test]
fn explicit_profile_override_is_serialized_with_llama_cpp_wire_keys() {
    let object = payload_from_config(
        "[endpoint]\nprofile = \"hy_mt2_7b\"\nbackend = \"llama_cpp\"\n\n[inference.override]\ntemperature = 0.8\nrepetition_penalty = 1.1\n",
    );

    assert_eq!(object["temperature"], 0.8);
    assert_eq!(object["repeat_penalty"], 1.1);
    assert!(object.get("repetition_penalty").is_none());
    for key in ["top_p", "top_k", "min_p", "repeat_last_n"] {
        assert!(
            object.get(key).is_none(),
            "unconfigured override must omit {key}"
        );
    }
}

#[test]
fn openai_compatible_omits_nonstandard_sampling_extensions() {
    let object = payload(GenerationBackend::OpenAiCompatible, false);

    assert_eq!(object["temperature"], 0.7);
    assert_eq!(object["top_p"], 0.6);
    for key in [
        "top_k",
        "repeat_penalty",
        "repetition_penalty",
        "min_p",
        "repeat_last_n",
    ] {
        assert!(
            object.get(key).is_none(),
            "openai_compatible must not send nonstandard {key} without an explicit adapter"
        );
    }
}

#[test]
fn llama_cpp_and_vllm_use_distinct_repetition_penalty_wire_keys() {
    let llama = payload(GenerationBackend::LlamaCpp, false);
    assert_eq!(llama["repeat_penalty"], 1.05);
    assert!(llama.get("repetition_penalty").is_none());

    let vllm = payload(GenerationBackend::Vllm, false);
    assert_eq!(vllm["repetition_penalty"], 1.05);
    assert!(vllm.get("repeat_penalty").is_none());
}

#[test]
fn disabled_top_k_uses_each_adapter_documented_wire_value() {
    let llama = payload(GenerationBackend::LlamaCpp, false);
    assert_eq!(llama["top_k"], 0);

    let vllm = payload(GenerationBackend::Vllm, false);
    assert_eq!(vllm["top_k"], -1);
}

#[test]
fn server_default_omits_every_backend_specific_sampling_field() {
    for backend in [GenerationBackend::LlamaCpp, GenerationBackend::Vllm] {
        let object = serde_json::to_value(ChatPayload::from_generation_settings(
            "translate this",
            128,
            String::new(),
            false,
            &GenerationSettings::server_defaults(),
            backend,
        ))
        .expect("payload must serialize");

        for key in [
            "top_k",
            "repeat_penalty",
            "repetition_penalty",
            "min_p",
            "repeat_last_n",
        ] {
            assert!(
                object.get(key).is_none(),
                "{backend:?} server-default payload must omit {key}"
            );
        }
    }
}

#[test]
fn streaming_and_non_streaming_use_the_same_llama_sampling_policy() {
    let non_streaming = payload(GenerationBackend::LlamaCpp, false);
    let mut streaming = payload(GenerationBackend::LlamaCpp, true);

    assert!(non_streaming.get("stream").is_none());
    assert_eq!(streaming["stream"], true);
    streaming
        .as_object_mut()
        .expect("payload object")
        .remove("stream");
    assert_eq!(streaming, non_streaming);
}

#[test]
fn inference_cache_refresh_keeps_identity_and_respects_bypass() {
    use super::contract_test_support::config_fixture;
    use super::TranslationClient;

    let fixture = config_fixture("http://127.0.0.1:1/v1", "llama_cpp", None, "", false);
    let original = TranslationClient::new(fixture.config.clone()).unwrap();
    let app = original
        .clone()
        .with_app_cache_refresh(true)
        .with_cache_refresh(false);
    let refresh = original
        .clone()
        .with_cache_refresh(true)
        .with_app_cache_refresh(false)
        .with_config(fixture.config)
        .unwrap()
        .with_cache_bypass(false);
    let retry = refresh.with_cache_bypass(true);
    assert!(app.app_cache_refresh() && !app.cache_refresh());
    assert!(refresh.app_cache_refresh() && refresh.cache_refresh());
    assert!(!refresh.cache_bypass() && retry.cache_bypass());
    for name in ["x-hymt-cache-refresh", "x-bf-eh-x-hymt-cache-refresh"] {
        assert!(!original.build_headers().contains_key(name));
        assert!(!app.build_headers().contains_key(name));
        assert_eq!(refresh.build_headers()[name], "1");
        assert!(!retry.build_headers().contains_key(name));
    }
    for name in ["x-hymt-cache-bypass", "x-bf-eh-x-hymt-cache-bypass"] {
        assert!(!refresh.build_headers().contains_key(name));
        assert_eq!(retry.build_headers()[name], "1");
    }
    for stream in [false, true] {
        assert_eq!(
            original.request_bytes("same prompt", stream).unwrap(),
            serde_json::to_vec(&refresh.build_payload("same prompt", stream).unwrap()).unwrap()
        );
    }
}

#[test]
fn inference_cache_bypass_preserves_identity_and_shared_io() {
    use super::contract_test_support::config_fixture;
    use super::TranslationClient;
    use std::sync::Arc;

    let fixture = config_fixture("http://127.0.0.1:1/v1", "llama_cpp", None, "", false);
    let original = TranslationClient::new(fixture.config.clone()).unwrap();
    let bypass = original
        .with_cache_bypass(true)
        .clone()
        .with_config(fixture.config)
        .unwrap()
        .with_cache_bypass(false);
    assert!(Arc::ptr_eq(
        &original.inner.semaphore,
        &bypass.inner.semaphore
    ));
    for name in ["x-hymt-cache-bypass", "x-bf-eh-x-hymt-cache-bypass"] {
        assert!(original.build_headers().get(name).is_none());
        assert!(original
            .with_cache_bypass(false)
            .build_headers()
            .get(name)
            .is_none());
        assert_eq!(bypass.build_headers()[name], "1");
    }
    for stream in [false, true] {
        assert_eq!(
            serde_json::to_value(original.build_payload("same prompt", stream).unwrap()).unwrap(),
            serde_json::to_value(bypass.build_payload("same prompt", stream).unwrap()).unwrap()
        );
    }
}
