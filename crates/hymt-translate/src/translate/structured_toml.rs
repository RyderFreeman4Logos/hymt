//! Translate explicitly selected TOML values using the original file as the output skeleton.

use super::{
    effective_document_translation_policy, plan_translation_input, prepare_invocation,
    translate_text_planned, PlanningPolicy, TranslationCtx,
};
use anyhow::{anyhow, bail, ensure, Context, Result};
use futures_util::{stream, StreamExt, TryStreamExt};
use hymt_core::completeness::{preserved_placeholder_ranges, structured_url_ranges};
use hymt_core::templates::{PromptOpts, TemplateType};
use pulldown_cmark::{Event, Parser, Tag, TagEnd};
use std::{cmp::Reverse, collections::BTreeMap, ops::Range};
use toml_edit::{ImDocument, Item, Value};

/// Validated plan for translating string values selected by exact JSON Pointers.
pub struct TomlTranslation<'a> {
    source: &'a str,
    fields: Vec<Field>,
}

struct Field {
    path: String,
    span: Range<usize>,
    text: String,
}

impl<'a> TomlTranslation<'a> {
    /// Parse every selection before preparing a backend. Duplicate positions and
    /// non-string targets are errors. Empty string values require no inference.
    pub fn new(source: &'a str, paths: &[String]) -> Result<Self> {
        let doc = ImDocument::parse(source).map_err(|error| {
            if let Some(span) = error.span() {
                anyhow!("invalid TOML at byte {}", span.start)
            } else {
                anyhow!("invalid TOML")
            }
        })?;
        let mut fields = Vec::with_capacity(paths.len());
        for path in paths {
            let value = resolve(doc.as_item(), path)?;
            let text = value
                .as_str()
                .with_context(|| format!("TOML field {path:?} must be a string"))?;
            let span = value
                .span()
                .filter(|span| source.get(span.clone()).is_some())
                .with_context(|| format!("TOML field {path:?} has no source range"))?;
            fields.push(Field {
                path: path.clone(),
                span,
                text: text.to_owned(),
            });
        }
        fields.sort_unstable_by_key(|field| field.span.start);
        for pair in fields.windows(2) {
            if let [first, second] = pair {
                ensure!(
                    first.span.end <= second.span.start,
                    "duplicate TOML field selection {:?}",
                    second.path
                );
            }
        }
        fields.retain(|field| !field.text.trim().is_empty());
        Ok(Self { source, fields })
    }

    /// Whether the validated plan can return the input without inference.
    pub fn is_empty(&self) -> bool {
        self.fields.is_empty()
    }

    /// Translate all selected values on a single backend snapshot and build a
    /// document only after every field passes its mechanical checks. Intermediate
    /// results bypass caches and history because they have not passed assembly.
    pub async fn translate(
        &self,
        target_lang: &str,
        template: &TemplateType,
        opts: &PromptOpts,
        ctx: &TranslationCtx<'_>,
    ) -> Result<String> {
        if self.is_empty() {
            return Ok(self.source.to_owned());
        }
        let translations = translate_structured_texts(
            self.fields
                .iter()
                .map(|field| (Some(field.path.as_str()), field.text.as_str())),
            target_lang,
            template,
            opts,
            ctx,
        )
        .await?;
        self.render(&translations)
    }

    fn render(&self, translations: &[String]) -> Result<String> {
        ensure!(
            translations.len() == self.fields.len(),
            "missing TOML field translations"
        );
        let mut output = String::with_capacity(self.source.len());
        let mut end = 0;
        for (field, translated) in self.fields.iter().zip(translations) {
            output.push_str(&self.source[end..field.span.start]);
            if translated == &field.text {
                output.push_str(&self.source[field.span.clone()]);
            } else {
                output.push_str(&Value::from(translated.as_str()).to_string());
            }
            end = field.span.end;
        }
        output.push_str(&self.source[end..]);
        let parsed = ImDocument::parse(output.as_str())
            .map_err(|_| anyhow!("reassembled TOML is invalid"))?;
        for (field, translated) in self.fields.iter().zip(translations) {
            ensure!(
                resolve(parsed.as_item(), &field.path)?.as_str() == Some(translated.as_str()),
                "reassembled TOML field {:?} changed during encoding",
                field.path
            );
        }
        Ok(output)
    }
}

