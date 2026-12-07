use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use anyhow::Result;
use clap::Subcommand;
use serde_json::{json, Value};

use hymt_core::config::HotConfig;
use hymt_core::language::resolve_target_language_with_reason;
use hymt_core::language_spec::{
    language_spec_for_profile, language_specs_for_profile, LanguageSpec,
};

const SCHEMA_VERSION: u8 = 1;

#[derive(Subcommand)]
pub(crate) enum LanguageCommand {
    /// Resolve one target from UTF-8 text, a file, or stdin
    Resolve {
        /// Print the versioned JSON response
        #[arg(long = "json", required = true)]
        _json: bool,
        /// Read input from this UTF-8 file
        #[arg(long, conflicts_with = "text")]
        file: Option<PathBuf>,
        /// Text words to join with spaces. Reads stdin if omitted with --file absent.
        text: Vec<String>,
    },
    /// List the targets accepted by the active model profile
    List {
        /// Print the versioned JSON response
        #[arg(long = "json", required = true)]
        _json: bool,
    },
}

impl LanguageCommand {
    pub(crate) fn run(&self, explicit: Option<&str>, named: Option<&str>) -> Result<()> {
        let Ok((config, profile)) = HotConfig::for_profile(named).and_then(|config| {
            let profile = config.model_profile()?;
            Ok((config, profile))
        }) else {
            return report_error("config_error", "could not load hymt configuration");
        };

        match self {
            Self::List { .. } => write_json(json!({
                "schema_version": SCHEMA_VERSION,
                "profile": profile.id(),
                "languages": language_specs_for_profile(profile)
                    .iter().map(language_metadata).collect::<Vec<_>>(),
            })),
            Self::Resolve { file, text, .. } => {
                let source = match read_text(file.as_deref(), text) {
                    Ok(source) => source,
                    Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                        return report_error("invalid_utf8", "language input must be UTF-8");
                    }
                    Err(_) => {
                        return report_error("input_read_failed", "could not read language input")
                    }
                };
                let primary = config.primary_lang();
                let secondary = config.secondary_lang();
                let result = resolve_target_language_with_reason(
                    &source,
                    explicit.unwrap_or_default(),
                    &primary,
                    &secondary,
                    explicit.is_some(),
                );
                let Ok(target) = language_spec_for_profile(&result.target, profile) else {
                    return report_error(
                        "unsupported_language",
                        "target is unsupported for the active profile; see hymt language list --json",
                    );
                };
                write_json(json!({
                    "schema_version": SCHEMA_VERSION,
                    "profile": profile.id(),
                    "primary": primary,
                    "secondary": secondary,
                    "target": language_metadata(target),
                    "reason": result.reason,
                    "uncertain": result.uncertain,
                }))
            }
        }
    }
}

fn read_text(file: Option<&Path>, words: &[String]) -> io::Result<String> {
    if let Some(file) = file {
        std::fs::read_to_string(file)
    } else if words.is_empty() {
        let mut text = String::new();
        io::stdin().read_to_string(&mut text)?;
        Ok(text)
    } else {
        Ok(words.join(" "))
    }
}

fn language_metadata(spec: &LanguageSpec) -> Value {
    json!({
        "code": spec.canonical_code,
        "file_suffix": spec.output_suffix,
        "display_name": spec.english_name,
    })
}

pub(crate) fn invalid_arguments() -> Result<()> {
    report_error(
        "invalid_arguments",
        "invalid arguments; see hymt language --help",
    )
}

fn report_error(code: &str, message: &str) -> Result<()> {
    write_json(json!({
        "schema_version": SCHEMA_VERSION,
        "error": {"code": code, "message": message},
    }))?;
    anyhow::bail!("{message}")
}

fn write_json(body: Value) -> Result<()> {
    Ok(writeln!(io::stdout().lock(), "{body}")?)
}
