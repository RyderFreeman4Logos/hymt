use std::collections::{BTreeMap, HashMap, HashSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use anyhow::{anyhow, bail, Context, Result};
use chrono::Utc;
use futures_util::StreamExt;
use hymt_core::runtime::matches_hy_mt3_llama_cpp_build;
use hymt_core::templates::{build_prompt, PromptOpts, TemplateType};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::corpus::{load_corpus, validate_corpus, Corpus, Example};
use crate::model::{
    score_example, summarize, BenchmarkReport, CacheMetadata, DecisionGates, GateResult,
    HostMetadata, MetricSummary, ReproducibilityMetadata, RunRecord, SamplerVariant,
    SystemDefinition, SystemMetadata, SystemsConfig, TimingMetrics,
};

const DIRECT_CACHE_METHOD: &str = "direct backend; Cache-Control: no-store, X-Hymt-Cache-Bypass, unique run header, and llama.cpp cache_prompt=false";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RunMode {
    Mock,
    DryRun,
    Live,
}

#[derive(Clone, Debug)]
pub struct RunOptions {
    pub corpus_path: PathBuf,
    pub systems_path: PathBuf,
    pub gates_path: PathBuf,
    pub output_dir: PathBuf,
    pub mode: RunMode,
    pub baseline_path: Option<PathBuf>,
    pub system_ids: Vec<String>,
}

pub fn load_decision_gates(path: &Path) -> Result<DecisionGates> {
    let source = fs::read_to_string(path)
        .with_context(|| format!("read decision gates {}", path.display()))?;
    let gates: DecisionGates = toml::from_str(&source)
        .with_context(|| format!("parse decision gates {}", path.display()))?;
    validate_gates(&gates)?;
    Ok(gates)
}

pub fn run_benchmark(options: &RunOptions) -> Result<BenchmarkReport> {
    run_benchmark_with_samplers(options, false)
}

/// Restrict the comparison run to the service-owned sampler configuration.
pub fn run_service_defaults_benchmark(options: &RunOptions) -> Result<BenchmarkReport> {
    run_benchmark_with_samplers(options, true)
}

fn run_benchmark_with_samplers(
    options: &RunOptions,
    service_defaults_only: bool,
) -> Result<BenchmarkReport> {
    let corpus = load_corpus(&options.corpus_path)?;
    validate_corpus(&corpus)?;
    validate_benchmark_prompts(&corpus)?;
    let mut systems = load_systems(&options.systems_path)?;
    validate_systems(&systems, &corpus)?;
    if service_defaults_only {
        for system in &mut systems.systems {
            system
                .sampler_variants
                .retain(|sampler| sampler.id == "service-defaults");
        }
    }
    let gates = load_decision_gates(&options.gates_path)?;
    let mut selected = select_systems(&systems, &options.system_ids)?;
    if options.mode == RunMode::Live && options.system_ids.is_empty() {
        selected.retain(|system| system.pinned_model.is_none());
    }
    if selected
        .iter()
        .any(|system| system.sampler_variants.is_empty())
    {
        bail!("selected benchmark systems must have at least one requested sampler");
    }
    if options.mode == RunMode::Live {
        if env::var("HYMT_BENCHMARK_LIVE").as_deref() != Ok("1") {
            bail!("live benchmark execution requires HYMT_BENCHMARK_LIVE=1; use --mock or --dry-run otherwise");
        }
        validate_live_metadata(&selected)?;
    }
    let mut metadata =
        reproducibility_metadata(&options.mode, &options.corpus_path, &corpus, &selected)?;

    let baseline = options
        .baseline_path
        .as_deref()
        .map(load_report)
        .transpose()?;
    if let Some(baseline) = baseline.as_ref() {
        validate_baseline_compatibility(baseline, &metadata, &selected)?;
    }

    let records = match options.mode {
        RunMode::DryRun => Vec::new(),
        RunMode::Mock => mock_records(&corpus, &selected),
        RunMode::Live => {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            let (records, live_metadata) =
                runtime.block_on(live_records(&corpus, &selected, &metadata.run_id))?;
            metadata.systems = live_metadata;
            records
        }
    };

    let summaries = summarize(&records, &corpus);
    let gates = if options.mode == RunMode::DryRun {
        vec![GateResult {
            name: "configuration-valid".into(),
            passed: true,
            status: "not-evaluated".into(),
            observed: None,
            threshold: None,
            message: "corpus, systems, and gate schemas validated; no backend was executed".into(),
        }]
    } else {
        evaluate_gates(
            &records,
            &corpus,
            &summaries,
            &gates,
            baseline.as_ref(),
            &selected,
        )
    };
    let report = BenchmarkReport {
        schema_version: "hymt-benchmark-results/v1".into(),
        metadata,
        records,
        summaries,
        gates,
    };
    write_report(&report, &options.output_dir)?;
    Ok(report)
}

fn load_systems(path: &Path) -> Result<SystemsConfig> {
    let source = fs::read_to_string(path)
        .with_context(|| format!("read systems config {}", path.display()))?;
    toml::from_str(&source).with_context(|| format!("parse systems config {}", path.display()))
}

fn validate_systems(systems: &SystemsConfig, corpus: &Corpus) -> Result<()> {
    if systems.schema_version != "hymt-benchmark-systems/v1" {
        bail!("unsupported systems schema: {}", systems.schema_version);
    }
    if systems.prompt_schema_version != corpus.prompt_schema_version {
        bail!("systems prompt schema does not match corpus prompt schema");
    }
    let required = ["transformers", "vllm", "llama-cpp-q6-k", "llama-cpp-q4-k-m"];
    for id in required {
        let Some(system) = systems.systems.iter().find(|system| system.id == id) else {
            bail!("systems configuration is missing {id}");
        };
        if system.sampler_variants.len() < 5 {
            bail!("system {id} requires all five sampler variants");
        }
    }
    for system in &systems.systems {
        if system.sampler_variants.iter().any(|sampler| {
            sampler.id == "service-defaults"
                && (sampler.client_overrides
                    || sampler.top_p.is_some()
                    || sampler.min_p.is_some()
                    || sampler.repeat_last_n.is_some())
        }) {
            bail!(
                "system {} service-defaults must not configure client overrides",
                system.id
            );
        }
    }
    Ok(())
}

fn validate_gates(gates: &DecisionGates) -> Result<()> {
    if gates.schema_version != "hymt-benchmark-gates/v1" {
        bail!("unsupported gate schema: {}", gates.schema_version);
    }
    for (name, value) in [
        ("quality.min_chrf", gates.quality.min_chrf),
        ("preservation.min_rate", gates.preservation.min_rate),
        ("parse.min_rate", gates.parse.min_rate),
        ("truncation.max_rate", gates.truncation.max_rate),
        ("residue.max_rate", gates.residue.max_rate),
    ] {
        if !(0.0..=1.0).contains(&value) {
            bail!("gate {name} must be within 0..=1");
        }
    }
    Ok(())
}

fn select_systems<'a>(
    systems: &'a SystemsConfig,
    ids: &[String],
) -> Result<Vec<&'a SystemDefinition>> {
    let selected: Vec<_> = systems
        .systems
        .iter()
        .filter(|system| ids.is_empty() || ids.iter().any(|id| id == &system.id))
        .collect();
    if selected.is_empty() {
        bail!("no configured systems matched requested filter");
    }
    for id in ids {
        if !selected.iter().any(|system| &system.id == id) {
            bail!("unknown benchmark system {id}");
        }
    }
    Ok(selected)
}

fn mock_records(corpus: &Corpus, systems: &[&SystemDefinition]) -> Vec<RunRecord> {
    systems
        .iter()
        .flat_map(|system| {
            system.sampler_variants.iter().flat_map(move |sampler| {
                corpus.examples.iter().map(move |example| {
                    let output = example
                        .reference
                        .clone()
                        .unwrap_or_else(|| example.source.clone());
                    let timing = TimingMetrics::default();
                    RunRecord {
                        system_id: system.id.clone(),
                        backend: system.backend.clone(),
                        quantization: system.quantization.clone(),
                        sampler_id: sampler.id.clone(),
                        example_id: example.id.clone(),
                        metrics: score_example(example, &output, Some("stop")),
                        output,
                        finish_reason: Some("stop".into()),
                        timing,
                        error: None,
                    }
                })
            })
        })
        .collect()
}

async fn live_records(
    corpus: &Corpus,
    systems: &[&SystemDefinition],
    run_id: &str,
) -> Result<(Vec<RunRecord>, Vec<SystemMetadata>)> {
    let canonical = canonical_systems()?;
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let mut records = Vec::new();
    let mut metadata = Vec::new();
    for system in systems {
        let endpoint = env::var(&system.endpoint_env)
            .with_context(|| format!("{} is required for live execution", system.endpoint_env))?;
        let model =
            env_value(&system.model_env).expect("live metadata must be validated before execution");
        let pinned_definition = canonical
            .systems
            .iter()
            .find(|definition| definition.id == system.id && definition.pinned_model.is_some());
        let system_metadata =
            live_system_metadata(&client, system, pinned_definition, &endpoint, &model).await?;
        for sampler in &system.sampler_variants {
            for example in &corpus.examples {
                let result = execute_request(
                    &client,
                    system,
                    sampler,
                    example,
                    &endpoint,
                    &system_metadata,
                    run_id,
                )
                .await;
                let (output, finish_reason, timing, error) = match result {
                    Ok(response) => (
                        response.output,
                        response.finish_reason,
                        response.timing,
                        None,
                    ),
                    Err(error) => (
                        String::new(),
                        None,
                        TimingMetrics::default(),
                        Some(error.to_string()),
                    ),
                };
                let metrics = score_example(example, &output, finish_reason.as_deref());
                records.push(RunRecord {
                    system_id: system.id.clone(),
                    backend: system.backend.clone(),
                    quantization: system.quantization.clone(),
                    sampler_id: sampler.id.clone(),
                    example_id: example.id.clone(),
                    output,
                    finish_reason,
                    metrics,
                    timing,
                    error,
                });
            }
        }
        metadata.push(system_metadata);
    }
    Ok((records, metadata))
}

