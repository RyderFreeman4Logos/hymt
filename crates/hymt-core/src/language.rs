//! Document language analysis and section-level translation planning.
//!
//! Language detection estimates Chinese text by paragraph and returns
//! `None` for all other targets.

use std::borrow::Cow;

use pulldown_cmark::{Event, Parser, Tag, TagEnd};
use serde::{Deserialize, Serialize};

use crate::language_spec::{language_spec_or_none, normalize_language_code, LanguageFamily};

/// Broad Unicode 17 ranges for token estimates and text boundaries.
const CJK_RANGES: &[(u32, u32)] = &[
    (0x1100, 0x11FF), // Hangul Jamo
    // CJK Radicals Supplement through CJK Unified Ideographs Extension A.
    (0x2E80, 0x4DBF),
    (0x4E00, 0x9FFF),   // CJK Unified Ideographs
    (0xA960, 0xA97F),   // Hangul Jamo Extended-A
    (0xAC00, 0xD7FF),   // Hangul Syllables and Jamo Extended-B
    (0xF900, 0xFAFF),   // CJK Compatibility Ideographs
    (0xFE10, 0xFE1F),   // Vertical Forms
    (0xFE30, 0xFE4F),   // CJK Compatibility Forms
    (0xFF00, 0xFFEF),   // Halfwidth and Fullwidth Forms
    (0x16FE0, 0x16FFF), // Ideographic Symbols and Punctuation
    (0x1AFF0, 0x1B2FF), // Kana Extended-B through Nushu
    (0x1F200, 0x1F2FF), // Enclosed Ideographic Supplement
    (0x20000, 0x2A6DF), // CJK Unified Ideographs Extension B
    (0x2A700, 0x2EE5F), // CJK Unified Ideographs Extensions C, D, E, F, I
    (0x2F800, 0x2FA1F), // CJK Compatibility Ideographs Supplement
    (0x30000, 0x3347F), // CJK Unified Ideographs Extensions G, H, J
];

/// Returns whether a Unicode scalar belongs to the shared CJK classifier.
pub fn is_cjk_char(character: char) -> bool {
    let codepoint = character as u32;
    CJK_RANGES
        .iter()
        .any(|&(start, end)| (start..=end).contains(&codepoint))
}

/// Minimum paragraph ratio required to declare a section "already in target language".
pub const TARGET_PARAGRAPH_RATIO: f64 = 0.60;

/// Minimum analyzed characters required before paragraph-level target detection can skip text.
pub const MIN_TARGET_PARAGRAPH_ANALYZED_CHARS: usize = 4;

/// How the document planner should treat already-target-language paragraphs.
///
/// Code and frontmatter are preserved under every policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DocumentTranslationPolicy {
    /// Submit every non-code paragraph to the translation model.
    TranslateAll,
    /// Preserve only paragraphs detected as confidently already in the target language.
    SkipHighConfidenceTargetParagraphs,
}

// ── Result types ─────────────────────────────────────────────────────────────

/// Result of running language detection on a text chunk.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LanguageDetectionResult {
    /// Fraction of analyzed characters that belong to the target language.
    pub target_ratio: f64,
    /// Most-frequently detected language tag, if any.
    pub detected_lang: Option<String>,
    /// Number of non-whitespace characters analyzed.
    pub analyzed_chars: usize,
}

/// Semantic role of a document section.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SectionKind {
    Paragraph,
    Separator,
    Code,
}

/// One logical section of a document.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DocumentSection {
    pub text: String,
    pub kind: SectionKind,
    pub paragraph_index: Option<usize>,
    pub detected_lang: Option<String>,
    pub target_ratio: Option<f64>,
    pub analyzed_chars: usize,
    pub is_target_language: bool,
    pub should_translate: bool,
}

impl DocumentSection {
    fn raw(text: impl Into<String>, kind: SectionKind, paragraph_index: Option<usize>) -> Self {
        Self {
            text: text.into(),
            kind,
            paragraph_index,
            detected_lang: None,
            target_ratio: None,
            analyzed_chars: 0,
            is_target_language: false,
            should_translate: false,
        }
    }
}

/// Translation plan for an entire document.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DocumentLanguagePlan {
    pub sections: Vec<DocumentSection>,
    pub target_lang: String,
}

