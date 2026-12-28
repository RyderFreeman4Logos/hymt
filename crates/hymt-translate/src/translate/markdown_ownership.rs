use super::{
    markdown_link_context, DocumentLanguagePlan, FinalRequestBudgetOptions, SectionKind, Segmenter,
};
use anyhow::Result;
use pulldown_cmark::{Event, LinkType, Parser, Tag, TagEnd};
use std::collections::{BTreeSet, HashMap};
use std::ops::Range;

// Keep parser-resolved identity separate from the translated display label.
// Parser IDs retain source escapes (only whitespace is normalized); do not
// escape them again or normalize them independently of the definition lookup.
// The existing explicit-reference ownership/reconstruction path handles both.
fn make_short_references_explicit(
    plan: &mut DocumentLanguagePlan,
    copy_only_ranges: &[Range<usize>],
) {
    let source: String = plan
        .sections
        .iter()
        .map(|section| section.text.as_str())
        .collect();
    let mut edits = Vec::new();
    for (event, node) in Parser::new(&source).into_offset_iter() {
        if let Event::Start(Tag::Link { link_type, id, .. } | Tag::Image { link_type, id, .. }) =
            event
        {
            if matches!(link_type, LinkType::Shortcut | LinkType::Collapsed) {
                // pulldown's collapsed node ends before its trailing empty ID.
                let end = node.end
                    + if link_type == LinkType::Collapsed && source[node.end..].starts_with("[]") {
                        2
                    } else {
                        0
                    };
                edits.push((node.clone(), node.end..end, format!("[{id}]")));
            }
        }
    }
    edits.sort_by_key(|(_, range, _)| range.start);
    let mut index = 0;
    let mut offset = 0;
    for section in &mut plan.sections {
        let end = offset + section.text.len();
        let first = index;
        while index < edits.len() && edits[index].1.start <= end {
            index += 1;
        }
        if section.should_translate && section.kind == SectionKind::Paragraph {
            let mut normalized = String::with_capacity(section.text.len());
            let mut cursor = 0;
            for (node, range, id) in &edits[first..index] {
                let copy_only = copy_only_ranges
                    .iter()
                    .any(|copy| node.start < copy.end && copy.start < range.end);
                if node.start >= offset && range.end <= end && !copy_only {
                    normalized.push_str(&section.text[cursor..range.start - offset]);
                    normalized.push_str(id);
                    cursor = range.end - offset;
                }
            }
            if cursor > 0 {
                normalized.push_str(&section.text[cursor..]);
                section.text = normalized;
            }
        }
        offset = end;
    }
}

// Only structural unions may be coalesced; owner and opaque containment must
// continue to refer to a single original interval.
fn merge_ranges(mut ranges: Vec<Range<usize>>) -> Vec<Range<usize>> {
    ranges.sort_by_key(|range| range.start);
    let mut merged: Vec<Range<usize>> = Vec::with_capacity(ranges.len());
    for range in ranges {
        if let Some(previous) = merged.last_mut() {
            if range.start <= previous.end {
                previous.end = previous.end.max(range.end);
                continue;
            }
        }
        merged.push(range);
    }
    merged
}

fn clipped_ranges(
    ranges: &[Range<usize>],
    cursor: &mut usize,
    section: Range<usize>,
) -> Vec<Range<usize>> {
    while *cursor < ranges.len() && ranges[*cursor].end <= section.start {
        #[cfg(test)]
        super::tests::ownership_interval_tests::visit(2);
        *cursor += 1;
    }
    ranges[*cursor..]
        .iter()
        .take_while(|range| {
            #[cfg(test)]
            super::tests::ownership_interval_tests::visit(2);
            range.start < section.end
        })
        .filter_map(|range| {
            let left = range.start.max(section.start);
            let right = range.end.min(section.end);
            (left < right).then(|| left - section.start..right - section.start)
        })
        .collect()
}