struct LiveResponse {
    output: String,
    finish_reason: Option<String>,
    timing: TimingMetrics,
}

async fn execute_request(
    client: &reqwest::Client,
    system: &SystemDefinition,
    sampler: &SamplerVariant,
    example: &Example,
    endpoint: &str,
    identity: &SystemMetadata,
    run_id: &str,
) -> Result<LiveResponse> {
    let model = identity
        .model
        .as_deref()
        .ok_or_else(|| anyhow!("no requested model for {}", identity.id))?;
    let advertised_models = identity.advertised_models.as_deref().unwrap_or_default();
    let mut body = Map::new();
    body.insert("model".into(), Value::String(model.to_owned()));
    body.insert("stream".into(), Value::Bool(true));
    body.insert("max_tokens".into(), json!(4096));
    if system.backend == "llama.cpp" {
        body.insert("cache_prompt".into(), Value::Bool(false));
    }
    body.insert(
        "messages".into(),
        json!([{"role":"user", "content": benchmark_prompt(example)}]),
    );
    if sampler.client_overrides {
        if let Some(top_p) = sampler.top_p {
            body.insert("top_p".into(), json!(top_p));
        }
        if system.supports_min_p {
            if let Some(min_p) = sampler.min_p {
                body.insert("min_p".into(), json!(min_p));
            }
        }
        if system.supports_repeat_last_n {
            if let Some(repeat_last_n) = sampler.repeat_last_n {
                body.insert("repeat_last_n".into(), json!(repeat_last_n));
            }
        }
    }
    let start = Instant::now();
    let response = client
        .post(endpoint)
        .header("Cache-Control", "no-store")
        .header("X-Hymt-Cache-Bypass", "1")
        .header("X-HyMT-Benchmark-Run", run_id)
        .json(&body)
        .send()
        .await?;
    if !response.status().is_success() {
        bail!("backend returned HTTP {}", response.status());
    }
    require_direct_response(&response)?;
    let streaming = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.contains("text/event-stream"));
    if !streaming {
        let value: Value = response.json().await?;
        validate_completion_model(&value, model, advertised_models)?;
        let output = completion_content(&value)
            .ok_or_else(|| anyhow!("backend response did not include completion content"))?;
        let finish_reason = completion_finish_reason(&value);
        validate_finish_reason(finish_reason.as_deref())?;
        let elapsed = start.elapsed().as_secs_f64() * 1000.0;
        return Ok(LiveResponse {
            timing: timing_for(&output, elapsed, None),
            output,
            finish_reason,
        });
    }
    let mut stream = response.bytes_stream();
    let mut completion = StreamCompletion {
        model,
        advertised_models,
        ..StreamCompletion::default()
    };
    while let Some(chunk) = stream.next().await {
        completion.push_chunk(&chunk?, start)?;
    }
    completion.finish(start)
}

fn require_direct_response(response: &reqwest::Response) -> Result<()> {
    if response.headers().contains_key("X-Hymt-Cache") {
        bail!("benchmark needs the direct backend endpoint; received X-Hymt-Cache");
    }
    Ok(())
}

fn validate_completion_model(
    value: &Value,
    model: &str,
    advertised_models: &[String],
) -> Result<()> {
    let Some(reported) = value.get("model") else {
        return Ok(());
    };
    let reported = reported
        .as_str()
        .ok_or_else(|| anyhow!("backend reported a non-string completion model"))?;
    if reported != model && !advertised_models.iter().any(|allowed| allowed == reported) {
        bail!("backend reported completion model {reported:?} outside the selected model identity");
    }
    Ok(())
}

#[derive(Default)]
struct StreamCompletion<'a> {
    model: &'a str,
    advertised_models: &'a [String],
    pending: Vec<u8>,
    output: String,
    finish_reason: Option<String>,
    first_token_ms: Option<f64>,
    done: bool,
}

impl StreamCompletion<'_> {
    fn push_chunk(&mut self, bytes: &[u8], start: Instant) -> Result<()> {
        for part in bytes.split_inclusive(|&byte| byte == b'\n') {
            self.pending.extend_from_slice(part);
            if !part.ends_with(b"\n") {
                continue;
            }
            let line = std::str::from_utf8(&self.pending)?.trim();
            if let Some(data) = line.strip_prefix("data:").map(str::trim) {
                if self.done {
                    bail!("backend emitted a stream event after DONE");
                }
                if data == "[DONE]" {
                    self.done = true;
                    self.pending.clear();
                    continue;
                }
                let value: Value =
                    serde_json::from_str(data).context("parse streamed backend event")?;
                validate_completion_model(&value, self.model, self.advertised_models)?;
                if value.get("error").is_some() {
                    bail!("backend reported an error in the completion stream");
                }
                if let Some(content) = stream_content(&value).filter(|text| !text.is_empty()) {
                    if self.finish_reason.is_some() {
                        bail!("backend emitted streamed content after the finish reason");
                    }
                    self.first_token_ms
                        .get_or_insert_with(|| start.elapsed().as_secs_f64() * 1000.0);
                    self.output.push_str(&content);
                }
                if let Some(reason) = completion_finish_reason(&value) {
                    validate_finish_reason(Some(&reason))?;
                    if self
                        .finish_reason
                        .as_ref()
                        .is_some_and(|first| first != &reason)
                    {
                        bail!("backend emitted conflicting stream finish reasons");
                    }
                    self.finish_reason.get_or_insert(reason);
                }
            }
            self.pending.clear();
        }
        Ok(())
    }

    fn finish(self, start: Instant) -> Result<LiveResponse> {
        if !self.pending.is_empty() {
            bail!("backend ended with an incomplete stream line");
        }
        validate_finish_reason(self.finish_reason.as_deref())?;
        let elapsed = start.elapsed().as_secs_f64() * 1000.0;
        Ok(LiveResponse {
            timing: timing_for(&self.output, elapsed, self.first_token_ms),
            output: self.output,
            finish_reason: self.finish_reason,
        })
    }
}

fn validate_finish_reason(reason: Option<&str>) -> Result<()> {
    if !matches!(reason, Some("stop" | "length")) {
        bail!("backend did not report a supported finish reason: {reason:?}");
    }
    Ok(())
}

fn validate_benchmark_prompts(corpus: &Corpus) -> Result<()> {
    for example in &corpus.examples {
        let (target, template, opts) = benchmark_prompt_parts(example)?;
        build_prompt(&example.source, target, &template, &opts).with_context(|| {
            format!(
                "build production prompt for benchmark example {}",
                example.id
            )
        })?;
    }
    Ok(())
}

fn benchmark_prompt(example: &Example) -> String {
    let (target, template, opts) = benchmark_prompt_parts(example)
        .expect("benchmark corpus prompt configuration must be validated before execution");
    build_prompt(&example.source, target, &template, &opts)
        .expect("benchmark corpus production prompt must be validated before execution")
}

fn benchmark_prompt_parts(example: &Example) -> Result<(&str, TemplateType, PromptOpts)> {
    let (_, target) = example
        .language_pair
        .split_once('-')
        .ok_or_else(|| anyhow!("example {} has invalid language_pair", example.id))?;
    let (template, opts) = match example.template_type.as_str() {
        "terminology" => (
            TemplateType::Terminology,
            PromptOpts {
                terms: Some(
                    example
                        .expected_preserved_tokens
                        .iter()
                        .map(|token| (token.clone(), token.clone()))
                        .collect(),
                ),
                ..PromptOpts::default()
            },
        ),
        "formal" | "casual" | "concise" => (
            TemplateType::Style,
            PromptOpts {
                style: Some(example.template_type.clone()),
                ..PromptOpts::default()
            },
        ),
        "context" => (
            TemplateType::ContextAware,
            PromptOpts {
                context: Some(example.invariants.join("; ")),
                ..PromptOpts::default()
            },
        ),
        "json" | "yaml" | "toml" => (
            TemplateType::Structured,
            PromptOpts {
                format_type: Some(
                    example
                        .structured_format
                        .clone()
                        .unwrap_or_else(|| example.template_type.clone())
                        .to_uppercase(),
                ),
                ..PromptOpts::default()
            },
        ),
        "segments" => (TemplateType::Delimiters, PromptOpts::default()),
        "prose" | "ui" | "cli-help" | "markdown" | "mixed" | "adversarial" => {
            (TemplateType::Default, PromptOpts::default())
        }
        other => bail!(
            "example {} uses unsupported benchmark template type {other}",
            example.id
        ),
    };
    Ok((target, template, opts))
}
fn completion_content(value: &Value) -> Option<String> {
    value
        .pointer("/choices/0/message/content")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .or_else(|| stream_content(value))
}
fn stream_content(value: &Value) -> Option<String> {
    value
        .pointer("/choices/0/delta/content")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
}
fn completion_finish_reason(value: &Value) -> Option<String> {
    value
        .pointer("/choices/0/finish_reason")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
}
fn timing_for(output: &str, latency_ms: f64, first_token_latency_ms: Option<f64>) -> TimingMetrics {
    TimingMetrics {
        latency_ms: Some(latency_ms),
        first_token_latency_ms,
        throughput_chars_per_second: (latency_ms > 0.0)
            .then(|| output.chars().count() as f64 / (latency_ms / 1000.0)),
    }
}