impl DocumentLanguagePlan {
    /// Returns a new plan with every paragraph marked for translation.
    pub fn translate_all_paragraphs(mut self) -> Self {
        for section in &mut self.sections {
            if section.kind == SectionKind::Paragraph {
                section.should_translate = true;
            }
        }
        self
    }
}

// ── Public API ───────────────────────────────────────────────────────────────

/// Detects how much of `text` is in `target_lang`.
///
/// Returns `None` when detection is unsupported for the given target.
/// Only CJK (zh/yue) detection is available.
pub fn detect_target_language(text: &str, target_lang: &str) -> Option<LanguageDetectionResult> {
    if !is_chinese_family(target_lang) {
        return None;
    }
    detect_prose(
        split_document_sections(text)
            .iter()
            .filter(|s| s.kind == SectionKind::Paragraph)
            .map(|s| visible_prose(&s.text)),
    )
}

/// Determines the effective target language for a document.
///
/// Explicit targets take precedence. Automatic selection uses the same
/// CJK-only heuristic as [`resolve_target_language_with_reason`].
pub fn resolve_target_language(
    text: &str,
    requested_target_lang: &str,
    primary_lang: &str,
    secondary_lang: &str,
    explicit_target: bool,
) -> String {
    resolve_target_language_with_reason(
        text,
        requested_target_lang,
        primary_lang,
        secondary_lang,
        explicit_target,
    )
    .target
}

/// Why a target was selected by the document routing heuristic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetSelectionReason {
    /// The caller supplied a target.
    Explicit,
    /// The configured primary is the default.
    DefaultPrimary,
    /// The CJK ratio exceeded the threshold for a Chinese-family primary.
    CjkSecondary,
}

/// Effective target and evidence about the routing decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetLanguageResolution {
    /// Canonical code for recognized targets, otherwise the trimmed request.
    pub target: String,
    /// Which selector determined the target.
    pub reason: TargetSelectionReason,
    /// Detection was unavailable, sparse, or yielded a Chinese ratio strictly between zero and one.
    pub uncertain: bool,
}

/// Resolve the same target as [`resolve_target_language`] and explain the choice.
///
/// The heuristic detects character ranges and does not identify source languages.
pub fn resolve_target_language_with_reason(
    text: &str,
    requested_target_lang: &str,
    primary_lang: &str,
    secondary_lang: &str,
    explicit_target: bool,
) -> TargetLanguageResolution {
    if explicit_target {
        return TargetLanguageResolution {
            target: canonical_or_requested(requested_target_lang),
            reason: TargetSelectionReason::Explicit,
            uncertain: false,
        };
    }
    let detection = detect_target_language(text, primary_lang);
    let uncertain = detection.as_ref().is_none_or(|d| {
        d.analyzed_chars < MIN_TARGET_PARAGRAPH_ANALYZED_CHARS
            || (d.target_ratio > 0.0 && d.target_ratio < 1.0)
    });
    let (target, reason) = if detection.is_some_and(|d| d.target_ratio > TARGET_PARAGRAPH_RATIO) {
        (secondary_lang, TargetSelectionReason::CjkSecondary)
    } else {
        (primary_lang, TargetSelectionReason::DefaultPrimary)
    };
    TargetLanguageResolution {
        target: canonical_or_requested(target),
        reason,
        uncertain,
    }
}

fn is_short_code_like_paragraph(text: &str) -> bool {
    let trimmed = text.trim();
    trimmed.chars().count() <= 32
        && trimmed
            .chars()
            .any(|c| matches!(c, ';' | '=' | '{' | '}' | '(' | ')' | '[' | ']' | '`'))
}

/// Splits `text` into sections and annotates each paragraph with language
/// detection results. Paragraphs already in `target_lang` are flagged
/// `is_target_language = true` and `should_translate = false`.
pub fn analyze_document_language(text: &str, target_lang: &str) -> DocumentLanguagePlan {
    if !is_chinese_family(target_lang) {
        return build_document_translation_plan(text, target_lang);
    }
    let raw_sections = split_document_sections(text);
    let sections = raw_sections
        .into_iter()
        .map(|mut section| {
            if section.kind != SectionKind::Paragraph {
                return section;
            }
            let prose = visible_prose(&section.text);
            let code_like = is_short_code_like_paragraph(&prose);
            let detection = detect_prose([prose]);
            let is_target = !code_like
                && detection
                    .as_ref()
                    .map(|d| {
                        d.analyzed_chars >= MIN_TARGET_PARAGRAPH_ANALYZED_CHARS
                            && d.target_ratio > TARGET_PARAGRAPH_RATIO
                    })
                    .unwrap_or(false);
            section.detected_lang = detection.as_ref().and_then(|d| d.detected_lang.clone());
            section.target_ratio = detection.as_ref().map(|d| d.target_ratio);
            section.analyzed_chars = detection.as_ref().map(|d| d.analyzed_chars).unwrap_or(0);
            section.is_target_language = is_target;
            section.should_translate = !is_target;
            section
        })
        .collect();

    DocumentLanguagePlan {
        sections,
        target_lang: canonical_or_requested(target_lang),
    }
}

