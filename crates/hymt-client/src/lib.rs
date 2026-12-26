//! HTTP client for the translation endpoint (OpenAI-compatible API).
//!
//! Provides concurrency limiting, exponential-backoff retry on transient errors,
//! `finish_reason == "length"` truncation detection, and SSE streaming support.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

mod general;
mod retry;
mod strict_runtime;
use retry::RetryBudget;

use futures_core::Stream;
use hymt_core::completeness::CompletionTermination;
use hymt_core::config::{GenerationBackend, GenerationSettings, HotConfig, Setting};
use hymt_core::model_profile::ModelProfile;
use hymt_core::runtime::{BackendRuntimeInfo, BackendVerificationStatus};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::Semaphore;
use tokio_stream::wrappers::ReceiverStream;

/// Accept historical planning only with one explicit marker and a retained timestamp.
fn historical_observation(
    headers: &reqwest::header::HeaderMap,
    now: u64,
) -> Result<Option<u64>, &'static str> {
    let markers: Vec<_> = headers.get_all("x-hymt-planning").iter().collect();
    let observations: Vec<_> = headers.get_all("x-hymt-observed-at").iter().collect();
    if markers.is_empty() && observations.is_empty() {
        return Ok(None);
    }
    if markers.len() != 1 || markers[0] != "historical" || observations.len() != 1 {
        return Err("invalid inference-cache planning provenance");
    }
    let observed = observations[0]
        .to_str()
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|value| *value > 0 && *value <= now)
        .ok_or("invalid historical planning timestamp")?;
    Ok(Some(observed))
}

// ── Error ─────────────────────────────────────────────────────────────────────

/// All errors that can occur during a translation request.
#[derive(Debug, Error)]
pub enum ClientError {
    #[error("invalid configuration: {0}")]
    Config(#[from] hymt_core::error::CoreError),

    /// Model stopped at `max_tokens` rather than completing the text.
    #[error(
        "segment truncated (hit max_tokens); \
         reduce per_request_context or increase max_output_tokens"
    )]
    Truncated,

    #[error("HTTP {status}: {body}")]
    Http { status: u16, body: String },

    #[error("general translation provider returned HTTP {status}")]
    GeneralHttp { status: u16 },

    #[error("inference service returned a cache hit despite a fresh generation request")]
    UnexpectedCacheHit,

    #[error("general translation provider refused or filtered the translation")]
    Refused,

    #[error("invalid general translation response: {0}")]
    GeneralProtocol(&'static str),

    #[error("the official OpenAI profile requires a valid OPENAI_API_KEY")]
    OpenAiCredential,

    #[error("request error: {0}")]
    Request(#[from] reqwest::Error),

    #[error("invalid JSON: {0}")]
    Json(#[from] serde_json::Error),

    #[error("translation response missing choices")]
    MissingChoices,

    #[error("translation response missing message content")]
    MissingContent,

    #[error("semaphore closed")]
    SemaphoreClosed,

    #[error("strict backend preflight refused translation: {0}")]
    BackendPreflight(String),

    #[error("named backend inference scope changed after planning; start a new translation")]
    NamedRuntimeChanged,

    #[error("configuration changed during backend preflight")]
    ConfigChangedDuringPreflight,
}

/// A buffered translation with its provider termination signal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranslationCompletion {
    pub text: String,
    pub termination: CompletionTermination,
    /// True only for one explicit X-Hymt-Cache: MISS or BYPASS response marker.
    pub cold_generation: bool,
}

/// An item emitted by a termination-aware translation stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TranslationStreamEvent {
    /// Response provenance, emitted before content; unmarked responses are unknown.
    ColdGeneration(bool),
    /// Discard the unpublished content and terminal state of the interrupted attempt.
    Restarted,
    Token(String),
    Finished(CompletionTermination),
}

/// Configured values shown beside service-discovered values by `hymt backend inspect`.
/// API keys and endpoint credentials are deliberately absent.
#[derive(Debug, Clone)]
pub struct ConfiguredBackendInfo {
    pub backend: GenerationBackend,
    pub model: Option<String>,
    pub profile: String,
    pub total_context: u32,
    pub parallel_slots: u32,
    pub per_request_context: u32,
    pub max_output_tokens: u32,
    pub sampler_overrides: GenerationSettings,
}

/// Result of one cached or fresh backend preflight.
#[derive(Debug, Clone)]
pub struct BackendPreflight {
    pub configured: ConfiguredBackendInfo,
    pub runtime: BackendRuntimeInfo,
    pub warnings: Vec<String>,
}

impl BackendPreflight {
    /// Emit runtime diagnostics after either eager or deferred live preflight.
    pub fn report_warnings(&self) {
        for warning in &self.warnings {
            eprintln!("Warning: {warning}");
        }
    }
}

// ── Serde types ───────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize)]
struct Message {
    role: &'static str,
    content: String,
}

/// The standard chat-completions fields shared by every endpoint adapter.
#[derive(Debug, Clone, Serialize)]
struct ChatPayloadCore {
    messages: Vec<Message>,
    max_tokens: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stream: Option<bool>,
}

/// A backend-specific request body. Each variant owns only the extensions that
/// its endpoint documents, rather than exposing one pseudo-OpenAI sampler schema.
#[derive(Debug, Clone)]
enum ChatPayload {
    LlamaCpp(LlamaCppPayload),
    Vllm(VllmPayload),
    OpenAiCompatible(OpenAiCompatiblePayload),
    OpenAi(general::OpenAiPayload),
}

impl Serialize for ChatPayload {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match self {
            Self::LlamaCpp(payload) => payload.serialize(serializer),
            Self::Vllm(payload) => payload.serialize(serializer),
            Self::OpenAiCompatible(payload) => payload.serialize(serializer),
            Self::OpenAi(payload) => payload.serialize(serializer),
        }
    }
}

impl ChatPayload {
    fn from_generation_settings(
        prompt: &str,
        max_tokens: u32,
        model: String,
        stream: bool,
        settings: &GenerationSettings,
        backend: GenerationBackend,
    ) -> Self {
        let core = ChatPayloadCore {
            messages: vec![Message {
                role: "user",
                content: prompt.to_owned(),
            }],
            max_tokens,
            model: (!model.is_empty()).then_some(model),
            stream: stream.then_some(true),
        };
        match backend {
            GenerationBackend::LlamaCpp => Self::LlamaCpp(LlamaCppPayload::new(core, settings)),
            GenerationBackend::Vllm => Self::Vllm(VllmPayload::new(core, settings)),
            GenerationBackend::OpenAiCompatible => {
                Self::OpenAiCompatible(OpenAiCompatiblePayload::new(core, settings))
            }
            GenerationBackend::OpenAi => {
                unreachable!("the official adapter requires a reasoning effort")
            }
        }
    }

    fn suppress_false_eos_token(&mut self, token_id: Option<u32>) {
        if let (Some(token_id), Self::LlamaCpp(payload)) = (token_id, self) {
            payload.suppress_false_eos_token(token_id);
        }
    }
}

/// llama.cpp's documented native sampler extensions.
#[derive(Debug, Clone, Serialize)]
struct LlamaCppPayload {
    #[serde(flatten)]
    core: ChatPayloadCore,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    top_p: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    top_k: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    repeat_penalty: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    min_p: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    repeat_last_n: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    logit_bias: Option<BTreeMap<String, i32>>,
}

impl LlamaCppPayload {
    fn new(core: ChatPayloadCore, settings: &GenerationSettings) -> Self {
        Self {
            core,
            temperature: map_f64_setting(settings.temperature, 0.0),
            top_p: map_f64_setting(settings.top_p, 1.0),
            top_k: map_i32_setting(settings.top_k, 0),
            repeat_penalty: map_f64_setting(settings.repetition_penalty, 1.0),
            min_p: map_f64_setting(settings.min_p, 0.0),
            repeat_last_n: map_i64_setting(settings.repeat_last_n, 0),
            logit_bias: None,
        }
    }

    fn suppress_false_eos_token(&mut self, token_id: u32) {
        self.logit_bias = Some(BTreeMap::from([(token_id.to_string(), -100)]));
    }
}

/// vLLM's documented OpenAI-server sampler extensions.
#[derive(Debug, Clone, Serialize)]
struct VllmPayload {
    #[serde(flatten)]
    core: ChatPayloadCore,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    top_p: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    top_k: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    repetition_penalty: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    min_p: Option<f64>,
}

impl VllmPayload {
    fn new(core: ChatPayloadCore, settings: &GenerationSettings) -> Self {
        Self {
            core,
            temperature: map_f64_setting(settings.temperature, 0.0),
            top_p: map_f64_setting(settings.top_p, 1.0),
            // vLLM uses -1 for disabled top-k, unlike llama.cpp's 0.
            top_k: map_i32_setting(settings.top_k, -1),
            repetition_penalty: map_f64_setting(settings.repetition_penalty, 1.0),
            min_p: map_f64_setting(settings.min_p, 0.0),
        }
    }
}

/// Strict generic mode sends only common chat-completions sampling fields.
#[derive(Debug, Clone, Serialize)]
struct OpenAiCompatiblePayload {
    #[serde(flatten)]
    core: ChatPayloadCore,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    top_p: Option<f64>,
}

impl OpenAiCompatiblePayload {
    fn new(core: ChatPayloadCore, settings: &GenerationSettings) -> Self {
        Self {
            core,
            temperature: map_f64_setting(settings.temperature, 0.0),
            top_p: map_f64_setting(settings.top_p, 1.0),
        }
    }
}

fn map_f64_setting(setting: Setting<f64>, disabled_value: f64) -> Option<f64> {
    match setting {
        Setting::ServerDefault => None,
        Setting::Disabled => Some(disabled_value),
        Setting::Value(value) => Some(value),
    }
}