async fn live_system_metadata(
    client: &reqwest::Client,
    system: &SystemDefinition,
    pinned_definition: Option<&SystemDefinition>,
    endpoint: &str,
    effective_model: &str,
) -> Result<SystemMetadata> {
    let without_completion = endpoint
        .strip_suffix("/chat/completions")
        .unwrap_or(endpoint);
    let base = without_completion
        .strip_suffix("/v1")
        .unwrap_or(without_completion)
        .trim_end_matches('/');
    let props_url = format!("{base}{}", system.props_path);
    let resolved_props = match client
        .get(props_url)
        .header("Cache-Control", "no-store")
        .header("X-Hymt-Cache-Bypass", "1")
        .send()
        .await
    {
        Ok(response) if response.status().is_success() => {
            require_direct_response(&response)?;
            response.json::<Value>().await.ok()
        }
        _ => None,
    };
    let mut metadata = system_metadata(system, true, resolved_props);
    metadata.model = Some(effective_model.to_owned());
    if let Some(definition) = pinned_definition {
        validate_canonical_report(definition, &metadata)?;
    } else {
        validate_pinned_runtime(system, metadata.resolved_props.as_ref(), false)?;
    }
    if let Ok(response) = client
        .get(format!("{base}/v1/models"))
        .header("Cache-Control", "no-store")
        .header("X-Hymt-Cache-Bypass", "1")
        .timeout(std::time::Duration::from_secs(3))
        .send()
        .await
    {
        if response.status().is_success() {
            require_direct_response(&response)?;
            if let Ok(models) = response.json::<Value>().await {
                if let Some(models) = models.get("data").and_then(Value::as_array) {
                    let runtime_alias = metadata
                        .resolved_props
                        .as_ref()
                        .and_then(runtime_model_name);
                    let groups: Vec<Vec<String>> = models
                        .iter()
                        .map(|model| {
                            model
                                .get("id")
                                .and_then(Value::as_str)
                                .into_iter()
                                .chain(
                                    model
                                        .get("aliases")
                                        .and_then(Value::as_array)
                                        .into_iter()
                                        .flatten()
                                        .filter_map(Value::as_str),
                                )
                                .filter(|name| !name.is_empty())
                                .map(str::to_owned)
                                .collect()
                        })
                        .collect();
                    let unique_names = |name: &str| -> Result<&Vec<String>> {
                        let mut matching = groups
                            .iter()
                            .filter(|names| names.iter().any(|entry| entry == name));
                        match (matching.next(), matching.next()) {
                            (Some(names), None) => Ok(names),
                            _ => bail!(
                                "system {} model name must identify exactly one advertised row",
                                system.id
                            ),
                        }
                    };
                    let selected = unique_names(effective_model)?;
                    if let Some(alias) = runtime_alias {
                        if unique_names(alias)? != selected {
                            bail!("system {} requested and runtime names identify different model rows", system.id);
                        }
                    }
                    metadata.advertised_models = Some(
                        selected
                            .iter()
                            .filter(|name| unique_names(name).is_ok())
                            .cloned()
                            .collect(),
                    );
                }
            }
        }
    }
    validate_advertised_model(&metadata)?;
    Ok(metadata)
}

fn validate_pinned_runtime(
    system: &SystemDefinition,
    props: Option<&Value>,
    require_exact_build: bool,
) -> Result<()> {
    let Some(pinned) = &system.pinned_model else {
        return Ok(());
    };
    let props =
        props.ok_or_else(|| anyhow!("pinned system {} requires valid /props", system.id))?;
    let alias = props.get("model_alias").and_then(Value::as_str);
    let filename = props
        .get("model_path")
        .and_then(Value::as_str)
        .and_then(|path| Path::new(path).file_name());
    if alias != Some(pinned.alias.as_str())
        || filename != Some(std::ffi::OsStr::new(&pinned.gguf_source.filename))
    {
        bail!(
            "system {} /props does not match the pinned model alias and filename",
            system.id
        );
    }
    let build_matches = if require_exact_build {
        matches_hy_mt3_llama_cpp_build(props)
    } else {
        runtime_build_matches(props, &pinned.backend_version)
    };
    if !build_matches {
        bail!(
            "system {} /props build does not match the pinned backend commit",
            system.id
        );
    }
    Ok(())
}

fn validate_canonical_report(system: &SystemDefinition, metadata: &SystemMetadata) -> Result<()> {
    if !metadata.endpoint_configured
        || metadata.backend != system.backend
        || metadata.quantization != system.quantization
        || system
            .pinned_model
            .as_ref()
            .is_some_and(|pin| metadata.gguf_source.as_ref() != Some(&pin.gguf_source))
    {
        bail!(
            "report identity does not match the canonical system {}",
            system.id
        );
    }
    let fields = [
        (system.model_env.as_str(), metadata.model.as_ref()),
        (
            system.model_revision_env.as_str(),
            metadata.model_revision.as_ref(),
        ),
        (
            system.tokenizer_revision_env.as_str(),
            metadata.tokenizer_revision.as_ref(),
        ),
        (
            system.backend_version_env.as_str(),
            metadata.backend_version.as_ref(),
        ),
        (
            system.gguf_sha256_env.as_deref().unwrap_or_default(),
            metadata.gguf_sha256.as_ref(),
        ),
    ];
    validate_live_metadata_with(&[system], |name| {
        fields
            .iter()
            .find(|(key, _)| *key == name)
            .and_then(|(_, value)| value.filter(|value| !value.trim().is_empty()))
            .cloned()
    })?;
    let props = metadata.resolved_props.as_ref();
    validate_pinned_runtime(system, props, true)?;
    if system.pinned_model.is_some() {
        let params = props.and_then(|value| value.pointer("/default_generation_settings/params"));
        let sampler = |field| params.and_then(|value| value.get(field));
        for (field, expected) in [
            ("temperature", 0.7_f64),
            ("top_p", 0.6),
            ("min_p", 0.0),
            ("repeat_penalty", 1.05),
        ] {
            // llama.cpp can serialize a rounded f32 as a wider JSON number.
            let tolerance = expected.abs() * f64::from(f32::EPSILON);
            if !sampler(field)
                .and_then(Value::as_f64)
                .is_some_and(|actual| (actual - expected).abs() <= tolerance)
            {
                bail!("system {} /props sampler {field} does not attest the service default {expected}", system.id);
            }
        }
        for (field, expected) in [("top_k", 20), ("repeat_last_n", 64)] {
            if sampler(field).and_then(Value::as_i64) != Some(expected) {
                bail!("system {} /props sampler {field} does not attest the service default {expected}", system.id);
            }
        }
    }
    Ok(())
}

fn canonical_systems() -> Result<SystemsConfig> {
    toml::from_str(include_str!("../../../benchmarks/systems.toml"))
        .context("parse embedded canonical benchmark systems")
}

fn runtime_model_name(props: &Value) -> Option<&str> {
    props
        .get("model_alias")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .or_else(|| {
            props
                .get("model")
                .and_then(Value::as_str)
                .filter(|name| !name.is_empty())
        })
}

fn validate_advertised_model(metadata: &SystemMetadata) -> Result<()> {
    let model = metadata.model.as_deref().unwrap_or_default();
    let advertised = metadata
        .resolved_props
        .as_ref()
        .and_then(runtime_model_name);
    let matches = match &metadata.advertised_models {
        Some(names) => {
            names.iter().any(|name| name == model)
                && advertised.is_none_or(|alias| names.iter().any(|name| name == alias))
        }
        None => advertised.is_none_or(|alias| alias == model),
    };
    if !matches {
        bail!(
            "system {} advertised model does not match the recorded request identity",
            metadata.id
        );
    }
    Ok(())
}

fn runtime_build_matches(props: &Value, expected_commit: &str) -> bool {
    props
        .get("build_info")
        .and_then(Value::as_str)
        .is_some_and(|build| {
            build
                .split(|ch: char| !ch.is_ascii_alphanumeric())
                .any(|part| part.len() >= 7 && expected_commit.starts_with(part))
        })
}

fn system_metadata(
    system: &SystemDefinition,
    endpoint_configured: bool,
    resolved_props: Option<Value>,
) -> SystemMetadata {
    SystemMetadata {
        id: system.id.clone(),
        backend: system.backend.clone(),
        quantization: system.quantization.clone(),
        endpoint_configured,
        model: env_value(&system.model_env),
        model_revision: env_value(&system.model_revision_env),
        tokenizer_revision: env_value(&system.tokenizer_revision_env),
        gguf_sha256: system.gguf_sha256_env.as_deref().and_then(env_value),
        gguf_source: system
            .pinned_model
            .as_ref()
            .map(|pin| pin.gguf_source.clone()),
        backend_version: env_value(&system.backend_version_env),
        resolved_props,
        advertised_models: None,
    }
}
fn env_value(name: &str) -> Option<String> {
    env::var(name).ok().filter(|value| !value.trim().is_empty())
}

fn validate_live_metadata(systems: &[&SystemDefinition]) -> Result<()> {
    validate_live_metadata_with(systems, env_value)
}