/// Builds a document translation plan according to `policy`.
///
/// [`DocumentTranslationPolicy::SkipHighConfidenceTargetParagraphs`] reuses the
/// CJK-only analyzer; unsupported target languages conservatively translate all
/// paragraphs. [`DocumentTranslationPolicy::TranslateAll`] bypasses detection.
pub fn plan_document_translation(
    text: &str,
    target_lang: &str,
    policy: DocumentTranslationPolicy,
) -> DocumentLanguagePlan {
    match policy {
        DocumentTranslationPolicy::TranslateAll => {
            build_document_translation_plan(text, target_lang)
        }
        DocumentTranslationPolicy::SkipHighConfidenceTargetParagraphs => {
            analyze_document_language(text, target_lang)
        }
    }
}

/// Builds a plan that marks every paragraph for translation without running
/// any language detection.
pub fn build_document_translation_plan(text: &str, target_lang: &str) -> DocumentLanguagePlan {
    let sections = split_document_sections(text)
        .into_iter()
        .map(|mut s| {
            if s.kind == SectionKind::Paragraph {
                s.should_translate = true;
            }
            s
        })
        .collect();
    DocumentLanguagePlan {
        sections,
        target_lang: canonical_or_requested(target_lang),
    }
}

// ── Internals ─────────────────────────────────────────────────────────────────

fn canonical_or_requested(code: &str) -> String {
    normalize_language_code(code)
        .map(str::to_owned)
        .unwrap_or_else(|_| code.trim().to_owned())
}

/// Whether the target participates in Chinese paragraph detection.
pub fn is_chinese_family(target_lang: &str) -> bool {
    language_spec_or_none(target_lang).is_some_and(|spec| spec.family == LanguageFamily::Chinese)
}

fn is_kana_or_hangul(c: char) -> bool {
    matches!(c as u32,
        0x3041..=0x3096 | 0x309D..=0x309F | 0x30A1..=0x30FA | 0x30FD..=0x30FF
        | 0x31F0..=0x31FF | 0xFF66..=0xFF9D | 0x1AFF0..=0x1AFFF | 0x1B000..=0x1B16F
        | 0x1100..=0x11FF | 0x3131..=0x318E | 0xA960..=0xA97F | 0xAC00..=0xD7FF
        | 0xFFA0..=0xFFDC
    )
}

// Only the detector sees this projection. Reconstruction and token budgets use the original.
fn visible_prose(text: &str) -> Cow<'_, str> {
    if !text.contains(['[', '`', '<', '*', '_', '&', '#']) {
        return Cow::Borrowed(text);
    }
    let mut prose = String::new();
    let mut code = false;
    for event in Parser::new(text) {
        match event {
            Event::Start(Tag::CodeBlock(_)) => code = true,
            Event::End(TagEnd::CodeBlock) => code = false,
            Event::Text(s) if !code => prose.push_str(&s),
            Event::SoftBreak | Event::HardBreak | Event::Code(_) => prose.push(' '),
            _ => {}
        }
    }
    Cow::Owned(prose)
}

fn is_han(c: char) -> bool {
    matches!(c as u32,
        0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF
        | 0x20000..=0x2A6DF | 0x2A700..=0x2EE5F | 0x2F800..=0x2FA1F | 0x30000..=0x3347F
    )
}