/// Translate fields concurrently while preserving the input order of results and errors.
pub(super) async fn translate_structured_texts<'a>(
    strings: impl IntoIterator<Item = (Option<&'a str>, &'a str)>,
    target_lang: &str,
    template: &TemplateType,
    opts: &PromptOpts,
    ctx: &TranslationCtx<'_>,
) -> Result<Vec<String>> {
    let client = ctx
        .client
        .with_cache_bypass(true)
        .with_deferred_preflight(true);
    let uncached = TranslationCtx {
        client: &client,
        cache_enabled: false,
        ..*ctx
    };
    let (config, client) = prepare_invocation(&uncached).await?;
    let invocation = TranslationCtx {
        config: &config,
        client: &client,
        ..uncached
    };
    let mut opts = opts.clone();
    opts.warn_only_completeness = Some(false);
    let document = effective_document_translation_policy(&opts, invocation.config);
    let translate = |(index, (path, text))| {
        let invocation = &invocation;
        let opts = &opts;
        async move {
            let label = match path {
                Some(path) => format!("TOML field {path:?}"),
                None => format!("structured string {}", index + 1),
            };
            let plan = plan_translation_input(
                text,
                target_lang,
                invocation.config,
                invocation.segmenter,
                template,
                opts,
                PlanningPolicy {
                    document,
                    keep_field_placeholder_context: true,
                },
            )
            .with_context(|| format!("planning {label}"))?;
            let result =
                translate_text_planned(text, target_lang, template, opts, invocation, plan, false)
                    .await
                    .with_context(|| format!("translating {label}"))?;
            ensure!(!result.is_completeness_degraded(), "incomplete {label}");
            validate_structured_text(&label, text, &result.text)?;
            Ok(result.text)
        }
    };
    stream::iter(strings.into_iter().enumerate().map(translate))
        .buffered(client.concurrency())
        .try_collect()
        .await
}

fn resolve<'a>(mut item: &'a Item, path: &str) -> Result<&'a Value> {
    let components = path
        .strip_prefix('/')
        .with_context(|| format!("TOML field path {path:?} must begin with '/'"))?;
    for component in components.split('/') {
        let key = decode_component(component)
            .with_context(|| format!("invalid TOML field path {path:?}"))?;
        item = if item.is_array() || item.is_array_of_tables() {
            ensure!(
                !key.is_empty()
                    && key.bytes().all(|byte| byte.is_ascii_digit())
                    && (key.len() == 1 || !key.starts_with('0')),
                "invalid array index in TOML field path {path:?}"
            );
            key.parse::<usize>().ok().and_then(|index| item.get(index))
        } else {
            item.get(key.as_str())
        }
        .with_context(|| format!("unknown TOML field {path:?}"))?;
    }
    item.as_value()
        .with_context(|| format!("TOML field {path:?} must be a string"))
}

fn decode_component(component: &str) -> Result<String> {
    let mut decoded = String::with_capacity(component.len());
    let mut characters = component.chars();
    while let Some(character) = characters.next() {
        decoded.push(match character {
            '~' => match characters.next() {
                Some('0') => '~',
                Some('1') => '/',
                _ => bail!("invalid JSON Pointer escape"),
            },
            character => character,
        });
    }
    Ok(decoded)
}