fn map_i32_setting(setting: Setting<i32>, disabled_value: i32) -> Option<i32> {
    match setting {
        Setting::ServerDefault => None,
        Setting::Disabled => Some(disabled_value),
        Setting::Value(value) => Some(value),
    }
}

fn map_i64_setting(setting: Setting<i64>, disabled_value: i64) -> Option<i64> {
    match setting {
        Setting::ServerDefault => None,
        Setting::Disabled => Some(disabled_value),
        Setting::Value(value) => Some(value),
    }
}

#[derive(Debug, Deserialize)]
struct ChatResponse {
    choices: Option<Vec<Choice>>,
}

#[derive(Debug, Deserialize)]
struct LlamaCppTokenizeResponse {
    tokens: Vec<u32>,
}

#[derive(Debug, Deserialize)]
struct Choice {
    finish_reason: Option<String>,
    message: Option<ChoiceContent>,
    delta: Option<ChoiceContent>,
    text: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ChoiceContent {
    content: Option<String>,
}

#[derive(Debug, Deserialize)]
struct StreamResponse {
    choices: Vec<StreamChoice>,
}

#[derive(Debug, Deserialize)]
struct StreamChoice {
    index: u32,
    finish_reason: Option<String>,
    delta: Option<ChoiceContent>,
    text: Option<String>,
}

// ── Inner shared state ────────────────────────────────────────────────────────

const BACKEND_PREFLIGHT_TTL: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, PartialEq, Eq)]
struct RuntimeCacheKey {
    endpoint_url: String,
    model: String,
    backend: GenerationBackend,
    profile: String,
    config_generation: u64,
}

#[derive(Debug, Clone)]
struct RuntimeCacheEntry {
    key: RuntimeCacheKey,
    checked_at: Instant,
    runtime: BackendRuntimeInfo,
    warnings: Vec<String>,
}

struct Inner {
    config: HotConfig,
    http: reqwest::Client,
    semaphore: Arc<Semaphore>,
    concurrency: usize,
    runtime_cache: Mutex<Option<RuntimeCacheEntry>>,
}

// ── TranslationClient ─────────────────────────────────────────────────────────

/// Async HTTP client for the Hy-MT2 translation endpoint.
///
/// Cheap to clone — all clones share the same semaphore and HTTP connection pool.
#[derive(Clone)]
pub struct TranslationClient {
    inner: Arc<Inner>,
    cache_bypass: bool,
    cache_refresh: bool,
    app_cache_refresh: bool,
    deferred_preflight: bool,
    pinned_named_runtime: bool,
}

impl TranslationClient {
    /// Creates a new client.
    ///
    /// Reads `concurrency` and `timeout` once at construction; other config values
    /// (endpoint URL, model, token limits) are refreshed on each call via `maybe_reload`.
    pub fn new(config: HotConfig) -> Result<Self, ClientError> {
        let concurrency = config.concurrency() as usize;
        Self::with_concurrency(config, concurrency)
    }

    /// Creates a new client with an explicit concurrency limit.
    ///
    /// Use this when a CLI/runtime override must replace `[translation].concurrency`
    /// for the lifetime of the client. `concurrency` is clamped to at least 1.
    pub fn with_concurrency(config: HotConfig, concurrency: usize) -> Result<Self, ClientError> {
        config.generation_settings()?;
        config.generation_backend()?;
        let concurrency = concurrency.max(1);
        let http = Self::http_client(&config)?;
        Ok(Self {
            cache_bypass: false,
            cache_refresh: false,
            app_cache_refresh: false,
            deferred_preflight: false,
            pinned_named_runtime: false,
            inner: Arc::new(Inner {
                config,
                http,
                semaphore: Arc::new(Semaphore::new(concurrency)),
                concurrency,
                runtime_cache: Mutex::new(None),
            }),
        })
    }

    fn http_client(config: &HotConfig) -> Result<reqwest::Client, ClientError> {
        let timeout_secs = config.timeout();
        let timeout = if timeout_secs.is_finite() && timeout_secs > 0.0 {
            Duration::from_secs_f64(timeout_secs.min(86_400.0))
        } else {
            Duration::from_secs(300)
        };
        let mut builder = reqwest::Client::builder().timeout(timeout);
        if config.named_profile().is_some() {
            builder = builder
                .redirect(reqwest::redirect::Policy::none())
                .no_proxy();
            if config.strict_backend_preflight() {
                // Every replay of a completion must pass the per-attempt admission guard.
                builder = builder.retry(reqwest::retry::never());
            }
        }
        Ok(builder.build()?)
    }

    /// Effective request concurrency baked into this client at construction.
    pub fn concurrency(&self) -> usize {
        self.inner.concurrency
    }

    /// Clone with inference-cache bypass, retaining existing bypass and shared IO.
    /// This request policy is independent of application-cache configuration.
    pub fn with_cache_bypass(&self, bypass: bool) -> Self {
        Self {
            cache_bypass: self.cache_bypass || bypass,
            ..self.clone()
        }
    }

    /// Whether inference cache reads and writes are disabled for this request.
    pub fn cache_bypass(&self) -> bool {
        self.cache_bypass
    }

    /// Refresh both application and inference caches. Bypass wins on retry.
    pub fn with_cache_refresh(mut self, refresh: bool) -> Self {
        self.cache_refresh = refresh;
        self
    }

    /// Whether the invocation requested a fresh generation.
    pub fn cache_refresh(&self) -> bool {
        self.cache_refresh
    }

    /// Skip application-cache reads for this invocation while retaining writes.
    /// This does not set the inference-service cache bypass header.
    pub fn with_app_cache_refresh(mut self, refresh: bool) -> Self {
        self.app_cache_refresh = refresh;
        self
    }

    pub fn app_cache_refresh(&self) -> bool {
        self.app_cache_refresh || self.cache_refresh
    }

    /// Defer CLI live preflight until the local complete-output replay misses.
    pub fn with_deferred_preflight(mut self, deferred: bool) -> Self {
        self.deferred_preflight = deferred;
        self
    }

    pub fn has_deferred_preflight(&self) -> bool {
        self.deferred_preflight
    }

    /// Bind an invocation configuration while retaining the existing concurrency limit.
    /// Named configs reuse transport and preflight cache within the same selection.
    pub fn with_config(&self, config: HotConfig) -> Result<Self, ClientError> {
        config.generation_settings()?;
        config.generation_backend()?;
        let same_selection = config.shares_named_selection(&self.inner.config);
        let (http, runtime_cache) = if same_selection {
            (
                self.inner.http.clone(),
                self.inner
                    .runtime_cache
                    .lock()
                    .ok()
                    .and_then(|entry| entry.clone()),
            )
        } else {
            (Self::http_client(&config)?, None)
        };
        Ok(Self {
            cache_bypass: self.cache_bypass,
            cache_refresh: self.cache_refresh,
            app_cache_refresh: self.app_cache_refresh,
            deferred_preflight: self.deferred_preflight,
            pinned_named_runtime: false,
            inner: Arc::new(Inner {
                config,
                http,
                semaphore: Arc::clone(&self.inner.semaphore),
                concurrency: self.inner.concurrency,
                runtime_cache: Mutex::new(runtime_cache),
            }),
        })
    }

    /// Discover runtime state once per endpoint/backend/profile TTL.
    ///
    /// Normal mode always returns a report: an unavailable or malformed endpoint
    /// becomes explicitly unverified and callers plan conservatively. Strict mode
    /// refuses before its caller can reach cache lookup or model invocation.
    pub async fn preflight_backend(&self) -> Result<BackendPreflight, ClientError> {
        self.preflight_backend_inner(false, true).await
    }

    /// Enforce strict preflight for a named translation. Revalidate recorded facts
    /// before reuse, including observations recorded by diagnostic inspection.
    /// Returns whether the named strict policy applies.
    pub async fn enforce_named_strict_preflight(&self) -> Result<bool, ClientError> {
        if self.inner.config.live_named_observation().is_none() {
            return Ok(false);
        }
        self.preflight_backend().await?;
        Ok(true)
    }

    /// Bypass the preflight TTL, for inspection and restart/profile-change checks.
    pub async fn refresh_backend_preflight(&self) -> Result<BackendPreflight, ClientError> {
        self.preflight_backend_inner(true, true).await
    }

    /// Return a fresh resolved-state report even when strict translation policy
    /// would refuse work. Diagnostic inspection does not retry outages.
    pub async fn inspect_backend(&self) -> Result<BackendPreflight, ClientError> {
        self.preflight_backend_inner(true, false).await
    }

    async fn preflight_backend_inner(
        &self,
        force_refresh: bool,
        enforce_strict: bool,
    ) -> Result<BackendPreflight, ClientError> {
        if let Some(observation) = self.inner.config.live_named_observation() {
            return self
                .named_backend_preflight(observation, force_refresh, enforce_strict, true)
                .await;
        }
        let _ = self.inner.config.maybe_reload();
        let generation = self.inner.config.generation();
        let key = self.runtime_cache_key()?;
        if !force_refresh {
            if let Some(entry) = self.cached_runtime(&key) {
                if !self
                    .inner
                    .config
                    .set_backend_runtime_info_if_generation(generation, entry.runtime.clone())
                {
                    return Err(ClientError::ConfigChangedDuringPreflight);
                }
                return self.backend_preflight_report(
                    entry.runtime,
                    entry.warnings,
                    enforce_strict,
                );
            }
        }

        // A changed endpoint/backend/profile must never continue planning against
        // a previous server's runtime state while this request is in flight.
        if !self
            .inner
            .config
            .clear_backend_runtime_info_if_generation(generation)
        {
            return Err(ClientError::ConfigChangedDuringPreflight);
        }
        let observed_at = unix_timestamp_secs();
        let max_retries = if enforce_strict {
            self.inner.config.network_max_retries()
        } else {
            0
        };
        let headers = if self.inner.config.is_general_translation() {
            self.general_headers()?
        } else {
            self.build_headers()
        };
        let runtime = self
            .fetch_backend_runtime(key.backend, observed_at, max_retries, headers)
            .await;
        if !self
            .inner
            .config
            .set_backend_runtime_info_if_generation(generation, runtime.clone())
        {
            return Err(ClientError::ConfigChangedDuringPreflight);
        }
        let configured = self.configured_backend_info()?;
        let warnings = self.preflight_warnings(&runtime, &configured)?;
        self.log_incomplete_sampler_defaults(&runtime, &configured);
        if self.inner.config.generation() != generation {
            return Err(ClientError::ConfigChangedDuringPreflight);
        }
        if let Ok(mut cache) = self.inner.runtime_cache.lock() {
            *cache = Some(RuntimeCacheEntry {
                key,
                checked_at: Instant::now(),
                runtime: runtime.clone(),
                warnings: warnings.clone(),
            });
        }
        self.backend_preflight_report(runtime, warnings, enforce_strict)
    }