fn detect_prose<'a>(
    paragraphs: impl IntoIterator<Item = Cow<'a, str>>,
) -> Option<LanguageDetectionResult> {
    let mut analyzed_chars = 0usize;
    let mut target_chars = 0usize;

    for prose in paragraphs {
        let mut heading = true;
        let mut han = 0;
        let mut other_script = false;
        let mut prev = None;
        let mut chars = prose.chars().peekable();
        while let Some(c) = chars.next() {
            analyzed_chars += usize::from(!c.is_whitespace());
            if is_han(c) {
                han += 1;
            } else if !c.is_whitespace() && !c.is_numeric() && !"()（）:：.。、，,・-—".contains(c)
            {
                // Keep quoted Japanese examples in otherwise Chinese prose out of this rule.
                heading = false;
            }
            if is_kana_or_hangul(c) {
                // A single quoted letter can itself be the subject of Chinese prose.
                other_script |= !matches!(
                    (prev, chars.peek().copied()),
                    (Some('「'), Some('」'))
                        | (Some('『'), Some('』'))
                        | (Some('“'), Some('”'))
                        | (Some('"'), Some('"'))
                );
            }
            prev = Some(c);
        }
        // shortcut: shared Han alone is ambiguous, extend only with unambiguous spellings.
        let japanese_heading = heading
            && ["国際", "国連", "経済", "発表", "関係", "図書", "読書"]
                .iter()
                .any(|word| prose.contains(word));
        if !other_script && !japanese_heading {
            target_chars += han;
        }
    }

    if analyzed_chars == 0 {
        return None;
    }

    let target_ratio = target_chars as f64 / analyzed_chars as f64;
    let detected_lang = (target_chars > 0).then(|| "zh".to_owned());

    Some(LanguageDetectionResult {
        target_ratio,
        detected_lang,
        analyzed_chars,
    })
}

/// Splits a document into paragraphs, separators, and code blocks.
fn split_document_sections(text: &str) -> Vec<DocumentSection> {
    let mut sections: Vec<DocumentSection> = Vec::new();
    let mut paragraph_lines: Vec<&str> = Vec::new();
    let mut code_lines: Vec<&str> = Vec::new();
    let mut fence_char = '\0';
    let mut fence_len = 0usize;
    let mut paragraph_index = 0usize;

    let flush_paragraph = |sections: &mut Vec<DocumentSection>,
                           paragraph_lines: &mut Vec<&str>,
                           paragraph_index: &mut usize| {
        if paragraph_lines.is_empty() {
            return;
        }
        *paragraph_index += 1;
        let text = paragraph_lines.join("");
        sections.push(DocumentSection::raw(
            text,
            SectionKind::Paragraph,
            Some(*paragraph_index),
        ));
        paragraph_lines.clear();
    };

    let body = if let Some((frontmatter, rest)) = split_yaml_frontmatter(text) {
        sections.push(DocumentSection::raw(frontmatter, SectionKind::Code, None));
        rest
    } else {
        text
    };

    for line in lines_with_endings(body) {
        if !code_lines.is_empty() {
            code_lines.push(line);
            if is_closing_fence(line, fence_char, fence_len) {
                sections.push(DocumentSection::raw(
                    code_lines.join(""),
                    SectionKind::Code,
                    None,
                ));
                code_lines.clear();
                fence_char = '\0';
                fence_len = 0;
            }
            continue;
        }

        if let Some((fc, fl)) = opening_fence(line) {
            flush_paragraph(&mut sections, &mut paragraph_lines, &mut paragraph_index);
            fence_char = fc;
            fence_len = fl;
            code_lines.push(line);
            continue;
        }

        if line.trim().is_empty() {
            flush_paragraph(&mut sections, &mut paragraph_lines, &mut paragraph_index);
            sections.push(DocumentSection::raw(line, SectionKind::Separator, None));
            continue;
        }

        paragraph_lines.push(line);
    }

    if !code_lines.is_empty() {
        sections.push(DocumentSection::raw(
            code_lines.join(""),
            SectionKind::Code,
            None,
        ));
    }
    flush_paragraph(&mut sections, &mut paragraph_lines, &mut paragraph_index);
    sections
}

fn split_yaml_frontmatter(text: &str) -> Option<(&str, &str)> {
    let first_line_end = text.find('\n')? + 1;
    let first_line = &text[..first_line_end];
    if !is_yaml_frontmatter_marker(first_line) {
        return None;
    }

    let mut offset = first_line_end;
    for line in lines_with_endings(&text[first_line_end..]) {
        offset += line.len();
        if is_yaml_frontmatter_marker(line) {
            return Some((&text[..offset], &text[offset..]));
        }
    }

    None
}

fn is_yaml_frontmatter_marker(line: &str) -> bool {
    line.trim_end() == "---"
}

