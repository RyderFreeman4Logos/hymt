pub mod error;
mod split;
#[cfg(test)]
mod tests;

pub use error::SegmentError;
pub use split::split_sentences;

use std::path::PathBuf;

use hymt_core::model_profile::ModelProfile;

#[cfg(feature = "tokenizer")]
use tokenizers::Tokenizer as HfTokenizer;

const TOKENIZER_FILENAME: &str = "tokenizer.json";
#[cfg(feature = "tokenizer")]
const MAX_TOKENIZER_BYTES: u64 = 32 * 1024 * 1024;

/// Fallback token estimate: ~4 UTF-8 bytes per token (matches Python's _estimate_token_count).
fn estimate_token_count(text: &str) -> usize {
    if text.is_empty() {
        return 0;
    }
    text.len().div_ceil(4).max(1)
}

fn tokenizer_cache_dir(profile: ModelProfile) -> Option<PathBuf> {
    profile.tokenizer()?;
    let home = PathBuf::from(std::env::var_os("HOME")?);
    home.is_absolute()
        .then(|| home.join(".cache/hymt/tokenizer").join(profile.id()))
}

/// Cache path for a profile's pinned tokenizer, if it has one.
///
/// The profile id is part of the path, so a prior 7B download can never be
/// silently reused for the 1.8B or 30B-A3B profiles.
pub fn tokenizer_path(profile: ModelProfile) -> Option<PathBuf> {
    tokenizer_cache_dir(profile).map(|dir| dir.join(TOKENIZER_FILENAME))
}

/// Download the selected profile's pinned tokenizer into the profile cache.
#[cfg(feature = "tokenizer")]
pub fn ensure_tokenizer(
    profile: ModelProfile,
    force_download: bool,
) -> Result<PathBuf, SegmentError> {
    let source = profile.tokenizer().ok_or_else(|| {
        SegmentError::Download(
            "generic model profile has no tested tokenizer; set [endpoint].profile".into(),
        )
    })?;
    let dest = tokenizer_path(profile).ok_or_else(|| {
        SegmentError::Download("tested model profile is missing a tokenizer cache path".into())
    })?;
    if dest.exists() && !force_download {
        return Ok(dest);
    }
    let cache_dir = dest.parent().ok_or_else(|| {
        SegmentError::Download("tokenizer cache path has no parent directory".into())
    })?;
    std::fs::create_dir_all(cache_dir)?;
    let repo = hf_hub::Repo::with_revision(
        source.repo.to_owned(),
        hf_hub::RepoType::Model,
        source.revision.to_owned(),
    );
    let expected_sha256 = profile.tokenizer_sha256();
    if profile == ModelProfile::HyMt3_7b {
        let cached = if force_download {
            None
        } else {
            verified_hub_tokenizer(&hf_hub::Cache::default(), &repo, expected_sha256)
        };
        let bytes = match cached {
            Some(bytes) => bytes,
            None => {
                let url = format!(
                    "https://huggingface.co/{}/resolve/{}/{}",
                    source.repo, source.revision, TOKENIZER_FILENAME
                );
                fetch_tokenizer(url)?
            }
        };
        publish_tokenizer(&dest, &bytes, expected_sha256)?;
    } else {
        let api =
            hf_hub::api::sync::Api::new().map_err(|e| SegmentError::Download(e.to_string()))?;
        let downloaded = api
            .repo(repo)
            .get(TOKENIZER_FILENAME)
            .map_err(|e| SegmentError::Download(e.to_string()))?;
        replace_tokenizer(&dest, std::fs::File::open(downloaded)?)?;
    }
    Ok(dest)
}

#[cfg(feature = "tokenizer")]
fn verified_hub_tokenizer(
    cache: &hf_hub::Cache,
    repo: &hf_hub::Repo,
    expected_sha256: Option<&str>,
) -> Option<Vec<u8>> {
    // Full commit snapshots do not require a refs entry in the Hub cache.
    let path = cache
        .path()
        .join(repo.folder_name())
        .join("snapshots")
        .join(repo.revision())
        .join(TOKENIZER_FILENAME);
    let metadata = path.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > MAX_TOKENIZER_BYTES {
        return None;
    }
    let bytes = bounded_tokenizer_bytes(std::fs::File::open(path).ok()?).ok()?;
    tokenizer_digest_matches(&bytes, expected_sha256).then_some(bytes)
}

