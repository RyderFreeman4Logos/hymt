//! Source URL identity bounded by parser-owned Markdown spans.

use std::collections::HashSet;

pub fn urls(text: &str) -> HashSet<String> {
    preserved_url_ranges(text)
        .into_iter()
        .map(|range| text[range].to_owned())
        .collect()
}

/// Source byte ranges of immutable URLs, using the same grammar as completeness
/// validation. Markdown boundaries belong to formatting or link labels, not URLs.
pub fn preserved_url_ranges(text: &str) -> Vec<std::ops::Range<usize>> {
    preserved_url_ranges_with_scan(text, |_, _| {})
}

/// URL ranges in a structured string, including path punctuation inside an
/// explicit pair of quotes. Bare prose keeps its normal punctuation rules.
pub fn structured_url_ranges(text: &str) -> Vec<std::ops::Range<usize>> {
    let boundaries = markdown_boundaries(text, &mut |_, _| {});
    scan_url_ranges(text, &boundaries, true, &mut |_, _| {}, |_| {})
}

#[derive(Clone, Copy)]
enum UrlScanStep {
    Scheme,
    Lexical,
    Boundary,
    Delimiter,
}

fn preserved_url_ranges_with_scan(
    text: &str,
    mut scanned: impl FnMut(UrlScanStep, usize),
) -> Vec<std::ops::Range<usize>> {
    let boundaries = markdown_boundaries(text, &mut scanned);
    scan_url_ranges(text, &boundaries, false, &mut scanned, |_| {})
}