/// Iterates over lines of `text`, preserving line endings.
fn lines_with_endings(text: &str) -> impl Iterator<Item = &str> {
    let mut rest = text;
    std::iter::from_fn(move || {
        if rest.is_empty() {
            return None;
        }
        let end = rest.find('\n').map(|i| i + 1).unwrap_or(rest.len());
        let (line, remaining) = rest.split_at(end);
        rest = remaining;
        Some(line)
    })
}

/// Returns `(fence_char, fence_length)` when `line` starts a code fence.
fn opening_fence(line: &str) -> Option<(char, usize)> {
    let stripped = line.trim_start_matches([' ', '\t']);
    let fc = stripped.chars().next()?;
    if fc != '`' && fc != '~' {
        return None;
    }
    let count = stripped.chars().take_while(|&c| c == fc).count();
    if count < 3 {
        return None;
    }
    Some((fc, count))
}

/// Returns `true` when `line` closes a code fence opened by `fence_char` × `fence_len`.
fn is_closing_fence(line: &str, fence_char: char, fence_len: usize) -> bool {
    let stripped = line.trim();
    if stripped.is_empty() {
        return false;
    }
    let count = stripped.chars().take_while(|&c| c == fence_char).count();
    if count < fence_len {
        return false;
    }
    stripped[count..].trim().is_empty()
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    // ── CJK detection ────────────────────────────────────────────────────────

    #[test]
    fn detects_chinese_text() {
        let text = "这是一段中文文本，包含大量汉字，占据了主要字符。";
        let result = detect_target_language(text, "zh").unwrap();
        assert!(result.target_ratio > 0.5, "ratio={}", result.target_ratio);
        assert_eq!(result.detected_lang.as_deref(), Some("zh"));
    }

    #[test]
    fn english_text_has_low_cjk_ratio() {
        let text = "This is English text with no Chinese characters at all.";
        let result = detect_target_language(text, "zh").unwrap();
        assert!(result.target_ratio < 0.05, "ratio={}", result.target_ratio);
    }

    #[test]
    fn non_zh_target_returns_none() {
        // Only CJK detection is implemented.
        let result = detect_target_language("hello world", "fr");
        assert!(result.is_none());
    }

    #[test]
    fn empty_text_returns_none() {
        assert!(detect_target_language("   \n  ", "zh").is_none());
    }

    #[test]
    fn chinese_family_aliases_support_detection() {
        let text = "这是一段中文文本，包含大量汉字，占据了主要字符。";
        for target in ["zh-Hant", "ZH_tw", "YUE"] {
            let result = detect_target_language(text, target)
                .unwrap_or_else(|| panic!("expected detection support for {target}"));
            assert!(
                result.target_ratio > 0.5,
                "target={target}, ratio={}",
                result.target_ratio
            );
        }
    }

    // ── resolve_target_language ───────────────────────────────────────────────

    #[test]
    fn explicit_target_passes_through() {
        let lang = resolve_target_language("text", "fr", "zh", "en", true);
        assert_eq!(lang, "fr");
    }

    #[test]
    fn auto_routing_zh_source_returns_secondary() {
        let zh_text = "这段文字主要是中文，用于测试语言路由功能。中文内容非常多。";
        let lang = resolve_target_language(zh_text, "en", "zh", "en", false);
        assert_eq!(lang, "en");
    }

    #[test]
    fn kana_and_hangul_are_not_already_chinese() {
        for source in [
            "国際機関の設立計画について説明します。",
            "国際連合安全保障理事会の活動報告",
            "ﾃｽﾄ用文章",
            "한국어 문단입니다.",
        ] {
            assert_eq!(resolve_target_language(source, "", "zh", "en", false), "zh");
            let mixed =
                format!("![img](data:image/png;base64,AAA)\n\n{source}\n\n这段话已经是中文。");
            let plan = analyze_document_language(&mixed, "zh");
            let decisions: Vec<_> = plan
                .sections
                .iter()
                .filter(|s| s.kind == SectionKind::Paragraph)
                .map(|s| s.should_translate)
                .collect();
            assert_eq!(decisions, [true, true, false]);
        }
        assert_eq!(
            resolve_target_language("日本語です。", "en", "zh", "en", true),
            "en"
        );
    }

    #[test]
    fn han_only_headings_use_distinctive_spellings() {
        for (source, translate) in [
            ("国際連合安全保障理事会活動報告", true),
            ("経済政策発表", true),
            ("# 経済政策発表", true),
            ("[経済政策発表](https://example.org/)（速報）", true),
            ("[第2回経済政策発表](https://example.org/)。", true),
            ("## 第２回 経済政策発表（速報）", true),
            ("这段中文引用了「経済」。", false),
            ("国际联合安全保障理事会活动报告", false),
            ("國際聯合安全保障理事會活動報告", false),
            ("安全保障理事会", false),
        ] {
            let target = if translate { "zh" } else { "en" };
            assert_eq!(
                resolve_target_language(source, "", "zh", "en", false),
                target,
                "{source}"
            );
            assert_eq!(
                analyze_document_language(source, "zh").sections[0].should_translate,
                translate,
                "{source}"
            );
        }
    }

    #[test]
    fn visible_chinese_prose_survives_quoted_letters_and_markdown() {
        for source in [
            "这段中文里只引用了一个日语助词「の」。",
            "这个词在日语中写作「国際」。",
            "韓文中的一個字『한』。",
            "[这是一篇中文报道](https://example.org/かな)",
            "这段中文包含 `한국어` 和图片 ![](data:image/png;base64,AAAA)。",
        ] {
            assert_eq!(
                resolve_target_language(source, "", "zh", "en", false),
                "en",
                "{source}"
            );
            let plan = analyze_document_language(source, "zh-Hant");
            assert!(!plan.sections[0].should_translate, "{source}");
            assert_eq!(plan.sections[0].text, source);
        }
        for source in [
            "宣言「日本語です」全文",
            "安全保障理事会「の活動報告",
            "[安全保障理事会の活動報告](https://example.org/)",
            "！？？！ＡＢＣＤ",
        ] {
            assert!(
                analyze_document_language(source, "zh").sections[0].should_translate,
                "{source}"
            );
        }
    }

    #[test]
    fn script_evidence_stops_at_document_section_boundaries() {
        let chinese = "这段文字全部使用中文书写，应该被自动翻译为英文。";
        let japanese = "国際機関の設立計画について説明します。";
        for source in [
            format!("{chinese}\r\n\r\n日本語です。"),
            format!("{chinese}\n \t\n한국어"),
            format!("{chinese}\n~~~\n{japanese}\n~~~"),
            format!("---\ntitle: {japanese}\n---\n{chinese}"),
        ] {
            assert_eq!(
                resolve_target_language(&source, "", "zh", "en", false),
                "en"
            );
        }
        let code = format!("~~~\n{}\n~~~", chinese.repeat(4));
        assert!(detect_target_language(&code, "zh").is_none());
        let source = format!("{code}\n{japanese}");
        assert_eq!(
            resolve_target_language(&source, "", "zh", "en", false),
            "zh"
        );
    }

    #[test]
    fn auto_routing_english_source_returns_primary() {
        let en_text = "This paragraph is written in English and contains no Chinese characters.";
        let lang = resolve_target_language(en_text, "en", "zh", "en", false);
        // English text has low CJK ratio → target_ratio < 0.60 → return primary (zh)
        assert_eq!(lang, "zh");
    }

    // ── Document section splitting ────────────────────────────────────────────

    #[test]
    fn splits_paragraphs_and_separators() {
        let text = "First paragraph.\n\nSecond paragraph.\n";
        let sections = split_document_sections(text);
        let kinds: Vec<&SectionKind> = sections.iter().map(|s| &s.kind).collect();
        assert!(kinds.contains(&&SectionKind::Paragraph));
        assert!(kinds.contains(&&SectionKind::Separator));
        let paras: Vec<&DocumentSection> = sections
            .iter()
            .filter(|s| s.kind == SectionKind::Paragraph)
            .collect();
        assert_eq!(paras.len(), 2);
    }

    #[test]
    fn isolates_code_blocks() {
        let text = "intro\n\n```rust\nfn main() {}\n```\n\nconclusion\n";
        let sections = split_document_sections(text);
        let kinds: Vec<&SectionKind> = sections.iter().map(|s| &s.kind).collect();
        assert!(kinds.contains(&&SectionKind::Code));
        let code: Vec<_> = sections
            .iter()
            .filter(|s| s.kind == SectionKind::Code)
            .collect();
        assert_eq!(code.len(), 1);
        assert!(code[0].text.contains("fn main()"));
    }

    #[test]
    fn tilde_fence_detected() {
        let text = "~~~python\nprint('hi')\n~~~\n";
        let sections = split_document_sections(text);
        assert!(sections.iter().any(|s| s.kind == SectionKind::Code));
    }

    #[test]
    fn yaml_frontmatter_is_untranslated_code_section() {
        let text = "---\ntitle: Test\n---\n\nBody paragraph.\n";
        let sections = split_document_sections(text);
        assert_eq!(sections[0].kind, SectionKind::Code);
        assert_eq!(sections[0].text, "---\ntitle: Test\n---\n");
        assert!(!sections[0].should_translate);
        assert!(sections
            .iter()
            .any(|s| s.kind == SectionKind::Paragraph && s.text == "Body paragraph.\n"));
    }

    #[test]
    fn indented_yaml_marker_remains_paragraph() {
        let text = " ---\ntitle: Test\n---\n\nBody paragraph.\n";
        let sections = split_document_sections(text);
        assert_eq!(sections[0].kind, SectionKind::Paragraph);
        assert_eq!(sections[0].text, " ---\ntitle: Test\n---\n");
    }

    #[test]
    fn unclosed_document_start_marker_remains_paragraph() {
        let text = "---\nBody paragraph.\n";
        let sections = split_document_sections(text);
        assert_eq!(sections[0].kind, SectionKind::Paragraph);
    }

    #[test]
    fn paragraph_indices_increment() {
        let text = "A\n\nB\n\nC\n";
        let paras: Vec<_> = split_document_sections(text)
            .into_iter()
            .filter(|s| s.kind == SectionKind::Paragraph)
            .collect();
        assert_eq!(paras.len(), 3);
        assert_eq!(paras[0].paragraph_index, Some(1));
        assert_eq!(paras[1].paragraph_index, Some(2));
        assert_eq!(paras[2].paragraph_index, Some(3));
    }

    // ── analyze_document_language ─────────────────────────────────────────────

    #[test]
    fn chinese_paragraphs_marked_as_target() {
        let text = "这是中文段落，含有大量的汉字，比例很高，超过阈值。\n\n这又是另一段中文。\n";
        let plan = analyze_document_language(text, "zh");
        for section in plan
            .sections
            .iter()
            .filter(|s| s.kind == SectionKind::Paragraph)
        {
            assert!(
                section.is_target_language,
                "Expected Chinese paragraph to be flagged as target: {}",
                &section.text[..section.text.len().min(30)]
            );
            assert!(!section.should_translate);
        }
    }

    #[test]
    fn short_code_like_paragraph_is_not_confidently_classified_as_target_language() {
        let plan = analyze_document_language("变量名;", "zh");
        let paragraph = plan
            .sections
            .iter()
            .find(|section| section.kind == SectionKind::Paragraph)
            .unwrap();
        assert!(paragraph.target_ratio.unwrap() > TARGET_PARAGRAPH_RATIO);
        assert!(!paragraph.is_target_language);
        assert!(paragraph.should_translate);
    }

    #[test]
    fn english_paragraphs_not_target_for_zh() {
        let text = "This is plain English text with no Chinese content.\n";
        let plan = analyze_document_language(text, "zh");
        for section in plan
            .sections
            .iter()
            .filter(|s| s.kind == SectionKind::Paragraph)
        {
            assert!(!section.is_target_language);
            assert!(section.should_translate);
        }
    }

    // ── build_document_translation_plan ──────────────────────────────────────

    #[test]
    fn all_paragraphs_marked_for_translation() {
        let text = "Paragraph one.\n\nParagraph two.\n";
        let plan = build_document_translation_plan(text, "zh");
        assert!(plan
            .sections
            .iter()
            .filter(|s| s.kind == SectionKind::Paragraph)
            .all(|s| s.should_translate));
    }

    #[test]
    fn translate_all_paragraphs_method() {
        let text = "Foo.\n\nBar.\n";
        let plan = analyze_document_language(text, "zh").translate_all_paragraphs();
        assert!(plan
            .sections
            .iter()
            .filter(|s| s.kind == SectionKind::Paragraph)
            .all(|s| s.should_translate));
    }

    #[test]
    fn document_plans_preserve_canonical_target_codes() {
        assert_eq!(
            analyze_document_language("text", "zh_tw").target_lang,
            "zh-Hant"
        );
    }
}