/// Ordinary inline Markdown can travel as a complete source paragraph.
/// Containers, references and opaque block syntax keep their source-owned
/// reconstruction path.
pub(super) fn is_coherent_inline_paragraph(source: &str) -> bool {
    if source.contains(['|', '$', '\\', '{', '}']) {
        return false;
    }
    let citations = literal_numeric_citation_ranges(source);
    let has_citation = !citations.is_empty();
    if citations.iter().any(|range| {
        source[..range.start].ends_with('!')
            || source[range.end..].starts_with('[')
            || source[range.end..].trim_start().starts_with('(')
    }) {
        return false;
    }
    let mut link_probe = source.as_bytes().to_vec();
    for range in citations {
        link_probe[range].fill(b' ');
    }
    if std::str::from_utf8(&link_probe).map_or(true, super::has_unparsed_link_syntax) {
        return false;
    }
    let mut paragraphs = 0;
    let mut inline = has_citation;
    for event in Parser::new(source) {
        match event {
            Event::Start(Tag::Paragraph) => paragraphs += 1,
            Event::Start(Tag::Emphasis | Tag::Strong | Tag::Strikethrough)
            | Event::Code(_)
            | Event::Start(
                Tag::Link {
                    link_type: LinkType::Inline,
                    ..
                }
                | Tag::Image {
                    link_type: LinkType::Inline,
                    ..
                },
            ) => inline = true,
            Event::Text(_)
            | Event::SoftBreak
            | Event::HardBreak
            | Event::End(
                TagEnd::Paragraph
                | TagEnd::Emphasis
                | TagEnd::Strong
                | TagEnd::Strikethrough
                | TagEnd::Link
                | TagEnd::Image,
            ) => {}
            _ => return false,
        }
    }
    paragraphs == 1 && inline
}

/// A numeric citation is a literal text atom only when the Markdown parser has
/// not already assigned it a link or another structural role.
fn literal_numeric_citation_ranges(text: &str) -> Vec<Range<usize>> {
    let mut literal_text: Vec<Range<usize>> = Vec::new();
    for (event, range) in Parser::new(text).into_offset_iter() {
        let Event::Text(content) = event else {
            continue;
        };
        if text.get(range.clone()) != Some(content.as_ref()) {
            continue;
        }
        if let Some(previous) = literal_text.last_mut() {
            if previous.end == range.start {
                previous.end = range.end;
                continue;
            }
        }
        literal_text.push(range);
    }
    let mut citations = Vec::new();
    for range in literal_text {
        let bytes = &text.as_bytes()[range.clone()];
        let mut cursor = 0;
        while cursor < bytes.len() {
            if bytes[cursor] != b'[' {
                cursor += 1;
                continue;
            }
            let start = cursor;
            cursor += 1;
            let digits = cursor;
            while cursor < bytes.len() && bytes[cursor].is_ascii_digit() {
                cursor += 1;
            }
            if cursor > digits && bytes.get(cursor) == Some(&b']') {
                cursor += 1;
                citations.push(range.start + start..range.start + cursor);
            }
        }
    }
    citations
}

