use std::path::PathBuf;

use hymt_bench::{
    compare_benchmarks, load_corpus, load_decision_gates, run_benchmark,
    run_service_defaults_benchmark, validate_corpus, RunMode, RunOptions,
};

fn repo_path(relative: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(relative)
}

fn mock_options(output_dir: PathBuf) -> RunOptions {
    RunOptions {
        corpus_path: repo_path("benchmarks/corpus/v1.json"),
        systems_path: repo_path("benchmarks/systems.toml"),
        gates_path: repo_path("benchmarks/decision-gates.toml"),
        output_dir,
        mode: RunMode::Mock,
        baseline_path: None,
        system_ids: Vec::new(),
    }
}

fn mark_fixture_live(report: &mut hymt_bench::BenchmarkReport) {
    report.metadata.mode = "live".into();
    for identity in &mut report.metadata.systems {
        identity.endpoint_configured = true;
        identity.tokenizer_revision = Some("fixture-tokenizer-revision".into());
        identity.backend_version = Some("fixture-backend-version".into());
    }
    for record in &mut report.records {
        record.timing.latency_ms = Some(25.0);
    }
}

#[test]
fn corpus_is_versioned_diverse_and_valid() {
    let corpus = load_corpus(&repo_path("benchmarks/corpus/v1.json")).unwrap();
    validate_corpus(&corpus).unwrap();

    assert!(corpus.examples.len() >= 50);
    assert_eq!(corpus.schema_version, "hymt-benchmark-corpus/v1");
    for category in [
        "zh-en-prose",
        "additional-language-pairs",
        "ui-strings",
        "long-paragraphs",
        "terminology",
        "style",
        "context-aware",
        "cli-help",
        "markdown",
        "structured-data",
        "mixed-language",
        "multi-segment",
        "adversarial-repetition-truncation",
        "original-literary",
    ] {
        assert!(
            corpus
                .examples
                .iter()
                .any(|example| example.category == category),
            "missing benchmark category {category}"
        );
    }
    assert!(corpus
        .examples
        .iter()
        .all(|example| !example.expected_preserved_tokens.is_empty()));
}

#[test]
fn mock_run_emits_machine_and_human_reports_with_reproducibility_metadata() {
    let output = tempfile::tempdir().unwrap();
    let report = run_benchmark(&mock_options(output.path().to_path_buf())).unwrap();

    assert!(report.records.len() >= 50 * 4);
    assert_eq!(report.metadata.mode, "mock");
    assert_eq!(report.metadata.cache.status, "disabled");
    assert!(!report.metadata.benchmark_commit.is_empty());
    assert!(report.metadata.corpus_sha256.len() >= 32);
    assert!(
        report.gates.iter().all(|gate| gate.passed),
        "{:#?}",
        report.gates
    );
    assert!(report
        .records
        .iter()
        .all(|record| record.metrics.chrf == Some(1.0)));
    assert!(report
        .records
        .iter()
        .all(|record| record.metrics.preservation_rate == 1.0));
    assert!(report.records.iter().all(|record| {
        record.metrics.structured_parse_success != Some(false)
            && !record.metrics.truncated_or_incomplete
    }));
    assert!(report.records.iter().all(|record| {
        record
            .metrics
            .source_language_residue_rate
            .is_none_or(|rate| rate <= 0.2)
    }));

    let json = output.path().join("results.json");
    let markdown = output.path().join("report.md");
    assert!(json.is_file());
    assert!(markdown.is_file());
    let markdown = std::fs::read_to_string(markdown).unwrap();
    assert!(markdown.contains("# HyMT translation benchmark"));
    assert!(markdown.contains("## Decision gates"));
    assert!(markdown.contains("first-token latency"));
}

#[test]
fn dry_run_validates_the_harness_without_executing_backends() {
    let output = tempfile::tempdir().unwrap();
    let report = run_benchmark(&RunOptions {
        mode: RunMode::DryRun,
        ..mock_options(output.path().to_path_buf())
    })
    .unwrap();

    assert_eq!(report.metadata.mode, "dry-run");
    assert!(report.records.is_empty());
    assert!(report.gates.iter().all(|gate| gate.passed));
    assert!(output.path().join("results.json").is_file());
}