fn scan_url_ranges(
    text: &str,
    boundaries: &[(usize, Option<usize>)],
    allow_quoted_urls: bool,
    scanned: &mut impl FnMut(UrlScanStep, usize),
    mut candidate_end: impl FnMut(usize),
) -> Vec<std::ops::Range<usize>> {
    let mut urls = Vec::new();
    let mut offset = 0;
    let mut boundary = 0;
    let mut surrounding_quotes = Vec::new();
    while let Some(start) = earliest_url_scheme_start(&text[offset..], scanned) {
        let start = offset + start;
        let explicit_ends = if allow_quoted_urls {
            update_surrounding_quotes(&text[offset..start], &mut surrounding_quotes);
            text[..start]
                .trim_end()
                .chars()
                .next_back()
                .map_or(&[][..], quote_endings)
        } else {
            &[]
        };
        let quote_ends = if explicit_ends.is_empty() {
            surrounding_quotes.last().copied().unwrap_or(&[])
        } else {
            explicit_ends
        };
        let matches_quote = |character| quote_ends.contains(&character);
        let retained_length = |address: &str| {
            if explicit_ends.is_empty() {
                address.trim_end_matches(is_trailing_url_punctuation).len()
            } else {
                address.len()
            }
        };
        while boundary < boundaries.len() && boundaries[boundary].0 <= start {
            scanned(UrlScanStep::Boundary, 1);
            boundary += 1;
        }
        let mut end = text.len();
        let mut retained_end = start;
        let mut attached_quote = None;
        let mut path_quotes = Vec::new();
        let mut in_query = false;
        let mut pending_query_escape = false;
        let mut retained_path_close = false;
        // Each kind has its own balance; accepted URLs need not be properly nested.
        let mut balances = [0usize; 4];
        'candidate: for (relative, character) in text[start..].char_indices() {
            let index = start + relative;
            while boundary < boundaries.len() && boundaries[boundary].0 <= index {
                scanned(UrlScanStep::Boundary, 1);
                let (owner_end, opening) = boundaries[boundary];
                if owner_end > start && opening.is_none_or(|opening| opening < start) {
                    end = owner_end;
                    break 'candidate;
                }
                boundary += 1;
            }
            scanned(UrlScanStep::Lexical, 1);
            let path_close = if std::mem::take(&mut pending_query_escape) {
                true
            } else if character == '\''
                && path_quotes.last().is_some_and(|ends| *ends == ['\''])
                && is_query_quote_escape(&text[index + 1..], matches_quote('\''))
            {
                // A doubled quote is literal data inside a quoted query value.
                pending_query_escape = true;
                true
            } else {
                close_quote(&mut path_quotes, character)
            };
            if let Some((quote_end, quote_boundary)) = attached_quote.filter(|_| {
                !path_close
                    && (asymmetric_quote_endings(character).is_some()
                        || starts_quoted_url(&text[index..])
                        || starts_single_quoted_label(&text[index..]))
            }) {
                // A new quoted phrase owns its own scan.
                end = quote_end;
                boundary = quote_boundary;
                retained_end = start + retained_length(&text[start..end]);
                break;
            }
            let quote_tail = (!path_close && matches_quote(character))
                .then(|| quote_prose_tail(&text[index + character.len_utf8()..]));
            let quote_boundary = allow_quoted_urls
                && (character == '"'
                    || quote_tail.is_some_and(|tail| {
                        !matches!(character, '\'' | '’') || closes_prose_quote(tail)
                    }));
            if character.is_whitespace()
                || quote_boundary
                || (!path_close
                    && explicit_ends.is_empty()
                    && is_fullwidth_url_punctuation(character))
            {
                end = index;
                break;
            }
            if allow_quoted_urls && !path_close {
                let prefix = &text[start..index];
                if in_query
                    && character == '\''
                    && (prefix.ends_with(['=', '(', ',', '?']) || prefix.ends_with("%20"))
                {
                    path_quotes.push(&['\'']);
                } else {
                    path_quotes.extend(asymmetric_quote_endings(character));
                }
                in_query = character == '?' || (in_query && character != '#');
            }
            if quote_tail.is_some_and(starts_unspaced_prose) {
                // A single quote before unspaced prose is ambiguous until the
                // end of the candidate. Earlier matches might be path bytes.
                attached_quote = Some((index, boundary));
            }
            let delimiter = match character {
                '(' | ')' => Some((0, character == ')')),
                '[' | ']' => Some((1, character == ']')),
                '{' | '}' => Some((2, character == '}')),
                '<' | '>' => Some((3, character == '>')),
                _ => None,
            };
            if let Some((kind, closing)) = delimiter {
                scanned(UrlScanStep::Delimiter, 1);
                if closing {
                    if balances[kind] == 0 {
                        end = index;
                        break;
                    }
                    balances[kind] -= 1;
                } else {
                    balances[kind] += 1;
                }
            }
            // Trailing punctuation is consumed; later URL bytes can retain it.
            if !is_trailing_url_punctuation(character) {
                retained_end = index + character.len_utf8();
                retained_path_close = path_close;
            }
        }
        if !quote_ends.is_empty() {
            let tail = text[end..].trim_start();
            if tail.starts_with(matches_quote) && !starts_quoted_url(tail) {
                retained_end = start + retained_length(&text[start..end]);
            } else if !retained_path_close
                && quote_ends.iter().any(|quote| matches!(quote, '\'' | '’'))
            {
                // A Markdown or full-width boundary can fall right after the quote.
                let candidate = text[start..end].trim_end_matches(is_trailing_url_punctuation);
                if let Some(address) = candidate.strip_suffix(matches_quote) {
                    retained_end = start + retained_length(address);
                } else if let Some((quote_end, quote_boundary)) = attached_quote {
                    end = quote_end;
                    boundary = quote_boundary;
                    retained_end = start + retained_length(&text[start..end]);
                }
            }
        }
        if retained_end > start {
            urls.push(start..retained_end);
        }
        candidate_end(end);
        offset = end;
    }
    urls
}

fn is_trailing_url_punctuation(character: char) -> bool {
    matches!(character, ',' | '.' | ';' | ':' | '!' | '?')
}

fn quote_endings(opening: char) -> &'static [char] {
    match opening {
        '"' => &['"'],
        '\'' => &['\''],
        '“' => &['”'],
        '„' => &['“', '”'],
        '‘' => &['’'],
        '‚' => &['‘', '’'],
        '«' => &['»'],
        '「' => &['」'],
        '『' => &['』'],
        _ => &[],
    }
}

fn asymmetric_quote_endings(opening: char) -> Option<&'static [char]> {
    let endings = quote_endings(opening);
    (!endings.is_empty() && !endings.contains(&opening)).then_some(endings)
}

fn close_quote(quotes: &mut Vec<&'static [char]>, character: char) -> bool {
    let closes = quotes.last().is_some_and(|ends| ends.contains(&character));
    if closes {
        quotes.pop();
    }
    closes
}