    fn runtime_cache_key(&self) -> Result<RuntimeCacheKey, ClientError> {
        Ok(RuntimeCacheKey {
            endpoint_url: self.inner.config.endpoint_url(),
            model: self.inner.config.model(),
            backend: self.inner.config.generation_backend()?,
            profile: self.inner.config.model_profile()?.id().to_owned(),
            config_generation: self.inner.config.generation(),
        })
    }

    fn cached_runtime(&self, key: &RuntimeCacheKey) -> Option<RuntimeCacheEntry> {
        let cache = self.inner.runtime_cache.lock().ok()?;
        let entry = cache.as_ref()?;
        (entry.key == *key && entry.checked_at.elapsed() < BACKEND_PREFLIGHT_TTL)
            .then(|| entry.clone())
    }

    async fn fetch_backend_runtime(
        &self,
        backend: GenerationBackend,
        observed_at_unix_secs: u64,
        max_retries: u32,
        headers: reqwest::header::HeaderMap,
    ) -> BackendRuntimeInfo {
        let url = match backend {
            GenerationBackend::LlamaCpp => {
                Self::llama_cpp_props_url(&self.inner.config.endpoint_url())
            }
            GenerationBackend::Vllm
            | GenerationBackend::OpenAiCompatible
            | GenerationBackend::OpenAi => Self::models_url(&self.inner.config.endpoint_url()),
        };

        let mut budget = RetryBudget::new(max_retries);
        let result = retry::json::<serde_json::Value, _>(
            self.requires_generation(),
            || {
                std::future::ready(Ok(self
                    .inner
                    .http
                    .get(&url)
                    .headers(headers.clone())
                    .timeout(Duration::from_secs(3))))
            },
            &mut budget,
        )
        .await;
        match result {
            Ok((mut body, headers, _)) => {
                let historical = match historical_observation(&headers, observed_at_unix_secs) {
                    Ok(value) => value,
                    Err(message) => {
                        return BackendRuntimeInfo::unverified(
                            backend,
                            observed_at_unix_secs,
                            message,
                        )
                    }
                };
                let parsed = match backend {
                    GenerationBackend::LlamaCpp => {
                        BackendRuntimeInfo::from_llama_cpp_props(&body, observed_at_unix_secs)
                    }
                    GenerationBackend::Vllm
                    | GenerationBackend::OpenAiCompatible
                    | GenerationBackend::OpenAi => {
                        if self.inner.config.is_general_translation() {
                            BackendRuntimeInfo::from_openai_models_for(
                                backend,
                                &body,
                                observed_at_unix_secs,
                                &self.inner.config.model(),
                            )
                        } else {
                            // Keep the configured gateway row and its cache identity together.
                            let model = self.inner.config.model();
                            if backend == GenerationBackend::OpenAiCompatible && !model.is_empty() {
                                if let Some(rows) = body
                                    .get_mut("data")
                                    .and_then(serde_json::Value::as_array_mut)
                                {
                                    rows.retain(|row| row.get("id").is_some_and(|id| id == &model));
                                }
                            }
                            BackendRuntimeInfo::from_openai_models(
                                backend,
                                &body,
                                observed_at_unix_secs,
                            )
                        }
                    }
                };
                match parsed {
                    Ok(mut runtime) => {
                        if backend == GenerationBackend::LlamaCpp
                            && self.inner.config.model_profile().ok()
                                == Some(ModelProfile::HyMt3_7b)
                            && !runtime.attests_hy_mt3(&self.inner.config.model())
                        {
                            return BackendRuntimeInfo::unverified(
                                backend,
                                observed_at_unix_secs,
                                "Hy-MT3 runtime model, build, chat template or EOS differs from the pinned profile",
                            );
                        }
                        if let Some(observed) = historical {
                            runtime.verification_status = BackendVerificationStatus::Historical;
                            runtime.observed_at_unix_secs = observed;
                            runtime.verification_message = Some(
                                "historical inference-cache planning; live backend unavailable"
                                    .to_owned(),
                            );
                        }
                        if let Some(false_eos_token) = runtime.false_eos_token.clone() {
                            runtime.false_eos_token_id = self
                                .llama_cpp_false_eos_token_id(&false_eos_token, max_retries)
                                .await;
                            if historical.is_some() && runtime.false_eos_token_id.is_none() {
                                return BackendRuntimeInfo::unverified(
                                    backend,
                                    runtime.observed_at_unix_secs,
                                    "historical false-EOS tokenization evidence is unavailable",
                                );
                            }
                        }
                        runtime
                    }
                    Err(error) => BackendRuntimeInfo::unverified(
                        backend,
                        observed_at_unix_secs,
                        format!("malformed backend response: {error}"),
                    ),
                }
            }
            Err(ClientError::Http { status, .. }) => BackendRuntimeInfo::unverified(
                backend,
                observed_at_unix_secs,
                format!("backend endpoint returned HTTP {status}"),
            ),
            Err(ClientError::Json(_)) => BackendRuntimeInfo::unverified(
                backend,
                observed_at_unix_secs,
                "backend returned invalid JSON",
            ),
            Err(_) => BackendRuntimeInfo::unverified(
                backend,
                observed_at_unix_secs,
                "backend endpoint is unavailable",
            ),
        }
    }

    async fn llama_cpp_false_eos_token_id(&self, eos_token: &str, max_retries: u32) -> Option<u32> {
        let url = Self::llama_cpp_tokenize_url(&self.inner.config.endpoint_url());
        let headers = self.build_headers();
        let payload = serde_json::json!({"content": eos_token});
        let mut budget = RetryBudget::new(max_retries);
        let (response, _, _) = retry::json::<LlamaCppTokenizeResponse, _>(
            self.requires_generation(),
            || {
                std::future::ready(Ok(self
                    .inner
                    .http
                    .post(&url)
                    .headers(headers.clone())
                    .json(&payload)
                    .timeout(Duration::from_secs(3))))
            },
            &mut budget,
        )
        .await
        .ok()?;
        match response.tokens.as_slice() {
            [token_id] => Some(*token_id),
            _ => None,
        }
    }

    fn backend_preflight_report(
        &self,
        runtime: BackendRuntimeInfo,
        warnings: Vec<String>,
        enforce_strict: bool,
    ) -> Result<BackendPreflight, ClientError> {
        let configured = self.configured_backend_info()?;
        let identity_verified = runtime.is_verified() && runtime.served_model.is_some();
        if enforce_strict
            && self.inner.config.strict_backend_preflight()
            && (!identity_verified || !warnings.is_empty())
        {
            let reasons = if warnings.is_empty() {
                "runtime model identity is unavailable".to_owned()
            } else {
                warnings.join("; ")
            };
            return Err(ClientError::BackendPreflight(reasons));
        }
        Ok(BackendPreflight {
            configured,
            runtime,
            warnings,
        })
    }

    fn configured_backend_info(&self) -> Result<ConfiguredBackendInfo, ClientError> {
        let model = self.inner.config.model();
        Ok(ConfiguredBackendInfo {
            backend: self.inner.config.generation_backend()?,
            model: (!model.is_empty()).then_some(model),
            profile: self.inner.config.model_profile()?.id().to_owned(),
            total_context: self.inner.config.total_context(),
            parallel_slots: self.inner.config.parallel_slots(),
            per_request_context: self.inner.config.per_request_context(),
            max_output_tokens: self.inner.config.max_output_tokens(),
            sampler_overrides: self.inner.config.generation_settings()?,
        })
    }