/// Let the normal packer handle long prose when only italics are protected.
/// Keep each italic sentence intact even if unrelated prose needs finer splits.
fn pack_italic_sentences(
    text: &str,
    ranges: &mut Vec<Range<usize>>,
    max_tokens: usize,
    budget: &FinalRequestBudgetOptions<'_>,
) -> Result<()> {
    // Adjacent italic words can share one protected range such as "* *".
    let mut markers = Vec::with_capacity(ranges.len());
    for range in ranges.iter() {
        for (offset, c) in text[range.clone()].char_indices() {
            match c {
                '*' | '_' => markers.push(range.start + offset),
                c if c.is_whitespace() => {}
                _ => return Ok(()),
            }
        }
    }
    if markers.is_empty()
        || !is_coherent_inline_paragraph(text)
        || budget.segmenter.count_tokens(text) <= max_tokens
    {
        return Ok(());
    }

    // Literal underscores, stray stars and clipped wrappers stay source-owned.
    let parsed = Parser::new(text)
        .into_offset_iter()
        .filter(|(event, _)| matches!(event, Event::Start(Tag::Emphasis)))
        .flat_map(|(_, span)| [span.start, span.end - 1]);
    if !markers.iter().copied().eq(parsed) {
        return Ok(());
    }
    // Only release delimiters for whole sentences. A single long sentence
    // must not force the entire paragraph into the isolated-word fallback.
    let mut whole = Vec::new();
    let mut pack = vec![false; markers.len()];
    let (mut start, mut end, mut first) = (0, 0, 0);
    for sentence in hymt_segment::split_sentences(text) {
        end += sentence.len();
        let last = markers.partition_point(|&marker| marker < end);
        if !last.is_multiple_of(2) {
            continue; // One emphasis span can cover several sentences.
        }
        if first < last && budget.segmenter.count_tokens(&text[start..end]) <= max_tokens {
            pack[first..last].fill(true);
            whole.push(end - text[start..end].trim_start().len()..text[..end].trim_end().len());
        }
        start = end;
        first = last;
    }
    if whole.is_empty() {
        return Ok(());
    }

    let mut remaining = Vec::new();
    for range in ranges.iter() {
        let left = markers.partition_point(|&marker| marker < range.start);
        let right = markers.partition_point(|&marker| marker < range.end);
        if left == right || pack[left..right].contains(&false) {
            remaining.push(range.clone());
            continue;
        }
        // A Markdown line break and a neighboring marker can share a range.
        // Release only the marker and its ordinary horizontal padding.
        let mut from = range.start;
        for to in markers[left..right].iter().copied().chain([range.end]) {
            if text[from..to].contains(['\n', '\r']) {
                remaining.push(from..to);
            }
            from = to + 1;
        }
    }

    // Check the actual gaps the downstream segmenter will receive, including
    // final prompt overhead. On a clipped span or unsafe cut keep the old plan.
    let mut pending = whole.iter().peekable();
    let mut cursor = 0;
    for fixed in remaining
        .iter()
        .cloned()
        .chain(std::iter::once(text.len()..text.len()))
    {
        if pending
            .peek()
            .is_some_and(|sentence| sentence.start < fixed.start)
        {
            let Ok(parts) = budget
                .segmenter
                .segment(&text[cursor..fixed.start], max_tokens)
            else {
                return Ok(());
            };
            for part in parts {
                let end = cursor + part.len();
                if pending.peek().is_some_and(|s| s.start < end) && !budget.fits_request(&part)? {
                    return Ok(());
                }
                while let Some(sentence) = pending.next_if(|s| s.start < end) {
                    if sentence.start < cursor || sentence.end > end {
                        return Ok(());
                    }
                }
                cursor = end;
            }
        }
        cursor = fixed.end;
    }
    if pending.peek().is_none() {
        *ranges = remaining;
    }
    Ok(())
}