#[test]
fn decision_gates_are_versioned_and_cover_required_tradeoffs() {
    let gates = load_decision_gates(&repo_path("benchmarks/decision-gates.toml")).unwrap();
    assert_eq!(gates.schema_version, "hymt-benchmark-gates/v1");
    assert!(gates.quality.min_chrf > 0.0);
    assert_eq!(gates.preservation.min_rate, 1.0);
    assert!(gates.truncation.max_rate < 0.1);
    assert!(gates.quantization.q4_vs_q6_max_chrf_drop > 0.0);
    assert!(gates.sampler.max_chrf_spread > 0.0);
}

#[test]
fn explicit_generation_comparison_requires_the_exact_corpus_and_full_coverage() {
    let output = tempfile::tempdir().unwrap();
    let baseline_dir = output.path().join("baseline");
    let candidate_dir = output.path().join("candidate");
    let baseline = mock_options(baseline_dir.clone());
    let baseline = RunOptions {
        system_ids: vec!["llama-cpp-q6-k".into()],
        ..baseline
    };
    run_service_defaults_benchmark(&baseline).unwrap();
    let baseline_report = baseline_dir.join("results.json");

    let candidate = RunOptions {
        system_ids: vec!["hy-mt3-q6-k".into()],
        ..mock_options(candidate_dir.clone())
    };
    let mut report = run_service_defaults_benchmark(&candidate).unwrap();
    let candidate_report = candidate_dir.join("results.json");
    let previous = RunOptions {
        baseline_path: Some(baseline_report.clone()),
        ..candidate.clone()
    };
    assert!(run_service_defaults_benchmark(&previous)
        .unwrap_err()
        .to_string()
        .contains("baseline is missing metadata"));

    let compare = || {
        compare_benchmarks(
            &candidate.corpus_path,
            &baseline_report,
            "llama-cpp-q6-k",
            &candidate_report,
            "hy-mt3-q6-k",
        )
    };
    let comparison = compare().unwrap();
    assert_eq!(comparison["chrf_delta"], 0.0);
    assert_eq!(
        comparison["candidate"]["identity"]["gguf_source"]["filename"],
        "Hy-MT3-7B-Q6_K.gguf"
    );
    assert_eq!(
        comparison["candidate"]["summary"]["samples"],
        load_corpus(&candidate.corpus_path).unwrap().examples.len()
    );

    let only_record = report.records.pop().unwrap();
    std::fs::write(&candidate_report, serde_json::to_vec(&report).unwrap()).unwrap();
    assert!(compare()
        .unwrap_err()
        .to_string()
        .contains("lacks 1 corpus example"));

    report.records.push(only_record.clone());
    report.records.push(only_record);
    std::fs::write(&candidate_report, serde_json::to_vec(&report).unwrap()).unwrap();
    assert!(compare()
        .unwrap_err()
        .to_string()
        .contains("duplicate example"));

    report.metadata.prompt_schema_version = "different prompt".into();
    std::fs::write(&candidate_report, serde_json::to_vec(&report).unwrap()).unwrap();
    assert!(compare().unwrap_err().to_string().contains("prompt schema"));
}