    fn preflight_warnings(
        &self,
        runtime: &BackendRuntimeInfo,
        configured: &ConfiguredBackendInfo,
    ) -> Result<Vec<String>, ClientError> {
        let mut warnings = Vec::new();
        if runtime.verification_status == BackendVerificationStatus::Historical {
            warnings.push(format!("runtime planning is historical (last verified at Unix {}); live backend is unavailable", runtime.observed_at_unix_secs));
        }
        if runtime.verification_status == BackendVerificationStatus::Unverified {
            warnings.push(format!(
                "runtime preflight is unverified: {}",
                runtime
                    .verification_message
                    .as_deref()
                    .unwrap_or("backend did not provide verifiable metadata")
            ));
            return Ok(warnings);
        }
        if let Some(total_context) = runtime.total_context {
            if total_context != configured.total_context {
                warnings.push(format!(
                    "context mismatch: configured total_context={} but service reports {}",
                    configured.total_context, total_context
                ));
            }
        }
        if let Some(per_slot_context) = runtime.per_slot_context {
            if per_slot_context != configured.per_request_context {
                warnings.push(format!(
                    "context mismatch: configured per_request_context={} but service reports {}",
                    configured.per_request_context, per_slot_context
                ));
            }
        }
        if let (Some(configured_model), Some(served_model)) =
            (configured.model.as_deref(), runtime.served_model.as_deref())
        {
            if configured_model != served_model {
                warnings.push(format!(
                    "profile/model mismatch: configured model {configured_model:?} but service reports {served_model:?}"
                ));
            }
        }
        let profile = self.inner.config.model_profile()?;
        if configured.model.is_none() && !profile.is_generic() {
            if let Some(served_model) = runtime.served_model.as_deref() {
                let normalized_served = served_model.to_ascii_lowercase();
                let recognized = profile
                    .gguf_aliases()
                    .iter()
                    .any(|alias| normalized_served == alias.to_ascii_lowercase())
                    || profile.model().is_some_and(|source| {
                        source
                            .repo
                            .rsplit('/')
                            .next()
                            .is_some_and(|name| normalized_served == name.to_ascii_lowercase())
                    });
                if !recognized {
                    warnings.push(format!(
                        "profile/model mismatch: profile {} does not recognize service model {served_model:?}",
                        profile.id()
                    ));
                }
            }
        }
        if let Some(discovered_wire_key) = runtime
            .sampler_defaults
            .repetition_penalty_wire_key
            .as_deref()
        {
            let expected_wire_key = match configured.backend {
                GenerationBackend::LlamaCpp => Some("repeat_penalty"),
                GenerationBackend::Vllm => Some("repetition_penalty"),
                GenerationBackend::OpenAiCompatible | GenerationBackend::OpenAi => None,
            };
            if let Some(expected_wire_key) = expected_wire_key {
                if discovered_wire_key != expected_wire_key {
                    warnings.push(format!(
                        "sampler wire-key mismatch: configured backend expects {expected_wire_key}, service advertises {discovered_wire_key}"
                    ));
                }
            }
        }
        Ok(warnings)
    }

    fn log_incomplete_sampler_defaults(
        &self,
        runtime: &BackendRuntimeInfo,
        configured: &ConfiguredBackendInfo,
    ) {
        // Missing defaults affect cache attestation only. An advertised wire-key
        // mismatch is a strict warning in preflight_warnings for both paths.
        if runtime.verification_status != BackendVerificationStatus::Unverified
            && !self.inner.config.is_general_translation()
            && !runtime.sampler_defaults.is_complete()
            && configured.sampler_overrides.uses_any_server_defaults()
        {
            eprintln!(
                "debug: service-owned sampler defaults are incomplete in runtime metadata \
                 (temperature={:?}, top_p={:?}, top_k={:?}, min_p={:?}, \
                 repetition_penalty={:?}, repeat_last_n={:?})",
                runtime.sampler_defaults.temperature,
                runtime.sampler_defaults.top_p,
                runtime.sampler_defaults.top_k,
                runtime.sampler_defaults.min_p,
                runtime.sampler_defaults.repetition_penalty,
                runtime.sampler_defaults.repeat_last_n,
            );
        }
    }

    /// Query llama.cpp's `/props` endpoint for its service-owned sampler defaults.
    ///
    /// This is diagnostic-only: failures never alter a request or block
    /// translation. Normal requests still omit sampler fields unless an explicit
    /// configuration override supplies one.
    pub async fn llama_cpp_props_diagnostic(&self) -> Option<String> {
        let _ = self.inner.config.maybe_reload();
        match self.inner.config.generation_backend() {
            Ok(GenerationBackend::LlamaCpp) => {}
            Ok(_) => return None,
            Err(error) => {
                return Some(format!(
                    "Warning: cannot determine backend for llama.cpp /props diagnostics ({error}); \
                     client will continue omitting sampler fields."
                ));
            }
        }

        let url = Self::llama_cpp_props_url(&self.inner.config.endpoint_url());
        match self
            .inner
            .http
            .get(&url)
            .headers(self.build_headers())
            .timeout(Duration::from_secs(3))
            .send()
            .await
        {
            Ok(response) if response.status().is_success() => match response.json().await {
                Ok(props) => Some(llama_cpp_props_default_message(&url, &props)),
                Err(error) => Some(format!(
                    "Warning: llama.cpp GET {url} returned invalid /props JSON ({error}); \
                     client will continue omitting sampler fields."
                )),
            },
            Ok(response) => Some(format!(
                "Warning: llama.cpp GET {url} returned HTTP {}; client will continue omitting \
                 sampler fields.",
                response.status()
            )),
            Err(error) => Some(format!(
                "Warning: llama.cpp GET {url} is unavailable ({error}); client will continue \
                 omitting sampler fields."
            )),
        }
    }

    /// Translates `prompt` to a single string (non-streaming).
    ///
    /// Acquires one concurrency slot for the duration of the request.
    /// Retries on transient errors and returns an error for `finish_reason == "length"`.
    ///
    /// Call [`Self::translate_with_completion`] when the caller needs the partial
    /// output and termination signal for completeness handling.
    pub async fn translate(&self, prompt: &str) -> Result<String, ClientError> {
        let completion = self.translate_with_completion(prompt).await?;
        match completion.termination {
            CompletionTermination::Length => Err(ClientError::Truncated),
            CompletionTermination::MissingTerminal
                if self.inner.config.is_general_translation() =>
            {
                Err(ClientError::GeneralProtocol("missing finish reason"))
            }
            _ => Ok(completion.text),
        }
    }

    /// Buffer the same recoverable SSE request used by incremental clients.
    /// Preserves partial output and the provider termination signal.
    pub async fn translate_with_completion(
        &self,
        prompt: &str,
    ) -> Result<TranslationCompletion, ClientError> {
        use tokio_stream::StreamExt as _;

        if self.inner.config.is_general_translation() {
            return self.general_completion(prompt).await;
        }
        let mut stream = self.translate_stream_with_recovery(prompt).await?;
        let mut completion = TranslationCompletion {
            text: String::new(),
            termination: CompletionTermination::Unknown,
            cold_generation: false,
        };
        while let Some(event) = stream.next().await {
            match event? {
                TranslationStreamEvent::ColdGeneration(cold) => completion.cold_generation = cold,
                TranslationStreamEvent::Restarted => {
                    completion.text.clear();
                    completion.termination = CompletionTermination::Unknown;
                    completion.cold_generation = false;
                }
                TranslationStreamEvent::Token(token) => completion.text.push_str(&token),
                TranslationStreamEvent::Finished(termination) => {
                    completion.termination = termination
                }
            }
        }
        Ok(completion)
    }

    /// Translates `prompt` with SSE streaming.
    ///
    /// Returns a stream where each item is a content token string.  Errors (including
    /// truncation) surface as `Err` items within the stream.
    ///
    /// The connection is established (with retries) before this method returns.
    pub async fn translate_stream(
        &self,
        prompt: &str,
    ) -> Result<impl Stream<Item = Result<String, ClientError>>, ClientError> {
        if self.inner.config.is_general_translation() {
            let (tx, rx) = tokio::sync::mpsc::channel(1);
            tx.send(self.translate(prompt).await)
                .await
                .map_err(|_| ClientError::SemaphoreClosed)?;
            return Ok(ReceiverStream::new(rx));
        }
        let _ = self.inner.config.maybe_reload();

        let permit = Arc::clone(&self.inner.semaphore)
            .acquire_owned()
            .await
            .map_err(|_| ClientError::SemaphoreClosed)?;

        let client = self.prepare_completion_client().await?;
        let payload = client.build_payload(prompt, true)?;
        let headers = client.build_headers();
        let url = client.chat_url();

        let mut budget = RetryBudget::new(client.inner.config.network_max_retries());
        let (response, _) = client
            .connect_stream_with_retry(&url, &payload, &headers, &mut budget)
            .await?;
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<String, ClientError>>(64);

        let is_sse = is_event_stream(&response);
        tokio::spawn(async move {
            let _permit = permit; // held for the entire stream duration
            let closed = tx.clone();
            tokio::select! {
                biased;
                _ = closed.closed() => {},
                _ = async {
            if is_sse {
                parse_sse(response, tx).await;
            } else {
                // Non-SSE fallback: read the whole body as a single completion
                let result = async {
                    let body = response.bytes().await?;
                    let resp: ChatResponse = serde_json::from_slice(&body)?;
                    extract_from_response(resp)
                }
                .await;
                let _ = tx.send(result).await;
            }
                } => {},
            }
        });

        Ok(ReceiverStream::new(rx))
    }

    /// Translates `prompt` with SSE streaming while preserving termination events.
    ///
    /// A `finish_reason == "length"` response emits [`TranslationStreamEvent::Finished`]
    /// with [`CompletionTermination::Length`] after all available partial tokens.
    /// Body interruptions retry only before any content token; a partial draft
    /// is never replayed because its caller may already have published it.
    pub async fn translate_stream_with_completion(
        &self,
        prompt: &str,
    ) -> Result<ReceiverStream<Result<TranslationStreamEvent, ClientError>>, ClientError> {
        self.completion_stream(prompt, false).await
    }

    /// Like [`Self::translate_stream_with_completion`], but retries interrupted
    /// bodies. Callers MUST buffer output and discard it on `Restarted`; content
    /// already published to an end user cannot safely be replayed.
    pub async fn translate_stream_with_recovery(
        &self,
        prompt: &str,
    ) -> Result<ReceiverStream<Result<TranslationStreamEvent, ClientError>>, ClientError> {
        self.completion_stream(prompt, true).await
    }