/// Split source-owned Markdown syntax from translatable prose. A whole-paragraph
/// request may also keep its syntax source-owned if the prose remains one request.
pub(super) fn split_oversized_protected_blocks(
    doc_plan: &mut DocumentLanguagePlan,
    segmenter: &Segmenter,
    max_tokens: usize,
    coherent_sections: &mut BTreeSet<usize>,
    wrapped_body_budget: Option<&FinalRequestBudgetOptions<'_>>,
) -> Result<HashMap<usize, String>> {
    let original: String = doc_plan
        .sections
        .iter()
        .map(|section| section.text.as_str())
        .collect();
    let copy_only_ranges: Vec<_> = protected_markdown_block_ranges(&original)
        .into_iter()
        .filter(|range| segmenter.count_tokens(&original[range.clone()]) > max_tokens)
        .collect();
    make_short_references_explicit(doc_plan, &copy_only_ranges);
    // Reference definitions and Setext markers can live in another section.
    // Parse once in complete-document context, then intersect source byte ranges.
    let source: String = doc_plan
        .sections
        .iter()
        .map(|section| section.text.as_str())
        .collect();
    let context_budget = wrapped_body_budget.filter(|budget| budget.contextual_link_labels());
    let structure = markdown_structure(&source, context_budget.is_some());
    let structural_ranges = merge_ranges(structure.protected_ranges);
    let mut isolated_gaps = Vec::new();
    let mut structural_cursor = 0;
    let mut offset = 0;
    let mut split_sections = Vec::with_capacity(doc_plan.sections.len());
    for section in std::mem::take(&mut doc_plan.sections) {
        let start = offset;
        offset += section.text.len();
        let mut structural_ranges =
            clipped_ranges(&structural_ranges, &mut structural_cursor, start..offset);
        if section.kind != SectionKind::Paragraph || !section.should_translate {
            split_sections.push(section);
            continue;
        }
        if let Some(owner) = section
            .paragraph_index
            .filter(|owner| coherent_sections.contains(owner))
        {
            let body_and_budget = wrapped_body_budget.and_then(|budget| {
                let body = wrapped_literal_body(&section.text, &structural_ranges)?;
                (segmenter.count_tokens(body) <= max_tokens).then_some((body, budget))
            });
            let fits = match body_and_budget {
                Some((body, budget)) => budget.fits_request(body)?,
                None => false,
            };
            if !fits {
                split_sections.push(section);
                continue;
            }
            coherent_sections.remove(&owner);
        }

        if let Some(budget) = wrapped_body_budget {
            pack_italic_sentences(&section.text, &mut structural_ranges, max_tokens, budget)?;
        }

        let oversized_ranges: Vec<_> = protected_markdown_block_ranges(&section.text)
            .into_iter()
            .filter(|range| {
                let tokens = segmenter.count_tokens(&section.text[range.clone()]);
                if tokens <= max_tokens {
                    return false;
                }
                eprintln!(
                    "Warning: preserved protected block untranslated ({tokens} tokens exceeds segment limit {max_tokens})"
                );
                true
            })
            .collect();
        if oversized_ranges.is_empty() && structural_ranges.is_empty() {
            split_sections.push(section);
            continue;
        }

        let mut pieces: Vec<Range<usize>> = oversized_ranges;
        pieces.extend(structural_ranges);
        let merged = merge_ranges(pieces);
        let mut cursor = 0;
        for range in merged {
            if range.start < cursor {
                continue;
            }
            if cursor < range.start {
                let gap = start + cursor..start + range.start;
                if structure
                    .literal_label_ranges
                    .binary_search_by_key(&(gap.start, gap.end), |label| (label.start, label.end))
                    .is_ok()
                {
                    isolated_gaps.push((gap, split_sections.len()));
                }
                let mut before = section.clone();
                before.text = section.text[cursor..range.start].to_owned();
                split_sections.push(before);
            }
            let mut protected = section.clone();
            protected.text = section.text[range.clone()].to_owned();
            protected.should_translate = false;
            split_sections.push(protected);
            cursor = range.end;
        }
        if cursor < section.text.len() {
            let mut after = section;
            after.text = after.text[cursor..].to_owned();
            split_sections.push(after);
        }
    }
    doc_plan.sections = split_sections;
    let Some(budget) = context_budget.filter(|budget| !budget.config.is_general_translation())
    else {
        return Ok(HashMap::new());
    };
    markdown_link_context::link_prompts(
        &source,
        &structure.source_urls,
        &isolated_gaps,
        |paragraph| {
            #[cfg(test)]
            super::tests::ownership_interval_tests::visit(4);
            let oversized = segmenter.count_tokens(paragraph) > max_tokens
                || !budget.fits_request(paragraph)?;
            Ok(oversized && is_coherent_inline_paragraph(paragraph))
        },
    )
}

/// Find the sole literal text leaf when the full document protects exactly its flanks.
fn wrapped_literal_body<'a>(source: &'a str, protected: &[Range<usize>]) -> Option<&'a str> {
    let [left, right] = protected else {
        return None;
    };
    if left.start != 0 || right.end != source.len() {
        return None;
    }
    let mut events = Parser::new(source).into_offset_iter().peekable();
    if !matches!(events.next(), Some((Event::Start(Tag::Paragraph), _))) {
        return None;
    }
    let mut wrappers = 0;
    while matches!(
        events.peek(),
        Some((
            Event::Start(
                Tag::Emphasis
                    | Tag::Strong
                    | Tag::Link {
                        link_type: LinkType::Inline,
                        ..
                    }
            ),
            _
        ))
    ) {
        events.next();
        wrappers += 1;
    }
    let (Event::Text(parsed), range) = events.next()? else {
        return None;
    };
    let literal = source.get(range.clone())?;
    if wrappers == 0
        || literal != parsed.as_ref()
        || left.end != range.start + literal.len() - literal.trim_start().len()
        || right.start != range.start + literal.trim_end().len()
    {
        return None;
    }
    for _ in 0..wrappers {
        if !matches!(
            events.next(),
            Some((
                Event::End(TagEnd::Emphasis | TagEnd::Strong | TagEnd::Link),
                _
            ))
        ) {
            return None;
        }
    }
    if matches!(events.next(), Some((Event::End(TagEnd::Paragraph), _))) && events.next().is_none()
    {
        source.get(left.end..right.start)
    } else {
        None
    }
}