fn update_surrounding_quotes(prose: &str, surrounding: &mut Vec<&'static [char]>) {
    let is_word_letter =
        |character: char| character.is_alphanumeric() && !crate::language::is_cjk_char(character);
    let mut previous = None;
    let mut characters = prose.char_indices().peekable();
    while let Some((_, character)) = characters.next() {
        let follows_word = previous.is_some_and(is_word_letter);
        let is_apostrophe = matches!(character, '\'' | '’')
            && follows_word
            && characters.peek().is_some_and(|&(index, next)| {
                is_word_letter(next)
                    || (matches!(previous, Some('s' | 'S'))
                        && next.is_whitespace()
                        && prose[index..].trim_start().starts_with(is_word_letter))
            });
        previous = Some(character);
        if is_apostrophe {
            continue;
        }
        // A straight quote after a word can only close an existing frame.
        if !close_quote(surrounding, character) && (character != '\'' || !follows_word) {
            let endings = quote_endings(character);
            if !endings.is_empty() {
                surrounding.push(endings);
            }
        }
    }
}

fn quote_prose_tail(after: &str) -> &str {
    after.trim_start_matches(|next| {
        is_fullwidth_url_punctuation(next)
            || matches!(
                next,
                ',' | '.' | ';' | ':' | '!' | '?' | ')' | ']' | '}' | '>'
            )
    })
}

fn closes_prose_quote(tail: &str) -> bool {
    tail.chars().next().is_none_or(char::is_whitespace) || starts_quoted_url(tail)
}

fn starts_unspaced_prose(tail: &str) -> bool {
    tail.starts_with(|next| matches!(next, '–' | '—') || crate::language::is_cjk_char(next))
}

fn is_query_quote_escape(after_quote: &str, has_straight_quote_frame: bool) -> bool {
    let Some(following) = after_quote.strip_prefix('\'') else {
        return false;
    };
    if !has_straight_quote_frame {
        return true;
    }
    let tail = quote_prose_tail(following);
    // At the end of a quoted URL, the two quotes can close separate frames.
    !closes_prose_quote(tail)
        && (!starts_unspaced_prose(tail)
            || tail
                .chars()
                .take_while(|next| !next.is_whitespace() && !is_fullwidth_url_punctuation(*next))
                .any(|next| next == '\''))
}

fn starts_quoted_url(text: &str) -> bool {
    let mut characters = text.chars();
    characters
        .next()
        .is_some_and(|first| !quote_endings(first).is_empty())
        && starts_url_scheme(characters.as_str().trim_start().as_bytes())
}

fn starts_single_quoted_label(text: &str) -> bool {
    let Some(opened) = text.strip_prefix('\'') else {
        return false;
    };
    let Some(end) = opened.find('\'') else {
        return false;
    };
    let label = &opened[..end];
    // A complete later phrase resolves an ambiguous ASCII apostrophe. URL
    // syntax in the phrase or a new URL after its quote takes precedence.
    !starts_quoted_url(&opened[end..])
        && !label.contains(['\r', '\n'])
        && label.chars().any(char::is_alphabetic)
        && label
            .chars()
            .all(|character| character.is_alphanumeric() || character.is_whitespace())
}

fn markdown_boundaries(
    text: &str,
    scanned: &mut impl FnMut(UrlScanStep, usize),
) -> Vec<(usize, Option<usize>)> {
    use pulldown_cmark::{Event, Parser, Tag, TagEnd};
    let mut boundaries = Vec::new();
    let mut inline = Vec::new();
    let mut paragraph = false;
    let mut link_depth = 0;
    for (event, range) in Parser::new(text).into_offset_iter() {
        match event {
            Event::Start(Tag::Paragraph) => paragraph = true,
            Event::End(TagEnd::Paragraph) => paragraph = false,
            Event::Start(Tag::Link { .. } | Tag::Image { .. }) => {
                boundaries.push((range.start, None));
                link_depth += 1;
            }
            Event::End(TagEnd::Link | TagEnd::Image) => link_depth -= 1,
            Event::Code(_) => {
                let ticks = text[range.clone()]
                    .bytes()
                    .take_while(|b| *b == b'`')
                    .count();
                boundaries.extend([(range.start, None), (range.end - ticks, None)]);
            }
            Event::Html(_) | Event::InlineHtml(_) => boundaries.push((range.start, None)),
            // Match the translator's source-owned table-like paragraph layout.
            // Only literal Text owns separators; link destinations and code do not.
            Event::Text(content)
                if paragraph && link_depth == 0 && text[range.clone()] == *content =>
            {
                boundaries.extend(
                    content
                        .match_indices('|')
                        .map(|(offset, _)| (range.start + offset, None)),
                );
            }
            Event::Start(Tag::Emphasis) => {
                boundaries.push((range.end - 1, Some(range.start)));
                inline.push(range);
            }
            Event::Start(Tag::Strong | Tag::Strikethrough) => {
                boundaries.push((range.end - 2, Some(range.start)));
                inline.push(range);
            }
            _ => {}
        }
    }
    // Preserve internal a*b*c, but a parsed suffix before the actual URL
    // endpoint belongs to Markdown. Reuse the lexer (including delimiter
    // balance), so neither later owners nor unmatched closers hide that suffix.
    boundaries.sort_unstable();
    boundaries.dedup();
    let mut stops: Vec<_> = boundaries
        .iter()
        .filter_map(|&(offset, opening)| opening.is_none().then_some(offset))
        .collect();
    scan_url_ranges(text, &boundaries, false, scanned, |end| stops.push(end));
    stops.sort_unstable();
    stops.dedup();
    let mut stop = stops.len();
    inline.sort_unstable_by_key(|range| std::cmp::Reverse(range.end));
    let mut suffix = text.char_indices().rev().peekable();
    let mut has_text = false;
    for range in inline {
        while let Some(&(offset, character)) = suffix.peek() {
            if offset < range.end {
                break;
            }
            suffix.next();
            while stop > 0 && stops[stop - 1] > offset {
                has_text = false;
                stop -= 1;
            }
            if character.is_whitespace() || is_fullwidth_url_punctuation(character) {
                has_text = false;
            } else if !character.is_ascii_punctuation() {
                has_text = true;
            }
            if stop > 0 && stops[stop - 1] == offset {
                has_text = false;
                stop -= 1;
            }
        }
        if !has_text {
            boundaries.push((range.start, None));
        }
    }
    boundaries.sort_unstable();
    boundaries.dedup();
    boundaries
}

