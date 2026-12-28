use std::collections::HashMap;
use std::ops::Range;

use anyhow::Result;
use pulldown_cmark::{Event, LinkType, Parser, Tag, TagEnd};

const MASK: &str = "〔待翻译片段〕";
const BACKGROUND_HEADER: &str = "〖背景信息〗";
const SOURCE_HEADER: &str = "〖待翻译文本〗";
const MAX_CONTEXT_SIDE_BYTES: usize = 192;
const OPAQUE_URL: char = '\0';

/// Return source-ordered ranges of literal inline-link labels and italic text.
pub(super) fn literal_label_ranges(
    source: &str,
    events: &[(Event<'_>, Range<usize>)],
) -> Vec<Range<usize>> {
    events
        .windows(3)
        .filter_map(|events| match events {
            [(
                Event::Start(
                    Tag::Link {
                        link_type: LinkType::Inline,
                        ..
                    }
                    | Tag::Emphasis,
                ),
                _,
            ), (Event::Text(text), range), (Event::End(TagEnd::Link | TagEnd::Emphasis), _)]
                if !text.is_empty()
                    && text.len() <= MAX_CONTEXT_SIDE_BYTES
                    && text.trim() == text.as_ref()
                    && source.get(range.clone()) == Some(text.as_ref()) =>
            {
                Some(range.clone())
            }
            _ => None,
        })
        .collect()
}

/// Prepare sentence context only for eligible literal gaps selected during the document parse.
/// Isolated gaps are literal label ranges sorted by absolute source start and do not overlap.
pub(super) fn link_prompts(
    source: &str,
    source_urls: &[Range<usize>],
    isolated_gaps: &[(Range<usize>, usize)],
    mut eligible_paragraph: impl FnMut(&str) -> Result<bool>,
) -> Result<HashMap<usize, String>> {
    let mut prompts = HashMap::new();
    if isolated_gaps.is_empty() {
        return Ok(prompts);
    }
    let mut prose = String::new();
    let mut labels = Vec::new();
    let mut blocks = Vec::new();
    let mut in_block = false;
    let mut include_links = false;
    let mut opened_link = None;
    for (event, range) in Parser::new(source).into_offset_iter() {
        // Tight list items can have direct text before and after a nested block.
        // A rule or block boundary always ends the current sentence context.
        let boundary = match &event {
            Event::Start(tag) => Some(tag.to_end()),
            Event::End(tag) => Some(*tag),
            _ => None,
        };
        if matches!(
            boundary,
            Some(
                TagEnd::Paragraph
                    | TagEnd::Heading(_)
                    | TagEnd::Item
                    | TagEnd::List(_)
                    | TagEnd::BlockQuote(_)
                    | TagEnd::CodeBlock
                    | TagEnd::HtmlBlock
            )
        ) || matches!(event, Event::Rule)
        {
            add_sentence_prompts(source, &prose, &mut labels, &mut prompts);
            prose.clear();
            match &event {
                Event::Start(tag) => {
                    blocks.push(in_block);
                    let first = isolated_gaps.partition_point(|(gap, _)| gap.start < range.start);
                    in_block = matches!(tag, Tag::Paragraph | Tag::Heading { .. } | Tag::Item)
                        && isolated_gaps
                            .get(first)
                            .is_some_and(|(gap, _)| gap.end <= range.end);
                    include_links = in_block
                        && blocks.len() == 1
                        && matches!(tag, Tag::Paragraph)
                        && eligible_paragraph(&source[range])?;
                }
                Event::End(_) => {
                    in_block = blocks.pop().unwrap_or(false);
                    include_links = false;
                }
                _ => {}
            }
            opened_link = None;
            continue;
        }
        match &event {
            Event::Text(_)
                if in_block
                    && matches!(opened_link, Some(LinkType::Autolink | LinkType::Email)) =>
            {
                prose.push(' ');
            }
            // Only a literal pipe signals a possible table, not a pipe in inline code.
            Event::Text(text)
                if in_block && text.contains('|') && source[range.clone()] == **text =>
            {
                labels.clear();
                in_block = false;
            }
            Event::Text(text) if in_block => {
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
                if opened_link.is_none() || include_links {
                    let index = isolated_gaps.partition_point(|(gap, _)| gap.start < range.start);
                    if let Some((_, section)) =
                        isolated_gaps.get(index).filter(|(gap, _)| *gap == range)
                    {
                        labels.push((range, start..prose.len(), *section));
                    }
                }
            }
            Event::Code(_) | Event::InlineHtml(_) | Event::SoftBreak | Event::HardBreak
                if in_block =>
            {
                prose.push(' ');
            }
            _ => {}
        }
        opened_link = match event {
            Event::Start(Tag::Link { link_type, .. }) => Some(link_type),
            _ => None,
        };
    }
    Ok(prompts)
}

fn add_sentence_prompts(
    source: &str,
    prose: &str,
    labels: &mut Vec<(Range<usize>, Range<usize>, usize)>,
    prompts: &mut HashMap<usize, String>,
) {
    for (source_range, label, section) in labels.drain(..) {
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
        prompts.insert(section, prompt);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn projected_prompts(source: &str) -> HashMap<usize, String> {
        let events: Vec<_> = Parser::new(source).into_offset_iter().collect();
        let gaps: Vec<_> = literal_label_ranges(source, &events)
            .into_iter()
            .map(|range| (range.clone(), range.start))
            .collect();
        let urls = hymt_core::completeness::preserved_url_ranges(source);
        link_prompts(source, &urls, &gaps, |_| Ok(true)).unwrap()
    }

    #[test]
    fn inline_code_pipes_do_not_hide_italic_context() {
        let source = "Battery *charge* beside `red|green`.\n\nBattery *fee* | Criminal *charge*.";
        let prompts = projected_prompts(source);
        assert_eq!(prompts.len(), 1);
        let context = &prompts[&source.find("charge").unwrap()];
        assert!(context.contains(&format!("Battery {MASK} beside")));
        assert!(!context.contains("red"));
    }

    #[test]
    fn tight_list_italics_do_not_cross_block_boundaries() {
        let source =
            "- Battery *charge*\n  ***\n  Criminal *charge*\n- # Heading\n  Shipping *charge*";
        let prompts = projected_prompts(source);
        assert_eq!(prompts.len(), 3);
        for word in ["Battery", "Criminal", "Shipping"] {
            let index = source.find(word).unwrap() + word.len() + 2;
            assert_eq!(
                prompts[&index].lines().nth(1).unwrap(),
                format!("{word} {MASK}")
            );
        }
    }

    #[test]
    fn isolated_italics_stay_within_their_own_block() {
        let source = "# Criminal *charge*\n\n> Battery *charge*\n\n- Shipping *charge*\n- Admission _charge_\n\nA $10 *charge* [fee](/fee).";
        let events: Vec<_> = Parser::new(source).into_offset_iter().collect();
        let gaps: Vec<_> = literal_label_ranges(source, &events)
            .into_iter()
            .enumerate()
            .map(|(index, range)| (range, index))
            .collect();
        let prompts = link_prompts(source, &[], &gaps, |_| Ok(false)).unwrap();
        assert_eq!(prompts.len(), 5);
        for (index, context) in ["Criminal", "Battery", "Shipping", "Admission", "A $10"]
            .into_iter()
            .enumerate()
        {
            let line = prompts[&index].lines().nth(1).unwrap();
            let suffix = if index == 4 { " fee." } else { "" };
            assert_eq!(line, format!("{context} {MASK}{suffix}"));
        }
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
    fn checks_the_budget_only_for_paragraphs_with_an_isolated_gap() {
        let source = "Read [x](/d) and [y](/e).\n\nRead this [label](/selected).";
        let start = source.find("label").unwrap();
        let mut checked = 0;
        let prompts = link_prompts(
            source,
            &[],
            &[(start..start + "label".len(), 0)],
            |paragraph| {
                assert_eq!(paragraph, "Read this [label](/selected).");
                checked += 1;
                Ok(false)
            },
        )
        .unwrap();
        assert_eq!(checked, 1);
        assert!(prompts.is_empty());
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
        let (offset, prompt) = prompts.iter().next().unwrap();
        assert!(source[*offset..].starts_with("charge"));
        let background = prompt.lines().nth(1).unwrap();
        assert!(background.ends_with("漢 remains 〔待翻译片段〕."));
        assert!(background.len() <= 2 * MAX_CONTEXT_SIDE_BYTES + MASK.len());
    }
}