    async fn completion_stream(
        &self,
        prompt: &str,
        recover_body: bool,
    ) -> Result<ReceiverStream<Result<TranslationStreamEvent, ClientError>>, ClientError> {
        if self.inner.config.is_general_translation() {
            let completion = self.general_completion(prompt).await?;
            let (tx, rx) = tokio::sync::mpsc::channel(3);
            for event in [
                TranslationStreamEvent::ColdGeneration(completion.cold_generation),
                TranslationStreamEvent::Token(completion.text),
                TranslationStreamEvent::Finished(completion.termination),
            ] {
                tx.send(Ok(event))
                    .await
                    .map_err(|_| ClientError::SemaphoreClosed)?;
            }
            return Ok(ReceiverStream::new(rx));
        }
        let _ = self.inner.config.maybe_reload();
        let permit = Arc::clone(&self.inner.semaphore)
            .acquire_owned()
            .await
            .map_err(|_| ClientError::SemaphoreClosed)?;
        let client = self.prepare_completion_client().await?;
        let payload = client.build_payload(prompt, true)?;
        let headers = client.build_headers();
        let url = client.chat_url();
        let mut budget = RetryBudget::new(client.inner.config.network_max_retries());
        let (response, cold) = client
            .connect_stream_with_retry(&url, &payload, &headers, &mut budget)
            .await?;
        let (tx, rx) = tokio::sync::mpsc::channel(64);
        let client = client.into_owned();
        tokio::spawn(async move {
            let _permit = permit;
            let closed = tx.clone();
            tokio::select! {
                biased;
                _ = closed.closed() => {},
                result = async {
                    let mut response = response;
                    let mut cold = cold;
                    loop {
                        if tx.send(Ok(TranslationStreamEvent::ColdGeneration(cold))).await.is_err() {
                            return Ok(());
                        }
                        let mut saw_content = false;
                        match read_completion_stream(response, tx.clone(), &mut saw_content).await {
                            Ok(()) => return Ok(()),
                            Err(ClientError::Request(error)) if recover_body || !saw_content => {
                                budget.wait(error.into()).await?;
                                if tx.send(Ok(TranslationStreamEvent::Restarted)).await.is_err() {
                                    return Ok(());
                                }
                                (response, cold) = client.connect_stream_with_retry(&url, &payload, &headers, &mut budget).await?;
                            }
                            Err(error) => return Err(error),
                        }
                    }
                } => {
                    if let Err(error) = result {
                        let _ = tx.send(Err(error)).await;
                    }
                },
            }
        });
        Ok(ReceiverStream::new(rx))
    }

    // ── Private helpers ────────────────────────────────────────────────────────

    /// Canonical adapter request body used to bind retained local output and plan identity.
    /// Credentials, headers and per-attempt cache controls are excluded.
    pub fn request_bytes(&self, prompt: &str, stream: bool) -> Result<Vec<u8>, ClientError> {
        Ok(serde_json::to_vec(
            &self.build_payload_with_cache_policy(prompt, stream, false)?,
        )?)
    }

    fn build_payload(&self, prompt: &str, stream: bool) -> Result<ChatPayload, ClientError> {
        self.build_payload_with_cache_policy(prompt, stream, self.cache_bypass)
    }

    fn build_payload_with_cache_policy(
        &self,
        prompt: &str,
        stream: bool,
        cache_bypass: bool,
    ) -> Result<ChatPayload, ClientError> {
        let cfg = &self.inner.config;
        let backend = cfg.generation_backend()?;
        if let Some(effort) = cfg.reasoning_effort() {
            return Ok(ChatPayload::OpenAi(general::OpenAiPayload::new(
                prompt,
                cfg.model(),
                cfg.resolved_max_output_tokens(),
                effort,
                cache_bypass,
            )));
        }
        let general = cfg.is_general_translation();
        let false_eos_token_id = cfg
            .backend_runtime_info()
            .filter(|runtime| runtime.backend == backend)
            .and_then(|runtime| runtime.false_eos_token_id)
            .filter(|id| {
                cfg.model_profile().ok() != Some(ModelProfile::HyMt3_7b)
                    || !matches!(id, 127_960 | 127_967)
            });
        let mut payload = ChatPayload::from_generation_settings(
            prompt,
            cfg.resolved_max_output_tokens(),
            cfg.model(),
            stream && !general,
            &cfg.generation_settings()?,
            backend,
        );
        if general {
            if let ChatPayload::OpenAiCompatible(payload) = &mut payload {
                payload
                    .core
                    .messages
                    .insert(0, general::instruction("system"));
            }
        }
        payload.suppress_false_eos_token(false_eos_token_id);
        Ok(payload)
    }

    fn requires_generation(&self) -> bool {
        self.cache_bypass || self.cache_refresh
    }

    fn build_headers(&self) -> reqwest::header::HeaderMap {
        let mut map = reqwest::header::HeaderMap::new();
        map.insert(
            reqwest::header::CONTENT_TYPE,
            reqwest::header::HeaderValue::from_static("application/json"),
        );
        let key = self.inner.config.api_key();
        if !key.is_empty() {
            if let Ok(val) = reqwest::header::HeaderValue::from_str(&format!("Bearer {key}")) {
                map.insert(reqwest::header::AUTHORIZATION, val);
            }
        }
        if self.requires_generation()
            && self.inner.config.generation_backend().ok() != Some(GenerationBackend::OpenAi)
        {
            let names = if self.cache_bypass {
                ["x-hymt-cache-bypass", "x-bf-eh-x-hymt-cache-bypass"]
            } else {
                ["x-hymt-cache-refresh", "x-bf-eh-x-hymt-cache-refresh"]
            };
            for name in names {
                map.insert(name, reqwest::header::HeaderValue::from_static("1"));
            }
        }
        map
    }

    fn chat_url(&self) -> String {
        format!("{}/chat/completions", self.inner.config.endpoint_url())
    }

    fn llama_cpp_props_url(endpoint_url: &str) -> String {
        let endpoint_url = endpoint_url.trim_end_matches('/');
        let server_url = endpoint_url.strip_suffix("/v1").unwrap_or(endpoint_url);
        format!("{server_url}/props")
    }

    fn llama_cpp_tokenize_url(endpoint_url: &str) -> String {
        let endpoint_url = endpoint_url.trim_end_matches('/');
        let server_url = endpoint_url.strip_suffix("/v1").unwrap_or(endpoint_url);
        format!("{server_url}/tokenize")
    }

    fn models_url(endpoint_url: &str) -> String {
        format!("{}/models", endpoint_url.trim_end_matches('/'))
    }

    async fn connect_stream_with_retry(
        &self,
        url: &str,
        payload: &ChatPayload,
        headers: &reqwest::header::HeaderMap,
        budget: &mut RetryBudget,
    ) -> Result<(reqwest::Response, bool), ClientError> {
        let response = retry::connect(
            self.requires_generation(),
            || self.completion_attempt(url, payload, headers),
            budget,
        )
        .await?;
        if self.inner.config.named_profile().is_some() && !response.status().is_success() {
            return Err(http_error(response.status().as_u16(), &[]));
        }
        let cold = !budget.retried() && cold_generation(response.headers());
        Ok((response, cold))
    }
}

// Missing, malformed, duplicate, HIT and UNKNOWN markers cannot prove cold generation.
fn cold_generation(headers: &reqwest::header::HeaderMap) -> bool {
    let mut markers = headers.get_all("x-hymt-cache").iter();
    let marker = markers.next();
    markers.next().is_none()
        && matches!(
            marker.map(|value| value.as_bytes()),
            Some(b"MISS" | b"BYPASS")
        )
}

fn unix_timestamp_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

// ── SSE streaming ─────────────────────────────────────────────────────────────

fn is_event_stream(response: &reqwest::Response) -> bool {
    response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|ct| ct.contains("text/event-stream"))
        .unwrap_or(false)
}

async fn parse_sse(
    response: reqwest::Response,
    tx: tokio::sync::mpsc::Sender<Result<String, ClientError>>,
) {
    use tokio_stream::StreamExt as _;

    let mut byte_stream = response.bytes_stream();
    let mut buf: Vec<u8> = Vec::new();
    let mut data_lines: Vec<String> = Vec::new();

    loop {
        match byte_stream.next().await {
            Some(Ok(chunk)) => {
                buf.extend_from_slice(&chunk);
                while let Some(pos) = buf.iter().position(|&b| b == b'\n') {
                    let raw: Vec<u8> = buf.drain(..=pos).collect();
                    let line = String::from_utf8_lossy(&raw)
                        .trim_end_matches(['\r', '\n'])
                        .to_owned();
                    if let Some(result) = process_sse_line(&line, &mut data_lines) {
                        if tx.send(result).await.is_err() {
                            return;
                        }
                    }
                }
            }
            Some(Err(e)) => {
                let _ = tx.send(Err(ClientError::Request(e))).await;
                return;
            }
            None => break,
        }
    }

    // Handle any incomplete line left in the buffer
    if !buf.is_empty() {
        let line = String::from_utf8_lossy(&buf)
            .trim_end_matches(['\r', '\n'])
            .to_owned();
        if let Some(data) = line.strip_prefix("data:") {
            data_lines.push(data.trim_start().to_owned());
        }
    }
    // Flush any remaining accumulated data lines
    if let Some(result) = tokens_from_sse_data(&data_lines) {
        let _ = tx.send(result).await;
    }
}

async fn read_completion_stream(
    response: reqwest::Response,
    tx: tokio::sync::mpsc::Sender<Result<TranslationStreamEvent, ClientError>>,
    saw_content: &mut bool,
) -> Result<(), ClientError> {
    if is_event_stream(&response) {
        return parse_sse_with_completion(response, tx, saw_content)
            .await
            .map_err(Into::into);
    }
    let body = response.bytes().await?;
    let completion = extract_completion_from_response(serde_json::from_slice(&body)?)?;
    if !completion.text.is_empty()
        && tx
            .send(Ok(TranslationStreamEvent::Token(completion.text)))
            .await
            .is_err()
    {
        return Ok(());
    }
    let _ = tx
        .send(Ok(TranslationStreamEvent::Finished(completion.termination)))
        .await;
    Ok(())
}