#[test]
fn saved_comparison_requires_one_identity_matching_every_selected_record() {
    let output = tempfile::tempdir().unwrap();
    let archive =
        run_service_defaults_benchmark(&mock_options(output.path().to_path_buf())).unwrap();
    let baseline_path = output.path().join("results.json");
    let candidate_path = output.path().join("candidate.json");
    let candidate_id = "hy-mt3-q6-k";
    let compare = |report: &hymt_bench::BenchmarkReport| {
        std::fs::write(&candidate_path, serde_json::to_vec(report).unwrap()).unwrap();
        compare_benchmarks(
            &repo_path("benchmarks/corpus/v1.json"),
            &baseline_path,
            "llama-cpp-q6-k",
            &candidate_path,
            candidate_id,
        )
    };

    let comparison = compare(&archive).unwrap();
    let side = &comparison["candidate"];
    assert_eq!(side["identity"]["id"], candidate_id);
    for field in ["backend", "quantization"] {
        assert_eq!(side["identity"][field], side["summary"][field]);
    }

    let mut ambiguous = archive.clone();
    let mut duplicate = archive
        .metadata
        .systems
        .iter()
        .find(|metadata| metadata.id == candidate_id)
        .unwrap()
        .clone();
    duplicate.gguf_sha256 = Some("f".repeat(64));
    ambiguous.metadata.systems.push(duplicate);
    let mut unchecked = Vec::new();
    if !matches!(compare(&ambiguous), Err(error) if error.to_string().contains("duplicate metadata"))
    {
        unchecked.push("duplicate metadata".to_owned());
    }

    let mut selected = archive
        .records
        .iter()
        .enumerate()
        .filter_map(|(index, record)| {
            (record.system_id == candidate_id && record.sampler_id == "service-defaults")
                .then_some(index)
        });
    let first = selected.next().unwrap();
    let last = selected.next_back().unwrap();
    for index in [first, last] {
        for field in ["backend", "quantization"] {
            let mut contradictory = archive.clone();
            let record = &mut contradictory.records[index];
            if field == "backend" {
                record.backend = "vllm".into();
            } else {
                record.quantization = "Q4_K_M".into();
            }
            let example_id = &archive.records[index].example_id;
            if !matches!(compare(&contradictory), Err(error)
                if error.to_string().contains("contradicts metadata") && error.to_string().contains(example_id))
            {
                unchecked.push(format!("{example_id} {field}"));
            }
        }
    }
    assert!(
        unchecked.is_empty(),
        "unreported identity violations: {unchecked:?}"
    );
}

#[test]
fn service_defaults_entry_rejects_a_sampler_with_client_overrides() {
    let output = tempfile::tempdir().unwrap();
    let systems = std::fs::read_to_string(repo_path("benchmarks/systems.toml")).unwrap();
    let systems = systems.replacen(
        "id = \"service-defaults\"\nclient_overrides = false",
        "id = \"service-defaults\"\nclient_overrides = true\ntop_p = 0.8",
        1,
    );
    let systems_path = output.path().join("systems.toml");
    std::fs::write(&systems_path, systems).unwrap();
    let options = RunOptions {
        systems_path,
        system_ids: vec!["transformers".into()],
        ..mock_options(output.path().join("report"))
    };
    assert!(
        matches!(run_service_defaults_benchmark(&options), Err(error)
        if error.to_string().contains("service-defaults must not configure client overrides"))
    );
    assert!(!options.output_dir.exists());
}

