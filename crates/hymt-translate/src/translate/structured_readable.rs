//! Translate a reading copy without sending the surrounding document syntax.

mod document;
mod yaml_input;

use super::{structured_toml::translate_structured_texts, TranslationCtx};
use anyhow::Result;
use document::ReadableDocument;
use hymt_core::templates::{PromptOpts, TemplateType};
use std::collections::BTreeSet;

/// Same-format reading copy of YAML, TOML, or JSON with localized keys and strings.
pub struct ReadableConfigTranslation<'a> {
    source: &'a str,
    document: ReadableDocument,
    strings: BTreeSet<String>,
}

impl<'a> ReadableConfigTranslation<'a> {
    /// Parse and select text before contacting a backend. The source file extension
    /// selects the input and output format.
    pub fn new(source: &'a str, extension: &str) -> Result<Self> {
        let document = ReadableDocument::parse(source, extension)?;
        let strings = document.strings();
        Ok(Self {
            source,
            document,
            strings,
        })
    }

    /// Whether the original bytes can be returned without inference.
    pub fn is_empty(&self) -> bool {
        self.strings.is_empty()
    }

    /// Translate each distinct string once. Preserve the data structure and
    /// scalar types while allowing the serializer to normalize formatting.
    pub async fn translate(
        self,
        target_lang: &str,
        template: &TemplateType,
        opts: &PromptOpts,
        ctx: &TranslationCtx<'_>,
    ) -> Result<String> {
        if self.is_empty() {
            return Ok(self.source.to_owned());
        }
        let translated = translate_structured_texts(
            self.strings.iter().map(|text| (None, text.as_str())),
            target_lang,
            template,
            opts,
            ctx,
        )
        .await?;
        self.document
            .render(&self.strings.into_iter().zip(translated).collect())
    }
}