#[cfg(feature = "tokenizer")]
fn fetch_tokenizer(url: String) -> Result<Vec<u8>, SegmentError> {
    use std::{sync::Mutex, time::Duration};

    // A system resolver can outlive the caller's deadline. Keep at most one such fetch per process.
    static DOWNLOAD: Mutex<()> = Mutex::new(());
    let timeout = Duration::from_secs(60);
    within_download_deadline(timeout, move || {
        let _guard = DOWNLOAD.try_lock().map_err(|_| {
            SegmentError::Download("another tokenizer download is in progress".into())
        })?;
        let auth = hf_hub::Cache::default().token();
        read_tokenizer(&tokenizer_agent(timeout), &url, auth.as_deref())
    })
}

#[cfg(feature = "tokenizer")]
fn tokenizer_agent(timeout: std::time::Duration) -> ureq::Agent {
    ureq::builder()
        .timeout(timeout)
        .redirect_auth_headers(ureq::RedirectAuthHeaders::Never)
        .build()
}

#[cfg(feature = "tokenizer")]
fn within_download_deadline(
    timeout: std::time::Duration,
    download: impl FnOnce() -> Result<Vec<u8>, SegmentError> + Send + 'static,
) -> Result<Vec<u8>, SegmentError> {
    let (send, receive) = std::sync::mpsc::channel();
    std::thread::Builder::new().spawn(move || {
        let _ = send.send(download());
    })?;
    receive.recv_timeout(timeout).map_err(|error| {
        SegmentError::Download(format!("tokenizer download did not finish: {error}"))
    })?
}

#[cfg(feature = "tokenizer")]
fn read_tokenizer(
    agent: &ureq::Agent,
    url: &str,
    hub_token: Option<&str>,
) -> Result<Vec<u8>, SegmentError> {
    let mut request = agent.get(url);
    if let Some(token) = hub_token {
        request = request.set("Authorization", &format!("Bearer {token}"));
    }
    let response = request
        .call()
        .map_err(|error| SegmentError::Download(error.to_string()))?;
    bounded_tokenizer_bytes(response.into_reader())
}

