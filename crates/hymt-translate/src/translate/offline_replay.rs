//! Retained output is replay authority only, never a runtime for new requests.
use super::*;
use hymt_core::runtime::BackendRuntimeInfo;
use hymt_core::templates::GENERAL_PROMPT_SCHEMA_ID;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const VERSION: u64 = 2;

fn digest(bytes: impl AsRef<[u8]>) -> String {
    format!("{:x}", Sha256::digest(bytes.as_ref()))
}

fn configured_digest(
    text: &str,
    target: &str,
    template: &TemplateType,
    opts: &PromptOpts,
    ctx: &TranslationCtx<'_>,
    streaming: bool,
) -> Result<String> {
    let config = ctx.config;
    let configured = config.detached_snapshot();
    configured.clear_backend_runtime_info();
    let options = template_options_hash(opts, effective_document_translation_policy(opts, config));
    Ok(digest(serde_json::to_vec(&json!({
        "source": digest(text), "target": target,
        "inference": configured.inference_fingerprint(template.as_str(), &options)?.hash(),
        "limits": [configured.total_context(), configured.parallel_slots(),
            configured.per_request_context(), configured.max_source_tokens_per_segment()],
        "version": configured.config_version(),
        "strict_preflight": configured.strict_backend_preflight(),
        "strict_budget": configured.strict_token_budget(),
        "warn_only": opts.warn_only_completeness.unwrap_or_else(|| configured.completeness_warn_only()),
        "tokenizer": ctx.segmenter.tokenizer_identity(),
        "first_chunk_priority": configured.first_chunk_priority(),
        "streaming": streaming, "concurrency": ctx.client.concurrency(),
        "configured_concurrency": configured.concurrency(),
    }))?))
}

// Length framing retains request order and avoids ambiguous concatenations.
pub(super) fn request_plan_digest(
    plan: &TranslationPlan,
    target: &str,
    template: &TemplateType,
    opts: &PromptOpts,
    client: &TranslationClient,
) -> Result<String> {
    let mut hash = Sha256::new();
    let mut bind = |bytes: &[u8]| {
        hash.update((bytes.len() as u64).to_le_bytes());
        hash.update(bytes);
    };
    bind(&serde_json::to_vec(&json!({
        "source_tokens": plan.source_tokens,
        "available_source_tokens": plan.available_source_tokens,
        "budget": format!("{:?}", plan.token_budget),
        "document": plan.document_plan,
        "indexes": plan.segment_section_indexes,
        "groups": plan.segment_section_groups,
        "original_paragraphs": format!("{:?}", plan.original_paragraphs),
        "coherent_paragraphs": plan.coherent_paragraphs,
    }))?);
    for (index, segment) in plan.segments.iter().enumerate() {
        let prompt = render_segment_prompt(
            segment,
            plan.prepared_prompt(index),
            target,
            template,
            opts,
            plan.token_budget.prompt_schema == GENERAL_PROMPT_SCHEMA_ID,
        )?;
        bind(segment.as_bytes());
        bind(prompt.as_bytes());
        // Output buffering never changes the inference request.
        bind(&client.request_bytes(&prompt, true)?);
    }
    Ok(format!("{:x}", hash.finalize()))
}

