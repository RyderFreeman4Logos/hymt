use std::collections::HashSet;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, Transaction, TransactionBehavior};

use crate::error::CacheError;

mod memory;
pub use memory::TranslationSpan;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS tasks (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    started_at TEXT NOT NULL,
    finished_at TEXT NOT NULL,
    duration_seconds REAL NOT NULL,
    input_tokens INTEGER NOT NULL,
    output_tokens INTEGER NOT NULL,
    segments INTEGER NOT NULL,
    concurrency INTEGER NOT NULL,
    source_lang TEXT,
    target_lang TEXT NOT NULL,
    template_type TEXT NOT NULL,
    model TEXT,
    tokens_per_second REAL NOT NULL,
    input_chars INTEGER NOT NULL,
    output_chars INTEGER NOT NULL,
    output_text TEXT,
    input_hash TEXT,
    config_version INTEGER DEFAULT 1,
    profile_id TEXT NOT NULL DEFAULT '',
    inference_fingerprint TEXT NOT NULL DEFAULT '',
    prompt_schema TEXT NOT NULL DEFAULT '',
    cache_hits INTEGER,
    cold_source_tokens INTEGER,
    counting_source TEXT,
    estimated_seconds REAL
);

CREATE TABLE IF NOT EXISTS segment_cache (
    content_hash TEXT NOT NULL,
    target_lang TEXT NOT NULL,
    template_type TEXT NOT NULL,
    options_hash TEXT NOT NULL DEFAULT '',
    profile_id TEXT NOT NULL DEFAULT '',
    inference_fingerprint TEXT NOT NULL DEFAULT '',
    translated_text TEXT NOT NULL,
    created_at TEXT NOT NULL,
    PRIMARY KEY (content_hash, target_lang, template_type, options_hash, profile_id, inference_fingerprint)
);
";

#[derive(Debug, Clone)]
pub struct TaskRecord {
    pub id: Option<i64>,
    pub started_at: String,
    pub finished_at: String,
    pub duration_seconds: f64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub segments: i64,
    pub concurrency: i64,
    pub source_lang: Option<String>,
    pub target_lang: String,
    pub template_type: String,
    pub model: Option<String>,
    /// Stable endpoint model-profile identifier pinned for this translation.
    pub profile_id: String,
    /// SHA-256 inference identity used to scope every cache entry in this task.
    pub inference_fingerprint: String,
    /// Versioned prompt contract used to render this task's model input.
    pub prompt_schema: String,
    /// Number of segments served from cache; None is legacy/unknown history.
    pub cache_hits: Option<i64>,
    /// Model-visible source tokens, present only for an entirely proven cold run
    /// without application-cache hits or completeness retries. Legacy is unknown.
    pub cold_source_tokens: Option<i64>,
    /// Tokenizer units used by cold_source_tokens (local or approximate).
    pub counting_source: Option<String>,
    /// Forecast frozen before the first request; completion never calibrates itself.
    pub estimated_seconds: Option<f64>,
    pub tokens_per_second: f64,
    pub input_chars: i64,
    pub output_chars: i64,
    pub output_text: Option<String>,
    pub input_hash: Option<String>,
    pub config_version: i64,
}

/// Cache-key dimensions shared by every segment in one translation session.
///
/// The profile ID and inference fingerprint are deliberately part of this scope
/// so results generated with different tokenizers, backend adapters, prompts, or
/// generation defaults cannot collide.
#[derive(Debug, Clone, Copy)]
pub struct SegmentCacheScope<'a> {
    pub target_lang: &'a str,
    pub template_type: &'a str,
    pub options_hash: &'a str,
    pub profile_id: &'a str,
    pub inference_fingerprint: &'a str,
}

/// Identity and counting units required for comparable cold timing observations.
#[derive(Debug, Clone, Copy)]
pub struct EstimateScope<'a> {
    pub target_lang: &'a str,
    pub template_type: &'a str,
    pub profile_id: &'a str,
    pub inference_fingerprint: &'a str,
    pub prompt_schema: &'a str,
    pub config_version: i64,
    pub counting_source: &'a str,
}

#[derive(Debug, Clone)]
pub struct TranslationPreview {
    pub position: usize,
    pub id: i64,
    pub finished_at: String,
    pub target_lang: String,
    pub template_type: String,
    pub output_chars: i64,
    pub preview: String,
}

#[derive(Debug, Clone)]
pub struct PerformanceStats {
    pub count: usize,
    pub avg_tokens_per_second: f64,
    /// Aggregate task throughput divided by its effective historical concurrency.
    pub avg_tokens_per_second_per_slot: f64,
    pub median_tokens_per_second: f64,
    pub p5_tokens_per_second: f64,
    pub p95_tokens_per_second: f64,
    pub avg_output_tokens_per_segment: f64,
    pub total_duration_seconds: f64,
    pub total_input_tokens: i64,
    pub total_output_tokens: i64,
}

#[derive(Debug, Clone)]
pub struct DurationEstimate {
    pub stats: PerformanceStats,
    /// Estimated wall-clock seconds. Always > 0.0 when present.
    pub seconds: f64,
    pub concurrency: i64,
}

pub fn history_path() -> PathBuf {
    home_dir().join(".local/share/hymt/history.db")
}

/// Format a duration (seconds) as a human-readable string, e.g. "2m05s".
pub fn format_duration(seconds: f64) -> String {
    if !seconds.is_finite() || seconds <= 0.0 {
        return "0s".to_owned();
    }
    let total = seconds.round() as u64;
    let hours = total / 3600;
    let minutes = (total % 3600) / 60;
    let secs = total % 60;
    if hours > 0 {
        format!("{}h{:02}m{:02}s", hours, minutes, secs)
    } else if minutes > 0 {
        format!("{}m{:02}s", minutes, secs)
    } else {
        format!("{}s", secs)
    }
}

pub struct HistoryDB {
    path: PathBuf,
    memory_scope: String,
    stdout_framing: bool,
}

impl HistoryDB {
    pub fn new(path: impl AsRef<Path>) -> Self {
        Self {
            path: path.as_ref().to_owned(),
            memory_scope: "local".into(),
            stdout_framing: false,
        }
    }
}

impl Default for HistoryDB {
    fn default() -> Self {
        Self::new(history_path())
    }
}

impl HistoryDB {
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn insert_task(&self, record: &TaskRecord) -> Result<(), CacheError> {
        self.insert_task_with_replay_proof(record, None)
    }