fn validate_live_metadata_with<F>(systems: &[&SystemDefinition], read_env: F) -> Result<()>
where
    F: Fn(&str) -> Option<String>,
{
    for system in systems {
        let pin = system.pinned_model.as_ref();
        for (field, environment_variable, expected) in [
            (
                "model identity",
                system.model_env.as_str(),
                pin.map(|pin| pin.alias.as_str()),
            ),
            (
                "model revision",
                system.model_revision_env.as_str(),
                pin.map(|pin| pin.model_revision.as_str()),
            ),
            (
                "tokenizer revision",
                system.tokenizer_revision_env.as_str(),
                pin.map(|pin| pin.tokenizer_revision.as_str()),
            ),
            (
                "backend version",
                system.backend_version_env.as_str(),
                pin.map(|pin| pin.backend_version.as_str()),
            ),
        ] {
            let value = read_env(environment_variable).ok_or_else(|| {
                anyhow!(
                    "{environment_variable} is required for live comparable runs ({field} for system {})",
                    system.id
                )
            })?;
            if expected.is_some_and(|expected| value != expected) {
                bail!(
                    "{environment_variable} does not match the {field} pinned for {}",
                    system.id
                );
            }
        }
        if let Some(environment_variable) = system.gguf_sha256_env.as_deref() {
            let hash = read_env(environment_variable).ok_or_else(|| {
                anyhow!(
                    "{environment_variable} is required for live comparable runs (GGUF SHA-256 for system {})",
                    system.id
                )
            })?;
            if hash.len() != 64 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                bail!(
                    "{environment_variable} must be a 64-character hexadecimal GGUF SHA-256 for system {}",
                    system.id
                );
            }
            if pin.is_some_and(|pin| !hash.eq_ignore_ascii_case(&pin.gguf_sha256)) {
                bail!(
                    "{environment_variable} does not match the GGUF SHA-256 pinned for {}",
                    system.id
                );
            }
        } else if pin.is_some() {
            bail!("pinned GGUF system {} requires gguf_sha256_env", system.id);
        }
    }
    Ok(())
}

fn reproducibility_metadata(
    mode: &RunMode,
    corpus_path: &Path,
    corpus: &Corpus,
    systems: &[&SystemDefinition],
) -> Result<ReproducibilityMetadata> {
    let bytes = fs::read(corpus_path)?;
    let mut optional_metrics = BTreeMap::new();
    optional_metrics.insert(
        "comet_xcomet".into(),
        "not-configured (external optional evaluator)".into(),
    );
    Ok(ReproducibilityMetadata {
        mode: match mode {
            RunMode::Mock => "mock",
            RunMode::DryRun => "dry-run",
            RunMode::Live => "live",
        }
        .into(),
        run_id: format!(
            "{}-{}",
            Utc::now().format("%Y%m%dT%H%M%SZ"),
            std::process::id()
        ),
        timestamp_utc: Utc::now().to_rfc3339(),
        benchmark_commit: git_commit(),
        corpus_sha256: hex::encode(Sha256::digest(bytes)),
        corpus_schema_version: corpus.schema_version.clone(),
        prompt_schema_version: corpus.prompt_schema_version.clone(),
        cache: CacheMetadata {
            status: "disabled".into(),
            method: DIRECT_CACHE_METHOD.into(),
        },
        host: host_metadata(),
        systems: systems
            .iter()
            .map(|system| system_metadata(system, env::var(&system.endpoint_env).is_ok(), None))
            .collect(),
        optional_metrics,
    })
}
fn git_commit() -> String {
    Command::new("git")
        .args(["rev-parse", "HEAD"])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .map(|value| value.trim().to_owned())
        .unwrap_or_else(|| "unavailable".into())
}
fn host_metadata() -> HostMetadata {
    let cpu = fs::read_to_string("/proc/cpuinfo").ok().and_then(|source| {
        source
            .lines()
            .find_map(|line| line.strip_prefix("model name\t: ").map(ToOwned::to_owned))
    });
    let memory_available_kib = fs::read_to_string("/proc/meminfo").ok().and_then(|source| {
        source.lines().find_map(|line| {
            line.strip_prefix("MemAvailable:")
                .and_then(|value| value.split_whitespace().next())
                .and_then(|value| value.parse().ok())
        })
    });
    HostMetadata {
        os: env::consts::OS.into(),
        architecture: env::consts::ARCH.into(),
        cpu,
        memory_available_kib,
    }
}

fn evaluate_gates(
    records: &[RunRecord],
    corpus: &Corpus,
    summaries: &[MetricSummary],
    gates: &DecisionGates,
    baseline: Option<&BenchmarkReport>,
    systems: &[&SystemDefinition],
) -> Vec<GateResult> {
    let summary_values = |selector: fn(&MetricSummary) -> Option<f64>| {
        summaries.iter().filter_map(selector).collect::<Vec<_>>()
    };
    let all_at_least = |values: &[f64], threshold| {
        !values.is_empty() && values.iter().all(|value| *value >= threshold)
    };
    let all_at_most = |values: &[f64], threshold| {
        !values.is_empty() && values.iter().all(|value| *value <= threshold)
    };
    let chrf = summary_values(|summary| summary.chrf);
    let preservation = summaries
        .iter()
        .map(|summary| summary.preservation_rate)
        .collect::<Vec<_>>();
    let parse = summary_values(|summary| summary.structured_parse_rate);
    let truncation = summaries
        .iter()
        .map(|summary| summary.truncation_rate)
        .collect::<Vec<_>>();
    let residue = summary_values(|summary| summary.source_language_residue_rate);
    let mut results = vec![
        completion_coverage_gate(records, corpus, systems),
        gate(
            "quality-chrf",
            all_at_least(&chrf, gates.quality.min_chrf),
            min_value(&chrf),
            gates.quality.min_chrf,
            "absolute corpus-weighted chrF",
        ),
        gate(
            "preservation",
            all_at_least(&preservation, gates.preservation.min_rate),
            min_value(&preservation),
            gates.preservation.min_rate,
            "exact required-token preservation",
        ),
        gate(
            "structured-parse",
            all_at_least(&parse, gates.parse.min_rate),
            min_value(&parse),
            gates.parse.min_rate,
            "JSON/YAML/TOML parse rate",
        ),
        gate(
            "truncation",
            all_at_most(&truncation, gates.truncation.max_rate),
            max_value(&truncation),
            gates.truncation.max_rate,
            "truncation or completeness failure rate",
        ),
        gate(
            "source-language-residue",
            all_at_most(&residue, gates.residue.max_rate),
            max_value(&residue),
            gates.residue.max_rate,
            "script-detection residue heuristic",
        ),
    ];
    results.push(baseline_gate(
        summaries,
        baseline,
        gates.quality.max_baseline_chrf_regression,
        systems,
    ));
    results.push(quantization_gate(summaries, systems, gates));
    results.push(quantization_throughput_gate(summaries, systems, gates));
    results.push(sampler_gate(summaries, gates));
    results
}

fn completion_coverage_gate(
    records: &[RunRecord],
    corpus: &Corpus,
    systems: &[&SystemDefinition],
) -> GateResult {
    let expected_examples: HashSet<_> = corpus
        .examples
        .iter()
        .map(|example| example.id.as_str())
        .collect();
    let mut coverage = Vec::new();
    let mut passed = !expected_examples.is_empty() && !systems.is_empty();

    for system in systems {
        for sampler in &system.sampler_variants {
            let group = records
                .iter()
                .filter(|record| record.system_id == system.id && record.sampler_id == sampler.id);
            let group_records: Vec<_> = group.collect();
            let has_error = group_records.iter().any(|record| record.error.is_some());
            let completed: HashSet<_> = group_records
                .iter()
                .filter(|record| record.error.is_none())
                .map(|record| record.example_id.as_str())
                .filter(|example_id| expected_examples.contains(example_id))
                .collect();
            let fraction = completed.len() as f64 / expected_examples.len() as f64;
            coverage.push(fraction);
            passed &= !has_error && completed.len() == expected_examples.len();
        }
    }

    gate(
        "request-completion-coverage",
        passed,
        min_value(&coverage),
        1.0,
        "per-system/per-sampler request coverage; any backend request error fails this quality gate",
    )
}

