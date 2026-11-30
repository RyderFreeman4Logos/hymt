use hymt_core::runtime::BackendRuntimeInfo;
use serde_json::{json, Value};

fn q6_props() -> Value {
    json!({
        "model_alias": "hy-mt3-7b-q6_k-90aa8361",
        "model_path": "/models/Hy-MT3-7B-Q6_K.gguf",
        "build_info": "b1-074f1f3",
        "chat_template": include_str!("fixtures/hy-mt3-7b-chat-template.jinja"),
        "eos_token": "<|eos|>",
    })
}

fn attests(props: &Value) -> bool {
    BackendRuntimeInfo::from_llama_cpp_props(props, 1)
        .unwrap()
        .attests_hy_mt3("hy-mt3-7b-q6_k-90aa8361")
}

#[test]
fn mt3_attestation_accepts_the_published_build_info_and_agreeing_build() {
    let mut props = q6_props();
    assert!(attests(&props));
    props["build"] = "b1-074f1f3".into();
    // The generic model field can legitimately contain a path instead of the alias.
    props["model"] = json!("/models/Hy-MT3-7B-Q6_K.gguf");
    assert!(attests(&props));
}

#[test]
fn mt3_attestation_rejects_conflicting_raw_build_fields() {
    for (build, build_info) in [("b1-074f1f3", "b1-deadbee"), ("b1-deadbee", "b1-074f1f3")] {
        let mut props = q6_props();
        props["build"] = build.into();
        props["build_info"] = build_info.into();
        let parsed = BackendRuntimeInfo::from_llama_cpp_props(&props, 1).unwrap();
        assert_eq!(parsed.build.as_deref(), Some(build));
        assert!(!parsed.attests_hy_mt3("hy-mt3-7b-q6_k-90aa8361"));
    }
}

#[test]
fn mt3_attestation_requires_the_published_raw_build_info() {
    for build_info in [None, Some(Value::Null)] {
        let mut props = q6_props();
        props.as_object_mut().unwrap().remove("build_info");
        if let Some(value) = build_info {
            props["build_info"] = value;
        }
        props["build"] = "b1-074f1f3".into();
        let parsed = BackendRuntimeInfo::from_llama_cpp_props(&props, 1).unwrap();
        assert_eq!(parsed.build.as_deref(), Some("b1-074f1f3"));
        assert!(!parsed.attests_hy_mt3("hy-mt3-7b-q6_k-90aa8361"));
    }
}

#[test]
fn mt3_attestation_requires_the_published_raw_model_alias() {
    let mut props = q6_props();
    props.as_object_mut().unwrap().remove("model_alias");
    props["model"] = "hy-mt3-7b-q6_k-90aa8361".into();
    let parsed = BackendRuntimeInfo::from_llama_cpp_props(&props, 1).unwrap();
    assert_eq!(
        parsed.served_model.as_deref(),
        Some("hy-mt3-7b-q6_k-90aa8361")
    );
    assert!(!parsed.attests_hy_mt3("hy-mt3-7b-q6_k-90aa8361"));
}

#[test]
fn mt3_attestation_rejects_a_different_candidate_basename() {
    let original = q6_props();
    assert!(attests(&original));
    for path in [json!("/models/Hy-MT3-7B-Q4_K_M.gguf"), Value::Null] {
        let mut changed = original.clone();
        changed["model_path"] = path;
        assert!(!attests(&changed));
    }
}

#[test]
fn mt3_attestation_rejects_an_unattested_executable_build() {
    let original = q6_props();
    assert!(attests(&original));
    for build in [
        "fixture-b123",
        "b1-deadbee",
        "074f1f3f",
        "074f1f3f730c1d17f34645d62c1859c74bedbdd8",
        "b2-074f1f3",
        "b1-074f1f3-dirty",
        "",
    ] {
        let mut changed = original.clone();
        changed["build_info"] = build.into();
        assert!(!attests(&changed), "{build}");
    }
}