#[cfg(feature = "tokenizer")]
fn bounded_tokenizer_bytes(reader: impl std::io::Read) -> Result<Vec<u8>, SegmentError> {
    use std::io::Read;

    let mut bytes = Vec::new();
    reader
        .take(MAX_TOKENIZER_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_TOKENIZER_BYTES {
        return Err(SegmentError::Download("tokenizer exceeds 32 MiB".into()));
    }
    Ok(bytes)
}

#[cfg(feature = "tokenizer")]
fn publish_tokenizer(
    dest: &std::path::Path,
    bytes: &[u8],
    expected_sha256: Option<&str>,
) -> Result<(), SegmentError> {
    if !tokenizer_digest_matches(bytes, expected_sha256) {
        return Err(SegmentError::Download("tokenizer SHA-256 mismatch".into()));
    }
    replace_tokenizer(dest, bytes)
}

#[cfg(feature = "tokenizer")]
fn replace_tokenizer(
    dest: &std::path::Path,
    mut source: impl std::io::Read,
) -> Result<(), SegmentError> {
    let parent = dest.parent().ok_or_else(|| {
        SegmentError::Download("tokenizer cache path has no parent directory".into())
    })?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    std::io::copy(&mut source, &mut temp)?;
    temp.persist(dest).map_err(|error| error.error)?;
    Ok(())
}

#[cfg(feature = "tokenizer")]
fn tokenizer_digest_matches(bytes: &[u8], expected_sha256: Option<&str>) -> bool {
    use sha2::{Digest, Sha256};

    expected_sha256.is_none_or(|expected| format!("{:x}", Sha256::digest(bytes)) == expected)
}

#[cfg(not(feature = "tokenizer"))]
pub fn ensure_tokenizer(
    _profile: ModelProfile,
    _force_download: bool,
) -> Result<PathBuf, SegmentError> {
    Err(SegmentError::Download(
        "tokenizer feature not compiled in".into(),
    ))
}

pub fn has_tokenizer_support() -> bool {
    cfg!(feature = "tokenizer")
}

/// Create a segmenter using the selected profile's cached tokenizer.
///
/// On a cold Hy-MT3 cache, fetch its pinned tokenizer before planning. When the
/// fetch is unavailable, the planner can still apply its configured fallback or
/// require exact budgeting. Other profiles can be downloaded explicitly.
pub fn create_segmenter(profile: ModelProfile) -> Result<Segmenter, SegmentError> {
    let path = tokenizer_path(profile).filter(|path| path.exists());
    let path = path.or_else(|| {
        if profile == ModelProfile::HyMt3_7b && has_tokenizer_support() {
            ensure_tokenizer(profile, false).ok()
        } else {
            None
        }
    });
    match path {
        Some(path) => Segmenter::new(Some(path)),
        None => Ok(Segmenter::fallback()),
    }
}

pub struct Segmenter {
    byte_counting: bool,
    #[cfg(feature = "tokenizer")]
    tokenizer: Option<HfTokenizer>,
    #[cfg(feature = "tokenizer")]
    tokenizer_identity: Option<String>,
}

impl Segmenter {
    pub fn new(tokenizer_path: Option<PathBuf>) -> Result<Self, SegmentError> {
        #[cfg(feature = "tokenizer")]
        {
            use sha2::{Digest, Sha256};
            let loaded = tokenizer_path
                .map(|p| {
                    let bytes = std::fs::read(p)?;
                    let tokenizer = HfTokenizer::from_bytes(&bytes)
                        .map_err(|e| SegmentError::Tokenizer(e.to_string()))?;
                    Ok::<_, SegmentError>((tokenizer, format!("{:x}", Sha256::digest(&bytes))))
                })
                .transpose()?;
            let (tokenizer, tokenizer_identity) = match loaded {
                Some((tokenizer, identity)) => (Some(tokenizer), Some(identity)),
                None => (None, None),
            };
            Ok(Self {
                byte_counting: false,
                tokenizer,
                tokenizer_identity,
            })
        }
        #[cfg(not(feature = "tokenizer"))]
        {
            let _ = tokenizer_path;
            Ok(Self::fallback())
        }
    }

    /// Create a `Segmenter` with the usual token estimate.
    pub fn fallback() -> Self {
        Self {
            byte_counting: false,
            #[cfg(feature = "tokenizer")]
            tokenizer: None,
            #[cfg(feature = "tokenizer")]
            tokenizer_identity: None,
        }
    }

    /// Estimate one token per UTF-8 byte when the request budget uses that unit.
    pub fn byte_counting() -> Self {
        Self {
            byte_counting: true,
            ..Self::fallback()
        }
    }

    pub fn count_tokens(&self, text: &str) -> usize {
        if self.byte_counting {
            return text.len();
        }
        #[cfg(feature = "tokenizer")]
        if let Some(tok) = &self.tokenizer {
            return tok
                .encode(text, false)
                .map(|enc| enc.get_ids().len())
                .unwrap_or_else(|_| estimate_token_count(text));
        }
        estimate_token_count(text)
    }

    /// Digest of the exact bytes loaded as the tokenizer; absent for approximation.
    pub fn tokenizer_identity(&self) -> Option<&str> {
        #[cfg(feature = "tokenizer")]
        {
            self.tokenizer_identity.as_deref()
        }
        #[cfg(not(feature = "tokenizer"))]
        {
            None
        }
    }

    /// Whether this segmenter can use the selected local tokenizer rather than
    /// the byte-based estimate.
    pub fn has_exact_tokenizer(&self) -> bool {
        #[cfg(feature = "tokenizer")]
        {
            self.tokenizer.is_some()
        }
        #[cfg(not(feature = "tokenizer"))]
        {
            false
        }
    }

    /// Count a fully rendered request with the local tokenizer. `None` means
    /// that no tokenizer is loaded or it rejected the text; callers must not
    /// present that result as an exact count.
    pub fn count_tokens_exact(&self, text: &str) -> Option<usize> {
        #[cfg(feature = "tokenizer")]
        {
            self.tokenizer
                .as_ref()
                .and_then(|tokenizer| tokenizer.encode(text, false).ok())
                .map(|encoding| encoding.get_ids().len())
        }
        #[cfg(not(feature = "tokenizer"))]
        {
            let _ = text;
            None
        }
    }

    pub fn segment(&self, text: &str, max_tokens: usize) -> Result<Vec<String>, SegmentError> {
        if max_tokens == 0 {
            return Err(SegmentError::InvalidMaxTokens);
        }
        if text.is_empty() {
            return Ok(vec![]);
        }
        if self.count_tokens(text) <= max_tokens {
            return Ok(vec![text.to_owned()]);
        }

        let mut units: Vec<String> = Vec::new();

        for block in split::split_markdown_blocks(text) {
            match block {
                // Fenced code and tables are atomic. Do not emit an oversized
                // atomic unit: a caller cannot safely submit it to a bounded
                // context window without an explicit split/placeholder policy.
                split::MarkdownBlock::FencedCode(s) | split::MarkdownBlock::Table(s) => {
                    let tokens = self.count_tokens(&s);
                    if tokens > max_tokens {
                        return Err(SegmentError::ProtectedBlockTooLarge { tokens, max_tokens });
                    }
                    units.push(s);
                }
                // Blockquotes are split at line boundaries when oversized,
                // preserving the `>` prefix on every resulting segment.
                split::MarkdownBlock::Blockquote(s) => {
                    if self.count_tokens(&s) <= max_tokens {
                        units.push(s);
                    } else {
                        units.extend(self.split_blockquote(&s, max_tokens));
                    }
                }
                // Lists split at top-level item boundaries when oversized.
                split::MarkdownBlock::List(s) => {
                    if self.count_tokens(&s) <= max_tokens {
                        units.push(s);
                    } else {
                        for item in split::split_list_items(&s) {
                            self.add_text_units(&mut units, &item, max_tokens)?;
                        }
                    }
                }
                // Normal paragraphs use the sentence→clause→word→char hierarchy.
                split::MarkdownBlock::Normal(s) => {
                    self.add_text_units(&mut units, &s, max_tokens)?;
                }
            }
        }

        self.pack_units(units, max_tokens)
    }

    /// Recursively split a normal text chunk using sentence → clause → word → char.
    fn add_text_units(
        &self,
        units: &mut Vec<String>,
        text: &str,
        max_tokens: usize,
    ) -> Result<(), SegmentError> {
        if self.count_tokens(text) <= max_tokens {
            units.push(text.to_owned());
            return Ok(());
        }
        for sentence in split::split_sentences(text) {
            if self.count_tokens(&sentence) <= max_tokens {
                units.push(sentence);
                continue;
            }
            for clause in split::split_clauses(&sentence) {
                if self.count_tokens(&clause) <= max_tokens {
                    units.push(clause);
                    continue;
                }
                units.extend(self.split_word_or_character(&clause, max_tokens)?);
            }
        }
        Ok(())
    }

    /// Split an oversized blockquote at line boundaries, keeping `>` prefixes.
    fn split_blockquote(&self, text: &str, max_tokens: usize) -> Vec<String> {
        let mut segments: Vec<String> = Vec::new();
        let mut current = String::new();

        for line in text.split_inclusive('\n') {
            let candidate = format!("{current}{line}");
            if !current.is_empty() && self.count_tokens(&candidate) > max_tokens {
                segments.push(std::mem::take(&mut current));
                current = line.to_owned();
            } else {
                current = candidate;
            }
        }

        if !current.is_empty() {
            segments.push(current);
        }

        segments
    }

    fn split_word_or_character(
        &self,
        text: &str,
        max_tokens: usize,
    ) -> Result<Vec<String>, SegmentError> {
        let word_units: Vec<String> = split::split_on_whitespace(text);

        if word_units.len() > 1 {
            let mut chunks: Vec<String> = Vec::new();
            for unit in word_units {
                if self.count_tokens(&unit) <= max_tokens {
                    chunks.push(unit);
                } else {
                    chunks.extend(self.split_characters(&unit, max_tokens)?);
                }
            }
            return self.pack_units(chunks, max_tokens);
        }

        self.split_characters(text, max_tokens)
    }

    fn split_characters(&self, text: &str, max_tokens: usize) -> Result<Vec<String>, SegmentError> {
        let mut chunks: Vec<String> = Vec::new();
        let mut current = String::new();

        for ch in text.chars() {
            let ch_str = ch.to_string();
            if self.count_tokens(&ch_str) > max_tokens {
                return Err(SegmentError::MaxTokensTooSmall);
            }
            let candidate = format!("{current}{ch}");
            if !current.is_empty() && self.count_tokens(&candidate) > max_tokens {
                chunks.push(std::mem::take(&mut current));
                current = ch_str;
            } else {
                current = candidate;
            }
        }

        if !current.is_empty() {
            chunks.push(current);
        }

        Ok(chunks)
    }

    fn pack_units(
        &self,
        units: Vec<String>,
        max_tokens: usize,
    ) -> Result<Vec<String>, SegmentError> {
        let mut segments: Vec<String> = Vec::new();
        let mut current = String::new();

        for unit in units {
            if unit.is_empty() {
                continue;
            }
            if self.count_tokens(&unit) > max_tokens {
                return Err(SegmentError::UnitExceedsMaxTokens);
            }
            let candidate = format!("{current}{unit}");
            if !current.is_empty() && self.count_tokens(&candidate) > max_tokens {
                segments.push(std::mem::take(&mut current));
                current = unit;
            } else {
                current = candidate;
            }
        }

        if !current.is_empty() {
            segments.push(current);
        }

        Ok(segments)
    }
}