async fn parse_sse_with_completion(
    response: reqwest::Response,
    tx: tokio::sync::mpsc::Sender<Result<TranslationStreamEvent, ClientError>>,
    saw_content: &mut bool,
) -> Result<(), reqwest::Error> {
    use tokio_stream::StreamExt as _;

    let mut byte_stream = response.bytes_stream();
    let mut buf: Vec<u8> = Vec::new();
    let mut data_lines: Vec<String> = Vec::new();
    let mut saw_terminal = false;
    let mut saw_choice = false;

    loop {
        match byte_stream.next().await {
            Some(Ok(chunk)) => {
                buf.extend_from_slice(&chunk);
                while let Some(pos) = buf.iter().position(|&byte| byte == b'\n') {
                    let raw: Vec<u8> = buf.drain(..=pos).collect();
                    let line = String::from_utf8_lossy(&raw)
                        .trim_end_matches(['\r', '\n'])
                        .to_owned();
                    if line.is_empty() {
                        if !flush_completion_sse_data(
                            &mut data_lines,
                            &tx,
                            &mut saw_terminal,
                            &mut saw_choice,
                            saw_content,
                        )
                        .await
                        {
                            return Ok(());
                        }
                    } else if !line.starts_with(':') {
                        if let Some(data) = line.strip_prefix("data:") {
                            data_lines.push(data.trim_start().to_owned());
                        }
                    }
                }
            }
            Some(Err(error)) => {
                return Err(error);
            }
            None => break,
        }
    }

    if !buf.is_empty() {
        let line = String::from_utf8_lossy(&buf)
            .trim_end_matches(['\r', '\n'])
            .to_owned();
        if let Some(data) = line.strip_prefix("data:") {
            data_lines.push(data.trim_start().to_owned());
        }
    }
    if !flush_completion_sse_data(
        &mut data_lines,
        &tx,
        &mut saw_terminal,
        &mut saw_choice,
        saw_content,
    )
    .await
    {
        return Ok(());
    }
    if !saw_terminal {
        let _ = tx
            .send(Ok(TranslationStreamEvent::Finished(
                CompletionTermination::MissingTerminal,
            )))
            .await;
    }
    Ok(())
}

async fn flush_completion_sse_data(
    data_lines: &mut Vec<String>,
    tx: &tokio::sync::mpsc::Sender<Result<TranslationStreamEvent, ClientError>>,
    saw_terminal: &mut bool,
    saw_choice: &mut bool,
    saw_content: &mut bool,
) -> bool {
    if data_lines.is_empty() {
        return true;
    }
    let data = data_lines.join("\n");
    data_lines.clear();
    if data == "[DONE]" {
        if !*saw_choice {
            let _ = tx.send(Err(ClientError::MissingChoices)).await;
            return false;
        }
        if !*saw_terminal {
            *saw_terminal = true;
            return tx
                .send(Ok(TranslationStreamEvent::Finished(
                    CompletionTermination::Stop,
                )))
                .await
                .is_ok();
        }
        return true;
    }

    let (observed_choice, events) = match serde_json::from_str::<StreamResponse>(&data) {
        Ok(response) => match extract_stream_completion_events(response) {
            Ok(events) => events,
            Err(error) => {
                let _ = tx.send(Err(error)).await;
                return false;
            }
        },
        Err(error) => {
            let _ = tx.send(Err(ClientError::Json(error))).await;
            return false;
        }
    };
    *saw_choice |= observed_choice;
    for event in events {
        if matches!(&event, TranslationStreamEvent::Token(token) if !token.is_empty()) {
            *saw_content = true;
        }
        if matches!(event, TranslationStreamEvent::Finished(_)) {
            *saw_terminal = true;
        }
        if tx.send(Ok(event)).await.is_err() {
            return false;
        }
    }
    true
}

/// Processes one SSE text line, mutating the `data_lines` accumulator.
///
/// Returns `Some(result)` only when an event boundary (empty line) is reached
/// and the accumulated data yields a non-empty token.
pub fn process_sse_line(
    line: &str,
    data_lines: &mut Vec<String>,
) -> Option<Result<String, ClientError>> {
    if line.is_empty() {
        let result = tokens_from_sse_data(data_lines);
        data_lines.clear();
        result
    } else if line.starts_with(':') {
        None // SSE comment
    } else if let Some(data) = line.strip_prefix("data:") {
        data_lines.push(data.trim_start().to_owned());
        None
    } else {
        None // other SSE fields (event, id, retry) are unused by this endpoint
    }
}

pub fn tokens_from_sse_data(data_lines: &[String]) -> Option<Result<String, ClientError>> {
    if data_lines.is_empty() {
        return None;
    }
    let data = data_lines.join("\n");
    if data == "[DONE]" {
        return None;
    }
    match serde_json::from_str::<ChatResponse>(&data) {
        Ok(resp) => match extract_stream_token(resp) {
            Ok(t) if t.is_empty() => None,
            Ok(t) => Some(Ok(t)),
            Err(e) => Some(Err(e)),
        },
        Err(e) => Some(Err(ClientError::Json(e))),
    }
}

// ── Response extraction ───────────────────────────────────────────────────────

fn termination_from_finish_reason(finish_reason: Option<&str>) -> CompletionTermination {
    match finish_reason {
        Some("stop") => CompletionTermination::Stop,
        Some("length") => CompletionTermination::Length,
        Some(_) | None => CompletionTermination::Unknown,
    }
}

fn extract_completion_from_response(
    resp: ChatResponse,
) -> Result<TranslationCompletion, ClientError> {
    let choices = resp.choices.unwrap_or_default();
    let first = choices
        .into_iter()
        .next()
        .ok_or(ClientError::MissingChoices)?;
    let termination = termination_from_finish_reason(first.finish_reason.as_deref());

    if let Some(msg) = first.message {
        if let Some(content) = msg.content {
            return Ok(TranslationCompletion {
                text: content,
                termination,
                cold_generation: false,
            });
        }
    }
    if let Some(text) = first.text {
        return Ok(TranslationCompletion {
            text,
            termination,
            cold_generation: false,
        });
    }

    Err(ClientError::MissingContent)
}

fn extract_from_response(resp: ChatResponse) -> Result<String, ClientError> {
    let completion = extract_completion_from_response(resp)?;
    if completion.termination == CompletionTermination::Length {
        return Err(ClientError::Truncated);
    }
    Ok(completion.text)
}

fn extract_stream_token(resp: ChatResponse) -> Result<String, ClientError> {
    let choices = resp.choices.unwrap_or_default();
    let first = match choices.into_iter().next() {
        Some(c) => c,
        None => return Ok(String::new()),
    };

    if first.finish_reason.as_deref() == Some("length") {
        return Err(ClientError::Truncated);
    }

    if let Some(delta) = first.delta {
        if let Some(content) = delta.content {
            return Ok(content);
        }
    }
    if let Some(text) = first.text {
        return Ok(text);
    }
    Ok(String::new())
}

fn extract_stream_completion_events(
    resp: StreamResponse,
) -> Result<(bool, Vec<TranslationStreamEvent>), ClientError> {
    if resp.choices.len() > 1 {
        return Err(ClientError::MissingChoices);
    }
    let Some(first) = resp.choices.into_iter().next() else {
        return Ok((false, Vec::new()));
    };
    // Requests ask for one completion, whose response slot is index zero.
    if first.index != 0 {
        return Err(ClientError::MissingChoices);
    }
    if first.delta.is_none() && first.text.is_none() {
        return Err(ClientError::MissingContent);
    }
    let termination = first
        .finish_reason
        .as_deref()
        .map(|finish_reason| termination_from_finish_reason(Some(finish_reason)));
    let content = first
        .delta
        .and_then(|delta| delta.content)
        .or(first.text)
        .unwrap_or_default();
    let mut events = Vec::new();
    if !content.is_empty() {
        events.push(TranslationStreamEvent::Token(content));
    }
    if let Some(termination) = termination {
        events.push(TranslationStreamEvent::Finished(termination));
    }
    Ok((true, events))
}

// ── Retry helpers ─────────────────────────────────────────────────────────────

const RETRYABLE_STATUSES: &[u16] = &[408, 429, 500, 502, 503, 504];

pub fn is_retryable_status(status: u16, _body: &[u8]) -> bool {
    RETRYABLE_STATUSES.contains(&status)
}

pub fn backoff_duration(attempt: u32) -> Duration {
    Duration::from_millis(500 * (1_u64 << attempt.min(4)))
}

fn http_error(status: u16, body: &[u8]) -> ClientError {
    ClientError::Http {
        status,
        body: String::from_utf8_lossy(body).chars().take(500).collect(),
    }
}