fn gate(
    name: &str,
    passed: bool,
    observed: Option<f64>,
    threshold: f64,
    message: &str,
) -> GateResult {
    GateResult {
        name: name.into(),
        passed,
        status: if passed { "evaluated" } else { "failed" }.into(),
        observed,
        threshold: Some(threshold),
        message: message.into(),
    }
}
fn min_value(values: &[f64]) -> Option<f64> {
    values.iter().copied().reduce(f64::min)
}
fn max_value(values: &[f64]) -> Option<f64> {
    values.iter().copied().reduce(f64::max)
}
fn baseline_gate(
    summaries: &[MetricSummary],
    baseline: Option<&BenchmarkReport>,
    max_regression: f64,
    systems: &[&SystemDefinition],
) -> GateResult {
    let Some(baseline) = baseline else {
        return GateResult {
            name: "baseline-quality-regression".into(),
            passed: true,
            status: "not-evaluated".into(),
            observed: None,
            threshold: Some(max_regression),
            message: "no baseline supplied".into(),
        };
    };
    let baseline_values: HashMap<_, _> = baseline
        .summaries
        .iter()
        .filter_map(|summary| {
            summary
                .chrf
                .map(|value| ((&summary.system_id, &summary.sampler_id), value))
        })
        .collect();
    let deltas: Vec<_> = summaries
        .iter()
        .filter_map(|summary| {
            summary.chrf.and_then(|value| {
                baseline_values
                    .get(&(&summary.system_id, &summary.sampler_id))
                    .map(|base| value - base)
            })
        })
        .collect();
    gate(
        "baseline-quality-regression",
        !deltas.is_empty()
            && deltas.len() == systems.iter().map(|system| system.sampler_variants.len()).sum::<usize>()
            && deltas.iter().all(|delta| *delta >= -max_regression),
        min_value(&deltas),
        max_regression,
        "every selected system/sampler requires a comparable chrF baseline; delta must meet the regression limit",
    )
}
fn quantization_gate(
    summaries: &[MetricSummary],
    systems: &[&SystemDefinition],
    gates: &DecisionGates,
) -> GateResult {
    if !systems.iter().any(|system| system.id == "llama-cpp-q4-k-m")
        || !systems.iter().any(|system| system.id == "llama-cpp-q6-k")
    {
        return GateResult {
            name: "q4-vs-q6-tradeoff".into(),
            passed: true,
            status: "not-evaluated".into(),
            observed: None,
            threshold: Some(gates.quantization.q4_vs_q6_max_chrf_drop),
            message: "quantization pair not selected".into(),
        };
    }
    let q4 = aggregate_system(summaries, "llama-cpp-q4-k-m", |summary| summary.chrf);
    let q6 = aggregate_system(summaries, "llama-cpp-q6-k", |summary| summary.chrf);
    let drop = q6.zip(q4).map(|(q6, q4)| q6 - q4);
    gate(
        "q4-vs-q6-tradeoff",
        drop.is_some_and(|drop| drop <= gates.quantization.q4_vs_q6_max_chrf_drop),
        drop,
        gates.quantization.q4_vs_q6_max_chrf_drop,
        "Q4_K_M chrF drop relative to Q6_K",
    )
}
fn quantization_throughput_gate(
    summaries: &[MetricSummary],
    systems: &[&SystemDefinition],
    gates: &DecisionGates,
) -> GateResult {
    if !systems.iter().any(|system| system.id == "llama-cpp-q4-k-m")
        || !systems.iter().any(|system| system.id == "llama-cpp-q6-k")
    {
        return GateResult {
            name: "q4-vs-q6-throughput".into(),
            passed: true,
            status: "not-evaluated".into(),
            observed: None,
            threshold: Some(gates.quantization.q4_min_throughput_ratio),
            message: "quantization pair not selected".into(),
        };
    }
    let q4 = aggregate_system(summaries, "llama-cpp-q4-k-m", |summary| {
        summary.throughput_chars_per_second
    });
    let q6 = aggregate_system(summaries, "llama-cpp-q6-k", |summary| {
        summary.throughput_chars_per_second
    });
    let ratio = q4.zip(q6).and_then(|(q4, q6)| (q6 > 0.0).then(|| q4 / q6));
    match ratio {
        Some(value) => gate(
            "q4-vs-q6-throughput",
            value >= gates.quantization.q4_min_throughput_ratio,
            Some(value),
            gates.quantization.q4_min_throughput_ratio,
            "Q4_K_M / Q6_K output-throughput ratio",
        ),
        None => GateResult {
            name: "q4-vs-q6-throughput".into(),
            passed: true,
            status: "not-evaluated".into(),
            observed: None,
            threshold: Some(gates.quantization.q4_min_throughput_ratio),
            message: "throughput unavailable (mock or non-timed run)".into(),
        },
    }
}

fn sampler_gate(summaries: &[MetricSummary], gates: &DecisionGates) -> GateResult {
    let absolute_passed = summaries.iter().all(|summary| {
        summary.preservation_rate >= gates.sampler.min_preservation_rate
            && summary.truncation_rate <= gates.sampler.max_truncation_rate
    });
    let mut grouped: HashMap<&str, Vec<&MetricSummary>> = HashMap::new();
    for summary in summaries {
        grouped.entry(&summary.system_id).or_default().push(summary);
    }
    grouped.retain(|_, samplers| samplers.len() > 1);
    if grouped.is_empty() {
        return GateResult {
            name: "sampler-compatibility".into(),
            passed: absolute_passed,
            status: if absolute_passed { "not-evaluated" } else { "failed" }.into(),
            observed: None,
            threshold: None,
            message: "absolute sampler preservation/truncation limits apply; cross-sampler spread not evaluated without multiple variants".into(),
        };
    }
    let spread: Vec<_> = grouped
        .values()
        .filter_map(|group| {
            let values: Vec<_> = group.iter().filter_map(|summary| summary.chrf).collect();
            if values.len() != group.len() {
                return None;
            }
            max_value(&values)
                .zip(min_value(&values))
                .map(|(max, min)| max - min)
        })
        .collect();
    let passed = absolute_passed
        && spread.len() == grouped.len()
        && max_value(&spread).is_some_and(|value| value <= gates.sampler.max_chrf_spread);
    gate(
        "sampler-compatibility",
        passed,
        max_value(&spread),
        gates.sampler.max_chrf_spread,
        "sampler chrF spread plus preservation/truncation compatibility",
    )
}
fn aggregate_system(
    summaries: &[MetricSummary],
    system: &str,
    selector: fn(&MetricSummary) -> Option<f64>,
) -> Option<f64> {
    let values: Vec<_> = summaries
        .iter()
        .filter(|summary| summary.system_id == system)
        .filter_map(selector)
        .collect();
    (!values.is_empty()).then(|| values.iter().sum::<f64>() / values.len() as f64)
}

fn load_report(path: &Path) -> Result<BenchmarkReport> {
    serde_json::from_slice(&fs::read(path)?)
        .with_context(|| format!("parse benchmark report {}", path.display()))
}

fn validate_comparison_protocol(
    baseline: &BenchmarkReport,
    current: &ReproducibilityMetadata,
) -> Result<()> {
    if baseline.schema_version != "hymt-benchmark-results/v1" {
        bail!(
            "baseline uses unsupported results schema {}; expected hymt-benchmark-results/v1",
            baseline.schema_version
        );
    }
    for (field, baseline_value, current_value) in [
        (
            "benchmark mode",
            baseline.metadata.mode.as_str(),
            current.mode.as_str(),
        ),
        (
            "corpus SHA-256",
            baseline.metadata.corpus_sha256.as_str(),
            current.corpus_sha256.as_str(),
        ),
        (
            "corpus schema",
            baseline.metadata.corpus_schema_version.as_str(),
            current.corpus_schema_version.as_str(),
        ),
        (
            "prompt schema",
            baseline.metadata.prompt_schema_version.as_str(),
            current.prompt_schema_version.as_str(),
        ),
    ] {
        if baseline_value != current_value {
            bail!(
                "baseline {field} is incompatible (baseline {baseline_value:?}, current {current_value:?})"
            );
        }
    }
    Ok(())
}

fn validate_baseline_compatibility(
    baseline: &BenchmarkReport,
    current: &ReproducibilityMetadata,
    systems: &[&SystemDefinition],
) -> Result<()> {
    validate_comparison_protocol(baseline, current)?;
    for system in systems {
        let current_system = current
            .systems
            .iter()
            .find(|metadata| metadata.id == system.id)
            .ok_or_else(|| anyhow!("current run is missing metadata for system {}", system.id))?;
        let baseline_system = baseline
            .metadata
            .systems
            .iter()
            .find(|metadata| metadata.id == system.id)
            .ok_or_else(|| anyhow!("baseline is missing metadata for system {}", system.id))?;
        for (field, compatible) in [
            ("backend", baseline_system.backend == current_system.backend),
            (
                "quantization",
                baseline_system.quantization == current_system.quantization,
            ),
            (
                "model identity",
                baseline_system.model == current_system.model,
            ),
            (
                "model revision",
                baseline_system.model_revision == current_system.model_revision,
            ),
            (
                "tokenizer revision",
                baseline_system.tokenizer_revision == current_system.tokenizer_revision,
            ),
            (
                "GGUF SHA-256",
                baseline_system.gguf_sha256 == current_system.gguf_sha256,
            ),
            (
                "GGUF source",
                baseline_system.gguf_source == current_system.gguf_source,
            ),
            (
                "backend version",
                baseline_system.backend_version == current_system.backend_version,
            ),
        ] {
            if !compatible {
                bail!("baseline {field} is incompatible for system {}", system.id);
            }
        }
    }
    Ok(())
}