/// Versioned, content-free provenance of the current translation plan.
pub fn translation_plan_provenance(
    source: &str,
    target: &str,
    template: &TemplateType,
    opts: &PromptOpts,
    ctx: &TranslationCtx<'_>,
    plan: &TranslationPlan,
    streaming: bool,
) -> Result<Value> {
    let config = ctx.config;
    let profile = config.model_profile()?;
    let target = language_spec_for_profile(target, profile)?.canonical_code;
    let options = template_options_hash(opts, effective_document_translation_policy(opts, config));
    let inference = config.inference_fingerprint(template.as_str(), &options)?;
    let configured = configured_digest(source, target, template, opts, ctx, streaming)?;
    let requests = request_plan_digest(plan, target, template, opts, ctx.client)?;
    let budget = &plan.token_budget;
    Ok(json!({
        "schema_version": 1,
        "target": target,
        "profile": {
            "name": config.named_profile(),
            "model_profile": profile.id(),
            "backend": config.generation_backend()?.name(),
            "model": config.model(),
            "endpoint": config.named_profile().map(|_| config.endpoint_url()),
        },
        "inference_sha256": inference.hash(),
        "prompt": {
            "schema": budget.prompt_schema,
            "template": template.as_str(),
            "options_sha256": if options.is_empty() { digest(b"{}") } else { options },
        },
        "source_sha256": digest(source),
        "request_plan_sha256": requests,
        "plan_sha256": digest(serde_json::to_vec(&[configured, requests])?),
        "segments": plan.segment_count(),
        "budget": {
            "counting": budget.counting_source.as_str(),
            "tokenizer": budget.tokenizer_revision,
            "chat_template": budget.chat_template_identity,
            "context_tokens": budget.per_slot_context,
            "input_tokens": budget.segment_input_tokens,
            "completion_tokens": budget.output_reservation_tokens,
            "reasoning_reserve_tokens": config.reasoning_reserve_tokens(),
            "reasoning_effort": config.reasoning_effort(),
        },
        "runtime": config.backend_runtime_info().map(|runtime| json!({
            "advertised_model": runtime.served_model,
            "status": runtime.verification_status,
        })),
    }))
}

pub(super) fn population_proof(
    text: (&str, &str),
    target: &str,
    template: &TemplateType,
    opts: &PromptOpts,
    ctx: &TranslationCtx<'_>,
    plan: &TranslationPlan,
    streaming: bool,
) -> Result<Option<(String, String)>> {
    let (source, output) = text;
    let Some(runtime) = ctx.config.backend_runtime_info().filter(valid_runtime) else {
        return Ok(None);
    };
    let options = template_options_hash(
        opts,
        effective_document_translation_policy(opts, ctx.config),
    );
    let inference = ctx
        .config
        .inference_fingerprint(template.as_str(), &options)?;
    if !inference.is_cache_verified() || output.len() > 16_777_216 {
        return Ok(None);
    }
    let configured = configured_digest(source, target, template, opts, ctx, streaming)?;
    let proof = serde_json::to_string(&json!({
        "version": VERSION, "configured": configured, "runtime": runtime,
        "inference": inference.hash(),
        "requests": request_plan_digest(plan, target, template, opts, ctx.client)?,
        "output": digest(output),
    }))?;
    Ok((proof.len() <= 16_384).then_some((configured, proof)))
}

fn valid_runtime(runtime: &BackendRuntimeInfo) -> bool {
    runtime.is_verified()
        && runtime
            .served_model
            .as_ref()
            .is_some_and(|model| !model.is_empty())
        && match (&runtime.false_eos_token, runtime.false_eos_token_id) {
            (None, None) => true,
            (Some(token), Some(_)) => {
                token.len() == 1 && token.as_bytes()[0].is_ascii_punctuation()
            }
            _ => false,
        }
}

pub(crate) struct Replay {
    pub(crate) plan: TranslationPlan,
    pub(crate) record: TaskRecord,
    observed_at: u64,
    options_hash: String,
}

impl Replay {
    // A proof binds the whole output. Reuse per-paragraph ownership only if the
    // current segment rows still reproduce that exact output.
    fn aligned_spans(
        &self,
        ctx: &TranslationCtx<'_>,
        source: &str,
        output: &str,
    ) -> Option<Vec<hymt_cache::history::TranslationSpan>> {
        if !ctx.config.reverse_cache_enabled() || self.plan.original_paragraphs.is_empty() {
            return None;
        }
        let scope = SegmentCacheScope {
            target_lang: &self.record.target_lang,
            template_type: &self.record.template_type,
            options_hash: &self.options_hash,
            profile_id: &self.record.profile_id,
            inference_fingerprint: &self.record.inference_fingerprint,
        };
        let mut completed = ctx
            .history
            .find_segment_sequence(
                self.plan.segment_cache_hashes().iter().map(String::as_str),
                scope,
            )
            .ok()??;
        let mut spans = Vec::new();
        let (body, _) = retained_original::finalize_with_notice(
            source,
            &self.plan,
            &mut completed,
            &mut Vec::new(),
            false,
            Some(&mut spans),
        )
        .ok()?;
        (body == output).then_some(spans)
    }