    /// Insert complete output and optional bounded replay evidence in one row.
    pub fn insert_task_with_replay_proof(
        &self,
        record: &TaskRecord,
        proof: Option<(&str, &str)>,
    ) -> Result<(), CacheError> {
        if proof.is_some_and(|(digest, proof)| digest.len() != 64 || proof.len() > 16_384) {
            return Err(CacheError::InvalidArg("invalid replay proof size".into()));
        }
        let conn = self.connect_create()?;
        ensure_schema(&conn)?;
        conn.execute(
            "INSERT INTO tasks (
                started_at, finished_at, duration_seconds,
                input_tokens, output_tokens, segments, concurrency,
                source_lang, target_lang, template_type, model,
                tokens_per_second, input_chars, output_chars,
                output_text, input_hash, config_version, profile_id, inference_fingerprint,
                prompt_schema, cache_hits, cold_source_tokens, counting_source, estimated_seconds, configured_request_digest, replay_proof
             ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24,?25,?26)",
            rusqlite::params![
                record.started_at,
                record.finished_at,
                record.duration_seconds,
                record.input_tokens,
                record.output_tokens,
                record.segments,
                record.concurrency,
                record.source_lang,
                record.target_lang,
                record.template_type,
                record.model,
                record.tokens_per_second,
                record.input_chars,
                record.output_chars,
                record.output_text,
                record.input_hash,
                record.config_version,
                record.profile_id,
                record.inference_fingerprint,
                record.prompt_schema,
                record.cache_hits,
                record.cold_source_tokens,
                record.counting_source,
                record.estimated_seconds,
                proof.map(|(digest, _)| digest),
                proof.map(|(_, proof)| proof),
            ],
        )?;
        Ok(())
    }

    /// Bounded candidates only; the caller must validate all evidence and output.
    pub fn find_replay_candidates(
        &self,
        input_hash: &str,
        configured_digest: &str,
    ) -> Result<Vec<(TaskRecord, String)>, CacheError> {
        let Some(conn) = self.connect_if_exists()? else {
            return Ok(Vec::new());
        };
        ensure_schema(&conn)?;
        let mut statement = conn.prepare(
            "SELECT * FROM tasks WHERE input_hash=?1 AND configured_request_digest=?2
             AND length(CAST(replay_proof AS BLOB)) BETWEEN 1 AND 16384
             AND length(CAST(output_text AS BLOB)) BETWEEN 0 AND 16777216
             ORDER BY id DESC LIMIT 8",
        )?;
        let rows = statement
            .query_map(rusqlite::params![input_hash, configured_digest], |row| {
                Ok((record_from_row(row)?, row.get("replay_proof")?))
            })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    pub fn find_segment_cached(
        &self,
        content_hash: &str,
        scope: SegmentCacheScope<'_>,
    ) -> Result<Option<String>, CacheError> {
        self.find_segment_sequence(std::iter::once(content_hash), scope)
            .map(|rows| rows.and_then(|mut values| values.pop()))
    }

    /// Read a complete ordered run under one connection, preserving repeated segments.
    pub fn find_segment_sequence<'a>(
        &self,
        hashes: impl Iterator<Item = &'a str>,
        scope: SegmentCacheScope<'_>,
    ) -> Result<Option<Vec<String>>, CacheError> {
        use rusqlite::OptionalExtension;
        let conn = match self.connect_if_exists()? {
            Some(c) => c,
            None => return Ok(None),
        };
        ensure_schema(&conn)?;
        let mut query = conn.prepare(
            "SELECT translated_text FROM segment_cache
             WHERE content_hash = ?1 AND target_lang = ?2
               AND template_type = ?3 AND options_hash = ?4 AND profile_id = ?5
               AND inference_fingerprint = ?6
             LIMIT 1",
        )?;
        let mut values = Vec::new();
        for content_hash in hashes {
            let Some(text) = query
                .query_row(
                    rusqlite::params![
                        content_hash,
                        scope.target_lang,
                        scope.template_type,
                        scope.options_hash,
                        scope.profile_id,
                        scope.inference_fingerprint,
                    ],
                    |row| row.get::<_, String>(0),
                )
                .optional()?
            else {
                return Ok(None);
            };
            values.push(text);
        }
        Ok(Some(values))
    }

    /// Remove one invalid cache row only while it still contains the value read.
    ///
    /// The expected value makes structural-cache recovery safe against a
    /// concurrent writer replacing the row with a newer translation.
    pub fn delete_segment_cached_if_matches(
        &self,
        content_hash: &str,
        scope: SegmentCacheScope<'_>,
        expected_translation: &str,
    ) -> Result<bool, CacheError> {
        let conn = match self.connect_if_exists()? {
            Some(c) => c,
            None => return Ok(false),
        };
        ensure_schema(&conn)?;
        let removed = conn.execute(
            "DELETE FROM segment_cache
             WHERE content_hash = ?1 AND target_lang = ?2
               AND template_type = ?3 AND options_hash = ?4 AND profile_id = ?5
               AND inference_fingerprint = ?6 AND translated_text = ?7",
            rusqlite::params![
                content_hash,
                scope.target_lang,
                scope.template_type,
                scope.options_hash,
                scope.profile_id,
                scope.inference_fingerprint,
                expected_translation,
            ],
        )?;
        Ok(removed > 0)
    }

    /// Return the subset of `content_hashes` that exist in the segment cache.
    pub fn find_cached_segment_hashes(
        &self,
        content_hashes: &[&str],
        scope: SegmentCacheScope<'_>,
    ) -> Result<HashSet<String>, CacheError> {
        if content_hashes.is_empty() {
            return Ok(HashSet::new());
        }
        let conn = match self.connect_if_exists()? {
            Some(c) => c,
            None => return Ok(HashSet::new()),
        };
        ensure_schema(&conn)?;

        // Deduplicate while preserving order
        let mut seen = HashSet::new();
        let unique: Vec<&str> = content_hashes
            .iter()
            .copied()
            .filter(|h| seen.insert(*h))
            .collect();

        let mut cached = HashSet::new();
        for chunk in unique.chunks(900) {
            let placeholders = (1..=chunk.len())
                .map(|i| format!("?{}", i))
                .collect::<Vec<_>>()
                .join(", ");
            let tl_idx = chunk.len() + 1;
            let tt_idx = chunk.len() + 2;
            let oh_idx = chunk.len() + 3;
            let profile_idx = chunk.len() + 4;
            let fingerprint_idx = chunk.len() + 5;
            let sql = format!(
                "SELECT content_hash FROM segment_cache
                 WHERE content_hash IN ({placeholders})
                   AND target_lang = ?{tl_idx}
                   AND template_type = ?{tt_idx}
                   AND options_hash = ?{oh_idx}
                   AND profile_id = ?{profile_idx}
                   AND inference_fingerprint = ?{fingerprint_idx}"
            );
            let mut params: Vec<rusqlite::types::Value> = chunk
                .iter()
                .map(|h| rusqlite::types::Value::Text(h.to_string()))
                .collect();
            params.push(rusqlite::types::Value::Text(scope.target_lang.to_owned()));
            params.push(rusqlite::types::Value::Text(scope.template_type.to_owned()));
            params.push(rusqlite::types::Value::Text(scope.options_hash.to_owned()));
            params.push(rusqlite::types::Value::Text(scope.profile_id.to_owned()));
            params.push(rusqlite::types::Value::Text(
                scope.inference_fingerprint.to_owned(),
            ));

            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt
                .query_map(rusqlite::params_from_iter(params), |row| {
                    row.get::<_, String>(0)
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            cached.extend(rows);
        }
        Ok(cached)
    }

    pub fn store_segment_cache(
        &self,
        content_hash: &str,
        scope: SegmentCacheScope<'_>,
        translated_text: &str,
        created_at: &str,
    ) -> Result<(), CacheError> {
        let conn = self.connect_create()?;
        ensure_schema(&conn)?;
        conn.execute(
            "INSERT INTO segment_cache
                 (content_hash, target_lang, template_type, options_hash, profile_id, inference_fingerprint, translated_text, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(content_hash, target_lang, template_type, options_hash, profile_id, inference_fingerprint)
             DO UPDATE SET
                 translated_text = excluded.translated_text,
                 created_at = excluded.created_at",
            rusqlite::params![
                content_hash,
                scope.target_lang,
                scope.template_type,
                scope.options_hash,
                scope.profile_id,
                scope.inference_fingerprint,
                translated_text,
                created_at,
            ],
        )?;
        Ok(())
    }

    pub fn fetch_recent(&self, limit: Option<usize>) -> Result<Vec<TaskRecord>, CacheError> {
        let conn = match self.connect_if_exists()? {
            Some(c) => c,
            None => return Ok(Vec::new()),
        };
        ensure_schema(&conn)?;
        let sql = match limit {
            Some(n) => format!(
                "SELECT * FROM tasks ORDER BY finished_at DESC, id DESC LIMIT {}",
                n
            ),
            None => "SELECT * FROM tasks ORDER BY finished_at DESC, id DESC".to_owned(),
        };
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt
            .query_map([], record_from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn fetch_recent_output(&self, position: usize) -> Result<Option<String>, CacheError> {
        if position < 1 {
            return Err(CacheError::InvalidArg(
                "position must be at least 1".to_owned(),
            ));
        }
        let conn = match self.connect_if_exists()? {
            Some(c) => c,
            None => return Ok(None),
        };
        ensure_schema(&conn)?;
        let result = conn.query_row(
            "SELECT output_text FROM tasks
             WHERE output_text IS NOT NULL
             ORDER BY finished_at DESC, id DESC
             LIMIT 1 OFFSET ?1",
            rusqlite::params![position as i64 - 1],
            |row| row.get::<_, Option<String>>(0),
        );
        match result {
            Ok(text) => Ok(text),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(CacheError::Db(e)),
        }
    }

    pub fn count_translations(&self) -> Result<usize, CacheError> {
        let conn = match self.connect_if_exists()? {
            Some(c) => c,
            None => return Ok(0),
        };
        ensure_schema(&conn)?;
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM tasks WHERE output_text IS NOT NULL",
            [],
            |row| row.get(0),
        )?;
        Ok(count as usize)
    }

    pub fn fetch_recent_translations(
        &self,
        limit: usize,
    ) -> Result<Vec<TranslationPreview>, CacheError> {
        let conn = match self.connect_if_exists()? {
            Some(c) => c,
            None => return Ok(Vec::new()),
        };
        ensure_schema(&conn)?;
        let mut stmt = conn.prepare(
            "SELECT id, finished_at, target_lang, template_type, output_chars, output_text
             FROM tasks
             WHERE output_text IS NOT NULL
             ORDER BY finished_at DESC, id DESC
             LIMIT ?1",
        )?;
        let rows = stmt
            .query_map(rusqlite::params![limit as i64], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, Option<String>>(5)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        let previews = rows
            .into_iter()
            .enumerate()
            .map(
                |(i, (id, finished_at, target_lang, template_type, output_chars, output_text))| {
                    TranslationPreview {
                        position: i + 1,
                        id,
                        finished_at,
                        target_lang,
                        template_type,
                        output_chars,
                        preview: output_text.as_deref().map(preview_text).unwrap_or_default(),
                    }
                },
            )
            .collect();
        Ok(previews)
    }

    /// Return performance statistics over all recorded translations.
    pub fn stats(
        &self,
        target_lang: Option<&str>,
        template_type: Option<&str>,
        config_version: Option<i64>,
    ) -> Result<Option<PerformanceStats>, CacheError> {
        let conn = match self.connect_if_exists()? {
            Some(c) => c,
            None => return Ok(None),
        };
        ensure_schema(&conn)?;

        let mut conditions: Vec<&str> = vec!["tokens_per_second > 0", "segments > 0"];
        let mut params: Vec<rusqlite::types::Value> = Vec::new();
        if let Some(tl) = target_lang {
            conditions.push("target_lang = ?");
            params.push(rusqlite::types::Value::Text(tl.to_owned()));
        }
        if let Some(tt) = template_type {
            conditions.push("template_type = ?");
            params.push(rusqlite::types::Value::Text(tt.to_owned()));
        }
        if let Some(cv) = config_version {
            conditions.push("config_version = ?");
            params.push(rusqlite::types::Value::Integer(cv));
        }

        // Re-index placeholders to ?1, ?2, ...
        let where_clause = build_where_clause(&conditions, &mut params);
        let sql = format!(
            "SELECT duration_seconds, input_tokens, output_tokens, segments, tokens_per_second, concurrency
             FROM tasks
             WHERE {where_clause}
             ORDER BY tokens_per_second"
        );

        let mut stmt = conn.prepare(&sql)?;
        let rows: Vec<(f64, i64, i64, i64, f64, i64)> = stmt
            .query_map(rusqlite::params_from_iter(params), |row| {
                Ok((
                    row.get::<_, f64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, f64>(4)?,
                    row.get::<_, i64>(5)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        Ok(stats_from_rows(&rows))
    }

    /// Estimate pending source work from at least three identical-identity cold
    /// observations. Unknown or incompatible evidence never broadens the cohort.
    pub fn estimate(
        &self,
        source_tokens: i64,
        segments: i64,
        concurrency: i64,
        scope: EstimateScope<'_>,
    ) -> Result<Option<DurationEstimate>, CacheError> {
        if source_tokens <= 0
            || segments <= 0
            || scope.profile_id.is_empty()
            || scope.inference_fingerprint.is_empty()
            || scope.prompt_schema.is_empty()
            || !matches!(scope.counting_source, "local" | "approximate")
        {
            return Ok(None);
        }
        let Some(conn) = self.connect_if_exists()? else {
            return Ok(None);
        };
        ensure_schema(&conn)?;
        let mut stmt = conn.prepare(
            "SELECT duration_seconds, input_tokens, output_tokens, segments,
                    tokens_per_second, concurrency, cold_source_tokens
             FROM tasks WHERE cache_hits = 0 AND cold_source_tokens > 0
               AND duration_seconds > 0 AND segments > 0 AND tokens_per_second > 0
               AND target_lang = ?1 AND template_type = ?2 AND profile_id = ?3
               AND inference_fingerprint = ?4 AND prompt_schema = ?5
               AND config_version = ?6 AND counting_source = ?7
             ORDER BY tokens_per_second",
        )?;
        let rows = stmt
            .query_map(
                rusqlite::params![
                    scope.target_lang,
                    scope.template_type,
                    scope.profile_id,
                    scope.inference_fingerprint,
                    scope.prompt_schema,
                    scope.config_version,
                    scope.counting_source,
                ],
                |row| {
                    let duration: f64 = row.get(0)?;
                    let segments: i64 = row.get(3)?;
                    let concurrency: i64 = row.get(5)?;
                    let tokens: i64 = row.get(6)?;
                    let rate = tokens as f64 / duration / concurrency.max(1).min(segments) as f64;
                    Ok((
                        (
                            duration,
                            row.get(1)?,
                            row.get(2)?,
                            segments,
                            row.get(4)?,
                            concurrency,
                        ),
                        rate,
                    ))
                },
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let rows: Vec<_> = rows
            .into_iter()
            .filter(|(row, rate)| row.0.is_finite() && rate.is_finite() && *rate > 0.0)
            .collect();
        if rows.len() < 3 {
            return Ok(None);
        }
        let rate = rows.iter().map(|(_, rate)| rate).sum::<f64>() / rows.len() as f64;
        let seconds = source_tokens as f64 / rate / concurrency.max(1).min(segments) as f64;
        if !seconds.is_finite() || seconds <= 0.0 {
            return Ok(None);
        }
        let observations: Vec<_> = rows.into_iter().map(|(row, _)| row).collect();
        Ok(
            stats_from_rows(&observations).map(|stats| DurationEstimate {
                stats,
                seconds,
                concurrency,
            }),
        )
    }

    pub fn clear(&self) -> Result<usize, CacheError> {
        let conn = match self.connect_if_exists()? {
            Some(c) => c,
            None => return Ok(0),
        };
        ensure_schema(&conn)?;
        let tx = Transaction::new_unchecked(&conn, TransactionBehavior::Immediate)?;
        tx.execute_batch(
            "DROP TABLE IF EXISTS memory_spans;
             DROP TABLE IF EXISTS memory_pairs;
             DROP TABLE IF EXISTS memory_texts;
             DELETE FROM segment_cache;",
        )?;
        let deleted = tx.execute("DELETE FROM tasks", [])?;
        tx.commit()?;
        Ok(deleted)
    }

    fn connect_create(&self) -> Result<Connection, CacheError> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(&self.path)?;
        Ok(conn)
    }

    fn connect_if_exists(&self) -> Result<Option<Connection>, CacheError> {
        if !self.path.exists() {
            return Ok(None);
        }
        let conn = Connection::open(&self.path)?;
        Ok(Some(conn))
    }
}

fn ensure_schema(conn: &Connection) -> Result<(), CacheError> {
    // Lock before reading columns: concurrent upgrades must not use stale snapshots.
    // The connection busy timeout bounds waiting; an error rolls back both tables.
    let transaction = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    transaction.execute_batch(SCHEMA)?;
    migrate_tasks_columns(&transaction)?;
    transaction.execute_batch("CREATE INDEX IF NOT EXISTS tasks_replay_request ON tasks(input_hash, configured_request_digest)")?;
    migrate_segment_cache_columns(&transaction)?;
    transaction.commit()?;
    Ok(())
}

fn migrate_tasks_columns(conn: &Connection) -> Result<(), CacheError> {
    let cols = table_column_names(conn, "tasks")?;
    if !cols.contains("output_text") {
        conn.execute_batch("ALTER TABLE tasks ADD COLUMN output_text TEXT")?;
    }
    if !cols.contains("input_hash") {
        conn.execute_batch("ALTER TABLE tasks ADD COLUMN input_hash TEXT")?;
    }
    if !cols.contains("config_version") {
        conn.execute_batch("ALTER TABLE tasks ADD COLUMN config_version INTEGER DEFAULT 1")?;
    }
    if !cols.contains("profile_id") {
        conn.execute_batch("ALTER TABLE tasks ADD COLUMN profile_id TEXT NOT NULL DEFAULT ''")?;
    }
    if !cols.contains("inference_fingerprint") {
        conn.execute_batch(
            "ALTER TABLE tasks ADD COLUMN inference_fingerprint TEXT NOT NULL DEFAULT ''",
        )?;
    }
    if !cols.contains("prompt_schema") {
        conn.execute_batch("ALTER TABLE tasks ADD COLUMN prompt_schema TEXT NOT NULL DEFAULT ''")?;
    }
    for (name, sql_type) in [
        ("cold_source_tokens", "INTEGER"),
        ("counting_source", "TEXT"),
        ("estimated_seconds", "REAL"),
        ("configured_request_digest", "TEXT"),
        ("replay_proof", "TEXT"),
    ] {
        if !cols.contains(name) {
            conn.execute_batch(&format!("ALTER TABLE tasks ADD COLUMN {name} {sql_type}"))?;
        }
    }
    if !cols.contains("cache_hits") {
        conn.execute_batch("ALTER TABLE tasks ADD COLUMN cache_hits INTEGER")?;
    }
    Ok(())
}

fn migrate_segment_cache_columns(conn: &Connection) -> Result<(), CacheError> {
    let cols = table_column_names(conn, "segment_cache")?;
    if !cols.contains("options_hash") {
        conn.execute_batch(
            "ALTER TABLE segment_cache ADD COLUMN options_hash TEXT NOT NULL DEFAULT ''",
        )?;
    }
    if !cols.contains("profile_id") {
        conn.execute_batch(
            "ALTER TABLE segment_cache ADD COLUMN profile_id TEXT NOT NULL DEFAULT ''",
        )?;
    }
    if !cols.contains("inference_fingerprint") {
        conn.execute_batch(
            "ALTER TABLE segment_cache ADD COLUMN inference_fingerprint TEXT NOT NULL DEFAULT ''",
        )?;
    }
    if !segment_cache_has_current_primary_key(conn)? {
        rebuild_segment_cache_pk(conn)?;
    }
    Ok(())
}

fn segment_cache_has_current_primary_key(conn: &Connection) -> Result<bool, CacheError> {
    let mut stmt = conn.prepare("PRAGMA table_info(segment_cache)")?;
    let mut columns = stmt
        .query_map([], |row| {
            Ok((row.get::<_, String>(1)?, row.get::<_, i64>(5)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    columns.retain(|(_, ordinal)| *ordinal > 0);
    columns.sort_by_key(|(_, ordinal)| *ordinal);
    Ok(columns.into_iter().map(|(name, _)| name).eq([
        "content_hash".to_owned(),
        "target_lang".to_owned(),
        "template_type".to_owned(),
        "options_hash".to_owned(),
        "profile_id".to_owned(),
        "inference_fingerprint".to_owned(),
    ]))
}

fn rebuild_segment_cache_pk(conn: &Connection) -> Result<(), CacheError> {
    conn.execute_batch(
        "CREATE TABLE segment_cache_new (
             content_hash TEXT NOT NULL,
             target_lang TEXT NOT NULL,
             template_type TEXT NOT NULL,
             options_hash TEXT NOT NULL DEFAULT '',
             profile_id TEXT NOT NULL DEFAULT '',
             inference_fingerprint TEXT NOT NULL DEFAULT '',
             translated_text TEXT NOT NULL,
             created_at TEXT NOT NULL,
             PRIMARY KEY (content_hash, target_lang, template_type, options_hash, profile_id, inference_fingerprint)
         );
         INSERT OR REPLACE INTO segment_cache_new
             (content_hash, target_lang, template_type, options_hash, profile_id, inference_fingerprint, translated_text, created_at)
         SELECT content_hash, target_lang, template_type,
                COALESCE(options_hash, ''), COALESCE(profile_id, ''),
                COALESCE(inference_fingerprint, ''), translated_text, created_at
         FROM segment_cache;
         DROP TABLE segment_cache;
         ALTER TABLE segment_cache_new RENAME TO segment_cache;",
    )?;
    Ok(())
}

fn table_column_names(conn: &Connection, table: &str) -> Result<HashSet<String>, CacheError> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let cols = stmt
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<rusqlite::Result<HashSet<_>>>()?;
    Ok(cols)
}

fn record_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<TaskRecord> {
    Ok(TaskRecord {
        id: row.get("id")?,
        started_at: row.get("started_at")?,
        finished_at: row.get("finished_at")?,
        duration_seconds: row.get("duration_seconds")?,
        input_tokens: row.get("input_tokens")?,
        output_tokens: row.get("output_tokens")?,
        segments: row.get("segments")?,
        concurrency: row.get("concurrency")?,
        source_lang: row.get("source_lang")?,
        target_lang: row.get("target_lang")?,
        template_type: row.get("template_type")?,
        model: row.get("model")?,
        profile_id: row
            .get::<_, Option<String>>("profile_id")?
            .unwrap_or_default(),
        inference_fingerprint: row
            .get::<_, Option<String>>("inference_fingerprint")?
            .unwrap_or_default(),
        prompt_schema: row
            .get::<_, Option<String>>("prompt_schema")?
            .unwrap_or_default(),
        cache_hits: row.get("cache_hits")?,
        cold_source_tokens: row.get("cold_source_tokens")?,
        counting_source: row.get("counting_source")?,
        estimated_seconds: row.get("estimated_seconds")?,
        tokens_per_second: row.get("tokens_per_second")?,
        input_chars: row.get("input_chars")?,
        output_chars: row.get("output_chars")?,
        output_text: row.get("output_text")?,
        input_hash: row.get("input_hash")?,
        config_version: row.get::<_, Option<i64>>("config_version")?.unwrap_or(1),
    })
}

fn preview_text(text: &str) -> String {
    let joined: String = text.split_whitespace().collect::<Vec<&str>>().join(" ");
    joined.chars().take(80).collect()
}

fn stats_from_rows(rows: &[(f64, i64, i64, i64, f64, i64)]) -> Option<PerformanceStats> {
    if rows.is_empty() {
        return None;
    }
    // rows are sorted by tokens_per_second (ORDER BY in caller)
    let rates: Vec<f64> = rows.iter().map(|(_, _, _, _, tps, _)| *tps).collect();
    let per_slot_rate: f64 = rows
        .iter()
        .map(|(_, _, _, segments, tps, concurrency)| {
            tps / (*concurrency).max(1).min((*segments).max(1)) as f64
        })
        .sum();
    let total_output_tokens: i64 = rows.iter().map(|(_, _, out, _, _, _)| *out).sum();
    let total_segments: i64 = rows.iter().map(|(_, _, _, seg, _, _)| *seg).sum();
    let total_duration: f64 = rows.iter().map(|(dur, _, _, _, _, _)| *dur).sum();
    let total_input_tokens: i64 = rows.iter().map(|(_, inp, _, _, _, _)| *inp).sum();
    let n = rates.len();
    Some(PerformanceStats {
        count: n,
        avg_tokens_per_second: rates.iter().sum::<f64>() / n as f64,
        avg_tokens_per_second_per_slot: per_slot_rate / n as f64,
        median_tokens_per_second: median(&rates),
        p5_tokens_per_second: percentile(&rates, 0.05),
        p95_tokens_per_second: percentile(&rates, 0.95),
        avg_output_tokens_per_segment: total_output_tokens as f64 / total_segments.max(1) as f64,
        total_duration_seconds: total_duration,
        total_input_tokens,
        total_output_tokens,
    })
}

/// Sorted ascending; already sorted by the SQL ORDER BY tokens_per_second.
fn median(sorted: &[f64]) -> f64 {
    let n = sorted.len();
    if n == 0 {
        return 0.0;
    }
    if n % 2 == 1 {
        sorted[n / 2]
    } else {
        (sorted[n / 2 - 1] + sorted[n / 2]) / 2.0
    }
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let n = sorted.len();
    let raw = (p * n as f64).ceil() as usize;
    let idx = raw.saturating_sub(1).min(n - 1);
    sorted[idx]
}

/// Build a WHERE clause string with positional `?N` placeholders, rebasing
/// from simple `?` markers in `conditions`.
fn build_where_clause(conditions: &[&str], params: &mut Vec<rusqlite::types::Value>) -> String {
    // Replace bare `?` with `?N` placeholders
    let mut idx = 0usize;
    let parts: Vec<String> = conditions
        .iter()
        .map(|c| {
            if *c == "tokens_per_second > 0" || *c == "segments > 0" {
                c.to_string()
            } else {
                idx += 1;
                c.replacen('?', &format!("?{idx}"), 1)
            }
        })
        .collect();
    // params already in the right order; just drop unused mutable ref
    let _ = params;
    parts.join(" AND ")
}

fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn sample_record(tps: f64, segments: i64, output_tokens: i64) -> TaskRecord {
        TaskRecord {
            id: None,
            started_at: "2024-01-01T00:00:00Z".to_owned(),
            finished_at: "2024-01-01T00:00:10Z".to_owned(),
            duration_seconds: output_tokens as f64 / tps,
            input_tokens: 100,
            output_tokens,
            segments,
            concurrency: 1,
            source_lang: None,
            target_lang: "en".to_owned(),
            template_type: "default".to_owned(),
            model: None,
            profile_id: "hy_mt2_7b".to_owned(),
            inference_fingerprint: "sha256:sample".to_owned(),
            prompt_schema: "hy-mt2-prompts/v2".to_owned(),
            cache_hits: Some(0),
            cold_source_tokens: Some(output_tokens),
            counting_source: Some("approximate".to_owned()),
            estimated_seconds: None,
            tokens_per_second: tps,
            input_chars: 500,
            output_chars: 400,
            output_text: Some("translation output".to_owned()),
            input_hash: None,
            config_version: 1,
        }
    }

    #[test]
    fn test_insert_and_fetch_recent() {
        let tmp = TempDir::new().unwrap();
        let db = HistoryDB::new(tmp.path().join("history.db"));
        db.insert_task(&sample_record(50.0, 2, 200)).unwrap();
        let records = db.fetch_recent(Some(10)).unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].target_lang, "en");
        assert_eq!(records[0].profile_id, "hy_mt2_7b");
        assert_eq!(records[0].inference_fingerprint, "sha256:sample");
        assert_eq!(records[0].prompt_schema, "hy-mt2-prompts/v2");
        assert!((records[0].tokens_per_second - 50.0).abs() < 1e-9);
    }

    #[test]
    fn test_concurrent_legacy_schema_migrations_preserve_rows() {
        use std::cell::RefCell;
        use std::sync::mpsc::{channel, Receiver, Sender};
        use std::thread;
        use std::time::Duration;

        thread_local! {
            static MIGRATION_GATE: RefCell<Option<(Sender<()>, Receiver<()>)>> = const { RefCell::new(None) };
        }

        fn migration_busy(count: i32) -> bool {
            if let Some((ready, release)) = MIGRATION_GATE.with(|gate| gate.borrow_mut().take()) {
                if ready.send(()).is_err() || release.recv_timeout(Duration::from_secs(5)).is_err()
                {
                    return false;
                }
            }
            if count >= 5000 {
                return false;
            }
            thread::sleep(Duration::from_millis(1));
            true
        }

        let mut failures = Vec::new();
        for legacy_tasks in [true, false] {
            let tmp = TempDir::new().unwrap();
            let path = tmp.path().join("concurrent-legacy-history.db");
            let conn = Connection::open(&path).unwrap();
            let mut tasks_schema = SCHEMA
                .split_once("CREATE TABLE IF NOT EXISTS segment_cache")
                .unwrap()
                .0
                .to_owned();
            if legacy_tasks {
                for column in [
                    "output_text TEXT",
                    "input_hash TEXT",
                    "config_version INTEGER DEFAULT 1",
                    "profile_id TEXT NOT NULL DEFAULT ''",
                    "inference_fingerprint TEXT NOT NULL DEFAULT ''",
                    "prompt_schema TEXT NOT NULL DEFAULT ''",
                    "cache_hits INTEGER",
                    "cold_source_tokens INTEGER",
                    "counting_source TEXT",
                    "estimated_seconds REAL",
                ] {
                    tasks_schema = tasks_schema.replace(&format!(",\n    {column}"), "");
                }
            }
            conn.execute_batch(&tasks_schema).unwrap();
            if legacy_tasks {
                conn.execute_batch(SCHEMA).unwrap();
            } else {
                conn.execute_batch(
                    "CREATE TABLE segment_cache (
                         content_hash TEXT NOT NULL,
                         target_lang TEXT NOT NULL,
                         template_type TEXT NOT NULL,
                         translated_text TEXT NOT NULL,
                         created_at TEXT NOT NULL,
                         PRIMARY KEY (content_hash, target_lang, template_type)
                     );",
                )
                .unwrap();
            }
            conn.execute_batch(
                "INSERT INTO tasks
                     (id, started_at, finished_at, duration_seconds, input_tokens,
                      output_tokens, segments, concurrency, target_lang,
                      template_type, tokens_per_second, input_chars, output_chars)
                 VALUES (7, 'start', 'finish', 10, 100, 200, 2, 1, 'en',
                         'default', 20, 500, 400);
                 INSERT INTO segment_cache
                     (content_hash, target_lang, template_type, translated_text, created_at)
                 VALUES ('hash', 'en', 'default', 'legacy translation', 'created');
                 BEGIN IMMEDIATE;",
            )
            .unwrap();

            let (ready_tx, ready_rx) = channel();
            let (ready, results) = thread::scope(|scope| {
                let mut releases = Vec::new();
                let mut workers = Vec::new();
                for _ in 0..2 {
                    let (release_tx, release_rx) = channel();
                    releases.push(release_tx);
                    let ready_tx = ready_tx.clone();
                    let path = &path;
                    workers.push(scope.spawn(move || {
                        let conn = Connection::open(path).unwrap();
                        MIGRATION_GATE.with(|gate| {
                            *gate.borrow_mut() = Some((ready_tx, release_rx));
                        });
                        conn.busy_handler(Some(migration_busy)).unwrap();
                        let result = ensure_schema(&conn);
                        // A deferred read-to-write upgrade can return BUSY without
                        // invoking SQLite's busy callback. Signal completion too.
                        if let Some((ready, _)) =
                            MIGRATION_GATE.with(|gate| gate.borrow_mut().take())
                        {
                            ready.send(()).unwrap();
                        }
                        result
                    }));
                }
                let ready = (0..2)
                    .map(|_| ready_rx.recv_timeout(Duration::from_secs(5)))
                    .collect::<Vec<_>>();
                conn.execute_batch("ROLLBACK").unwrap();
                for release in releases {
                    let _ = release.send(());
                }
                let results = workers
                    .into_iter()
                    .map(|worker| worker.join().unwrap())
                    .collect::<Vec<_>>();
                (ready, results)
            });
            assert!(
                ready.iter().all(Result::is_ok),
                "fixture synchronization failed"
            );
            for result in results {
                if let Err(error) = result {
                    failures.push(format!("legacy_tasks={legacy_tasks}: {error}"));
                }
            }

            let records = HistoryDB::new(&path).fetch_recent(Some(10)).unwrap();
            assert_eq!(records.len(), 1);
            let row = &records[0];
            assert_eq!(row.id, Some(7));
            assert_eq!(
                (row.input_tokens, row.output_tokens, row.segments),
                (100, 200, 2)
            );
            assert_eq!(row.cache_hits, None);
            assert_eq!(row.cold_source_tokens, None);
            assert_eq!(row.counting_source, None);
            assert_eq!(row.estimated_seconds, None);
            assert_eq!(row.config_version, 1);
            assert_eq!(row.profile_id, "");
            assert_eq!(row.inference_fingerprint, "");
            assert_eq!(row.prompt_schema, "");
            let cached = conn
                .query_row(
                    "SELECT translated_text, options_hash, profile_id, inference_fingerprint
                     FROM segment_cache WHERE content_hash = 'hash'",
                    [],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, String>(3)?,
                        ))
                    },
                )
                .unwrap();
            assert_eq!(
                cached,
                (
                    "legacy translation".to_owned(),
                    String::new(),
                    String::new(),
                    String::new()
                )
            );
            assert!(segment_cache_has_current_primary_key(&conn).unwrap());
        }
        assert!(
            failures.is_empty(),
            "concurrent migrations failed: {failures:?}"
        );
    }

    #[test]
    fn test_fetch_recent_no_db_returns_empty() {
        let tmp = TempDir::new().unwrap();
        let db = HistoryDB::new(tmp.path().join("absent.db"));
        let records = db.fetch_recent(Some(10)).unwrap();
        assert!(records.is_empty());
    }

    #[test]
    fn test_fetch_recent_output_by_position() {
        let tmp = TempDir::new().unwrap();
        let db = HistoryDB::new(tmp.path().join("history.db"));
        let mut r1 = sample_record(50.0, 1, 100);
        r1.finished_at = "2024-01-01T00:00:01Z".to_owned();
        r1.output_text = Some("first".to_owned());
        let mut r2 = sample_record(50.0, 1, 100);
        r2.finished_at = "2024-01-01T00:00:02Z".to_owned();
        r2.output_text = Some("second".to_owned());
        db.insert_task(&r1).unwrap();
        db.insert_task(&r2).unwrap();
        // position 1 = most recent
        assert_eq!(
            db.fetch_recent_output(1).unwrap().as_deref(),
            Some("second")
        );
        assert_eq!(db.fetch_recent_output(2).unwrap().as_deref(), Some("first"));
        assert!(db.fetch_recent_output(3).unwrap().is_none());
    }

    #[test]
    fn test_segment_cache_is_scoped_to_model_profile() {
        let tmp = TempDir::new().unwrap();
        let db = HistoryDB::new(tmp.path().join("history.db"));
        let seven_b = SegmentCacheScope {
            target_lang: "en",
            template_type: "default",
            options_hash: "",
            profile_id: "hy_mt2_7b",
            inference_fingerprint: "sha256:q4_k_m",
        };
        let thirty_b = SegmentCacheScope {
            profile_id: "hy_mt2_30b_a3b",
            ..seven_b
        };
        db.store_segment_cache("hash1", seven_b, "translation", "2024-01-01T00:00:00Z")
            .unwrap();
        let found = db.find_segment_cached("hash1", seven_b).unwrap();
        assert_eq!(found.as_deref(), Some("translation"));
        let miss = db.find_segment_cached("hash1", thirty_b).unwrap();
        assert!(
            miss.is_none(),
            "a different profile must not reuse this cache entry"
        );
    }

    #[test]
    fn test_find_cached_segment_hashes() {
        let tmp = TempDir::new().unwrap();
        let db = HistoryDB::new(tmp.path().join("history.db"));
        let scope = SegmentCacheScope {
            target_lang: "en",
            template_type: "default",
            options_hash: "",
            profile_id: "hy_mt2_7b",
            inference_fingerprint: "sha256:sample",
        };
        db.store_segment_cache("aaa", scope, "t1", "2024-01-01T00:00:00Z")
            .unwrap();
        db.store_segment_cache("bbb", scope, "t2", "2024-01-01T00:00:00Z")
            .unwrap();
        let found = db
            .find_cached_segment_hashes(&["aaa", "bbb", "ccc"], scope)
            .unwrap();
        assert!(found.contains("aaa"));
        assert!(found.contains("bbb"));
        assert!(!found.contains("ccc"));
        assert_eq!(found.len(), 2);
    }

    #[test]
    fn test_segment_cache_is_scoped_to_inference_fingerprint() {
        let tmp = TempDir::new().unwrap();
        let db = HistoryDB::new(tmp.path().join("history.db"));
        let q4 = SegmentCacheScope {
            target_lang: "en",
            template_type: "default",
            options_hash: "",
            profile_id: "hy_mt2_7b",
            inference_fingerprint: "sha256:q4_k_m",
        };
        let q6 = SegmentCacheScope {
            inference_fingerprint: "sha256:q6_k",
            ..q4
        };

        db.store_segment_cache("hash1", q4, "q4 translation", "2024-01-01T00:00:00Z")
            .unwrap();
        assert_eq!(
            db.find_segment_cached("hash1", q4).unwrap().as_deref(),
            Some("q4 translation"),
            "the identical inference fingerprint must hit"
        );
        assert!(
            db.find_segment_cached("hash1", q6).unwrap().is_none(),
            "a changed inference fingerprint must force a cache miss"
        );
    }

    #[test]
    fn cache_contract_reuses_a_segment_only_for_the_identical_full_fingerprint() {
        let tmp = TempDir::new().unwrap();
        let db = HistoryDB::new(tmp.path().join("history.db"));
        let baseline = SegmentCacheScope {
            target_lang: "zh",
            template_type: "default",
            options_hash: "options:v1",
            profile_id: "hy_mt2_7b",
            // Represents Q4_K_M + llama.cpp defaults + prompt schema v2 + tokenizer v1.
            inference_fingerprint: "sha256:q4-llama-defaults-prompts-v2-tokenizer-v1",
        };
        let changed_quantization = SegmentCacheScope {
            inference_fingerprint: "sha256:q6-llama-defaults-prompts-v2-tokenizer-v1",
            ..baseline
        };
        let changed_sampler = SegmentCacheScope {
            inference_fingerprint: "sha256:q4-llama-temp-0.2-prompts-v2-tokenizer-v1",
            ..baseline
        };
        let changed_prompt_schema = SegmentCacheScope {
            inference_fingerprint: "sha256:q4-llama-defaults-prompts-v3-tokenizer-v1",
            ..baseline
        };
        let changed_tokenizer = SegmentCacheScope {
            inference_fingerprint: "sha256:q4-llama-defaults-prompts-v2-tokenizer-v2",
            ..baseline
        };

        db.store_segment_cache(
            "same-source-segment",
            baseline,
            "cached Q4 translation",
            "2024-01-01T00:00:00Z",
        )
        .unwrap();

        assert_eq!(
            db.find_segment_cached("same-source-segment", baseline)
                .unwrap()
                .as_deref(),
            Some("cached Q4 translation"),
            "only the exact full inference fingerprint may hit"
        );
        for (name, changed_scope) in [
            ("quantization Q4 -> Q6", changed_quantization),
            ("sampler defaults", changed_sampler),
            ("prompt schema", changed_prompt_schema),
            ("tokenizer revision", changed_tokenizer),
        ] {
            assert!(
                db.find_segment_cached("same-source-segment", changed_scope)
                    .unwrap()
                    .is_none(),
                "changed {name} must never reuse the baseline cache entry"
            );
        }
    }

    #[test]
    fn test_legacy_segment_cache_rows_without_fingerprint_do_not_hit() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("legacy-history.db");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE segment_cache (
                 content_hash TEXT NOT NULL,
                 target_lang TEXT NOT NULL,
                 template_type TEXT NOT NULL,
                 options_hash TEXT NOT NULL DEFAULT '',
                 profile_id TEXT NOT NULL DEFAULT '',
                 translated_text TEXT NOT NULL,
                 created_at TEXT NOT NULL,
                 PRIMARY KEY (content_hash, target_lang, template_type, options_hash, profile_id)
             );",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO segment_cache
                 (content_hash, target_lang, template_type, options_hash, profile_id, translated_text, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            rusqlite::params![
                "hash1",
                "en",
                "default",
                "",
                "hy_mt2_7b",
                "legacy translation",
                "2024-01-01T00:00:00Z",
            ],
        )
        .unwrap();
        drop(conn);

        let db = HistoryDB::new(&path);
        let current = SegmentCacheScope {
            target_lang: "en",
            template_type: "default",
            options_hash: "",
            profile_id: "hy_mt2_7b",
            inference_fingerprint: "sha256:current",
        };
        assert!(
            db.find_segment_cached("hash1", current).unwrap().is_none(),
            "a legacy row without a fingerprint must never match a new lookup"
        );

        let conn = Connection::open(&path).unwrap();
        let legacy_sentinel: String = conn
            .query_row(
                "SELECT inference_fingerprint FROM segment_cache WHERE content_hash = 'hash1'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(legacy_sentinel, "");
    }

    #[test]
    fn test_segment_cache_migration_rebuilds_old_pk_when_fingerprint_column_exists() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("resumed-history.db");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE segment_cache (
                 content_hash TEXT NOT NULL,
                 target_lang TEXT NOT NULL,
                 template_type TEXT NOT NULL,
                 options_hash TEXT NOT NULL DEFAULT '',
                 profile_id TEXT NOT NULL DEFAULT '',
                 inference_fingerprint TEXT NOT NULL DEFAULT '',
                 translated_text TEXT NOT NULL,
                 created_at TEXT NOT NULL,
                 PRIMARY KEY (content_hash, target_lang, template_type, options_hash, profile_id)
             );",
        )
        .unwrap();
        drop(conn);

        let db = HistoryDB::new(&path);
        let q4 = SegmentCacheScope {
            target_lang: "en",
            template_type: "default",
            options_hash: "",
            profile_id: "hy_mt2_7b",
            inference_fingerprint: "sha256:q4",
        };
        let q6 = SegmentCacheScope {
            inference_fingerprint: "sha256:q6",
            ..q4
        };

        db.store_segment_cache("hash1", q4, "q4 translation", "2024-01-01T00:00:00Z")
            .unwrap();
        db.store_segment_cache("hash1", q6, "q6 translation", "2024-01-01T00:00:00Z")
            .unwrap();
        assert_eq!(
            db.find_segment_cached("hash1", q4).unwrap().as_deref(),
            Some("q4 translation")
        );
        assert_eq!(
            db.find_segment_cached("hash1", q6).unwrap().as_deref(),
            Some("q6 translation")
        );

        let conn = Connection::open(&path).unwrap();
        let primary_key = conn
            .prepare("PRAGMA table_info(segment_cache)")
            .unwrap()
            .query_map([], |row| {
                Ok((row.get::<_, String>(1)?, row.get::<_, i64>(5)?))
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(
            primary_key
                .into_iter()
                .filter(|(_, ordinal)| *ordinal > 0)
                .collect::<Vec<_>>(),
            vec![
                ("content_hash".to_owned(), 1),
                ("target_lang".to_owned(), 2),
                ("template_type".to_owned(), 3),
                ("options_hash".to_owned(), 4),
                ("profile_id".to_owned(), 5),
                ("inference_fingerprint".to_owned(), 6),
            ]
        );
    }

    #[test]
    fn test_stats_empty_returns_none() {
        let tmp = TempDir::new().unwrap();
        let db = HistoryDB::new(tmp.path().join("history.db"));
        let s = db.stats(None, None, None).unwrap();
        assert!(s.is_none());
    }

    #[test]
    fn test_stats_with_data() {
        let tmp = TempDir::new().unwrap();
        let db = HistoryDB::new(tmp.path().join("history.db"));
        db.insert_task(&sample_record(40.0, 2, 200)).unwrap();
        db.insert_task(&sample_record(60.0, 2, 200)).unwrap();
        let s = db.stats(None, None, None).unwrap().unwrap();
        assert_eq!(s.count, 2);
        assert!((s.avg_tokens_per_second - 50.0).abs() < 1e-9);
        // 200 out_tokens / 2 segments per record, 2 records → total 400/4 = 100.0
        assert!((s.avg_output_tokens_per_segment - 100.0).abs() < 1e-9);
    }

    fn estimate_scope() -> EstimateScope<'static> {
        EstimateScope {
            target_lang: "en",
            template_type: "default",
            profile_id: "hy_mt2_7b",
            inference_fingerprint: "sha256:sample",
            prompt_schema: "hy-mt2-prompts/v2",
            config_version: 1,
            counting_source: "approximate",
        }
    }

    #[test]
    fn test_estimate_empty_returns_none() {
        // Issue #53 fix: no history data → None, not DurationEstimate { seconds: 0.0 }
        let tmp = TempDir::new().unwrap();
        let db = HistoryDB::new(tmp.path().join("history.db"));
        let est = db.estimate(500, 5, 2, estimate_scope()).unwrap();
        assert!(
            est.is_none(),
            "expected None when no history, got Some({:?})",
            est.map(|e| e.seconds)
        );
    }

    fn set_cache_hits_for_test(db: &HistoryDB, input_hash: &str, cache_hits: Option<i64>) {
        let conn = Connection::open(db.path()).unwrap();
        let has_column = {
            let mut stmt = conn.prepare("PRAGMA table_info(tasks)").unwrap();
            stmt.query_map([], |row| row.get::<_, String>(1))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap()
                .iter()
                .any(|name| name == "cache_hits")
        };
        if !has_column {
            conn.execute("ALTER TABLE tasks ADD COLUMN cache_hits INTEGER", [])
                .unwrap();
        }
        conn.execute(
            "UPDATE tasks SET cache_hits = ?1 WHERE input_hash = ?2",
            rusqlite::params![cache_hits, input_hash],
        )
        .unwrap();
    }

    #[test]
    fn test_estimate_excludes_warm_and_unknown_cache_history() {
        let tmp = TempDir::new().unwrap();
        let db = HistoryDB::new(tmp.path().join("history.db"));

        for (label, tps, cache_hits, count) in [
            ("warm", 1_000.0, Some(3), 3),
            ("legacy", 500.0, None, 3),
            ("cold", 10.0, Some(0), 2),
        ] {
            let mut record = sample_record(tps, 5, 500);
            record.input_hash = Some(label.to_owned());
            for _ in 0..count {
                db.insert_task(&record).unwrap();
            }
            set_cache_hits_for_test(&db, label, cache_hits);
        }

        assert_eq!(db.stats(None, None, None).unwrap().unwrap().count, 8);
        let estimate = db.estimate(500, 5, 1, estimate_scope()).unwrap();
        assert!(
            estimate.is_none(),
            "only two known cache-free samples qualify; warm and legacy-unknown timing must not satisfy the minimum"
        );
    }

    #[test]
    fn test_estimate_normalizes_historical_concurrency_once() {
        let tmp = TempDir::new().unwrap();
        let db = HistoryDB::new(tmp.path().join("history.db"));
        for _ in 0..3 {
            let mut record = sample_record(300.0, 6, 3_000);
            record.concurrency = 3;
            db.insert_task(&record).unwrap();
        }
        let estimate = |segments, concurrency| {
            db.estimate(segments * 500, segments, concurrency, estimate_scope())
                .unwrap()
                .unwrap()
                .seconds
        };
        assert!((estimate(6, 3) - 10.0).abs() < 1e-9);
        assert!((estimate(6, 1) - 30.0).abs() < 1e-9);
        assert!((estimate(1, 8) - 5.0).abs() < 1e-9);
        assert_eq!(
            db.stats(None, None, None)
                .unwrap()
                .unwrap()
                .avg_tokens_per_second,
            300.0
        );
        for (concurrency, segments) in [(1, 6), (8, 1), (0, 1)] {
            let mut record = sample_record(100.0, segments, segments * 500);
            record.concurrency = concurrency;
            record.duration_seconds = record.output_tokens as f64 / record.tokens_per_second;
            db.insert_task(&record).unwrap();
        }
        assert!((estimate(6, 3) - 10.0).abs() < 1e-9);
    }

    #[test]
    fn test_estimate_with_data() {
        let tmp = TempDir::new().unwrap();
        let db = HistoryDB::new(tmp.path().join("history.db"));
        for _ in 0..4 {
            db.insert_task(&sample_record(100.0, 5, 500)).unwrap();
        }
        let est = db.estimate(500, 5, 1, estimate_scope()).unwrap();
        assert!(est.is_some());
        let est = est.unwrap();
        assert!(
            est.seconds > 0.0,
            "estimate must be positive, got {}",
            est.seconds
        );
        // 100 output_tokens/seg * 5 segs = 500 tokens / 100 tps / 1 concurrency = 5s
        assert!((est.seconds - 5.0).abs() < 0.5);
    }

    #[test]
    fn test_estimate_below_min_samples_returns_none() {
        let tmp = TempDir::new().unwrap();
        let db = HistoryDB::new(tmp.path().join("history.db"));
        // Only 2 records, min_samples=3 → None
        db.insert_task(&sample_record(100.0, 5, 500)).unwrap();
        db.insert_task(&sample_record(100.0, 5, 500)).unwrap();
        let est = db.estimate(500, 5, 1, estimate_scope()).unwrap();
        assert!(est.is_none());
    }

    #[test]
    fn test_legacy_history_migrates_as_unknown_timing() {
        let tmp = TempDir::new().unwrap();
        let db = HistoryDB::new(tmp.path().join("history.db"));
        let conn = Connection::open(db.path()).unwrap();
        let legacy_schema = SCHEMA.replace("    cache_hits INTEGER,\n", "");
        conn.execute_batch(&legacy_schema).unwrap();
        assert!(!table_column_names(&conn, "tasks")
            .unwrap()
            .contains("cache_hits"));
        for _ in 0..3 {
            conn.execute(
                "INSERT INTO tasks (
                    started_at, finished_at, duration_seconds, input_tokens,
                    output_tokens, segments, concurrency, target_lang,
                    template_type, tokens_per_second, input_chars, output_chars
                 ) VALUES ('2024-01-01T00:00:00Z', '2024-01-01T00:00:10Z', 10, 100,
                           500, 5, 1, 'en', 'default', 100, 500, 400)",
                [],
            )
            .unwrap();
        }
        drop(conn);

        assert_eq!(db.stats(None, None, None).unwrap().unwrap().count, 3);
        assert!(db.estimate(500, 5, 1, estimate_scope()).unwrap().is_none());
        let migrated = db.fetch_recent(Some(10)).unwrap();
        assert_eq!(migrated.len(), 3);
        assert!(migrated.iter().all(|record| record.cache_hits.is_none()));
    }

    #[test]
    fn test_estimate_fallback_below_min_samples_returns_none() {
        let tmp = TempDir::new().unwrap();
        let db = HistoryDB::new(tmp.path().join("history.db"));
        for _ in 0..3 {
            db.insert_task(&sample_record(100.0, 1, 1)).unwrap();
        }

        let broadened_config = db
            .estimate(
                100,
                1,
                1,
                EstimateScope {
                    config_version: 2,
                    ..estimate_scope()
                },
            )
            .unwrap();
        assert!(
            broadened_config.is_none(),
            "config-version fallback must not use incompatible samples"
        );

        let global = db
            .estimate(
                100,
                1,
                1,
                EstimateScope {
                    target_lang: "zh",
                    config_version: 2,
                    ..estimate_scope()
                },
            )
            .unwrap();
        assert!(
            global.is_none(),
            "global fallback must not use incompatible samples"
        );
    }

    #[test]
    fn estimate_requires_identical_identity_and_scales_pending_source_work() {
        let tmp = TempDir::new().unwrap();
        let db = HistoryDB::new(tmp.path().join("history.db"));
        for _ in 0..3 {
            db.insert_task(&sample_record(100.0, 1, 100)).unwrap();
        }
        let estimate = |tokens, scope| db.estimate(tokens, 1, 1, scope).unwrap();
        assert!((estimate(100, estimate_scope()).unwrap().seconds - 1.0).abs() < 1e-9);
        assert!((estimate(1000, estimate_scope()).unwrap().seconds - 10.0).abs() < 1e-9);
        for scope in [
            EstimateScope {
                target_lang: "zh",
                ..estimate_scope()
            },
            EstimateScope {
                template_type: "json",
                ..estimate_scope()
            },
            EstimateScope {
                profile_id: "other",
                ..estimate_scope()
            },
            EstimateScope {
                inference_fingerprint: "other",
                ..estimate_scope()
            },
            EstimateScope {
                inference_fingerprint: "",
                ..estimate_scope()
            },
            EstimateScope {
                prompt_schema: "other",
                ..estimate_scope()
            },
            EstimateScope {
                config_version: 2,
                ..estimate_scope()
            },
            EstimateScope {
                counting_source: "local",
                ..estimate_scope()
            },
        ] {
            assert!(estimate(100, scope).is_none(), "{scope:?}");
        }
        assert!(estimate(0, estimate_scope()).is_none());
    }

    #[test]
    fn legacy_app_cache_zero_does_not_invent_shared_cache_provenance() {
        let tmp = TempDir::new().unwrap();
        let db = HistoryDB::new(tmp.path().join("history.db"));
        let legacy = SCHEMA
            .replace("    cold_source_tokens INTEGER,\n", "")
            .replace("    counting_source TEXT,\n", "")
            .replace(",\n    estimated_seconds REAL", "");
        let conn = Connection::open(db.path()).unwrap();
        conn.execute_batch(&legacy).unwrap();
        for _ in 0..3 {
            conn.execute(
                "INSERT INTO tasks (started_at, finished_at, duration_seconds,
                input_tokens, output_tokens, segments, concurrency, target_lang, template_type,
                tokens_per_second, input_chars, output_chars, cache_hits, profile_id,
                inference_fingerprint, prompt_schema) VALUES ('start','finish',1,100,100,1,1,
                'en','default',100,400,400,0,'hy_mt2_7b','sha256:sample','hy-mt2-prompts/v2')",
                [],
            )
            .unwrap();
        }
        drop(conn);
        assert!(db.estimate(100, 1, 1, estimate_scope()).unwrap().is_none());
        let records = db.fetch_recent(None).unwrap();
        assert_eq!(records.len(), 3);
        assert!(records.iter().all(|record| record.cache_hits == Some(0)
            && record.cold_source_tokens.is_none()
            && record.estimated_seconds.is_none()));
    }

    #[test]
    fn test_clear_removes_all_records() {
        let tmp = TempDir::new().unwrap();
        let db = HistoryDB::new(tmp.path().join("history.db"));
        db.insert_task(&sample_record(50.0, 2, 100)).unwrap();
        db.insert_task(&sample_record(60.0, 3, 150)).unwrap();
        let deleted = db.clear().unwrap();
        assert_eq!(deleted, 2);
        assert!(db.fetch_recent(None).unwrap().is_empty());
    }

    #[test]
    fn test_count_translations() {
        let tmp = TempDir::new().unwrap();
        let db = HistoryDB::new(tmp.path().join("history.db"));
        db.insert_task(&sample_record(50.0, 1, 100)).unwrap();
        let mut no_output = sample_record(50.0, 1, 100);
        no_output.output_text = None;
        db.insert_task(&no_output).unwrap();
        assert_eq!(db.count_translations().unwrap(), 1);
    }

    #[test]
    fn test_format_duration() {
        assert_eq!(format_duration(0.0), "0s");
        assert_eq!(format_duration(-1.0), "0s");
        assert_eq!(format_duration(45.0), "45s");
        assert_eq!(format_duration(65.0), "1m05s");
        assert_eq!(format_duration(3665.0), "1h01m05s");
        assert_eq!(format_duration(f64::INFINITY), "0s");
    }
}