/// Compare the service defaults of two explicitly selected, different systems.
/// Live migration evidence requires distinct full 40- or 64-character upstream Git object IDs.
pub fn compare_benchmarks(
    corpus_path: &Path,
    baseline_path: &Path,
    baseline_system: &str,
    candidate_path: &Path,
    candidate_system: &str,
) -> Result<Value> {
    if baseline_system == candidate_system {
        bail!("select distinct systems for cross-system comparison");
    }
    let baseline = load_report(baseline_path)?;
    let candidate = load_report(candidate_path)?;
    validate_comparison_protocol(&candidate, &baseline.metadata)?;
    validate_comparison_protocol(&baseline, &candidate.metadata)?;
    if !matches!(candidate.metadata.mode.as_str(), "live" | "mock") {
        bail!("comparison requires completed live or mock runs");
    }

    let bytes = fs::read(corpus_path)?;
    let corpus: Corpus = serde_json::from_slice(&bytes)
        .with_context(|| format!("parse comparison corpus {}", corpus_path.display()))?;
    validate_corpus(&corpus)?;
    if candidate.metadata.corpus_sha256 != hex::encode(Sha256::digest(bytes))
        || candidate.metadata.corpus_schema_version != corpus.schema_version
        || candidate.metadata.prompt_schema_version != corpus.prompt_schema_version
    {
        bail!("comparison corpus does not match the saved reports");
    }

    let baseline_identity = comparison_identity(&baseline, baseline_system)?;
    let candidate_identity = comparison_identity(&candidate, candidate_system)?;
    if candidate.metadata.mode == "live" {
        for (label, report) in [("baseline", &baseline), ("candidate", &candidate)] {
            let cache = &report.metadata.cache;
            if cache.status != "disabled" || cache.method != DIRECT_CACHE_METHOD {
                bail!("live {label} report must attest direct backend acquisition with cache disabled");
            }
        }
        let canonical = canonical_systems()?;
        for system in [baseline_identity, candidate_identity] {
            if let Some(definition) = canonical
                .systems
                .iter()
                .find(|definition| definition.id == system.id)
            {
                validate_canonical_report(definition, system)?;
            } else if !system.endpoint_configured
                || system
                    .tokenizer_revision
                    .as_deref()
                    .is_none_or(|value| value.trim().is_empty())
                || system
                    .backend_version
                    .as_deref()
                    .is_none_or(|value| value.trim().is_empty())
            {
                bail!(
                    "live comparison requires endpoint configuration, tokenizer revision and backend version for {}",
                    system.id
                );
            }
            validate_advertised_model(system)?;
            if system
                .model
                .as_deref()
                .is_none_or(|value| value.trim().is_empty())
                || system.model_revision.as_deref().is_none_or(|value| {
                    !matches!(value.len(), 40 | 64)
                        || !value.bytes().all(|byte| byte.is_ascii_hexdigit())
                })
                || (system.backend == "llama.cpp"
                    && system.gguf_sha256.as_deref().is_none_or(|hash| {
                        hash.len() != 64 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit())
                    }))
            {
                bail!(
                    "live comparison requires model identity, a full 40- or 64-character upstream Git object ID and GGUF SHA-256 for {}",
                    system.id
                );
            }
        }
        if baseline_identity.model == candidate_identity.model
            || baseline_identity
                .model_revision
                .as_ref()
                .zip(candidate_identity.model_revision.as_ref())
                .is_some_and(|(base, candidate)| base.eq_ignore_ascii_case(candidate))
            || baseline_identity
                .gguf_sha256
                .as_ref()
                .zip(candidate_identity.gguf_sha256.as_ref())
                .is_some_and(|(base, candidate)| base.eq_ignore_ascii_case(candidate))
        {
            bail!("live migration comparison requires distinct model identities, revisions and weights");
        }
    }
    let baseline_summary = service_defaults_summary(&baseline, baseline_identity, &corpus)?;
    let candidate_summary = service_defaults_summary(&candidate, candidate_identity, &corpus)?;
    let delta = |baseline: Option<f64>, candidate: Option<f64>| {
        baseline.zip(candidate).map(|(base, new)| new - base)
    };
    Ok(json!({
        "schema_version": "hymt-benchmark-comparison/v1",
        "mode": candidate.metadata.mode,
        "corpus_sha256": candidate.metadata.corpus_sha256,
        "prompt_schema_version": corpus.prompt_schema_version,
        "baseline": comparison_side(&baseline, baseline_identity, &baseline_summary),
        "candidate": comparison_side(&candidate, candidate_identity, &candidate_summary),
        "chrf_delta": delta(baseline_summary.chrf, candidate_summary.chrf),
        "latency_p50_ms_delta": delta(baseline_summary.latency_p50_ms, candidate_summary.latency_p50_ms),
        "latency_p95_ms_delta": delta(baseline_summary.latency_p95_ms, candidate_summary.latency_p95_ms),
    }))
}

fn service_defaults_summary(
    report: &BenchmarkReport,
    identity: &SystemMetadata,
    corpus: &Corpus,
) -> Result<MetricSummary> {
    let system_id = &identity.id;
    let mut expected: HashMap<_, _> = corpus
        .examples
        .iter()
        .map(|example| (example.id.as_str(), example))
        .collect();
    let mut selected = Vec::with_capacity(expected.len());
    for record in report
        .records
        .iter()
        .filter(|record| &record.system_id == system_id && record.sampler_id == "service-defaults")
    {
        if record.backend != identity.backend || record.quantization != identity.quantization {
            bail!(
                "example {} for {system_id} contradicts metadata (backend {} versus {}, quantization {} versus {})",
                record.example_id,
                record.backend,
                identity.backend,
                record.quantization,
                identity.quantization
            );
        }
        let example = expected.remove(record.example_id.as_str()).ok_or_else(|| {
            anyhow!(
                "unexpected or duplicate example {} for {system_id}",
                record.example_id
            )
        })?;
        if record.error.is_some() {
            bail!("example {} failed for {system_id}", record.example_id);
        }
        validate_finish_reason(record.finish_reason.as_deref())?;
        let mut record = record.clone();
        if report.metadata.mode == "live" {
            let latency = record
                .timing
                .latency_ms
                .filter(|latency| latency.is_finite() && *latency > 0.0)
                .ok_or_else(|| {
                    anyhow!(
                        "example {} lacks a valid full-response latency for {system_id}",
                        record.example_id
                    )
                })?;
            let first_token = record.timing.first_token_latency_ms;
            if first_token.is_some_and(|value| !value.is_finite() || value < 0.0 || value > latency)
            {
                bail!(
                    "example {} has an invalid first-token latency for {system_id}",
                    record.example_id
                );
            }
            record.timing = timing_for(&record.output, latency, first_token);
            if record
                .timing
                .throughput_chars_per_second
                .is_none_or(|value| !value.is_finite())
            {
                bail!(
                    "example {} exceeds the throughput range for {system_id}",
                    record.example_id
                );
            }
        }
        record.metrics = score_example(example, &record.output, record.finish_reason.as_deref());
        selected.push(record);
    }
    if !expected.is_empty() {
        bail!(
            "service-defaults for {system_id} lacks {} corpus examples",
            expected.len()
        );
    }
    let summary = summarize(&selected, corpus)
        .pop()
        .ok_or_else(|| anyhow!("no service-defaults summary for {system_id}"))?;
    if report.metadata.mode == "live"
        && [
            summary.latency_p50_ms,
            summary.first_token_latency_p50_ms,
            summary.throughput_chars_per_second,
        ]
        .into_iter()
        .flatten()
        .any(|value| !value.is_finite())
    {
        bail!("service-defaults summary exceeds the timing range for {system_id}");
    }
    Ok(summary)
}

fn comparison_side(
    report: &BenchmarkReport,
    identity: &SystemMetadata,
    summary: &MetricSummary,
) -> Value {
    let mut side = json!({
        "run_id": report.metadata.run_id,
        "benchmark_commit": report.metadata.benchmark_commit,
        "identity": identity,
        "summary": summary,
    });
    if report.metadata.mode == "live" {
        side["cache"] = json!(report.metadata.cache);
    }
    side
}

fn comparison_identity<'a>(
    report: &'a BenchmarkReport,
    system_id: &str,
) -> Result<&'a SystemMetadata> {
    let mut matching = report
        .metadata
        .systems
        .iter()
        .filter(|system| system.id == system_id);
    let identity = matching
        .next()
        .ok_or_else(|| anyhow!("report lacks metadata for {system_id}"))?;
    if matching.next().is_some() {
        bail!("report contains duplicate metadata for {system_id}");
    }
    Ok(identity)
}

fn write_report(report: &BenchmarkReport, output_dir: &Path) -> Result<()> {
    fs::create_dir_all(output_dir)
        .with_context(|| format!("create output directory {}", output_dir.display()))?;
    fs::write(
        output_dir.join("results.json"),
        serde_json::to_vec_pretty(report)?,
    )?;
    fs::write(output_dir.join("report.md"), markdown_report(report))?;
    Ok(())
}

fn markdown_report(report: &BenchmarkReport) -> String {
    let mut markdown = format!("# HyMT translation benchmark\n\nRun `{}` in **{}** mode. Corpus SHA-256: `{}`.\n\n## Summary\n\n| system | sampler | samples | chrF | preservation | parse | truncation | residue | p50 latency (ms) | p95 latency (ms) | p50 first-token latency (ms) | chars/s |\n| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |\n", report.metadata.run_id, report.metadata.mode, report.metadata.corpus_sha256);
    for summary in &report.summaries {
        markdown.push_str(&format!(
            "| {} ({}) | {} | {} | {} | {:.3} | {} | {:.3} | {} | {} | {} | {} | {} |\n",
            summary.system_id,
            summary.quantization,
            summary.sampler_id,
            summary.samples,
            opt(summary.chrf),
            summary.preservation_rate,
            opt(summary.structured_parse_rate),
            summary.truncation_rate,
            opt(summary.source_language_residue_rate),
            opt(summary.latency_p50_ms),
            opt(summary.latency_p95_ms),
            opt(summary.first_token_latency_p50_ms),
            opt(summary.throughput_chars_per_second)
        ));
    }
    markdown.push_str("\n## Decision gates\n\n| gate | status | observed | threshold | detail |\n| --- | --- | ---: | ---: | --- |\n");
    for gate in &report.gates {
        markdown.push_str(&format!(
            "| {} | {} | {} | {} | {} |\n",
            gate.name,
            gate.status,
            opt(gate.observed),
            opt(gate.threshold),
            gate.message
        ));
    }
    markdown.push_str("\n## Reproducibility metadata\n\n");
    markdown.push_str(&format!(
        "- Commit: `{}`\n- Prompt schema: `{}`\n- Cache: {} ({})\n- Host: {} / {}\n",
        report.metadata.benchmark_commit,
        report.metadata.prompt_schema_version,
        report.metadata.cache.status,
        report.metadata.cache.method,
        report.metadata.host.os,
        report.metadata.host.architecture
    ));
    for system in &report.metadata.systems {
        markdown.push_str(&format!("- {}: backend={}, quantization={}, model_revision={}, tokenizer_revision={}, GGUF SHA-256={}, backend_version={}, props={}\n", system.id, system.backend, system.quantization, system.model_revision.as_deref().unwrap_or("unavailable"), system.tokenizer_revision.as_deref().unwrap_or("unavailable"), system.gguf_sha256.as_deref().unwrap_or("unavailable"), system.backend_version.as_deref().unwrap_or("unavailable"), if system.resolved_props.is_some() { "captured" } else { "unavailable" }));
        if let Some(gguf) = &system.gguf_source {
            markdown.push_str(&format!(
                "  - GGUF: `{}@{}/{}`\n",
                gguf.repository, gguf.revision, gguf.filename
            ));
        }
    }
    markdown
}
fn opt(value: Option<f64>) -> String {
    value
        .map(|value| format!("{value:.3}"))
        .unwrap_or_else(|| "n/a".into())
}

