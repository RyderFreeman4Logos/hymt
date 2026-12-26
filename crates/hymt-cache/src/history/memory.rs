//! Exact reverse lookup of complete output and paragraph occurrences.
use std::collections::HashMap;
use std::fs;
use std::ops::Range;
use std::os::unix::fs::{MetadataExt, PermissionsExt};

use rusqlite::{params, TransactionBehavior};
use sha2::{Digest, Sha256};

use super::{CacheError, HistoryDB};

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS memory_texts (
    digest BLOB PRIMARY KEY,
    body TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS memory_pairs (
    id INTEGER PRIMARY KEY,
    scope TEXT NOT NULL,
    source_lang TEXT NOT NULL,
    target_lang TEXT NOT NULL,
    source_hash BLOB NOT NULL,
    output_hash BLOB NOT NULL,
    layout BLOB NOT NULL,
    stdout_lf INTEGER NOT NULL,
    UNIQUE(output_hash, scope, source_lang, target_lang, source_hash, layout)
);
CREATE TABLE IF NOT EXISTS memory_spans (
    pair_id INTEGER NOT NULL,
    source_start INTEGER NOT NULL,
    source_end INTEGER NOT NULL,
    output_start INTEGER NOT NULL,
    output_end INTEGER NOT NULL,
    prefix BLOB NOT NULL,
    PRIMARY KEY(pair_id, output_start)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS memory_prefix ON memory_spans(prefix, output_end, pair_id);";

const PREFIX_BYTES: usize = 16;

/// Corresponding complete paragraph bodies, measured in UTF-8 bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TranslationSpan {
    pub source_bytes: Range<usize>,
    pub output_bytes: Range<usize>,
}

fn digest(text: &str) -> [u8; 32] {
    Sha256::digest(text).into()
}

fn invalid() -> CacheError {
    CacheError::InvalidArg("invalid translation memory record".into())
}

// SQLite creates new sidecars with the main file's mode, but may reuse older ones.
fn protect_history(path: &std::path::Path) -> Result<(), CacheError> {
    let path = path.canonicalize()?;
    let uid = fs::metadata("/proc/self")?.uid();
    for suffix in ["", "-journal", "-wal", "-shm"] {
        let mut file = path.as_os_str().to_owned();
        file.push(suffix);
        let metadata = match fs::symlink_metadata(&file) {
            Ok(m) => m,
            Err(e) if !suffix.is_empty() && e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e.into()),
        };
        if !metadata.is_file() || metadata.uid() != uid || metadata.nlink() != 1 {
            return Err(CacheError::InvalidArg(
                "history and SQLite sidecars must be private user-owned files".into(),
            ));
        }
        if metadata.mode() & 0o077 != 0 {
            fs::set_permissions(&file, fs::Permissions::from_mode(0o600))?;
        }
    }
    Ok(())
}

fn layout(source: &str, output: &str, spans: &[TranslationSpan]) -> Result<[u8; 32], CacheError> {
    let mut hash = Sha256::new();
    let mut last = (0, 0);
    for span in spans {
        let src = &span.source_bytes;
        let dst = &span.output_bytes;
        let original = source.get(src.clone()).ok_or_else(invalid)?;
        let translated = output.get(dst.clone()).ok_or_else(invalid)?;
        if src.start < last.0
            || dst.start < last.1
            || original.trim().is_empty()
            || translated.trim().is_empty()
        {
            return Err(invalid());
        }
        for n in [src.start, src.end, dst.start, dst.end] {
            hash.update((n as u64).to_le_bytes());
        }
        last = (src.end, dst.end);
    }
    Ok(hash.finalize().into())
}

enum Lookup {
    Missing,
    Ambiguous,
    Unique(String),
}

impl HistoryDB {
    /// Private namespace for reverse lookup only. A missing identity disables it.
    #[must_use]
    pub fn with_memory_scope(mut self, scope: &str) -> Self {
        self.memory_scope = scope.to_owned();
        self
    }

    /// Indicate that this invocation publishes to newline-framed stdout.
    #[must_use]
    pub fn with_stdout_framing(mut self, enabled: bool) -> Self {
        self.stdout_framing = enabled;
        self
    }

    pub fn stdout_framing(&self) -> bool {
        self.stdout_framing
    }