pub(super) fn protected_markdown_block_ranges(text: &str) -> Vec<std::ops::Range<usize>> {
    let mut offset = 0;
    let lines: Vec<_> = text
        .split_inclusive('\n')
        .map(|line| {
            let start = offset;
            offset += line.len();
            (start, offset, line.trim_end_matches(['\r', '\n']))
        })
        .collect();
    // Reverse skyline: a nearer, wider closer dominates every later narrower
    // closer. Descending widths permit a binary lookup without suffix rescans.
    let mut closers: Vec<(usize, usize)> = Vec::new();
    let mut next_closer = vec![None; lines.len()];
    for index in (0..lines.len()).rev() {
        #[cfg(test)]
        super::tests::ownership_interval_tests::visit(3);
        let line = lines[index].2.trim_start();
        if let Some(width) = opening_fence_width(line) {
            let count = closers.partition_point(|(candidate, _)| {
                #[cfg(test)]
                super::tests::ownership_interval_tests::visit(3);
                *candidate >= width
            });
            if count > 0 {
                next_closer[index] = Some(closers[count - 1].1);
            }
            if is_closing_fence(line, width) {
                while closers
                    .last()
                    .is_some_and(|(candidate, _)| *candidate <= width)
                {
                    closers.pop();
                }
                closers.push((width, index));
            }
        }
    }
    let mut ranges = Vec::new();
    let mut line_index = 0;
    while line_index < lines.len() {
        #[cfg(test)]
        super::tests::ownership_interval_tests::visit(3);
        if let Some(closing_index) = next_closer[line_index] {
            ranges.push(lines[line_index].0..lines[closing_index].1);
            line_index = closing_index + 1;
            continue;
        }

        if line_index + 2 < lines.len()
            && is_markdown_table_line(lines[line_index].2)
            && is_markdown_table_separator(lines[line_index + 1].2)
            && is_markdown_table_line(lines[line_index + 2].2)
        {
            let mut end_index = line_index + 3;
            while end_index < lines.len() && is_markdown_table_line(lines[end_index].2) {
                end_index += 1;
            }
            ranges.push(lines[line_index].0..lines[end_index - 1].1);
            line_index = end_index;
            continue;
        }

        line_index += 1;
    }
    ranges
}

struct MarkdownStructure {
    protected_ranges: Vec<Range<usize>>,
    source_urls: Vec<Range<usize>>,
    literal_label_ranges: Vec<Range<usize>>,
}