fn validate_structured_text(label: &str, source: &str, translation: &str) -> Result<()> {
    ensure!(
        source == translation
            || (protected_values(source) == protected_values(translation)
                && protected_markdown_urls(source) == protected_markdown_urls(translation)),
        "protected URLs or placeholders changed in {label}"
    );
    Ok(())
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum MarkdownUrl {
    Destination(String),
    InlineCode(String),
}

fn protected_markdown_urls(text: &str) -> BTreeMap<MarkdownUrl, usize> {
    let mut counts = BTreeMap::new();
    for event in Parser::new(text) {
        let literal = match event {
            Event::Start(Tag::Link { dest_url, .. } | Tag::Image { dest_url, .. }) => {
                MarkdownUrl::Destination(dest_url.into_string())
            }
            // Code spans give literal URL punctuation a parser-owned boundary.
            Event::Code(code) if code.contains("https://") || code.contains("http://") => {
                MarkdownUrl::InlineCode(code.into_string())
            }
            _ => continue,
        };
        *counts.entry(literal).or_default() += 1;
    }
    counts
}

pub(super) fn is_placeholder_prose(text: &str) -> bool {
    let ranges = field_placeholder_ranges(text);
    if ranges.is_empty() {
        return false;
    }
    let mut start = 0;
    let mut has_prose = false;
    for range in ranges
        .into_iter()
        .chain(std::iter::once(text.len()..text.len()))
    {
        let gap = &text[start..range.start];
        if gap.contains(['|', '$', '\\', '{', '}']) {
            return false;
        }
        has_prose |= gap.chars().any(char::is_alphabetic);
        start = range.end;
    }
    has_prose
        && !super::has_unparsed_link_syntax(text)
        && Parser::new(text).all(|event| {
            matches!(
                event,
                Event::Start(Tag::Paragraph)
                    | Event::End(TagEnd::Paragraph)
                    | Event::Text(_)
                    | Event::SoftBreak
                    | Event::HardBreak
            )
        })
}

fn field_placeholder_ranges(text: &str) -> Vec<Range<usize>> {
    let mut ranges = preserved_placeholder_ranges(text);
    let mut offset = 0;
    // An outer literal brace can hide an inner identifier from Markdown ownership.
    for piece in text.split_inclusive('}') {
        if let Some(open) = piece.rfind('{') {
            ranges.extend(
                preserved_placeholder_ranges(&piece[open..])
                    .into_iter()
                    .map(|span| offset + open + span.start..offset + open + span.end),
            );
        }
        offset += piece.len();
    }
    ranges.sort_unstable_by_key(|span| (span.start, Reverse(span.end)));
    let mut retained_end = 0;
    ranges.retain_mut(|span| {
        if span.start < retained_end {
            return false;
        }
        retained_end = span.end;
        if span.start > 0 && text.as_bytes().get(span.start - 1) == Some(&b'$') {
            span.start -= 1;
        }
        true
    });
    ranges
}

fn protected_values(text: &str) -> BTreeMap<&str, usize> {
    let mut counts = BTreeMap::new();
    for span in field_placeholder_ranges(text)
        .into_iter()
        .chain(structured_url_ranges(text))
    {
        *counts.entry(&text[span]).or_default() += 1;
    }
    counts
}

#[cfg(test)]
mod tests {
    use super::*;

    fn validate_field(field: &Field, translation: &str) -> Result<()> {
        validate_structured_text(&field.path, &field.text, translation)
    }

    #[test]
    fn structured_toml_preserves_the_full_url_in_inline_code() {
        for code in [
            "https://example.test/status!",
            "curl https://example.test/status!",
        ] {
            let source = format!("Open `{code}` now.");
            let valid = format!("Ouvrez `{code}` maintenant.");
            assert!(validate_structured_text("message", &source, &valid).is_ok());
            assert!(validate_structured_text("message", &source, &valid.replace('!', "")).is_err());
        }
    }

    #[test]
    fn structured_toml_keeps_link_destinations_separate_from_code_urls() {
        let source = "See [guide](https://a.test) and `https://b.test`.";
        let valid = "Voir [le guide](https://a.test) et `https://b.test`.";
        let swapped = "Voir [le guide](https://b.test) et `https://a.test`.";
        assert!(validate_structured_text("message", source, valid).is_ok());
        assert!(validate_structured_text("message", source, swapped).is_err());
    }

    #[test]
    fn structured_toml_preserves_explicit_quoted_url_suffix() {
        let source = r#"message = 'On the 10" screen, visit "https://example.test/alerts!" now.'"#;
        let plan = TomlTranslation::new(source, &["/message".to_owned()]).unwrap();
        let field = &plan.fields[0];
        assert!(validate_field(
            field,
            "Visitez « https://example.test/alerts! » maintenant !"
        )
        .is_ok());
        assert!(validate_field(
            field,
            r#"Visitez "https://example.test/alerts" maintenant !"#
        )
        .is_err());

        let source = "See *guide* at 'https://example.test/o'brien!' now.";
        let valid = "Lisez *guide* à « https://example.test/o'brien! » maintenant.";
        let chinese = "请打开‘https://example.test/o'brien!’，然后继续。";
        let invalid = "Lisez *guide* à « https://example.test/o'brien » maintenant.";
        assert!(validate_structured_text("message", source, valid).is_ok());
        assert!(validate_structured_text("message", source, chinese).is_ok());
        let chinese = "打开‘https://example.test/o'brien!’即可查看。";
        let dropped_suffix = "打开‘https://example.test/o'brien’即可查看。";
        assert!(validate_structured_text("message", source, chinese).is_ok());
        assert!(validate_structured_text("message", source, dropped_suffix).is_err());
        assert!(validate_structured_text("message", source, invalid).is_err());

        let source = "See 'https://example.test/a!' and 'https://example.test/b?'";
        let chinese = "请打开‘https://example.test/a!’和‘https://example.test/b?’。";
        let dropped_second = "请打开‘https://example.test/a!’。";
        assert!(validate_structured_text("message", source, chinese).is_ok());
        assert!(validate_structured_text("message", source, dropped_second).is_err());

        let source = "Open 'https://example.test/a!' beside the 'Help' label.";
        for chinese in [
            "打开‘https://example.test/a!’旁的‘帮助’。",
            "打开'https://example.test/a!'旁的'帮助'。",
            "打开‘https://example.test/a!’,再试。",
        ] {
            assert!(validate_structured_text("message", source, chinese).is_ok());
            assert!(
                validate_structured_text("message", source, &chinese.replace('!', "")).is_err()
            );
        }
        let source = "打开'https://example.test/a!'旁的'帮助'。";
        for valid in [
            "Open 'https://example.test/a!' beside 'Help'.",
            "参照'https://example.test/a!'の'ヘルプ'。",
        ] {
            assert!(validate_structured_text("message", source, valid).is_ok());
        }
        assert!(validate_structured_text(
            "message",
            "Open 'https://example.test/o' now.",
            "打开'https://example.test/o'布莱恩'。"
        )
        .is_err());

        let source = "Open 'https://example.test/a!'—then continue.";
        assert!(
            validate_structured_text("message", source, "打开‘https://example.test/a!’。").is_ok()
        );

        let source = r#"She wrote, "Visit https://example.test"."#;
        for valid in [
            "彼女は「詳細は https://example.test」と書いた。",
            "她写道：“请访问 https://example.test”，然后离开。",
            "Elle a écrit « Voir https://example.test».",
            "Er schrieb „Siehe https://example.test“ und ging.",
            "She said, ‘Don’t visit https://example.test’.",
            "She said, 'Don't visit https://example.test'.",
            "She said, “Please\nvisit https://example.test”.",
        ] {
            assert!(
                validate_structured_text("message", source, valid).is_ok(),
                "{valid}"
            );
        }
        assert!(validate_structured_text(
            "message",
            r#"She wrote, "Visit https://example.test/o’brien"."#,
            "她写道：‘请访问 https://example.test/o’brien’然后离开。"
        )
        .is_ok());
        let double_quoted = "See “Students’ guide at https://example.test”";
        let single_quoted = "See ‘Students’ guide at https://example.test’";
        assert!(validate_structured_text("message", double_quoted, single_quoted).is_ok());
        assert!(validate_structured_text("message", single_quoted, double_quoted).is_ok());

        let source = r#"Visit "https://example.test/a!"."#;
        for valid in [
            "参照「https://example.test/a!」。",
            "参照『https://example.test/a!』。",
            "Siehe „https://example.test/a!“.",
            "Siehe ‚https://example.test/a!‘.",
            "Zobacz „https://example.test/a!”.",
        ] {
            assert!(
                validate_structured_text("message", source, valid).is_ok(),
                "{valid}"
            );
            assert!(validate_structured_text("message", valid, &valid.replace('!', "")).is_err());
        }

        let source = "Open 'https://example.test/o!' and “https://example.test/o!'布莱恩!”";
        for chinese in [
            "打开'https://example.test/o!'布莱恩!'和'https://example.test/o!'。",
            "打开'https://example.test/o!'和 'https://example.test/o!'布莱恩!'。",
        ] {
            assert!(
                validate_structured_text("message", source, chinese).is_ok(),
                "{chinese}"
            );
        }
        let source = r#"See "https://example.test/「東京」/guide" now."#;
        for valid in [
            "Voir «https://example.test/「東京」/guide».",
            "参照「https://example.test/「東京」/guide」。",
        ] {
            assert!(validate_structured_text("message", source, valid).is_ok());
            let changed = valid.replace("/guide", "/wrong");
            assert!(validate_structured_text("message", source, &changed).is_err());
            assert!(validate_structured_text("message", valid, &changed).is_err());
        }

        let source =
            "Select 'Settings' then visit https://example.test/items?$filter=Color%20eq%20'Red'";
        let french = "Choisissez «Paramètres» puis ouvrez https://example.test/items?$filter=Color%20eq%20'Red'";
        assert!(validate_structured_text("message", source, french).is_ok());
        assert!(
            validate_structured_text("message", source, source.trim_end_matches('\'')).is_err()
        );

        let source = "Students' guides use https://example.test/items?$filter=Color%20eq%20'Red'";
        let french = "Les guides utilisent https://example.test/items?$filter=Color%20eq%20'Red'";
        assert!(validate_structured_text("message", source, french).is_ok());
        assert!(
            validate_structured_text("message", source, source.trim_end_matches('\'')).is_err()
        );

        let possessive = "See 'Students' guide at https://example.test'.";
        let french = "Voir «Guide étudiant à https://example.test».";
        assert!(validate_structured_text("message", possessive, french).is_ok());
        assert!(validate_structured_text("message", french, possessive).is_ok());

        let source = "The '90s archive uses https://example.test/items?$filter=Color%20eq%20'Red'";
        let french = "Les archives utilisent https://example.test/items?$filter=Color%20eq%20'Red'";
        assert!(validate_structured_text("message", source, french).is_ok());
        assert!(
            validate_structured_text("message", source, source.trim_end_matches('\'')).is_err()
        );
        let source = source.replace("'Red'", "'O''Reilly'");
        let french = french.replace("'Red'", "'O''Reilly'");
        assert!(validate_structured_text("message", &source, &french).is_ok());
        assert!(
            validate_structured_text("message", &source, source.trim_end_matches('\'')).is_err()
        );

        for value in ["'Red'", "'O''Reilly'", "''"] {
            let english = format!("Open 'https://example.test/items?name={value}' now.");
            let french = format!("Ouvrez «https://example.test/items?name={value}» maintenant.");
            let chinese = format!("打开'https://example.test/items?name={value}'即可。\n");
            for valid in [&english, &chinese] {
                assert!(
                    validate_structured_text("message", valid, &french).is_ok(),
                    "{valid}"
                );
                assert!(
                    validate_structured_text("message", &french, valid).is_ok(),
                    "{valid}"
                );
                let truncated = french.replace("'»", "»");
                assert!(validate_structured_text("message", valid, &truncated).is_err());
            }
        }

        let source = "See *'https://example.test/alerts!'* now.";
        let valid = "Lisez *« https://example.test/alerts! »* maintenant.";
        assert!(validate_structured_text("message", source, valid).is_ok());

        let source = "Read *‘ https://example.test/alerts! ’* now.";
        let invalid = "Lire *‘ https://example.test/alerts ’* maintenant.";
        assert!(validate_structured_text("message", source, invalid).is_err());
    }

    #[test]
    fn structured_toml_distinguishes_nested_placeholders_from_url_delimiters() {
        let source =
            r#"message = 'Use {"name":"{user}"}, {{name}}, and https://example.test/help'"#;
        let plan = TomlTranslation::new(source, &["/message".to_owned()]).unwrap();
        let field = &plan.fields[0];
        assert!(validate_field(
            field,
            r#"Consultez "https://example.test/help" avec {"name":"{user}"} et {{name}}."#,
        )
        .is_ok());
        assert!(validate_field(
            field,
            r#"Consultez "https://example.test/help" avec {"name":"{other}"} et {{name}}."#,
        )
        .is_err());

        let plan = TomlTranslation::new("message = 'Optional'", &["/message".to_owned()]).unwrap();
        validate_field(&plan.fields[0], "").unwrap();
        assert_eq!(plan.render(&[String::new()]).unwrap(), "message = \"\"");
    }

    #[test]
    fn structured_toml_only_keeps_placeholder_context_for_plain_prose() {
        assert!(is_placeholder_prose("Hello ${user}. Review your settings."));
        assert!(!is_placeholder_prose("{user} ${sub} {{who}}"));
        assert!(!is_placeholder_prose("Name | {user} | Count"));
        assert!(!is_placeholder_prose(r"Show \* to {user}"));
        assert!(!is_placeholder_prose("Read $HOME for {user}"));
        assert!(!is_placeholder_prose("Read {settings map} for {user}"));
        assert!(!is_placeholder_prose("Read [the guide] for {user}"));
    }

    #[test]
    fn structured_toml_preserves_original_bytes_outside_translated_literals() {
        let source = "[server]\r\n# keep\r\nhost = 'localhost'\r\nmessage = 'Welcome, ${name}!' # inline\r\ntimeout_ms = 0x5dc";
        let plan = TomlTranslation::new(source, &["/server/message".to_owned()]).unwrap();
        let updated = "Bienvenue, ${name}!\nIl a dit \"oui\".\\ Serveur: élan.\nforged = true";
        validate_field(&plan.fields[0], updated).unwrap();
        let document = plan.render(&[updated.to_owned()]).unwrap();
        assert!(document.starts_with("[server]\r\n# keep\r\nhost = 'localhost'\r\nmessage = "));
        assert!(document.ends_with(" # inline\r\ntimeout_ms = 0x5dc"));
        let parsed = ImDocument::parse(&document).unwrap();
        assert_eq!(
            resolve(parsed.as_item(), "/server/message")
                .unwrap()
                .as_str(),
            Some(updated)
        );
        assert!(resolve(parsed.as_item(), "/server/forged").is_err());
        assert_eq!(
            plan.render(&["Welcome, ${name}!".to_owned()]).unwrap(),
            source
        );
    }

    #[test]
    fn structured_toml_resolves_explicit_string_leaves() {
        let source = "\"a/b\" = { \"x~.é\" = [ 'hi', 'bye' ] }\nmap.01 = 'literal key'\n[[catalog]]\nlabel='Entry'";
        let choices = ["/catalog/0/label", "/map/01", "/a~1b/x~0.é/1"].map(str::to_owned);
        let plan = TomlTranslation::new(source, &choices).unwrap();
        let values: Vec<_> = plan
            .fields
            .iter()
            .map(|field| field.text.as_str())
            .collect();
        assert_eq!(values, ["bye", "literal key", "Entry"]);
        assert!(TomlTranslation::new(source, &[]).unwrap().is_empty());
        assert!(TomlTranslation::new("name = '  '", &["/name".to_owned()])
            .unwrap()
            .is_empty());
        for path in ["", "/a~2b", "/a~1b/x~0.é/01", "/a~1b/x~0.é/+1", "/a~1b"] {
            assert!(
                TomlTranslation::new(source, &[path.to_owned()]).is_err(),
                "{path}"
            );
        }
        let duplicate = ["/map/01", "/map/01"].map(str::to_owned);
        assert!(TomlTranslation::new(source, &duplicate).is_err());
        assert!(TomlTranslation::new("port = 80", &["/port".to_owned()]).is_err());
        assert!(TomlTranslation::new("port =", &[]).is_err());
    }

    #[test]
    fn structured_toml_rejects_marker_loss_duplication_and_mutation() {
        let source = "message = 'Hello ${name}, ${name} at https://example.test/help'";
        let plan = TomlTranslation::new(source, &["/message".to_owned()]).unwrap();
        let field = &plan.fields[0];
        let valid = "Sur https://example.test/help, bonjour ${name}, ${name}!";
        validate_field(field, valid).unwrap();
        for invalid in [
            "",
            "Bonjour ${name} sur https://example.test/help",
            "Bonjour ${name} {name} sur https://example.test/help",
            "Bonjour ${name} ${name} ${name} sur https://example.test/help",
            "Bonjour ${name} ${name} sur https://example.test/else",
        ] {
            assert!(validate_field(field, invalid).is_err(), "{invalid}");
        }
    }
}
