//! Exact reverse lookups use the configured bilingual pair, never a model identity.
use super::*;
use hymt_cache::history::TranslationSpan;

fn direction(
    ctx: &TranslationCtx<'_>,
    target: &str,
    template: &TemplateType,
) -> Option<(&'static str, &'static str)> {
    if ctx.client.cache_bypass()
        || !ctx.config.reverse_cache_enabled()
        || !matches!(template, TemplateType::Default)
    {
        return None;
    }
    let code = |s: &str| language_spec_or_none(s).map(|spec| spec.canonical_code);
    let primary = code(&ctx.config.primary_lang())?;
    let secondary = code(&ctx.config.secondary_lang())?;
    let target = code(target)?;
    if primary == secondary {
        None
    } else if target == primary {
        Some((secondary, primary))
    } else if target == secondary {
        Some((primary, secondary))
    } else {
        None
    }
}

impl TranslationCtx<'_> {
    /// An exact translation can contain mostly literal code, which defeats character ratios.
    /// Never override an explicit language, a bypass or a regeneration.
    pub fn automatic_target(&self, text: &str, template: &TemplateType, guess: String) -> String {
        let Some((other, target)) = direction(self, &guess, template) else {
            return guess;
        };
        if !self.client.app_cache_refresh()
            && matches!(
                self.history.restore_translation(text, target, other),
                Ok(Some(_))
            )
            && matches!(
                self.history.restore_translation(text, other, target),
                Ok(None)
            )
        {
            return other.to_owned();
        }
        guess
    }
}

pub(crate) fn restore(
    ctx: &TranslationCtx<'_>,
    text: &str,
    target: &str,
    template: &TemplateType,
) -> Option<TranslationOutcome> {
    if ctx.client.app_cache_refresh() {
        return None;
    }
    let (input, target) = direction(ctx, target, template)?;
    match ctx.history.restore_translation(text, input, target) {
        Ok(Some(text)) => Some(TranslationOutcome {
            text,
            completeness_degraded_segments: Vec::new(),
            retained_regions: Vec::new(),
        }),
        Ok(None) => None,
        Err(err) => {
            eprintln!("Warning: reverse cache lookup failed: {err}");
            None
        }
    }
}

fn body_end(text: &str) -> usize {
    text.strip_suffix("\r\n")
        .or_else(|| text.strip_suffix('\n'))
        .unwrap_or(text)
        .len()
}

pub(super) fn remember(
    ctx: &TranslationCtx<'_>,
    source: &str,
    output: &str,
    target: &str,
    template: &TemplateType,
    mut spans: Vec<TranslationSpan>,
) {
    let Some((input, target)) = direction(ctx, target, template) else {
        return;
    };
    // Keep original separators between selected paragraphs, excluding the final line break.
    spans.retain_mut(|span| {
        let src = &mut span.source_bytes;
        let dst = &mut span.output_bytes;
        src.end = src.start + body_end(&source[src.clone()]);
        dst.end = dst.start + body_end(&output[dst.clone()]);
        !source[src.clone()].trim().is_empty()
            && !output[dst.clone()].trim().is_empty()
            && !(dst.start == 0 && dst.end == output.len())
    });
    if let Err(err) = ctx.history.remember_translation(
        source,
        output,
        input,
        target,
        &spans,
        ctx.history.stdout_framing(),
    ) {
        eprintln!("Warning: reverse cache store failed: {err}");
    }
}