#[test]
fn live_comparison_rejects_same_weights_and_contradictory_runtime_identity() {
    let output = tempfile::tempdir().unwrap();
    let baseline_options = RunOptions {
        system_ids: vec!["llama-cpp-q6-k".into()],
        ..mock_options(output.path().join("baseline"))
    };
    let candidate_options = RunOptions {
        system_ids: vec!["hy-mt3-q6-k".into()],
        ..mock_options(output.path().join("candidate"))
    };
    let mut baseline = run_service_defaults_benchmark(&baseline_options).unwrap();
    let mut candidate = run_service_defaults_benchmark(&candidate_options).unwrap();
    candidate.metadata.systems[0].id = "unconfigured-candidate".into();
    for record in &mut candidate.records {
        record.system_id = "unconfigured-candidate".into();
    }
    let baseline_path = baseline_options.output_dir.join("results.json");
    let candidate_path = candidate_options.output_dir.join("results.json");
    let compare = |baseline: &hymt_bench::BenchmarkReport,
                   candidate: &hymt_bench::BenchmarkReport| {
        std::fs::write(&baseline_path, serde_json::to_vec(baseline).unwrap()).unwrap();
        std::fs::write(&candidate_path, serde_json::to_vec(candidate).unwrap()).unwrap();
        compare_benchmarks(
            &baseline_options.corpus_path,
            &baseline_path,
            "llama-cpp-q6-k",
            &candidate_path,
            "unconfigured-candidate",
        )
    };
    mark_fixture_live(&mut baseline);
    mark_fixture_live(&mut candidate);
    baseline.metadata.systems[0].model = Some("Hy-MT2-7B.i1-Q6_K.gguf".into());
    baseline.metadata.systems[0].model_revision = Some("a".repeat(40));
    baseline.metadata.systems[0].gguf_sha256 = Some("a".repeat(64));
    candidate.metadata.systems[0].model = Some("hy-mt3-7b-q6-k".into());
    candidate.metadata.systems[0].model_revision =
        Some("769b1a2c00af445807aa1b623a43f21549b9feae".into());
    candidate.metadata.systems[0].gguf_sha256 = Some("b".repeat(64));
    let comparison = compare(&baseline, &candidate).unwrap();
    assert_eq!(comparison["latency_p50_ms_delta"], 0.0);
    assert_eq!(comparison["latency_p95_ms_delta"], 0.0);
    assert!(comparison["baseline"]["summary"]["first_token_latency_p50_ms"].is_null());

    let mut admitted = Vec::new();
    for field in [
        "endpoint",
        "backend",
        "quantization",
        "tokenizer",
        "build",
        "GGUF",
    ] {
        let mut changed = baseline.clone();
        let identity = &mut changed.metadata.systems[0];
        match field {
            "endpoint" => identity.endpoint_configured = false,
            "backend" => {
                identity.backend = "vllm".into();
                for record in &mut changed.records {
                    record.backend = identity.backend.clone();
                }
            }
            "quantization" => {
                identity.quantization = "Q4_K_M".into();
                for record in &mut changed.records {
                    record.quantization = identity.quantization.clone();
                }
            }
            "tokenizer" => identity.tokenizer_revision = None,
            "build" => identity.backend_version = Some(" ".into()),
            "GGUF" => identity.gguf_sha256 = None,
            _ => unreachable!(),
        }
        if compare(&changed, &candidate).is_ok() {
            admitted.push(field.to_owned());
        }
    }
    for latency in [None, Some(0.0), Some(-1.0)] {
        let mut changed = candidate.clone();
        changed.records.last_mut().unwrap().timing.latency_ms = latency;
        if compare(&baseline, &changed).is_ok() {
            admitted.push(format!("latency={latency:?}"));
        }
    }
    for (status, method) in [
        ("enabled", baseline.metadata.cache.method.as_str()),
        (
            "disabled",
            "no HyMT cache client; Cache-Control: no-store and unique run header",
        ),
    ] {
        let mut changed_baseline = baseline.clone();
        let mut changed_candidate = candidate.clone();
        for changed in [&mut changed_baseline, &mut changed_candidate] {
            changed.metadata.cache.status = status.into();
            changed.metadata.cache.method = method.into();
        }
        if compare(&changed_baseline, &candidate).is_ok() {
            admitted.push(format!("baseline cache {status}: {method}"));
        }
        if compare(&baseline, &changed_candidate).is_ok() {
            admitted.push(format!("candidate cache {status}: {method}"));
        }
    }
    for first_token in [-1.0, 25.1] {
        let mut changed = candidate.clone();
        changed
            .records
            .last_mut()
            .unwrap()
            .timing
            .first_token_latency_ms = Some(first_token);
        if compare(&baseline, &changed).is_ok() {
            admitted.push(format!("first-token latency={first_token}"));
        }
    }
    let mut changed = candidate.clone();
    changed.records.last_mut().unwrap().timing.latency_ms = Some(f64::from_bits(1));
    if compare(&baseline, &changed).is_ok() {
        admitted.push("unrepresentable throughput".into());
    }
    for stored in [None, Some(999_999.0)] {
        let mut changed = candidate.clone();
        let slow = changed.records.last_mut().unwrap();
        slow.output = "雨🙂".into();
        slow.timing.latency_ms = Some(1000.0);
        slow.timing.first_token_latency_ms = Some(0.0);
        slow.timing.throughput_chars_per_second = stored;
        let expected = changed
            .records
            .iter()
            .map(|row| row.output.chars().count() as f64 * 1000.0 / row.timing.latency_ms.unwrap())
            .sum::<f64>()
            / changed.records.len() as f64;
        let checked = compare(&baseline, &changed).unwrap();
        let summary = &checked["candidate"]["summary"];
        assert_eq!(summary["first_token_latency_p50_ms"], 0.0);
        if !summary["throughput_chars_per_second"]
            .as_f64()
            .is_some_and(|actual| (actual - expected).abs() < 1e-10)
        {
            admitted.push(format!("stored throughput={stored:?}"));
        }
    }
    for (side, expected) in [
        ("baseline", &baseline.metadata.cache),
        ("candidate", &candidate.metadata.cache),
    ] {
        if comparison[side]["cache"] != serde_json::to_value(expected).unwrap() {
            admitted.push(format!("missing {side} cache proof"));
        }
    }
    assert!(
        admitted.is_empty(),
        "unsupported live evidence was admitted: {admitted:?}"
    );

    let mut hex_baseline = baseline.clone();
    let mut hex_candidate = candidate.clone();
    let revision = "769b1a2c00af445807aa1b623a43f21549b9feae";
    hex_baseline.metadata.systems[0].model_revision = Some(revision.to_ascii_uppercase());
    hex_candidate.metadata.systems[0].model_revision = Some(revision.into());
    assert!(compare(&hex_baseline, &hex_candidate).is_err());
    for (base, new, accepted) in [
        ("ab".into(), "AB".into(), false),
        ("named/REV".into(), "named/rev".into(), false),
        ("769b1a2".into(), revision.into(), false),
        ("a".repeat(39), "b".repeat(40), false),
        ("a".repeat(40), "b".repeat(63), false),
        ("g".repeat(40), "b".repeat(40), false),
        ("a".repeat(64), "b".repeat(64), true),
        ("A".repeat(64), "a".repeat(64), false),
    ] {
        hex_baseline.metadata.systems[0].model_revision = Some(base);
        hex_candidate.metadata.systems[0].model_revision = Some(new);
        assert_eq!(compare(&hex_baseline, &hex_candidate).is_ok(), accepted);
    }

    let mut same_revision = baseline.clone();
    same_revision.metadata.systems[0].model_revision =
        candidate.metadata.systems[0].model_revision.clone();
    assert!(compare(&same_revision, &candidate).is_err());

    let mut same = baseline.clone();
    same.metadata.systems[0].model = candidate.metadata.systems[0].model.clone();
    same.metadata.systems[0].model_revision = candidate.metadata.systems[0].model_revision.clone();
    same.metadata.systems[0].gguf_sha256 = candidate.metadata.systems[0].gguf_sha256.clone();
    assert!(compare(&same, &candidate).is_err());
    same.metadata.systems[0].model = Some("another-label".into());
    same.metadata.systems[0].model_revision = Some("c".repeat(40));
    same.metadata.systems[0].gguf_sha256 = Some("B".repeat(64));
    assert!(compare(&same, &candidate).is_err());

    baseline.metadata.systems[0].advertised_models = Some(vec!["Hy-MT2-7B.i1-Q6_K.gguf".into()]);
    assert!(compare(&baseline, &candidate).is_ok());
    baseline.metadata.systems[0].advertised_models = Some(vec!["hy-mt3-7b-q6-k".into()]);
    assert!(compare(&baseline, &candidate).is_err());
    baseline.metadata.systems[0].advertised_models = None;

    baseline.metadata.systems[0].resolved_props = Some(serde_json::json!({
        "model_alias": "quality"
    }));
    baseline.metadata.systems[0].advertised_models =
        Some(vec!["Hy-MT2-7B.i1-Q6_K.gguf".into(), "quality".into()]);
    assert!(compare(&baseline, &candidate).is_ok());
    baseline.metadata.systems[0].advertised_models = None;

    baseline.metadata.systems[0].resolved_props = Some(serde_json::json!({
        "model_alias": "hy-mt3-7b-q6-k"
    }));
    assert!(compare(&baseline, &candidate).is_err());
    baseline.metadata.systems[0].resolved_props = Some(serde_json::json!({
        "model_alias": null, "model": "hy-mt3-7b-q6-k"
    }));
    assert!(compare(&baseline, &candidate).is_err());
    baseline.metadata.mode = "mock".into();
    candidate.metadata.mode = "mock".into();
    baseline.metadata.systems[0].model_revision = Some("ab".into());
    candidate.metadata.systems[0].model_revision = Some("AB".into());
    let mock_comparison = compare(&baseline, &candidate).unwrap();
    assert!(mock_comparison["baseline"].get("cache").is_none());
    assert!(mock_comparison["candidate"].get("cache").is_none());
}