fn llama_cpp_props_default_message(url: &str, props: &serde_json::Value) -> String {
    match props.get("default_generation_settings") {
        Some(defaults) if defaults.is_object() => {
            format!("llama.cpp /props server sampling defaults from {url}: {defaults}")
        }
        _ => format!(
            "Warning: llama.cpp GET {url} did not expose default_generation_settings; \
             client will continue omitting sampler fields."
        ),
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[path = "backend_payload_tests.rs"]
mod backend_payload_tests;

#[cfg(test)]
#[path = "backend_preflight_tests.rs"]
mod backend_preflight_tests;

#[cfg(test)]
#[path = "contract_test_support.rs"]
mod contract_test_support;

#[cfg(test)]
#[path = "payload_snapshot_tests.rs"]
mod payload_snapshot_tests;

#[cfg(test)]
#[path = "sse_protocol_tests.rs"]
mod sse_protocol_tests;

#[cfg(test)]
mod network_retry_tests;

#[cfg(test)]
#[path = "llama_cpp_integration_tests.rs"]
mod llama_cpp_integration_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use hymt_core::config::{GenerationBackend, GenerationSettings, Setting};

    #[test]
    fn cold_generation_requires_one_explicit_marker() {
        use reqwest::header::{HeaderMap, HeaderValue};
        for (values, expected) in [
            (vec![], false),
            (vec!["MISS"], true),
            (vec!["BYPASS"], true),
            (vec!["HIT"], false),
            (vec!["UNKNOWN"], false),
            (vec!["miss"], false),
            (vec!["MISS,HIT"], false),
            (vec!["MISS", "MISS"], false),
            (vec!["MISS", "HIT"], false),
        ] {
            let mut headers = HeaderMap::new();
            for value in values {
                headers.append("x-hymt-cache", HeaderValue::from_str(value).unwrap());
            }
            assert_eq!(cold_generation(&headers), expected, "{headers:?}");
        }
        let mut headers = HeaderMap::new();
        headers.insert("x-hymt-cache", HeaderValue::from_bytes(&[0xff]).unwrap());
        assert!(!cold_generation(&headers));
    }

    fn parse_chat(json: &str) -> ChatResponse {
        serde_json::from_str(json).expect("test JSON must be valid")
    }

    // ── extract_from_response ────────────────────────────────────────────────

    #[test]
    fn extract_message_content() {
        let resp =
            parse_chat(r#"{"choices":[{"finish_reason":"stop","message":{"content":"Hello"}}]}"#);
        assert_eq!(extract_from_response(resp).unwrap(), "Hello");
    }

    #[test]
    fn completed_empty_content_is_distinct_from_absent_or_invalid_content() {
        let empty =
            parse_chat(r#"{"choices":[{"finish_reason":"stop","message":{"content":""}}]}"#);
        assert_eq!(extract_from_response(empty).unwrap(), "");
        for raw in [
            r#"{"choices":[{"finish_reason":"stop","message":{}}]}"#,
            r#"{"choices":[{"finish_reason":"stop","message":{"content":null}}]}"#,
        ] {
            assert!(matches!(
                extract_from_response(parse_chat(raw)),
                Err(ClientError::MissingContent)
            ));
        }
        for raw in ["not JSON", r#"{"choices":[{"message":{"content":123}}]}"#] {
            assert!(serde_json::from_str::<ChatResponse>(raw).is_err());
        }
    }

    #[test]
    fn extract_text_field_fallback() {
        let resp = parse_chat(r#"{"choices":[{"finish_reason":"stop","text":"World"}]}"#);
        assert_eq!(extract_from_response(resp).unwrap(), "World");
    }

    #[test]
    fn extract_truncated_finish_reason() {
        let resp =
            parse_chat(r#"{"choices":[{"finish_reason":"length","message":{"content":"cut"}}]}"#);
        assert!(matches!(
            extract_from_response(resp),
            Err(ClientError::Truncated)
        ));
    }

    #[test]
    fn extract_empty_choices_is_error() {
        let resp = parse_chat(r#"{"choices":[]}"#);
        assert!(matches!(
            extract_from_response(resp),
            Err(ClientError::MissingChoices)
        ));
    }

    #[test]
    fn extract_null_choices_is_error() {
        let resp = parse_chat(r#"{"choices":null}"#);
        assert!(matches!(
            extract_from_response(resp),
            Err(ClientError::MissingChoices)
        ));
    }

    #[test]
    fn extract_missing_content_is_error() {
        let resp = parse_chat(r#"{"choices":[{"finish_reason":"stop","message":{}}]}"#);
        assert!(matches!(
            extract_from_response(resp),
            Err(ClientError::MissingContent)
        ));
    }

    // ── extract_stream_token ─────────────────────────────────────────────────

    #[test]
    fn stream_token_delta_content() {
        let resp = parse_chat(r#"{"choices":[{"finish_reason":null,"delta":{"content":"tok"}}]}"#);
        assert_eq!(extract_stream_token(resp).unwrap(), "tok");
    }

    #[test]
    fn stream_token_truncated_finish_reason() {
        let resp = parse_chat(r#"{"choices":[{"finish_reason":"length","delta":{"content":""}}]}"#);
        assert!(matches!(
            extract_stream_token(resp),
            Err(ClientError::Truncated)
        ));
    }

    #[test]
    fn stream_token_empty_delta_returns_empty() {
        let resp = parse_chat(r#"{"choices":[{"finish_reason":null,"delta":{}}]}"#);
        assert_eq!(extract_stream_token(resp).unwrap(), "");
    }

    #[test]
    fn stream_token_no_choices_returns_empty() {
        let resp = parse_chat(r#"{"choices":[]}"#);
        assert_eq!(extract_stream_token(resp).unwrap(), "");
    }

    #[test]
    fn stream_token_text_field_fallback() {
        let resp = parse_chat(r#"{"choices":[{"finish_reason":null,"text":"fallback"}]}"#);
        assert_eq!(extract_stream_token(resp).unwrap(), "fallback");
    }

    // ── SSE line processing ──────────────────────────────────────────────────

    #[test]
    fn sse_data_line_accumulates() {
        let mut data_lines: Vec<String> = Vec::new();
        let result = process_sse_line("data: hello", &mut data_lines);
        assert!(result.is_none());
        assert_eq!(data_lines, vec!["hello"]);
    }

    #[test]
    fn sse_data_line_no_space() {
        let mut data_lines: Vec<String> = Vec::new();
        process_sse_line("data:hello", &mut data_lines);
        assert_eq!(data_lines, vec!["hello"]);
    }

    #[test]
    fn sse_comment_ignored() {
        let mut data_lines: Vec<String> = Vec::new();
        let result = process_sse_line(": heartbeat", &mut data_lines);
        assert!(result.is_none());
        assert!(data_lines.is_empty());
    }

    #[test]
    fn sse_empty_line_flushes_done() {
        let mut data_lines = vec!["[DONE]".to_owned()];
        let result = process_sse_line("", &mut data_lines);
        assert!(result.is_none()); // [DONE] yields nothing
        assert!(data_lines.is_empty()); // cleared
    }

    #[test]
    fn sse_done_sentinel_returns_none() {
        assert!(tokens_from_sse_data(&["[DONE]".to_owned()]).is_none());
    }

    #[test]
    fn sse_empty_data_lines_returns_none() {
        assert!(tokens_from_sse_data(&[]).is_none());
    }

    #[test]
    fn sse_valid_token_extracted() {
        let json = r#"{"choices":[{"finish_reason":null,"delta":{"content":"word"}}]}"#;
        let result = tokens_from_sse_data(&[json.to_owned()]);
        assert_eq!(result.unwrap().unwrap(), "word");
    }

    #[test]
    fn sse_truncated_propagates_as_error() {
        let json = r#"{"choices":[{"finish_reason":"length","delta":{"content":""}}]}"#;
        let result = tokens_from_sse_data(&[json.to_owned()]);
        assert!(matches!(result, Some(Err(ClientError::Truncated))));
    }

    #[test]
    fn sse_invalid_json_is_error() {
        let result = tokens_from_sse_data(&["not json".to_owned()]);
        assert!(matches!(result, Some(Err(ClientError::Json(_)))));
    }

    #[test]
    fn sse_empty_content_token_returns_none() {
        // A delta with empty content (e.g. final role announcement) is filtered out
        let json = r#"{"choices":[{"finish_reason":null,"delta":{"content":""}}]}"#;
        let result = tokens_from_sse_data(&[json.to_owned()]);
        assert!(result.is_none());
    }

    // ── SSE full event sequence ──────────────────────────────────────────────

    #[test]
    fn sse_multi_line_event() {
        // Multiple data: lines in one event are joined with \n before JSON parse.
        // In practice the endpoint always sends one data: line per event, but the
        // spec allows multiple lines.
        let json_part1 = r#"{"choices":[{"finish_reason":null,"delta":{"content":"hi"}}]}"#;
        let result = tokens_from_sse_data(&[json_part1.to_owned()]);
        assert_eq!(result.unwrap().unwrap(), "hi");
    }

    #[test]
    fn sse_full_sequence_via_process_line() {
        // Each SSE event is one data: line followed by an empty line delimiter.
        let lines = [
            r#"data: {"choices":[{"finish_reason":null,"delta":{"content":"He"}}]}"#,
            "",
            r#"data: {"choices":[{"finish_reason":null,"delta":{"content":"llo"}}]}"#,
            "",
            "data: [DONE]",
            "",
        ];

        let mut data_lines: Vec<String> = Vec::new();
        let mut tokens: Vec<String> = Vec::new();

        for line in &lines {
            if let Some(Ok(tok)) = process_sse_line(line, &mut data_lines) {
                tokens.push(tok);
            }
        }

        assert_eq!(tokens, vec!["He", "llo"]);
    }

    // ── Retry helpers ────────────────────────────────────────────────────────

    #[test]
    fn retryable_statuses() {
        for &code in &[408u16, 429, 500, 502, 503, 504] {
            assert!(
                is_retryable_status(code, b""),
                "status {code} should be retryable"
            );
        }
    }

    #[test]
    fn non_retryable_statuses() {
        assert!(!is_retryable_status(200, b""));
        assert!(!is_retryable_status(404, b"not found"));
        assert!(!is_retryable_status(400, b"bad request"));
        assert!(!is_retryable_status(401, b""));
    }

    #[test]
    fn status_400_json_parse_body_is_permanent() {
        assert!(!is_retryable_status(
            400,
            b"json parse error in request body"
        ));
        assert!(!is_retryable_status(400, b"failed to parse JSON"));
        assert!(!is_retryable_status(400, b"JSON_PARSE_FAILURE"));
    }

    #[test]
    fn backoff_values() {
        assert!((backoff_duration(0).as_secs_f64() - 0.5).abs() < 1e-9);
        assert!((backoff_duration(1).as_secs_f64() - 1.0).abs() < 1e-9);
        assert!((backoff_duration(2).as_secs_f64() - 2.0).abs() < 1e-9);
        assert!((backoff_duration(3).as_secs_f64() - 4.0).abs() < 1e-9);
        assert!((backoff_duration(4).as_secs_f64() - 8.0).abs() < 1e-9);
        // Capped at 8 seconds for high attempt numbers
        assert!((backoff_duration(10).as_secs_f64() - 8.0).abs() < 1e-9);
        assert!((backoff_duration(100).as_secs_f64() - 8.0).abs() < 1e-9);
        assert_eq!(backoff_duration(u32::MAX), Duration::from_secs(8));
    }

    // ── Payload serialization ────────────────────────────────────────────────

    #[test]
    fn llama_cpp_maps_disabled_samplers() {
        let payload = ChatPayload::from_generation_settings(
            "test",
            1,
            String::new(),
            false,
            &GenerationSettings {
                temperature: Setting::Value(0.7),
                top_p: Setting::ServerDefault,
                top_k: Setting::Disabled,
                repetition_penalty: Setting::Disabled,
                min_p: Setting::Disabled,
                repeat_last_n: Setting::Disabled,
            },
            GenerationBackend::LlamaCpp,
        );
        let object = serde_json::to_value(payload).unwrap();

        assert_eq!(object["temperature"], 0.7);
        assert!(object.get("top_p").is_none());
        assert_eq!(object["top_k"], 0);
        assert_eq!(object["repeat_penalty"], 1.0);
        assert_eq!(object["min_p"], 0.0);
        assert_eq!(object["repeat_last_n"], 0);
    }

    #[test]
    fn openai_compatible_omits_unsupported_profile_sampler_fields() {
        let settings = hymt_core::model_profile::ModelProfile::HyMt2_30bA3b.generation_defaults();
        let payload = ChatPayload::from_generation_settings(
            "test",
            1,
            String::new(),
            false,
            &settings,
            GenerationBackend::OpenAiCompatible,
        );
        let object = serde_json::to_value(payload).unwrap();

        assert_eq!(object["temperature"], 0.7);
        assert_eq!(object["top_p"], 1.0);
        for field in [
            "top_k",
            "repeat_penalty",
            "repetition_penalty",
            "min_p",
            "repeat_last_n",
        ] {
            assert!(object.get(field).is_none(), "{field} should be omitted");
        }
    }

    #[test]
    fn llama_cpp_payload_uses_repeat_penalty_wire_key() {
        let payload = ChatPayload::from_generation_settings(
            "test",
            1,
            String::new(),
            false,
            &GenerationSettings {
                temperature: Setting::ServerDefault,
                top_p: Setting::ServerDefault,
                top_k: Setting::ServerDefault,
                repetition_penalty: Setting::Value(1.05),
                min_p: Setting::ServerDefault,
                repeat_last_n: Setting::ServerDefault,
            },
            GenerationBackend::LlamaCpp,
        );

        let object = serde_json::to_value(payload).unwrap();
        assert_eq!(object["repeat_penalty"], 1.05);
        assert!(object.get("repetition_penalty").is_none());
    }

    #[test]
    fn vllm_payload_uses_repetition_penalty_wire_key() {
        let payload = ChatPayload::from_generation_settings(
            "test",
            1,
            String::new(),
            false,
            &GenerationSettings {
                temperature: Setting::ServerDefault,
                top_p: Setting::ServerDefault,
                top_k: Setting::ServerDefault,
                repetition_penalty: Setting::Value(1.05),
                min_p: Setting::ServerDefault,
                repeat_last_n: Setting::ServerDefault,
            },
            GenerationBackend::Vllm,
        );

        let object = serde_json::to_value(payload).unwrap();
        assert_eq!(object["repetition_penalty"], 1.05);
        assert!(object.get("repeat_penalty").is_none());
    }

    #[test]
    fn server_default_generation_settings_are_omitted_from_payload_json() {
        let payload = ChatPayload::from_generation_settings(
            "test",
            1,
            String::new(),
            false,
            &GenerationSettings::server_defaults(),
            GenerationBackend::LlamaCpp,
        );

        let json = serde_json::to_value(payload).unwrap();
        let object = json.as_object().unwrap();
        for field in [
            "temperature",
            "top_p",
            "top_k",
            "repeat_penalty",
            "repetition_penalty",
            "min_p",
            "repeat_last_n",
        ] {
            assert!(!object.contains_key(field), "{field} should be omitted");
        }
    }

    #[test]
    fn payload_omits_model_and_stream_when_none() {
        let payload = ChatPayload::from_generation_settings(
            "test",
            100,
            String::new(),
            false,
            &GenerationSettings::server_defaults(),
            GenerationBackend::LlamaCpp,
        );
        let json = serde_json::to_value(&payload).unwrap();
        let obj = json.as_object().unwrap();
        assert!(!obj.contains_key("model"), "model should be absent");
        assert!(!obj.contains_key("stream"), "stream should be absent");
    }

    #[test]
    fn payload_includes_model_and_stream_when_set() {
        let payload = ChatPayload::from_generation_settings(
            "test",
            4096,
            "hy-mt2".into(),
            true,
            &GenerationSettings::server_defaults(),
            GenerationBackend::LlamaCpp,
        );
        let json = serde_json::to_value(&payload).unwrap();
        let obj = json.as_object().unwrap();
        assert_eq!(obj["model"].as_str().unwrap(), "hy-mt2");
        assert!(obj["stream"].as_bool().unwrap());
    }

    #[test]
    fn payload_message_structure() {
        let payload = ChatPayload::from_generation_settings(
            "translate this",
            4096,
            String::new(),
            false,
            &GenerationSettings::server_defaults(),
            GenerationBackend::LlamaCpp,
        );
        let json = serde_json::to_value(&payload).unwrap();
        let messages = json["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0]["role"].as_str().unwrap(), "user");
        assert_eq!(messages[0]["content"].as_str().unwrap(), "translate this");
    }

    #[test]
    fn translation_chat_contract_has_one_user_message_and_generation_prefix() {
        let prompt = hymt_core::templates::build_prompt(
            "contract source",
            "zh",
            &hymt_core::templates::TemplateType::Default,
            &hymt_core::templates::PromptOpts::default(),
        )
        .unwrap();
        let payload = ChatPayload::from_generation_settings(
            &prompt,
            4096,
            "hy-mt2".into(),
            false,
            &GenerationSettings::server_defaults(),
            GenerationBackend::LlamaCpp,
        );
        let json = serde_json::to_value(&payload).unwrap();

        assert_eq!(
            json["messages"],
            serde_json::json!([{ "role": "user", "content": prompt }]),
            "translation must not add a default system message or mutate the prompt"
        );

        let rendered = hymt_core::model_profile::ModelProfile::HyMt2_7b
            .render_chat_user_prompt(json["messages"][0]["content"].as_str().unwrap())
            .expect("the Hy-MT2 7B chat template is pinned");
        assert_eq!(
            rendered,
            format!("<|startoftext|>{prompt}<|extra_0|>"),
            "the rendered request must retain both special tokens and the assistant generation prefix"
        );
        assert_eq!(rendered.matches("<|").count(), 2);
    }

    #[test]
    fn llama_cpp_props_diagnostics_use_the_server_root_and_report_literal_defaults() {
        assert_eq!(
            TranslationClient::llama_cpp_props_url("http://127.0.0.1:8401/v1/"),
            "http://127.0.0.1:8401/props"
        );

        let message = llama_cpp_props_default_message(
            "http://127.0.0.1:8401/props",
            &serde_json::json!({
                "default_generation_settings": {
                    "temperature": 0.7,
                    "top_p": 0.6,
                    "top_k": 20,
                    "repeat_penalty": 1.05
                }
            }),
        );
        assert!(message.contains("server sampling defaults"));
        assert!(message.contains("\"temperature\":0.7"));
        assert!(message.contains("\"repeat_penalty\":1.05"));
    }

    #[test]
    fn llama_cpp_props_diagnostics_fail_open_when_defaults_are_unavailable() {
        let message = llama_cpp_props_default_message(
            "http://127.0.0.1:8401/props",
            &serde_json::json!({"build": "old-server"}),
        );
        assert!(message.contains("did not expose default_generation_settings"));
        assert!(message.contains("continue omitting sampler fields"));
    }

    #[tokio::test]
    async fn llama_cpp_props_diagnostic_queries_props_without_affecting_requests() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0_u8; 1024];
            let count = socket.read(&mut request).await.unwrap();
            let request = std::str::from_utf8(&request[..count]).unwrap();
            assert!(request.starts_with("GET /props HTTP/1.1"));
            assert!(request
                .lines()
                .any(|line| { line.eq_ignore_ascii_case("authorization: Bearer props-test-key") }));
            assert!(request
                .lines()
                .any(|line| line.eq_ignore_ascii_case("content-type: application/json")));

            let body = r#"{"default_generation_settings":{"temperature":0.7,"top_p":0.6,"top_k":20,"repeat_penalty":1.05}}"#;
            socket
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
        });

        let path = std::env::temp_dir().join(format!(
            "hymt-client-props-{}-{}.toml",
            std::process::id(),
            address.port()
        ));
        std::fs::write(
            &path,
            format!(
                "[endpoint]\nurl = \"http://{address}/v1\"\nbackend = \"llama_cpp\"\napi_key = \"props-test-key\"\n"
            ),
        )
        .unwrap();
        let config = HotConfig::from_path(&path).unwrap();
        let client = TranslationClient::new(config).unwrap();
        let diagnostic = client
            .llama_cpp_props_diagnostic()
            .await
            .expect("llama.cpp diagnostics");

        server.await.unwrap();
        std::fs::remove_file(path).unwrap();
        assert!(diagnostic.contains("\"temperature\":0.7"));
        assert!(diagnostic.contains("\"repeat_penalty\":1.05"));
    }
}
