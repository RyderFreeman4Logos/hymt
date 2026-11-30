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
            "hy-mt3-q6-k",
        )
    };
    baseline.metadata.mode = "live".into();
    candidate.metadata.mode = "live".into();
    baseline.metadata.systems[0].model = Some("Hy-MT2-7B.i1-Q6_K.gguf".into());
    baseline.metadata.systems[0].model_revision = Some("a".repeat(40));
    baseline.metadata.systems[0].gguf_sha256 = Some("a".repeat(64));
    candidate.metadata.systems[0].model = Some("hy-mt3-7b-q6-k".into());
    candidate.metadata.systems[0].model_revision =
        Some("769b1a2c00af445807aa1b623a43f21549b9feae".into());
    candidate.metadata.systems[0].gguf_sha256 = Some("b".repeat(64));
    assert!(compare(&baseline, &candidate).is_ok());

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
    assert!(compare(&baseline, &candidate).is_ok());
}