#[test]
fn baseline_regression_requires_every_selected_sampler() {
    let output = tempfile::tempdir().unwrap();
    let defaults = RunOptions {
        system_ids: vec!["llama-cpp-q6-k".into()],
        ..mock_options(output.path().join("defaults"))
    };
    run_service_defaults_benchmark(&defaults).unwrap();
    let options = RunOptions {
        output_dir: output.path().join("current"),
        baseline_path: Some(defaults.output_dir.join("results.json")),
        ..defaults.clone()
    };
    let passed = |report: &hymt_bench::BenchmarkReport| {
        report
            .gates
            .iter()
            .find(|gate| gate.name == "baseline-quality-regression")
            .unwrap()
            .passed
    };
    assert!(!passed(&run_benchmark(&options).unwrap()));

    let archive = mock_options(output.path().join("archive"));
    let mut report = run_benchmark(&archive).unwrap();
    let archive_path = archive.output_dir.join("results.json");
    let options = RunOptions {
        baseline_path: Some(archive_path.clone()),
        ..options
    };
    assert!(passed(&run_benchmark(&options).unwrap()));
    assert!(passed(&run_service_defaults_benchmark(&options).unwrap()));

    let selected = report
        .summaries
        .iter()
        .position(|summary| {
            summary.system_id == "llama-cpp-q6-k" && summary.sampler_id != "service-defaults"
        })
        .unwrap();
    let omitted = report.summaries.remove(selected);
    std::fs::write(&archive_path, serde_json::to_vec(&report).unwrap()).unwrap();
    assert!(!passed(&run_benchmark(&options).unwrap()));
    assert!(passed(&run_service_defaults_benchmark(&options).unwrap()));
    report.summaries.push(omitted);
    report
        .summaries
        .iter_mut()
        .find(|summary| {
            summary.system_id == "llama-cpp-q6-k" && summary.sampler_id == "service-defaults"
        })
        .unwrap()
        .chrf = None;
    std::fs::write(&archive_path, serde_json::to_vec(&report).unwrap()).unwrap();
    assert!(!passed(&run_service_defaults_benchmark(&options).unwrap()));
}