fn earliest_url_scheme_start(
    text: &str,
    scanned: &mut impl FnMut(UrlScanStep, usize),
) -> Option<usize> {
    let bytes = text.as_bytes();
    for index in 0..bytes.len() {
        scanned(UrlScanStep::Scheme, 1);
        if bytes[index] == b'h' && starts_url_scheme(&bytes[index..]) {
            return Some(index);
        }
    }
    None
}

fn starts_url_scheme(bytes: &[u8]) -> bool {
    bytes.starts_with(b"http://") || bytes.starts_with(b"https://")
}

fn is_fullwidth_url_punctuation(character: char) -> bool {
    matches!(
        character,
        '，' | '。'
            | '；'
            | '：'
            | '！'
            | '？'
            | '）'
            | '］'
            | '｝'
            | '＞'
            | '》'
            | '〉'
            | '」'
            | '』'
            | '】'
            | '、'
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::completeness::preserved_urls;

    #[test]
    fn structured_urls_distinguish_delimiters_from_path_characters() {
        let source = concat!(
            "On a 10\" screen use \"https://example.test/a!\",\"https://example.test/b?\". ",
            "Then choose « https://example.test/c! » or https://example.test/“one” now. ",
            "See 'https://example.test/o'.brien!',‘https://example.test/o’brien?’ now. ",
            "Read https://example.test/o'brien too. ",
            "请打开‘https://example.test/e!’，然后继续。 ",
            "打开‘https://example.test/o’布莱恩!’即可查看。 ",
            "打开'https://example.test/j?'即可查看。 ",
            "打开‘https://example.test/x!’或‘https://example.test/y?’即可。 ",
            "打开‘https://example.test/k!’旁的‘帮助’。 ",
            "打开‘https://example.test/l!’,再试。 ",
            "Open 'https://example.test/m!'—then continue. ",
            "See *'https://example.test/f!'* now. ",
            "Read *‘ https://example.test/g! ’* now. ",
            "Finally visit https://example.test/d!"
        );
        let urls: Vec<_> = structured_url_ranges(source)
            .into_iter()
            .map(|span| &source[span])
            .collect();
        assert_eq!(
            urls,
            [
                "https://example.test/a!",
                "https://example.test/b?",
                "https://example.test/c!",
                "https://example.test/“one”",
                "https://example.test/o'.brien!",
                "https://example.test/o’brien?",
                "https://example.test/o'brien",
                "https://example.test/e!",
                "https://example.test/o’布莱恩!",
                "https://example.test/j?",
                "https://example.test/x!",
                "https://example.test/y?",
                "https://example.test/k!",
                "https://example.test/l!",
                "https://example.test/m!",
                "https://example.test/f!",
                "https://example.test/g!",
                "https://example.test/d",
            ]
        );
    }

    #[test]
    fn parser_owners_bound_urls_without_clipping_internal_punctuation() {
        for (source, expected) in [
            (
                "|https://example.test/x|Visible|\n|---|---|\n",
                "https://example.test/x",
            ),
            (
                "https://example.test/x**Visible**.",
                "https://example.test/x",
            ),
            (
                "https://example.test/x*Visible*，",
                "https://example.test/x",
            ),
            (
                "https://example.test/x`kept`Visible",
                "https://example.test/x",
            ),
            (
                "https://example.test/x<span>Visible</span>",
                "https://example.test/x",
            ),
            ("https://example.test/x|Visible", "https://example.test/x"),
            (
                "|https://example.test/x**Visible**|Other|\n|---|---|\n",
                "https://example.test/x",
            ),
            (
                "https://example.test/x**Visible**[Other](#other)",
                "https://example.test/x",
            ),
            (
                "https://example.test/x**Visible**)Other",
                "https://example.test/x",
            ),
            ("https://example.test/a*b*c", "https://example.test/a*b*c"),
            (
                "[Visible](https://example.test/a*b*c|d)",
                "https://example.test/a*b*c|d",
            ),
            (
                "|[Visible](https://example.test/a*b*c|d)|Tail|\n|---|---|\n",
                "https://example.test/a*b*c|d",
            ),
        ] {
            assert_eq!(
                preserved_urls(source),
                HashSet::from([expected.to_owned()]),
                "{source}"
            );
        }
    }

    #[test]
    fn urls_stop_at_markdown_boundaries_without_swallowing_link_labels() {
        for text in [
            "__https://example.com/path__[contain code](https://example.net/next)",
            "**https://example.com/path**[Figure A](https://example.net/next)",
            "https://example.com/path[visible label](https://example.net/next)",
        ] {
            assert_eq!(
                preserved_urls(text),
                HashSet::from([
                    "https://example.com/path".to_owned(),
                    "https://example.net/next".to_owned(),
                ]),
                "{text}"
            );
        }
        for url in [
            "https://[::1]/path",
            "https://example.com/?items[]=one",
            "https://example.com/a_b_(c)",
            "https://example.com/a*b*c",
            "https://example.com/a\\_b",
        ] {
            assert_eq!(preserved_urls(url), HashSet::from([url.to_owned()]));
        }
    }

    #[test]
    fn url_ranges_keep_later_formatting_boundaries() {
        let text = "https://first.test/x **https://second.test/y**";
        let urls: Vec<_> = preserved_url_ranges(text)
            .into_iter()
            .map(|range| &text[range])
            .collect();
        assert_eq!(urls, ["https://first.test/x", "https://second.test/y"]);
    }

    #[test]
    fn url_boundary_scans_stay_bounded_before_future_formatting() {
        for size in [128, 256] {
            let text = format!(
                "{}\n{}",
                "http://a.test/x https://b.test/y\n".repeat(size),
                "**word**\n".repeat(size)
            );
            let mut scans = 0;
            let ranges = preserved_url_ranges_with_scan(&text, |step, count| {
                if matches!(step, UrlScanStep::Boundary) {
                    scans += count;
                }
            });
            assert_eq!(ranges.len(), 2 * size);
            assert!(
                scans <= 2 * size,
                "{size} lines made {scans} boundary scans for {} URLs",
                ranges.len()
            );
        }
    }

    #[test]
    fn url_scan_work_stays_bounded_across_owner_and_lexer_shapes() {
        let mut results = Vec::new();
        for size in [8, 16] {
            let cases = [
                (
                    "strong-plain",
                    "**http://a.test/x**.**https://b.test/y**.".repeat(size),
                    ["http://a.test/x", "https://b.test/y"]
                        .repeat(size)
                        .into_iter()
                        .map(str::to_owned)
                        .collect::<Vec<_>>(),
                ),
                (
                    "strong",
                    "**http://a.test/x()**.**https://b.test/y()**.".repeat(size),
                    ["http://a.test/x()", "https://b.test/y()"]
                        .repeat(size)
                        .into_iter()
                        .map(str::to_owned)
                        .collect::<Vec<_>>(),
                ),
                (
                    "link",
                    "http://a.test/x[L](#x).https://b.test/y[L](#x).".repeat(size),
                    ["http://a.test/x", "https://b.test/y"]
                        .repeat(size)
                        .into_iter()
                        .map(str::to_owned)
                        .collect(),
                ),
                (
                    "image",
                    "http://a.test/x![L](#x).https://b.test/y![L](#x).".repeat(size),
                    ["http://a.test/x", "https://b.test/y"]
                        .repeat(size)
                        .into_iter()
                        .map(str::to_owned)
                        .collect(),
                ),
                (
                    "balanced",
                    format!("https://e.test/{}", "()".repeat(size * 16)),
                    vec![format!("https://e.test/{}", "()".repeat(size * 16))],
                ),
            ];
            for (shape, text, expected) in cases {
                let mut work = [0; 4];
                let ranges = preserved_url_ranges_with_scan(&text, |step, count| {
                    let index = match step {
                        UrlScanStep::Scheme => 0,
                        UrlScanStep::Lexical => 1,
                        UrlScanStep::Boundary => 2,
                        UrlScanStep::Delimiter => 3,
                    };
                    work[index] += count;
                });
                let actual = ranges
                    .into_iter()
                    .map(|range| text[range].to_owned())
                    .collect::<Vec<_>>();
                assert_eq!(actual, expected, "{shape} size={size}");
                results.push((shape, size, text.len(), work));
            }
        }
        for size in [128, 256] {
            let future_text = format!(
                "{}\n{}",
                "http://a.test/x https://b.test/y\n".repeat(size),
                "**word**\n".repeat(size)
            );
            let future_expected = ["http://a.test/x", "https://b.test/y"]
                .repeat(size)
                .into_iter()
                .map(str::to_owned)
                .collect::<Vec<_>>();
            let mut future_work = [0; 4];
            let future_actual = preserved_url_ranges_with_scan(&future_text, |step, count| {
                let index = match step {
                    UrlScanStep::Scheme => 0,
                    UrlScanStep::Lexical => 1,
                    UrlScanStep::Boundary => 2,
                    UrlScanStep::Delimiter => 3,
                };
                future_work[index] += count;
            })
            .into_iter()
            .map(|range| future_text[range].to_owned())
            .collect::<Vec<_>>();
            assert_eq!(future_actual, future_expected, "future size={size}");
            results.push(("future", size, future_text.len(), future_work));
            for (shape, source, expected) in [
                ("http", "http://a.test/x ", "http://a.test/x"),
                ("https", "https://b.test/y ", "https://b.test/y"),
                (
                    "invalid-prefix",
                    "httpx httpy http://a.test/x ",
                    "http://a.test/x",
                ),
            ] {
                let text = source.repeat(size);
                let mut work = [0; 4];
                let ranges = preserved_url_ranges_with_scan(&text, |step, count| {
                    let index = match step {
                        UrlScanStep::Scheme => 0,
                        UrlScanStep::Lexical => 1,
                        UrlScanStep::Boundary => 2,
                        UrlScanStep::Delimiter => 3,
                    };
                    work[index] += count;
                });
                let actual = ranges
                    .into_iter()
                    .map(|range| text[range].to_owned())
                    .collect::<Vec<_>>();
                assert_eq!(
                    actual,
                    vec![expected.to_owned(); size],
                    "{shape} size={size}"
                );
                results.push((shape, size, text.len(), work));
            }
        }
        let measured = results
            .iter()
            .map(|(shape, size, bytes, work)| format!("{shape}/{size}/{bytes}: {work:?}"))
            .collect::<Vec<_>>()
            .join("; ");
        for (shape, size, bytes, work) in results {
            let total: usize = work.iter().sum();
            assert!(
                total <= 12 * bytes + 16,
                "{shape} size={size} bytes={bytes} scheme={} lexical={} boundary={} delimiter={}; all: {measured}",
                work[0], work[1], work[2], work[3],
            );
        }
    }

    #[test]
    fn url_scan_preserves_balanced_and_unicode_source_bytes() {
        for (text, expected) in [
            ("https://[::1]/path", "https://[::1]/path"),
            (
                "https://example.com/?items[]=one",
                "https://example.com/?items[]=one",
            ),
            ("https://example.com/a\\_b", "https://example.com/a\\_b"),
            (
                "https://example.com/path([)]",
                "https://example.com/path([)]",
            ),
            (
                "前 https://example.com/路径_(甲)）后",
                "https://example.com/路径_(甲)",
            ),
            (
                "https://example.com/a_(c),;:!?",
                "https://example.com/a_(c)",
            ),
        ] {
            let urls = preserved_url_ranges(text)
                .into_iter()
                .map(|range| &text[range])
                .collect::<Vec<_>>();
            assert_eq!(urls, [expected], "{text}");
        }
    }
}