#[cfg(test)]
mod tests {
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    use super::*;
    use hymt_core::templates::{build_prompt, PromptOpts, TemplateType};

    #[test]
    fn pinned_runtime_requires_the_reported_build_commit() {
        let expected = "074f1f3f730c1d17f34645d62c1859c74bedbdd8";
        assert!(runtime_build_matches(
            &json!({"build_info": "b1-074f1f3"}),
            expected
        ));
        assert!(!runtime_build_matches(
            &json!({"build_info": "b1-192d8ae"}),
            expected
        ));
        assert!(!runtime_build_matches(&json!({}), expected));
    }

    #[test]
    fn benchmark_prompt_uses_the_production_style_template() {
        let example = Example {
            id: "style".into(),
            category: "style".into(),
            language_pair: "en-zh".into(),
            template_type: "formal".into(),
            source: "Please submit through {portal}.".into(),
            reference: None,
            invariants: vec!["preserve placeholder".into()],
            expected_preserved_tokens: vec!["{portal}".into()],
            structured_format: None,
        };

        let expected = build_prompt(
            &example.source,
            "zh",
            &TemplateType::Style,
            &PromptOpts {
                style: Some("formal".into()),
                ..PromptOpts::default()
            },
        )
        .unwrap();

        assert_eq!(benchmark_prompt(&example), expected);
    }

    #[test]
    fn streamed_completion_preserves_split_utf8_and_requires_finish_reason() {
        let start = Instant::now();
        let delta = "data: {\"choices\":[{\"delta\":{\"content\":\"雨\"}}]}\r\n\r\n";
        let split = delta.find('雨').unwrap() + 1;
        let mut completion = StreamCompletion::default();
        completion
            .push_chunk(&delta.as_bytes()[..split], start)
            .unwrap();
        completion
            .push_chunk(&delta.as_bytes()[split..], start)
            .unwrap();
        assert_eq!(completion.output, "雨");
        completion
            .push_chunk(
                b"data: {\"choices\":[{\"finish_reason\":\"length\"}]}\n\ndata: [DONE]\n\n",
                start,
            )
            .unwrap();
        let response = completion.finish(start).unwrap();
        assert_eq!(response.finish_reason.as_deref(), Some("length"));
        assert!(response.timing.first_token_latency_ms.is_some());

        let mut incomplete = StreamCompletion::default();
        incomplete.push_chunk(delta.as_bytes(), start).unwrap();
        incomplete.push_chunk(b"data: [DONE]\n\n", start).unwrap();
        assert!(incomplete.finish(start).is_err());
    }

    #[test]
    fn streamed_completion_cannot_replace_terminal_reason_or_cross_done() {
        let start = Instant::now();
        let repo = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let corpus = load_corpus(&repo.join("benchmarks/corpus/v1.json")).unwrap();
        for reason in ["length", "stop"] {
            let mut completion = StreamCompletion::default();
            completion
                .push_chunk(
                    b"data: {\"choices\":[{\"delta\":{\"content\":\"complete\"}}]}\n\n",
                    start,
                )
                .unwrap();
            completion
                .push_chunk(
                    format!("data: {{\"choices\":[{{\"finish_reason\":\"{reason}\"}}]}}\n\n")
                        .as_bytes(),
                    start,
                )
                .unwrap();
            let response = completion.finish(start).unwrap();
            assert_eq!(response.finish_reason.as_deref(), Some(reason));
            assert_eq!(
                score_example(
                    &corpus.examples[0],
                    &response.output,
                    response.finish_reason.as_deref()
                )
                .truncated_or_incomplete,
                reason == "length"
            );
        }
        let mut completion = StreamCompletion::default();
        completion
            .push_chunk(
                b"data: {\"choices\":[{\"finish_reason\":\"length\"}]}\n\n",
                start,
            )
            .unwrap();
        assert!(completion
            .push_chunk(
                b"data: {\"choices\":[{\"finish_reason\":\"stop\"}]}\n\n",
                start
            )
            .is_err());

        for later in [
            b"data: {\"choices\":[{\"delta\":{\"content\":\"late\"}}]}\n\n".as_slice(),
            b"data: {\"choices\":[{\"finish_reason\":\"stop\"}]}\n\n".as_slice(),
        ] {
            let mut completion = StreamCompletion::default();
            completion.push_chunk(b"data: [DONE]\n\n", start).unwrap();
            assert!(completion.push_chunk(later, start).is_err());
        }
    }

    #[tokio::test]
    async fn live_metadata_checks_optional_advertised_model_ids() {
        let requested = "/models/Hy-MT2-7B.i1-Q6_K.gguf";
        for (props, models, expected, names) in [
            (
                json!({}),
                Some(json!({"data": [{"id": requested}]})),
                true,
                Some(vec![requested]),
            ),
            (
                json!({}),
                Some(json!({"data": [{"id": "hy-mt3-7b-q6-k"}]})),
                false,
                None,
            ),
            (json!({}), None, true, None),
            (
                json!({}),
                Some(
                    json!({"data": [{"id": "A", "aliases": [requested]}, {"id": "B", "aliases": [requested]}]}),
                ),
                false,
                None,
            ),
            (
                json!({"model_alias": "A"}),
                Some(
                    json!({"data": [{"id": "A", "aliases": [requested]}, {"id": "B", "aliases": [requested]}]}),
                ),
                false,
                None,
            ),
            (
                json!({}),
                Some(
                    json!({"data": [{"id": "A", "aliases": [requested]}, {"id": "B", "aliases": ["other"]}]}),
                ),
                true,
                Some(vec!["A", requested]),
            ),
            (
                json!({"model_alias": "quality"}),
                Some(json!({"data": [{"id": requested, "aliases": ["quality"]}]})),
                true,
                Some(vec![requested, "quality"]),
            ),
            (
                json!({"model_alias": requested}),
                Some(json!({"data": [{"id": "primary", "aliases": [requested]}]})),
                true,
                Some(vec!["primary", requested]),
            ),
            (
                json!({"model_alias": "quality"}),
                Some(json!({"data": [{"id": "other", "aliases": ["quality"]}, {"id": requested}]})),
                false,
                None,
            ),
            (
                json!({"model_alias": "quality"}),
                Some(
                    json!({"data": [{"id": "other", "aliases": ["quality"]}, {"id": requested, "aliases": ["quality"]}]}),
                ),
                false,
                None,
            ),
            (
                json!({"model_alias": null, "model": "wrong-model"}),
                None,
                false,
                None,
            ),
            (
                json!({"model_alias": null, "model": requested}),
                None,
                true,
                None,
            ),
        ] {
            let metadata = wire_catalog(&props, models.as_ref(), requested).await;
            assert_eq!(
                metadata.is_ok(),
                expected,
                "props={props}, models={models:?}"
            );
            if let Ok(metadata) = metadata {
                assert_eq!(
                    metadata.advertised_models,
                    names.map(|names| names.into_iter().map(str::to_owned).collect())
                );
                let restored: SystemMetadata =
                    serde_json::from_value(serde_json::to_value(&metadata).unwrap()).unwrap();
                validate_advertised_model(&restored).unwrap();
            }
        }
    }

    async fn wire_catalog(
        props: &Value,
        models: Option<&Value>,
        requested: &str,
    ) -> Result<SystemMetadata> {
        let systems = canonical_systems().unwrap();
        let system = systems
            .systems
            .iter()
            .find(|system| system.id == "llama-cpp-q6-k")
            .unwrap();
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!(
            "http://{}/v1/chat/completions",
            listener.local_addr().unwrap()
        );
        let (metadata, ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(
                live_system_metadata(&client, system, None, &endpoint, requested),
                async {
                    for (path, body) in [("/props", Some(props)), ("/v1/models", models)] {
                        let (mut socket, _) = listener.accept().await.unwrap();
                        let mut reader = BufReader::new(&mut socket);
                        let mut line = String::new();
                        reader.read_line(&mut line).await.unwrap();
                        assert!(line.starts_with(&format!("GET {path} ")));
                        loop {
                            line.clear();
                            if reader.read_line(&mut line).await.unwrap() == 0 || line == "\r\n" {
                                break;
                            }
                        }
                        let (status, body) = match body {
                            Some(body) => ("200 OK", body.to_string()),
                            None => ("404 Not Found", "{}".to_owned()),
                        };
                        let response = format!(
                            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        socket.write_all(response.as_bytes()).await.unwrap();
                    }
                }
            )
        })
        .await
        .unwrap();
        metadata
    }

    #[test]
    fn single_sampler_still_enforces_absolute_sampler_limits() {
        let repo = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let mut gates = load_decision_gates(&repo.join("benchmarks/decision-gates.toml")).unwrap();
        gates.preservation.min_rate = 0.9;
        gates.truncation.max_rate = 0.1;
        let corpus_path = repo.join("benchmarks/corpus/v1.json");
        let corpus = load_corpus(&corpus_path).unwrap();
        let metadata =
            reproducibility_metadata(&RunMode::Mock, &corpus_path, &corpus, &[]).unwrap();
        let mut summary = MetricSummary {
            system_id: "single".into(),
            sampler_id: "service-defaults".into(),
            chrf: Some(1.0),
            preservation_rate: 0.95,
            truncation_rate: 0.0,
            ..MetricSummary::default()
        };
        let preservation = sampler_gate(&[summary.clone()], &gates);
        summary.preservation_rate = 1.0;
        summary.truncation_rate = 0.05;
        let truncation = sampler_gate(&[summary.clone()], &gates);
        for failure in [preservation, truncation] {
            assert!(!failure.passed);
            assert_eq!(failure.status, "failed");
            assert_eq!(failure.observed, None);
            assert!(failure
                .message
                .contains("cross-sampler spread not evaluated"));
            let report = BenchmarkReport {
                schema_version: "hymt-benchmark-results/v1".into(),
                metadata: metadata.clone(),
                records: Vec::new(),
                summaries: vec![summary.clone()],
                gates: vec![failure],
            };
            assert_eq!(
                serde_json::to_value(&report).unwrap()["gates"][0]["status"],
                "failed"
            );
            assert!(markdown_report(&report).contains("| sampler-compatibility | failed |"));
        }
        summary.truncation_rate = 0.0;
        let result = sampler_gate(&[summary], &gates);
        assert!(result.passed);
        assert_eq!(result.status, "not-evaluated");
    }