#[test]
fn live_canonical_comparison_revalidates_pins_and_runtime_proof() {
    let output = tempfile::tempdir().unwrap();
    let baseline_options = RunOptions {
        system_ids: vec!["llama-cpp-q6-k".into()],
        ..mock_options(output.path().join("baseline"))
    };
    let mut baseline = run_service_defaults_benchmark(&baseline_options).unwrap();
    mark_fixture_live(&mut baseline);
    baseline.metadata.systems[0].model = Some("legacy-mt2".into());
    baseline.metadata.systems[0].model_revision = Some("a".repeat(40));
    baseline.metadata.systems[0].gguf_sha256 = Some("a".repeat(64));
    let baseline_path = baseline_options.output_dir.join("results.json");
    std::fs::write(&baseline_path, serde_json::to_vec(&baseline).unwrap()).unwrap();
    let systems: toml::Value =
        toml::from_str(include_str!("../../../benchmarks/systems.toml")).unwrap();

    for id in ["hy-mt3-q6-k", "hy-mt3-q5-k-m", "hy-mt3-q4-k-m"] {
        let options = RunOptions {
            system_ids: vec![id.into()],
            ..mock_options(output.path().join(id))
        };
        let mut report = run_service_defaults_benchmark(&options).unwrap();
        mark_fixture_live(&mut report);
        let mut candidate = serde_json::to_value(report).unwrap();
        let definition = systems["systems"]
            .as_array()
            .unwrap()
            .iter()
            .find(|system| system["id"].as_str() == Some(id))
            .unwrap();
        let pin = &definition["pinned_model"];
        let identity = &mut candidate["metadata"]["systems"][0];
        for field in [
            "model_revision",
            "tokenizer_revision",
            "backend_version",
            "gguf_sha256",
            "gguf_source",
        ] {
            identity[field] = serde_json::to_value(&pin[field]).unwrap();
        }
        identity["model"] = serde_json::to_value(&pin["alias"]).unwrap();
        identity["endpoint_configured"] = true.into();
        identity["resolved_props"] = serde_json::json!({
            "model_alias": pin["alias"].as_str().unwrap(),
            "model_path": format!("/models/{}", pin["gguf_source"]["filename"].as_str().unwrap()),
            "build_info": "b1-074f1f3",
            "default_generation_settings": {"params": {
                "temperature": 0.699999988079071,
                "top_k": 20,
                "top_p": 0.6000000238418579,
                "min_p": 0.0,
                "repeat_last_n": 64,
                "repeat_penalty": 1.0499999523162842,
                "n_predict": -1
            }},
        });
        let candidate_path = options.output_dir.join("results.json");
        let compare = |candidate: &serde_json::Value| {
            std::fs::write(&candidate_path, serde_json::to_vec(candidate).unwrap()).unwrap();
            compare_benchmarks(
                &options.corpus_path,
                &baseline_path,
                "llama-cpp-q6-k",
                &candidate_path,
                id,
            )
        };
        assert!(compare(&candidate).is_ok(), "{id}");
        let mut absent = candidate.clone();
        absent["metadata"]["systems"][0]["resolved_props"]
            .as_object_mut()
            .unwrap()
            .remove("default_generation_settings");
        let mut admitted = Vec::new();
        if compare(&absent).is_ok() {
            admitted.push("default_generation_settings");
        }
        for (field, value) in [("build_info", "b1-074f1f3-dirty"), ("build", "b1-deadbee")] {
            let mut changed = candidate.clone();
            changed["metadata"]["systems"][0]["resolved_props"][field] = value.into();
            if compare(&changed).is_ok() {
                admitted.push(field);
            }
        }
        let mut matching_build = candidate.clone();
        matching_build["metadata"]["systems"][0]["resolved_props"]["build"] = "b1-074f1f3".into();
        assert!(compare(&matching_build).is_ok(), "{id}: matching build");
        for (field, value) in [
            ("temperature", serde_json::json!(0.8)),
            ("top_k", serde_json::json!(40)),
            ("top_p", serde_json::json!(0.95)),
            ("min_p", serde_json::json!(0.1)),
            ("repeat_last_n", serde_json::json!(128)),
            ("repeat_penalty", serde_json::json!(1.0)),
        ] {
            let mut changed = candidate.clone();
            changed["metadata"]["systems"][0]["resolved_props"]["default_generation_settings"]
                ["params"][field] = value;
            if compare(&changed).is_ok() {
                admitted.push(field);
            }
        }
        assert!(
            admitted.is_empty(),
            "{id}: unsupported runtime evidence admitted: {admitted:?}"
        );
        for (field, value) in [
            ("model", serde_json::json!("invented-model")),
            ("model_revision", serde_json::json!("d".repeat(40))),
            ("tokenizer_revision", serde_json::json!("d".repeat(40))),
            ("backend_version", serde_json::json!("e".repeat(40))),
            ("gguf_sha256", serde_json::json!("f".repeat(64))),
            ("backend", serde_json::json!("vllm")),
            ("quantization", serde_json::json!("invented-quant")),
            ("endpoint_configured", serde_json::json!(false)),
            ("resolved_props", serde_json::Value::Null),
        ] {
            let mut changed = candidate.clone();
            changed["metadata"]["systems"][0][field] = value;
            assert!(compare(&changed).is_err(), "{id}: {field}");
        }
        for (object, field, value) in [
            ("gguf_source", "repository", "invented/repository"),
            ("gguf_source", "revision", "invented-revision"),
            ("gguf_source", "filename", "invented.gguf"),
            ("resolved_props", "model_alias", "invented-model"),
            ("resolved_props", "model_path", "/models/invented.gguf"),
            ("resolved_props", "build_info", "b1-deadbeef"),
        ] {
            let mut changed = candidate.clone();
            changed["metadata"]["systems"][0][object][field] = value.into();
            assert!(compare(&changed).is_err(), "{id}: {object}.{field}");
        }
        let mut regenerated = candidate.clone();
        let identity = &mut regenerated["metadata"]["systems"][0];
        identity["model"] = "regenerated".into();
        identity["resolved_props"]["model_alias"] = "regenerated".into();
        identity["advertised_models"] = serde_json::json!(["regenerated"]);
        identity["model_revision"] = "d".repeat(40).into();
        identity["tokenizer_revision"] = "d".repeat(40).into();
        identity["gguf_sha256"] = "f".repeat(64).into();
        identity["gguf_source"]["repository"] = "regenerated/repository".into();
        identity["gguf_source"]["revision"] = "d".repeat(40).into();
        identity["gguf_source"]["filename"] = "regenerated.gguf".into();
        identity["resolved_props"]["model_path"] = "/models/regenerated.gguf".into();
        identity["backend_version"] = "e".repeat(40).into();
        identity["resolved_props"]["build_info"] = "e".repeat(40).into();
        assert!(compare(&regenerated).is_err());
    }
}
