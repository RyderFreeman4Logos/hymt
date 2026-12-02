use std::collections::HashMap;
use std::ops::Range;

use pulldown_cmark::{Event, LinkType, Tag, TagEnd};

const MASK: &str = "〔待翻译片段〕";
const BACKGROUND_HEADER: &str = "〖背景信息〗";
const SOURCE_HEADER: &str = "〖待翻译文本〗";
const MAX_CONTEXT_SIDE_BYTES: usize = 192;
const OPAQUE_URL: char = '\0';

/// Index contextual prompts by the original byte range of a literal inline-link label.
pub(super) fn link_prompts(
    source: &str,
    events: &[(Event<'_>, Range<usize>)],
    source_urls: &[Range<usize>],
) -> HashMap<Range<usize>, String> {
    let mut prompts = HashMap::new();
    let mut prose = String::new();
    let mut labels = Vec::new();
    let mut in_paragraph = false;
    let mut opened_link = None;
    for (index, (event, range)) in events.iter().enumerate() {
        match event {
            Event::Start(Tag::Paragraph) => in_paragraph = true,
            Event::End(TagEnd::Paragraph) => {
                if !labels.is_empty() {
                    add_sentence_prompts(source, &prose, &mut labels, &mut prompts);
                }
                prose.clear();
                in_paragraph = false;
            }
            Event::Text(_)
                if in_paragraph
                    && matches!(opened_link, Some(LinkType::Autolink | LinkType::Email)) =>
            {
                prose.push(' ');
            }
            Event::Text(text) if in_paragraph => {
                let first_url = source_urls.partition_point(|url| url.end <= range.start);
                let mut urls = source_urls[first_url..]
                    .iter()
                    .take_while(|url| url.start < range.end)
                    .peekable();
                let literal = source.get(range.clone()) == Some(text.as_ref());
                if urls.peek().is_some() {
                    if literal {
                        let mut start = range.start;
                        for url in urls {
                            prose.push_str(&source[start..url.start.max(start)]);
                            prose.push(OPAQUE_URL);
                            start = url.end.min(range.end);
                        }
                        prose.push_str(&source[start..range.end]);
                    } else {
                        // A decoded entity can hide part of the original URL.
                        prose.push(OPAQUE_URL);
                    }
                    opened_link = None;
                    continue;
                }
                let start = prose.len();
                prose.push_str(text);
                if opened_link == Some(LinkType::Inline)
                    && matches!(events.get(index + 1), Some((Event::End(TagEnd::Link), _)))
                    && !text.is_empty()
                    && text.len() <= MAX_CONTEXT_SIDE_BYTES
                    && text.trim() == text.as_ref()
                    && literal
                {
                    labels.push((range.clone(), start..prose.len()));
                }
            }
            Event::Code(_) | Event::InlineHtml(_) | Event::SoftBreak | Event::HardBreak
                if in_paragraph =>
            {
                prose.push(' ');
            }
            _ => {}
        }
        opened_link = match event {
            Event::Start(Tag::Link { link_type, .. }) => Some(*link_type),
            _ => None,
        };
    }
    prompts
}

fn add_sentence_prompts(
    source: &str,
    prose: &str,
    labels: &mut Vec<(Range<usize>, Range<usize>)>,
    prompts: &mut HashMap<Range<usize>, String>,
) {
    for (source_range, label) in labels.drain(..) {
        let start = prose.ceil_char_boundary(label.start.saturating_sub(MAX_CONTEXT_SIDE_BYTES));
        let end = prose.floor_char_boundary(prose.len().min(label.end + MAX_CONTEXT_SIDE_BYTES));
        // Abbreviation scanning depends on how much text precedes each period.
        // Limit the input before running the sentence splitter.
        let mut sentence_start = start;
        let mut sentence_end = start;
        for sentence in hymt_segment::split_sentences(&prose[start..end]) {
            sentence_end += sentence.len();
            if sentence_end <= label.start {
                sentence_start = sentence_end;
            }
            if sentence_end >= label.end {
                break;
            }
        }
        let before = &prose[sentence_start..label.start];
        let after = &prose[label.end..sentence_end];
        let label = &source[source_range.clone()];
        if (before.trim().is_empty() && after.trim().is_empty())
            || [before, after, label].iter().any(|part| {
                part.contains(OPAQUE_URL)
                    || [MASK, BACKGROUND_HEADER, SOURCE_HEADER]
                        .iter()
                        .any(|marker| part.contains(marker))
            })
        {
            continue;
        }
        let background = format!("{before}{MASK}{after}");
        let background = background.trim();
        let prompt = format!(
            "{BACKGROUND_HEADER}\n{background}\n请结合背景信息将以下文本翻译为中文。只输出待翻译文本的译文。\n{SOURCE_HEADER}\n{label}"
        );
        prompts.insert(source_range, prompt);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pulldown_cmark::Parser;

    fn projected_prompts(source: &str) -> HashMap<Range<usize>, String> {
        let events: Vec<_> = Parser::new(source).into_offset_iter().collect();
        let urls = hymt_core::completeness::preserved_url_ranges(source);
        link_prompts(source, &events, &urls)
    }

    #[test]
    fn escaped_whitespace_cannot_expose_the_tail_of_an_owned_url() {
        let address = format!("https://example.test/a&nbsp;{}", "x".repeat(220));
        let source = format!("The address {address} describes the [charge](/battery).");
        let urls = hymt_core::completeness::preserved_url_ranges(&source);
        assert!(urls.iter().any(|range| source[range.clone()] == address));
        assert!(projected_prompts(&source).is_empty());
    }

    #[test]
    fn url_in_previous_sentence_keeps_literal_context_for_the_label() {
        let source = "See https://example.test/manual. The battery meter reads the remaining [charge](/battery).";
        let prompts = projected_prompts(source);
        assert_eq!(prompts.len(), 1);
        let prompt = prompts.values().next().unwrap();
        assert_eq!(
            prompt.lines().nth(1),
            Some("The battery meter reads the remaining 〔待翻译片段〕.")
        );
    }

    #[test]
    fn dotted_paragraph_uses_a_bounded_utf8_window_and_skips_long_labels() {
        let source = format!(
            "{}漢 remains [charge](/battery).\n\nRead [{}](/long-label) first.",
            "a.".repeat(20_000),
            "b.".repeat(300),
        );
        let prompts = projected_prompts(&source);
        assert_eq!(prompts.len(), 1);
        let (range, prompt) = prompts.iter().next().unwrap();
        assert_eq!(&source[range.clone()], "charge");
        let background = prompt.lines().nth(1).unwrap();
        assert!(background.ends_with("漢 remains 〔待翻译片段〕."));
        assert!(background.len() <= 2 * MAX_CONTEXT_SIDE_BYTES + MASK.len());
    }
}
