//! Occurrence ownership is captured before reference normalization or segmentation.
use super::*;
use hymt_cache::history::TranslationSpan;
use std::collections::BTreeSet;
use std::ops::Range;

#[derive(Clone, Debug)]
pub(super) struct SourceParagraph {
    pub(super) index: usize,
    pub(super) bytes: Range<usize>,
}

/// An untranslated original paragraph, indexed by its occurrence in the source.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RetainedRegion {
    pub paragraph_index: usize,
    pub source_bytes: Range<usize>,
    pub output_bytes: Range<usize>,
}

pub(super) fn source_paragraphs(document: &DocumentLanguagePlan) -> Vec<SourceParagraph> {
    let mut offset = 0;
    document
        .sections
        .iter()
        .filter_map(|section| {
            let start = offset;
            offset += section.text.len();
            section.paragraph_index.map(|index| SourceParagraph {
                index,
                bytes: start..offset,
            })
        })
        .collect()
}

pub(super) fn owner(plan: &TranslationPlan, segment: usize) -> Option<usize> {
    let section = *plan.segment_section_groups.get(segment)?.first()?;
    plan.document_plan.as_ref()?.sections[section].paragraph_index
}

fn reset_owners(plan: &TranslationPlan, completed: &mut [String], retained: &BTreeSet<usize>) {
    for (index, text) in completed.iter_mut().enumerate() {
        if owner(plan, index).is_some_and(|owner| retained.contains(&owner)) {
            text.clone_from(&plan.segments[index]);
        }
    }
}

fn reconstruct(
    source: &str,
    plan: &TranslationPlan,
    completed: &[String],
    retained: &BTreeSet<usize>,
    mut spans: Option<&mut Vec<TranslationSpan>>,
) -> Result<(String, Vec<RetainedRegion>)> {
    let Some(document) = &plan.document_plan else {
        return Ok((plan.reconstruct(completed), Vec::new()));
    };
    // Atomic JSON can collapse several original paragraphs into one request.
    if document.sections.len() < plan.original_paragraphs.len() {
        spans = None;
    }
    let parts = reconstructed_section_parts(
        document,
        &plan.segment_section_groups,
        &plan.segments,
        completed,
    );
    let mut output = String::new();
    let mut emitted = BTreeSet::new();
    let mut regions = Vec::new();
    let mut previous = None;
    for (section, part) in document.sections.iter().zip(parts) {
        if let (Some(spans), Some(index)) = (spans.as_deref_mut(), section.paragraph_index) {
            let end = output.len() + part.len();
            if previous == Some(index) {
                if let Some(last) = spans.last_mut() {
                    last.output_bytes.end = end;
                }
            } else if let Some(owner) = plan
                .original_paragraphs
                .get(index.saturating_sub(1))
                .filter(|p| p.index == index)
            {
                spans.push(TranslationSpan {
                    source_bytes: owner.bytes.clone(),
                    output_bytes: output.len()..end,
                });
            }
        }
        previous = section.paragraph_index;
        if let Some(index) = section
            .paragraph_index
            .filter(|index| retained.contains(index))
        {
            if emitted.insert(index) {
                let paragraph = plan
                    .original_paragraphs
                    .iter()
                    .find(|paragraph| paragraph.index == index)
                    .context("retained paragraph has no original source owner")?;
                let start = output.len();
                output.push_str(
                    source
                        .get(paragraph.bytes.clone())
                        .context("invalid original paragraph byte range")?,
                );
                regions.push(RetainedRegion {
                    paragraph_index: index,
                    source_bytes: paragraph.bytes.clone(),
                    output_bytes: start..output.len(),
                });
            }
        } else {
            output.push_str(&part);
        }
    }
    Ok((output, regions))
}

/// Restore original source owners only after a transport failure.
#[cfg(test)]
pub(super) fn finalize(
    source: &str,
    plan: &TranslationPlan,
    completed: &mut [String],
    degraded_segments: &mut Vec<usize>,
) -> Result<(String, Vec<RetainedRegion>)> {
    finalize_with_notice(source, plan, completed, degraded_segments, false, None)
}

pub(super) fn finalize_with_notice(
    source: &str,
    plan: &TranslationPlan,
    completed: &mut [String],
    degraded_segments: &mut Vec<usize>,
    append_notice: bool,
    spans: Option<&mut Vec<TranslationSpan>>,
) -> Result<(String, Vec<RetainedRegion>)> {
    let retained: BTreeSet<_> = degraded_segments
        .iter()
        .map(|index| {
            owner(plan, index - 1).context("failed segment has no original paragraph owner")
        })
        .collect::<Result<_>>()?;
    reset_owners(plan, completed, &retained);
    let (mut body, mut regions) = reconstruct(source, plan, completed, &retained, spans)?;
    for index in 0..plan.segment_count() {
        if owner(plan, index).is_some_and(|owner| retained.contains(&owner)) {
            degraded_segments.push(index + 1);
        }
    }
    degraded_segments.sort_unstable();
    degraded_segments.dedup();
    if regions.is_empty() {
        return Ok((body, regions));
    }
    let mut notice = String::from("Translation incomplete. Untranslated original paragraphs were retained unchanged. Body line numbers below exclude this notice.\n\n");
    for region in &regions {
        let first = body[..region.output_bytes.start]
            .bytes()
            .filter(|byte| *byte == b'\n')
            .count()
            + 1;
        let last = first
            + body[region.output_bytes.clone()]
                .trim_end_matches(['\r', '\n'])
                .bytes()
                .filter(|byte| *byte == b'\n')
                .count();
        notice.push_str(&format!(
            "Untranslated original: paragraph {} (source bytes {}..{}; body lines {}..{}).\n\n",
            region.paragraph_index, region.source_bytes.start, region.source_bytes.end, first, last
        ));
    }
    if append_notice {
        if !body.ends_with("\n\n") {
            body.push_str("\n\n");
        }
        body.push_str(&notice);
        return Ok((body, regions));
    }
    // Keep existing YAML frontmatter at byte zero. All other notices precede the
    // complete body, including lists, tables, block quotes, and open fences.
    let insertion = plan
        .document_plan
        .as_ref()
        .and_then(|document| document.sections.first())
        .filter(|section| {
            section.kind == SectionKind::Code
                && section
                    .text
                    .lines()
                    .next()
                    .is_some_and(|line| line.trim() == "---")
        })
        .map_or(0, |section| section.text.len());
    if insertion > 0 && !body[..insertion].ends_with("\n\n") {
        notice.insert(0, '\n');
    }
    for region in &mut regions {
        region.output_bytes.start += notice.len();
        region.output_bytes.end += notice.len();
    }
    body.insert_str(insertion, &notice);
    Ok((body, regions))
}