    pub(super) fn finish(
        mut self,
        ctx: &TranslationCtx<'_>,
        source: &str,
        template: &TemplateType,
    ) -> Result<TranslationOutcome> {
        let output = self
            .record
            .output_text
            .take()
            .ok_or_else(|| anyhow!("missing replay output"))?;
        eprintln!(
            "Application cache replay: historical runtime observed_at={} (replay only)",
            self.observed_at
        );
        let spans = self.aligned_spans(ctx, source, &output).unwrap_or_default();
        self.record.id = None;
        self.record.started_at = Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true);
        self.record.finished_at = self.record.started_at.clone();
        self.record.duration_seconds = 0.0;
        self.record.tokens_per_second = 0.0;
        self.record.cache_hits = Some(self.plan.segment_count() as i64);
        self.record.cold_source_tokens = None;
        self.record.estimated_seconds = None;
        self.record.inference_fingerprint =
            format!("historical-replay:{}", self.record.inference_fingerprint);
        self.record.output_text = Some(output.clone());
        if self.plan.segment_count() > 0 {
            memory::remember(
                ctx,
                source,
                &output,
                &self.record.target_lang,
                template,
                spans,
            );
        }
        if let Err(error) = ctx.history.insert_task(&self.record) {
            eprintln!("Warning: failed to record cache replay: {error}");
        }
        Ok(TranslationOutcome {
            text: output,
            completeness_degraded_segments: Vec::new(),
            retained_regions: Vec::new(),
        })
    }
}

/// Replay validation uses a disposable snapshot. No retained runtime reaches the
/// caller, its client runtime cache, live planning, population, or timing scopes.
pub(crate) fn find_replay(
    source: &str,
    target: &str,
    template: &TemplateType,
    opts: &PromptOpts,
    ctx: &TranslationCtx<'_>,
    streaming: bool,
) -> Result<Option<Replay>> {
    let config = ctx.config;
    let configured = configured_digest(source, target, template, opts, ctx, streaming)?;
    for (record, bytes) in ctx
        .history
        .find_replay_candidates(&segment_cache_hash(source), &configured)?
    {
        let validate = || -> Result<Option<Replay>> {
            let proof: Value = serde_json::from_str(&bytes)?;
            if proof["version"].as_u64() != Some(VERSION) || proof["configured"] != configured {
                return Ok(None);
            }
            let runtime: BackendRuntimeInfo = serde_json::from_value(proof["runtime"].clone())?;
            if !valid_runtime(&runtime) || runtime.backend != config.generation_backend()? {
                return Ok(None);
            }
            let isolated = config.detached_snapshot();
            isolated.set_backend_runtime_info(runtime.clone());
            let options =
                template_options_hash(opts, effective_document_translation_policy(opts, &isolated));
            let fingerprint = isolated.inference_fingerprint(template.as_str(), &options)?;
            if !fingerprint.is_cache_verified()
                || proof["inference"] != fingerprint.hash()
                || record.inference_fingerprint != fingerprint.hash()
            {
                return Ok(None);
            }
            let plan = plan_translation(source, target, &isolated, ctx.segmenter, template, opts)?;
            let client =
                TranslationClient::with_concurrency(isolated.clone(), ctx.client.concurrency())?;
            let Some(output) = record.output_text.as_deref() else {
                return Ok(None);
            };
            if proof["output"] != digest(output)
                || proof["requests"] != request_plan_digest(&plan, target, template, opts, &client)?
            {
                return Ok(None);
            }
            Ok(Some(Replay {
                plan,
                record: record.clone(),
                observed_at: runtime.observed_at_unix_secs,
                options_hash: options,
            }))
        };
        if let Ok(Some(replay)) = validate() {
            return Ok(Some(replay));
        }
    }
    Ok(None)
}