    /// Record a completed translation. Only actual stdout framing licenses the extra LF.
    pub fn remember_translation(
        &self,
        source: &str,
        output: &str,
        source_lang: &str,
        target_lang: &str,
        spans: &[TranslationSpan],
        stdout_extra_lf: bool,
    ) -> Result<(), CacheError> {
        if self.memory_scope.trim().is_empty()
            || source_lang == target_lang
            || [source, output, source_lang, target_lang]
                .iter()
                .any(|s| s.trim().is_empty())
        {
            return Ok(());
        }
        let layout = layout(source, output, spans)?;
        let source_hash = digest(source);
        let output_hash = digest(output);
        let mut conn = self.connect_create()?;
        protect_history(&self.path)?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch(SCHEMA)?;
        for (hash, text) in [(source_hash, source), (output_hash, output)] {
            tx.execute(
                "INSERT INTO memory_texts VALUES (?1, ?2) ON CONFLICT(digest) DO NOTHING",
                params![hash, text],
            )?;
        }
        let pair: i64 = tx.query_row(
            "INSERT INTO memory_pairs (scope, source_lang, target_lang, source_hash, output_hash, layout, stdout_lf)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT DO UPDATE SET stdout_lf=max(stdout_lf, excluded.stdout_lf)
             RETURNING id",
            params![self.memory_scope, source_lang, target_lang, source_hash, output_hash,
                    layout, stdout_extra_lf && !output.ends_with('\n')],
            |r| r.get(0),
        )?;
        {
            let mut insert = tx.prepare(
                "INSERT INTO memory_spans VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(pair_id, output_start) DO NOTHING",
            )?;
            for span in spans {
                let src = &span.source_bytes;
                let dst = &span.output_bytes;
                let prefix =
                    &output.as_bytes()[dst.start..output.len().min(dst.start + PREFIX_BYTES)];
                insert.execute(params![
                    pair, src.start, src.end, dst.start, dst.end, prefix
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Return the only original byte sequence consistent with every exact match.
    pub fn restore_translation(
        &self,
        text: &str,
        input_lang: &str,
        target_lang: &str,
    ) -> Result<Option<String>, CacheError> {
        Ok(match self.lookup(text, input_lang, target_lang)? {
            Lookup::Unique(source) => Some(source),
            Lookup::Missing | Lookup::Ambiguous => None,
        })
    }

    /// Only a genuine miss can justify overriding the language detector.
    pub fn prefer_opposite_target(&self, text: &str, guess: &str, other: &str) -> bool {
        matches!(self.lookup(text, guess, other), Ok(Lookup::Unique(_)))
            && matches!(self.lookup(text, other, guess), Ok(Lookup::Missing))
    }

    fn lookup(
        &self,
        text: &str,
        input_lang: &str,
        target_lang: &str,
    ) -> Result<Lookup, CacheError> {
        if self.memory_scope.trim().is_empty()
            || text.trim().is_empty()
            || input_lang.trim().is_empty()
            || input_lang == target_lang
            || target_lang.trim().is_empty()
        {
            return Ok(Lookup::Missing);
        }
        let Some(mut conn) = self.connect_if_exists()? else {
            return Ok(Lookup::Missing);
        };
        let tx = conn.transaction()?;
        if !tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='memory_pairs')",
            [],
            |r| r.get::<_, bool>(0),
        )? {
            return Ok(Lookup::Missing);
        }
        // A short selection may end before its stored prefix does.
        let prefix = &text.as_bytes()[..text.len().min(PREFIX_BYTES)];
        let mut upper = [0xff; PREFIX_BYTES];
        upper[..prefix.len()].copy_from_slice(prefix);
        let mut candidates = tx.prepare(
            "SELECT p.id, p.source_hash, p.output_hash, p.layout, p.stdout_lf, s.body, o.body
             FROM memory_pairs p
             LEFT JOIN memory_texts s ON s.digest=p.source_hash
             LEFT JOIN memory_texts o ON o.digest=p.output_hash
             WHERE p.scope=?1 AND p.source_lang=?2 AND p.target_lang=?3 AND p.id IN (
                 SELECT id FROM memory_pairs WHERE scope=?1 AND source_lang=?2 AND target_lang=?3
                     AND output_hash IN (?4, ?5)
                 UNION SELECT pair_id FROM memory_spans WHERE prefix BETWEEN ?6 AND ?7
                     AND output_end-output_start<=?8
             )",
        )?;
        let mut rows = candidates.query(params![
            self.memory_scope,
            target_lang,
            input_lang,
            digest(text),
            text.strip_suffix('\n').map(digest),
            prefix,
            upper,
            text.len()
        ])?;
        let mut paragraphs = tx.prepare(
            "SELECT source_start, source_end, output_start, output_end FROM memory_spans
             WHERE pair_id=?1 ORDER BY output_start",
        )?;
        let mut result = None;
        while let Some(row) = rows.next()? {
            let source: String = row.get(5)?;
            let output: String = row.get(6)?;
            let spans = paragraphs
                .query_map([row.get::<_, i64>(0)?], |r| {
                    Ok(TranslationSpan {
                        source_bytes: r.get(0)?..r.get(1)?,
                        output_bytes: r.get(2)?..r.get(3)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            if digest(&source) != row.get::<_, [u8; 32]>(1)?
                || digest(&output) != row.get::<_, [u8; 32]>(2)?
                || layout(&source, &output, &spans)? != row.get::<_, [u8; 32]>(3)?
            {
                return Err(invalid());
            }
            let mut accept = |candidate: &str| {
                result.get_or_insert_with(|| candidate.to_owned()).as_str() == candidate
            };
            if (output == text
                || (row.get::<_, bool>(4)? && text.strip_suffix('\n') == Some(output.as_str())))
                && !accept(&source)
            {
                return Ok(Lookup::Ambiguous);
            }
            // Assembly may change blank separators. Unindexed literal bytes must agree.
            let mut starts = HashMap::new();
            let mut last = (0, 0);
            for span in spans {
                let src = span.source_bytes;
                let dst = span.output_bytes;
                let original_gap = &source[last.0..src.start];
                let translated_gap = &output[last.1..dst.start];
                if original_gap != translated_gap
                    && !(original_gap.trim().is_empty() && translated_gap.trim().is_empty())
                {
                    starts.clear();
                }
                starts.insert(dst.start, src.start);
                last = (src.end, dst.end);
                let Some(start) = dst.end.checked_sub(text.len()) else {
                    continue;
                };
                let Some(&from) = starts.get(&start) else {
                    continue;
                };
                if &output[start..dst.end] == text && !accept(&source[from..src.end]) {
                    return Ok(Lookup::Ambiguous);
                }
            }
        }
        Ok(result.map_or(Lookup::Missing, Lookup::Unique))
    }
}

#[cfg(test)]
mod tests;