/// Translate literal inline text leaves; keep their complete syntax source-owned.
/// Parser byte ranges preserve nested delimiters without inventing Markdown grammar.
fn markdown_structure(text: &str, contextual_links: bool) -> MarkdownStructure {
    let parser = Parser::new(text);
    let mut owned: Vec<_> = parser
        .reference_definitions()
        .iter()
        .map(|(_, definition)| definition.span.clone())
        .collect();
    // The definition map retains only the first binding. Parser-invisible gaps
    // also include later duplicate definitions; translating them creates visible
    // prose from hidden syntax. Preserve these bytes using the same offset parser.
    let events: Vec<_> = parser.into_offset_iter().collect();
    let literal_label_ranges = if contextual_links {
        markdown_link_context::literal_label_ranges(text, &events)
    } else {
        Vec::new()
    };
    let covered = merge_ranges(
        events
            .iter()
            .filter(|(event, _)| !matches!(event, Event::Start(_) | Event::End(_)))
            .map(|(_, range)| range.clone())
            .collect(),
    );
    let mut cursor = 0;
    for range in covered {
        if cursor < range.start && !text[cursor..range.start].trim().is_empty() {
            owned.push(cursor..range.start);
        }
        cursor = cursor.max(range.end);
    }
    if cursor < text.len() && !text[cursor..].trim().is_empty() {
        owned.push(cursor..text.len());
    }
    let bytes = text.as_bytes();
    let mut index = 0;
    while index + 1 < bytes.len() {
        if bytes[index] == b'\\' && bytes[index + 1].is_ascii_punctuation() {
            owned.push(index..index + 2);
            index += 2;
        } else {
            index += 1;
        }
    }
    let punctuation = |character: char| {
        character.is_ascii_punctuation()
            || (!character.is_ascii()
                && !character.is_whitespace()
                // Intraword underscores open only after parser-classified punctuation.
                && Parser::new(&format!("a{character}_b_")).any(|event| {
                    matches!(event, Event::Start(Tag::Emphasis))
                }))
    };
    // Index maximal punctuation runs once: nested owners can share long flanks.
    let mut punctuation_runs = Vec::<Range<usize>>::new();
    for (offset, character) in text.char_indices() {
        if punctuation(character) {
            if let Some(run) = punctuation_runs.last_mut() {
                if run.end == offset {
                    run.end += character.len_utf8();
                    continue;
                }
            }
            punctuation_runs.push(offset..offset + character.len_utf8());
        }
    }
    let punctuation_run = |offset| {
        let index = punctuation_runs.partition_point(|run| run.end < offset);
        punctuation_runs
            .get(index)
            .filter(|run| run.start <= offset)
    };
    // URLs are identity, including visible URL labels; only adjacent prose translates.
    let source_urls = hymt_core::completeness::preserved_url_ranges(text);
    for range in &source_urls {
        // Keep punctuation separating the URL from translated adjacent text.
        let left = punctuation_run(range.start).map_or(range.start, |run| run.start);
        let right = punctuation_run(range.end).map_or(range.end, |run| run.end);
        owned.push(left..right);
    }
    let mut opaque = owned.clone();
    let mut editable = Vec::new();
    let mut literal_delimiters = Vec::new();
    let mut paragraph = None;
    let mut table_paragraphs = Vec::new();
    for (event, range) in events {
        match event {
            Event::Start(Tag::Paragraph) => paragraph = Some(range),
            Event::End(TagEnd::Paragraph) => paragraph = None,
            Event::Start(Tag::Emphasis | Tag::Strong | Tag::Strikethrough) => {
                let left = punctuation_run(range.start).map_or(range.start, |run| run.start);
                let preceding = source_urls.partition_point(|url| url.end <= range.start);
                // URL-adjacent formatting needs its source boundary even when
                // ordinary Markdown could remain valid after that boundary vanished.
                // Other prose punctuation stays editable under the renderer contract.
                if preceding > 0 && source_urls[preceding - 1].end >= left {
                    let right = punctuation_run(range.end).map_or(range.end, |run| run.end);
                    for flank in [left..range.start, range.end..right] {
                        if !flank.is_empty() {
                            opaque.push(flank.clone());
                            owned.push(flank);
                        }
                    }
                }
                owned.push(range);
            }
            Event::Start(Tag::Heading { .. } | Tag::BlockQuote(_)) => owned.push(range),
            Event::Start(Tag::CodeBlock(_))
            | Event::Code(_)
            | Event::Html(_)
            | Event::InlineHtml(_) => {
                opaque.push(range.clone());
                owned.push(range);
            }
            Event::Start(Tag::Link { link_type, .. } | Tag::Image { link_type, .. }) => {
                if matches!(
                    link_type,
                    pulldown_cmark::LinkType::Autolink
                        | pulldown_cmark::LinkType::Email
                        | pulldown_cmark::LinkType::Shortcut
                        | pulldown_cmark::LinkType::Collapsed
                ) {
                    opaque.push(range.clone());
                }
                owned.push(range);
            }
            Event::Text(content) if text[range.clone()] == *content => {
                // Flanking whitespace belongs to syntax, not trimmed model text.
                let literal = &text[range.clone()];
                if literal.contains('|') {
                    if let Some(paragraph) = paragraph.take() {
                        table_paragraphs.push(paragraph);
                    }
                }
                literal_delimiters.extend(literal.char_indices().filter_map(
                    |(offset, character)| {
                        matches!(character, '*' | '_').then_some(range.start + offset)
                    },
                ));
                let start = range.start + literal.len() - literal.trim_start().len();
                let end = range.start + literal.trim_end().len();
                if start < end {
                    editable.push(start..end);
                }
            }
            _ => {}
        }
    }
    // Keep table-like prose malformed when present: models must not join headers
    // or invent separators. Preserve every row boundary, including ragged rows.
    for paragraph in table_paragraphs {
        let mut offset = paragraph.start;
        for line in text[paragraph].split_inclusive('\n') {
            let separator = line.contains('-')
                && line
                    .chars()
                    .all(|c| matches!(c, '|' | '-' | ':' | ' ' | '\t' | '\r' | '\n'));
            if separator {
                owned.push(offset..offset + line.len());
                opaque.push(offset..offset + line.len());
            } else {
                for (index, character) in line.char_indices() {
                    if matches!(character, '|' | '\r' | '\n') {
                        owned.push(offset + index..offset + index + 1);
                        opaque.push(offset + index..offset + index + 1);
                    }
                }
            }
            offset += line.len();
        }
    }
    // Literal delimiters and their punctuation flanks must not become new emphasis.
    let mut protected_end = 0;
    for offset in literal_delimiters {
        if offset < protected_end {
            continue;
        }
        let start = text[..offset].trim_end_matches(punctuation).len();
        let end = text.len() - text[offset..].trim_start_matches(punctuation).len();
        owned.push(start..end);
        opaque.push(start..end);
        protected_end = end;
    }
    // Immutable identities must never be divided into independently translated leaves.
    // Account actual haystack bytes handed to recognition, not result counts.
    #[cfg(test)]
    super::tests::record_placeholder_scan(text.len());
    for range in hymt_core::completeness::preserved_placeholder_ranges(text) {
        owned.push(range.clone());
        opaque.push(range);
    }
    exclude_opaque(&mut editable, opaque);
    MarkdownStructure {
        protected_ranges: owned_gaps(text, owned, &editable),
        source_urls,
        literal_label_ranges,
    }
}