    async fn wire_completion(
        identity: Option<&SystemMetadata>,
        headers: &str,
        body: &str,
    ) -> (Result<LiveResponse>, (HashMap<String, String>, Value)) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!(
            "http://{}/v1/chat/completions",
            listener.local_addr().unwrap()
        );
        let response = format!(
            "HTTP/1.1 200 OK\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(
                async {
                    let repo = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
                    let corpus = load_corpus(&repo.join("benchmarks/corpus/v1.json")).unwrap();
                    let systems = load_systems(&repo.join("benchmarks/systems.toml")).unwrap();
                    let system = systems
                        .systems
                        .iter()
                        .find(|system| system.id == "llama-cpp-q6-k")
                        .unwrap();
                    let client = reqwest::Client::builder().no_proxy().build().unwrap();
                    let mut fallback = system_metadata(system, true, None);
                    fallback.model = Some("test-model".into());
                    execute_request(
                        &client,
                        system,
                        &system.sampler_variants[0],
                        &corpus.examples[0],
                        &endpoint,
                        identity.unwrap_or(&fallback),
                        "test-run",
                    )
                    .await
                },
                async {
                    let (mut socket, _) = listener.accept().await.unwrap();
                    let mut reader = BufReader::new(&mut socket);
                    let mut headers = HashMap::new();
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).await.unwrap() == 0 || line == "\r\n" {
                            break;
                        }
                        if let Some((name, value)) = line.split_once(':') {
                            headers.insert(name.to_ascii_lowercase(), value.trim().to_owned());
                        }
                    }
                    let mut body = vec![0; headers["content-length"].parse().unwrap()];
                    reader.read_exact(&mut body).await.unwrap();
                    socket.write_all(response.as_bytes()).await.unwrap();
                    (headers, serde_json::from_slice::<Value>(&body).unwrap())
                },
            )
        })
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn live_requests_bypass_proxy_and_reject_proxied_measurements() {
        let (result, (headers, body)) = wire_completion(None, "X-Hymt-Cache: BYPASS\r\n", "").await;
        assert!(matches!(result, Err(error) if error.to_string().contains("direct backend")));
        assert_eq!(headers["cache-control"], "no-store");
        assert_eq!(headers["x-hymt-cache-bypass"], "1");
        assert_eq!(headers["x-hymt-benchmark-run"], "test-run");
        assert_eq!(body["cache_prompt"], false);
        assert_eq!(body["max_tokens"], 4096);
        assert!(body.get("temperature").is_none());
    }

    #[tokio::test]
    async fn live_completions_reject_models_other_than_selected_identity() {
        let identity = wire_catalog(
            &json!({"model_alias": "test-model"}),
            Some(&json!({"data": [
                {"id": "test-model", "aliases": ["test-alias", "shared"]},
                {"id": "another-model", "aliases": ["shared"]}
            ]})),
            "test-model",
        )
        .await
        .unwrap();
        let completion =
            r#""choices":[{"message":{"content":"translated"},"finish_reason":"stop"}]"#;
        let first_event =
            "data: {\"model\":\"test-model\",\"choices\":[{\"delta\":{\"content\":\"translated\"}}]}\n\n";
        let mut unexpected = Vec::new();
        let responses = [
            (None, true),
            (Some("test-model"), true),
            (Some("test-alias"), true),
            (Some("shared"), false),
            (Some("wrong"), false),
        ];
        for (model, expected) in responses {
            let json = match model {
                Some(model) => format!("{{\"model\":\"{model}\",{completion}}}"),
                None => format!("{{{completion}}}"),
            };
            let (result, _) =
                wire_completion(Some(&identity), "Content-Type: application/json\r\n", &json).await;
            if result.is_ok() != expected {
                unexpected.push(format!("buffered model={model:?}"));
            }
        }
        for (model, expected) in responses {
            let model_field = model
                .map(|name| format!("\"model\":\"{name}\","))
                .unwrap_or_default();
            let sse = format!(
                "{first_event}data: {{{model_field}\"choices\":[{{\"finish_reason\":\"stop\"}}]}}\n\ndata: [DONE]\n\n"
            );
            let (result, _) =
                wire_completion(Some(&identity), "Content-Type: text/event-stream\r\n", &sse).await;
            if result.is_ok() != expected {
                unexpected.push(format!("later stream model={model:?}"));
            }
        }
        assert!(
            unexpected.is_empty(),
            "unexpected model evidence: {unexpected:?}"
        );
    }

    #[test]
    fn request_errors_fail_the_per_system_sampler_completion_gate() {
        let repo = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let corpus = load_corpus(&repo.join("benchmarks/corpus/v1.json")).unwrap();
        let systems = load_systems(&repo.join("benchmarks/systems.toml")).unwrap();
        let gates = load_decision_gates(&repo.join("benchmarks/decision-gates.toml")).unwrap();
        let selected = select_systems(&systems, &[]).unwrap();
        let mut records = mock_records(&corpus, &selected);
        records[0].error = Some("connection reset".into());
        let summaries = summarize(&records, &corpus);

        let coverage = evaluate_gates(&records, &corpus, &summaries, &gates, None, &selected)
            .into_iter()
            .find(|gate| gate.name == "request-completion-coverage")
            .expect("completion coverage gate must be present");

        assert!(!coverage.passed);
        assert_eq!(coverage.threshold, Some(1.0));
        assert!(coverage.observed.is_some_and(|value| value < 1.0));
    }

    #[test]
    fn live_metadata_requires_identity_revisions_backend_and_valid_gguf_hash() {
        let system = SystemDefinition {
            id: "q4".into(),
            backend: "llama.cpp".into(),
            quantization: "Q4_K_M".into(),
            endpoint_env: "ENDPOINT".into(),
            model_env: "MODEL".into(),
            model_revision_env: "MODEL_REVISION".into(),
            tokenizer_revision_env: "TOKENIZER_REVISION".into(),
            gguf_sha256_env: Some("GGUF_SHA256".into()),
            backend_version_env: "BACKEND_VERSION".into(),
            pinned_model: None,
            supports_min_p: true,
            supports_repeat_last_n: true,
            props_path: "/props".into(),
            sampler_variants: Vec::new(),
        };
        let values = HashMap::from([
            ("MODEL", "hymt-q4"),
            ("MODEL_REVISION", "model-revision"),
            ("TOKENIZER_REVISION", "tokenizer-revision"),
            ("BACKEND_VERSION", "build-123"),
            (
                "GGUF_SHA256",
                "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            ),
        ]);
        let metadata = |name: &str| values.get(name).map(|value| (*value).to_owned());

        validate_live_metadata_with(&[&system], metadata).unwrap();

        let missing_model = |name: &str| {
            (name != "MODEL")
                .then(|| values.get(name).map(|value| (*value).to_owned()))
                .flatten()
        };
        assert!(validate_live_metadata_with(&[&system], missing_model)
            .unwrap_err()
            .to_string()
            .contains("MODEL"));

        let invalid_hash = |name: &str| {
            if name == "GGUF_SHA256" {
                Some("not-a-sha256".to_owned())
            } else {
                values.get(name).map(|value| (*value).to_owned())
            }
        };
        assert!(validate_live_metadata_with(&[&system], invalid_hash)
            .unwrap_err()
            .to_string()
            .contains("GGUF_SHA256"));
    }

    #[test]
    fn baseline_compatibility_rejects_schema_corpus_prompt_and_model_identity_mismatches() {
        let repo = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let corpus_path = repo.join("benchmarks/corpus/v1.json");
        let corpus = load_corpus(&corpus_path).unwrap();
        let systems = load_systems(&repo.join("benchmarks/systems.toml")).unwrap();
        let selected = select_systems(&systems, &[]).unwrap();
        let current =
            reproducibility_metadata(&RunMode::Mock, &corpus_path, &corpus, &selected).unwrap();
        let baseline = BenchmarkReport {
            schema_version: "hymt-benchmark-results/v1".into(),
            metadata: current.clone(),
            records: Vec::new(),
            summaries: Vec::new(),
            gates: Vec::new(),
        };

        let mut wrong_schema = baseline.clone();
        wrong_schema.schema_version = "hymt-benchmark-results/v0".into();
        assert!(validate_baseline_compatibility(&wrong_schema, &current, &selected).is_err());

        let mut wrong_corpus = baseline.clone();
        wrong_corpus.metadata.corpus_sha256 = "different-corpus".into();
        assert!(validate_baseline_compatibility(&wrong_corpus, &current, &selected).is_err());

        let mut wrong_prompt = baseline.clone();
        wrong_prompt.metadata.prompt_schema_version = "different-prompt".into();
        assert!(validate_baseline_compatibility(&wrong_prompt, &current, &selected).is_err());

        let mut wrong_model = baseline;
        let model = wrong_model.metadata.systems[0]
            .model
            .clone()
            .unwrap_or_default();
        wrong_model.metadata.systems[0].model = Some(format!("{model}-different"));
        assert!(validate_baseline_compatibility(&wrong_model, &current, &selected).is_err());
    }
}