fn exclude_opaque(editable: &mut Vec<Range<usize>>, mut opaque: Vec<Range<usize>>) {
    editable.sort_by_key(|range| range.start);
    opaque.sort_by_key(|range| range.start);
    let mut opaque_cursor = 0;
    let mut opaque_end = 0;
    editable.retain(|range| {
        while opaque_cursor < opaque.len() && opaque[opaque_cursor].start <= range.start {
            #[cfg(test)]
            super::tests::ownership_interval_tests::visit(1);
            opaque_end = opaque_end.max(opaque[opaque_cursor].end);
            opaque_cursor += 1;
        }
        range.end > opaque_end
    });
}

fn owned_gaps(
    text: &str,
    mut owned: Vec<Range<usize>>,
    editable: &[Range<usize>],
) -> Vec<Range<usize>> {
    for node in &mut owned {
        // Source section splitting keeps reference definitions and delimiter boundaries intact.
        node.start = text[..node.start].trim_end().len();
        node.end = text.len() - text[node.end..].trim_start().len();
    }
    owned.sort_by_key(|node| node.start);
    let mut protected = Vec::new();
    let mut first = 0;
    for node in owned {
        while first < editable.len() && editable[first].start < node.start {
            #[cfg(test)]
            super::tests::ownership_interval_tests::visit(0);
            first += 1;
        }
        let mut cursor = node.start;
        for content in editable[first..].iter().take_while(|content| {
            #[cfg(test)]
            super::tests::ownership_interval_tests::visit(0);
            content.start < node.end
        }) {
            if content.start < node.start || content.end > node.end {
                continue;
            }
            if cursor < content.start {
                protected.push(cursor..content.start);
            }
            cursor = content.end;
        }
        if cursor < node.end {
            protected.push(cursor..node.end);
        }
    }
    protected
}

#[cfg(test)]
mod tests;

fn opening_fence_width(line: &str) -> Option<usize> {
    let width = line
        .chars()
        .take_while(|character| *character == '`')
        .count();
    (width >= 3).then_some(width)
}

fn is_closing_fence(line: &str, opening_width: usize) -> bool {
    let line = line.trim_start();
    let width = line
        .chars()
        .take_while(|character| *character == '`')
        .count();
    width >= opening_width && line[width..].trim().is_empty()
}

fn is_markdown_table_line(line: &str) -> bool {
    let line = line.trim_start();
    line.starts_with('|') && line[1..].contains('|')
}

fn is_markdown_table_separator(line: &str) -> bool {
    let line = line.trim();
    if line.len() < 2 || !line.starts_with('|') || !line.ends_with('|') {
        return false;
    }
    let cells: Vec<_> = line[1..line.len() - 1].split('|').collect();
    cells.len() >= 2
        && cells.iter().all(|cell| {
            let marker = cell.trim().trim_matches(':');
            marker.len() >= 3 && marker.bytes().all(|byte| byte == b'-')
        })
}

#[cfg(test)]
mod document_proof_tests {
    use super::markdown_structure;

    #[test]
    fn duplicate_hidden_reference_definition_is_source_owned() {
        let hidden = "[ID]: ../second \"Hidden duplicate\"\n";
        let source = format!("[label][id]\n\n[id]: ../first \"Title\"\n{hidden}");
        let start = source.find(hidden).unwrap();
        let end = start + hidden.len();
        assert!(markdown_structure(&source, false)
            .protected_ranges
            .iter()
            .any(|range| range.start <= start && end <= range.end));
    }
}
