//! Local directory snapshot: load, search, and look up companies.
//!
//! The snapshot is the same read-only export the production directory serves:
//! JSON (or gzipped JSON) with a `companies` array. This crate never invents
//! records — an empty result or a failed lookup means "not in this snapshot".

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::Path;

/// Deterministic matching core (hard filters, soft scoring, ranking).
///
/// Owned by this crate so [`DirectoryIndex`] can expose ranking directly;
/// `rawmate-matching` re-exports these items as a compatibility facade.
pub mod matching;

pub use matching::{
    match_company, parse_criteria_json, rank, rank_all, rank_index, rank_semantic, CriterionKind,
    CriterionResult, CriterionStatus, Evidence, MatchCriteria, MatchError, MatchProvenance,
    MatchResult, RankedPage, ScoreWeights, SemanticStage,
};

/// Top-level snapshot envelope. `reviews` and `catalogue` are intentionally
/// ignored: this slice only needs the company read model.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Snapshot {
    #[serde(default)]
    pub version: u32,
    #[serde(default)]
    pub generated_at: Option<String>,
    #[serde(default)]
    pub companies: Vec<Company>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct Company {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub slug: String,
    #[serde(default)]
    pub company_name: String,
    #[serde(default)]
    pub company_type: Option<String>,
    #[serde(default)]
    pub location: Option<String>,
    #[serde(default)]
    pub country: Option<String>,
    #[serde(default)]
    pub state_code: Option<String>,
    #[serde(default)]
    pub city: Option<String>,
    #[serde(default)]
    pub categories: Vec<String>,
    #[serde(default)]
    pub products: Vec<String>,
    #[serde(default)]
    pub website: Option<String>,
    #[serde(default)]
    pub phone: Option<String>,
    #[serde(default)]
    pub email: Option<String>,
    #[serde(default)]
    pub verified: Option<bool>,
    #[serde(default)]
    pub rating: Option<f32>,
    #[serde(default)]
    pub rating_count: Option<u64>,
    #[serde(default)]
    pub source: Option<String>,
    /// Long-form description when the source provides one (API mode only;
    /// local snapshots may leave it unset).
    #[serde(default)]
    pub description: Option<String>,
    /// Canonical public URL for the company page, when known.
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub scraped_at: Option<String>,
    #[serde(default)]
    pub created_at: Option<String>,
}

/// A directory query. `limit` is clamped to 1..=50 by the tool; the library
/// treats 0 as "default 10" for convenience. `offset` is 0-based.
#[derive(Debug, Clone, Default)]
pub struct SearchQuery {
    pub text: String,
    pub country: Option<String>,
    pub state: Option<String>,
    pub category: Option<String>,
    pub company_type: Option<String>,
    pub limit: usize,
    pub offset: usize,
}

impl SearchQuery {
    pub fn new(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            ..Default::default()
        }
    }

    fn effective_limit(&self) -> usize {
        if self.limit == 0 {
            10
        } else {
            self.limit.min(50)
        }
    }
}

#[derive(Debug)]
pub struct DirectoryIndex {
    version: u32,
    generated_at: Option<String>,
    companies: Vec<Company>,
}

impl DirectoryIndex {
    /// Load a JSON or gzipped JSON snapshot from `path`.
    pub fn load(path: &Path) -> Result<Self, DirectoryError> {
        let bytes = std::fs::read(path).map_err(|e| DirectoryError::Read {
            path: path.display().to_string(),
            source: e,
        })?;
        let text = if is_gzip(&bytes) {
            let mut decoder = flate2::read::GzDecoder::new(&bytes[..]);
            let mut text = String::new();
            std::io::Read::read_to_string(&mut decoder, &mut text).map_err(|e| {
                DirectoryError::Read {
                    path: path.display().to_string(),
                    source: e,
                }
            })?;
            text
        } else {
            String::from_utf8(bytes).map_err(|_| DirectoryError::Utf8 {
                path: path.display().to_string(),
            })?
        };

        let snapshot: Snapshot =
            serde_json::from_str(&text).map_err(|e| DirectoryError::Parse {
                path: path.display().to_string(),
                source: e,
            })?;
        Ok(Self::from_snapshot(snapshot))
    }

    pub fn from_snapshot(snapshot: Snapshot) -> Self {
        Self {
            version: snapshot.version,
            generated_at: snapshot.generated_at.clone(),
            companies: snapshot
                .companies
                .into_iter()
                .filter(|c| !c.id.is_empty() || !c.slug.is_empty() || !c.company_name.is_empty())
                .collect(),
        }
    }

    pub fn version(&self) -> u32 {
        self.version
    }

    pub fn generated_at(&self) -> Option<&str> {
        self.generated_at.as_deref()
    }

    pub fn len(&self) -> usize {
        self.companies.len()
    }

    pub fn is_empty(&self) -> bool {
        self.companies.is_empty()
    }

    /// Search companies. Filters are hard filters; text is scored (exact name
    /// and domain first, then token overlap, then categories/products/location).
    /// Results are deterministic: score desc, then name asc.
    pub fn search(&self, query: &SearchQuery) -> Vec<&Company> {
        self.search_scored(query)
            .into_iter()
            .map(|(_, c)| c)
            .collect()
    }

    /// Same as [`DirectoryIndex::search`] but keeps the score with each hit.
    pub fn search_scored(&self, query: &SearchQuery) -> Vec<(u64, &Company)> {
        let mut scored: Vec<(u64, &Company)> = self
            .companies
            .iter()
            .filter(|c| matches_filters(c, query))
            .map(|c| (score(c, query), c))
            .filter(|(s, _)| *s > 0 || query.text.trim().is_empty())
            .collect();

        scored.sort_by(|a, b| {
            b.0.cmp(&a.0).then_with(|| {
                a.1.company_name
                    .to_lowercase()
                    .cmp(&b.1.company_name.to_lowercase())
            })
        });

        scored
            .into_iter()
            .skip(query.offset)
            .take(query.effective_limit())
            .collect()
    }

    /// Look up by id, slug, or website domain (with or without scheme/www/path).
    pub fn get(&self, key: &str) -> Option<&Company> {
        let key = key.trim();
        if key.is_empty() {
            return None;
        }
        self.companies
            .iter()
            .find(|c| c.id == key || c.slug == key)
            .or_else(|| {
                let needle = normalize_domain(key);
                if needle.is_empty() {
                    return None;
                }
                self.companies.iter().find(|c| {
                    c.website
                        .as_deref()
                        .map(|w| normalize_domain(w) == needle)
                        .unwrap_or(false)
                })
            })
    }
}

impl DirectoryIndex {
    /// Iterate every company in the snapshot, in snapshot order.
    pub fn companies(&self) -> impl Iterator<Item = &Company> + '_ {
        self.companies.iter()
    }

    /// Rank every company against `criteria`, dropping hard-filtered
    /// candidates. Ordering is deterministic: score desc, then company name
    /// asc (case-insensitive); remaining ties keep snapshot order.
    ///
    /// Each result carries its soft-criterion explanations
    /// ([`MatchResult::criteria`]) and, when hard-filtered, an empty score
    /// plus [`MatchResult::exclusion_reasons`] — excluded companies are
    /// omitted here; use [`DirectoryIndex::rank_all`] to see them.
    pub fn rank(&self, criteria: &MatchCriteria) -> Vec<MatchResult> {
        rank(criteria, self.companies())
    }

    /// Like [`DirectoryIndex::rank`] but keeps hard-filtered companies
    /// (score 0.0, with exclusion reasons) at the end for debugging.
    pub fn rank_all(&self, criteria: &MatchCriteria) -> Vec<MatchResult> {
        rank_all(criteria, self.companies())
    }

    /// A deterministic page of the ranking.
    ///
    /// The full ranking is computed first and then sliced, so pages are stable:
    /// concatenating pages 0..n in order reproduces [`DirectoryIndex::rank`]
    /// exactly, with no duplicates or gaps. `offset` is 0-based; `limit == 0`
    /// means "everything from `offset` onward". `total` counts non-excluded
    /// matches, so paging stops when `offset + len == total`.
    ///
    /// Cost is O(n log n) per call (the full ranking is built per page).
    pub fn rank_page(&self, criteria: &MatchCriteria, limit: usize, offset: usize) -> RankedPage {
        RankedPage::new(&self.rank(criteria), limit, offset)
    }

    /// Rank every eligible company, then pass each result through an optional
    /// [`SemanticStage`] (e.g. embedding similarity). Excluded companies never
    /// reach the stage and are omitted from the output. Ordering remains
    /// deterministic (score desc, then name asc).
    pub fn rank_semantic<S: SemanticStage>(
        &self,
        criteria: &MatchCriteria,
        stage: &S,
    ) -> Vec<MatchResult> {
        rank_semantic(criteria, self.companies(), stage)
    }
}

/// Full stored record for a company, plus an optional search score.
pub fn company_json(c: &Company, score: Option<u64>) -> Value {
    let mut value = serde_json::to_value(c).expect("Company serializes");
    if let Some(obj) = value.as_object_mut() {
        obj.insert("score".into(), json!(score));
    }
    value
}

fn is_gzip(bytes: &[u8]) -> bool {
    bytes.len() >= 2 && bytes[0] == 0x1f && bytes[1] == 0x8b
}

fn normalize_domain(input: &str) -> String {
    let mut value = input.trim().to_lowercase();
    if let Some(rest) = value
        .strip_prefix("https://")
        .or_else(|| value.strip_prefix("http://"))
    {
        value = rest.to_string();
    }
    if let Some(rest) = value.strip_prefix("www.") {
        value = rest.to_string();
    }
    value.split('/').next().unwrap_or(&value).to_string()
}

fn matches_filters(company: &Company, query: &SearchQuery) -> bool {
    if let Some(country) = query.country.as_deref().map(str::trim) {
        if !country.is_empty() && !eq_opt(country, company.country.as_deref()) {
            return false;
        }
    }
    if let Some(state) = query.state.as_deref().map(str::trim) {
        if !state.is_empty() && !eq_opt(state, company.state_code.as_deref()) {
            return false;
        }
    }
    if let Some(category) = query.category.as_deref().map(str::trim) {
        if !category.is_empty() {
            let category_l = category.to_lowercase();
            let ok = company.categories.iter().any(|c| {
                let c_l = c.to_lowercase();
                c_l.contains(&category_l) || category_l.contains(&c_l)
            });
            if !ok {
                return false;
            }
        }
    }
    if let Some(kind) = query.company_type.as_deref().map(str::trim) {
        if !kind.is_empty() && !eq_opt(kind, company.company_type.as_deref()) {
            return false;
        }
    }
    true
}

fn eq_opt(needle: &str, haystack: Option<&str>) -> bool {
    haystack
        .map(|h| h.eq_ignore_ascii_case(needle))
        .unwrap_or(false)
}

fn score(company: &Company, query: &SearchQuery) -> u64 {
    let text = query.text.trim().to_lowercase();
    if text.is_empty() {
        return 0;
    }

    let name = company.company_name.to_lowercase();
    if name == text {
        return 1000;
    }

    let mut score = 0u64;

    if let Some(website) = company.website.as_deref() {
        let domain = normalize_domain(website);
        if domain == text
            || (!domain.is_empty()
                && (domain.ends_with(&format!(".{text}")) || text.ends_with(&format!(".{domain}"))))
        {
            return 900;
        }
    }

    let name_tokens: Vec<String> = tokenize(&name);
    let query_tokens = tokenize(&text);
    if !query_tokens.is_empty() {
        if query_tokens
            .iter()
            .all(|t| name_tokens.iter().any(|n| n == t))
        {
            score += 300;
        } else if name.contains(&text) {
            score += 250;
        } else if query_tokens.iter().any(|t| name.contains(t.as_str())) {
            score += 120;
        }
    }

    let categories = company.categories.join(" ").to_lowercase();
    let products = company.products.join(" ").to_lowercase();
    for token in &query_tokens {
        if categories.contains(token.as_str()) {
            score += 60;
        }
        if products.contains(token.as_str()) {
            score += 40;
        }
    }

    let location = company.location.as_deref().unwrap_or("").to_lowercase();
    if query_tokens.iter().any(|t| location.contains(t.as_str())) {
        score += 30;
    }

    score
}

fn tokenize(input: &str) -> Vec<String> {
    input
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .map(|t| t.to_lowercase())
        .collect()
}

// ---------- snapshot download ----------
//
// `download_snapshot` fetches a directory export (plain JSON or `.json.gz`)
// from a URL and installs it at `dest` atomically: bytes go to a sibling temp
// file first, an optional SHA-256 checksum is verified, then the file is
// renamed into place. A failed download never leaves a partial snapshot.
//
// This is a library helper only — wiring it to `network.snapshot_url` is the
// CLI's job. Nothing here runs unless called, so offline-first is preserved.

/// Default upper bound for a snapshot download (512 MiB). Directory exports
/// are large but bounded; the cap prevents a hostile/misconfigured URL from
/// filling the disk.
pub const DEFAULT_MAX_SNAPSHOT_BYTES: u64 = 512 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct DownloadOptions {
    /// Reject responses larger than this many bytes.
    pub max_bytes: u64,
    /// Expected lowercase/uppercase hex SHA-256 of the payload. When `None`
    /// and `fetch_sidecar_checksum` is true, `{url}.sha256` is fetched first.
    pub sha256: Option<String>,
    /// Try `GET {url}.sha256` for a checksum companion when `sha256` is unset.
    pub fetch_sidecar_checksum: bool,
    /// Request timeout.
    pub timeout: std::time::Duration,
}

impl Default for DownloadOptions {
    fn default() -> Self {
        Self {
            max_bytes: DEFAULT_MAX_SNAPSHOT_BYTES,
            sha256: None,
            fetch_sidecar_checksum: true,
            timeout: std::time::Duration::from_secs(120),
        }
    }
}

/// Outcome of a successful [`DirectoryIndex::download_snapshot`].
#[derive(Debug, Clone)]
pub struct DownloadedSnapshot {
    /// Final on-disk path (the `dest` argument).
    pub path: std::path::PathBuf,
    /// Bytes written.
    pub bytes: u64,
    /// Hex SHA-256 of the payload (computed locally, always present).
    pub sha256: String,
    /// `true` when the checksum was verified against an expected value.
    pub checksum_verified: bool,
}

impl DirectoryIndex {
    /// Download a snapshot from `url` to `dest` (JSON or gzipped JSON).
    ///
    /// `opts.sha256` pins the expected checksum; when unset and
    /// `opts.fetch_sidecar_checksum` is set, `{url}.sha256` is fetched and
    /// used if it parses as a hex digest (a missing/unparseable sidecar is
    /// not an error — verification is then skipped and reported as
    /// `checksum_verified: false`).
    ///
    /// The write is atomic: the payload lands in a temp sibling file, is
    /// fsynced, checksum-verified, then renamed over `dest`.
    pub async fn download_snapshot(
        url: &str,
        dest: &Path,
        opts: &DownloadOptions,
    ) -> Result<DownloadedSnapshot, DirectoryError> {
        let client = reqwest::Client::builder()
            .timeout(opts.timeout)
            .build()
            .map_err(|e| DirectoryError::Download {
                url: url.to_string(),
                message: format!("http client: {e}"),
            })?;

        let expected = match &opts.sha256 {
            Some(s) => Some(normalize_sha256(s)?),
            None if opts.fetch_sidecar_checksum => {
                fetch_sidecar_checksum(&client, url, opts.timeout).await
            }
            None => None,
        };

        let mut resp = client
            .get(url)
            .send()
            .await
            .map_err(|e| DirectoryError::Download {
                url: url.to_string(),
                message: e.to_string(),
            })?;
        let status = resp.status();
        if !status.is_success() {
            return Err(DirectoryError::Download {
                url: url.to_string(),
                message: format!("HTTP {status}"),
            });
        }
        if let Some(len) = resp.content_length() {
            if len > opts.max_bytes {
                return Err(DirectoryError::TooLarge {
                    url: url.to_string(),
                    bytes: len,
                    max: opts.max_bytes,
                });
            }
        }

        // Stream to the temp file with a hard byte cap so a lying/missing
        // Content-Length cannot bypass max_bytes.
        let tmp = temp_path_for(dest);
        let write_result = async {
            use tokio::io::AsyncWriteExt;
            let mut file = tokio::fs::File::create(&tmp).await.map_err(io_err)?;
            let mut written: u64 = 0;
            while let Some(chunk) = resp.chunk().await.map_err(|e| DirectoryError::Download {
                url: url.to_string(),
                message: e.to_string(),
            })? {
                written += chunk.len() as u64;
                if written > opts.max_bytes {
                    return Err(DirectoryError::TooLarge {
                        url: url.to_string(),
                        bytes: written,
                        max: opts.max_bytes,
                    });
                }
                file.write_all(&chunk).await.map_err(io_err)?;
            }
            file.sync_all().await.map_err(io_err)?;
            Ok::<u64, DirectoryError>(written)
        }
        .await;

        let bytes = match write_result {
            Ok(b) => b,
            Err(e) => {
                let _ = tokio::fs::remove_file(&tmp).await;
                return Err(e);
            }
        };

        let digest = match sha256_file_hex(&tmp).await {
            Ok(d) => d,
            Err(e) => {
                let _ = tokio::fs::remove_file(&tmp).await;
                return Err(e);
            }
        };
        let checksum_verified = match &expected {
            Some(exp) if *exp != digest => {
                let _ = tokio::fs::remove_file(&tmp).await;
                return Err(DirectoryError::Checksum {
                    message: format!("sha256 mismatch: expected {exp}, got {digest}"),
                });
            }
            Some(_) => true,
            None => false,
        };

        // Atomic install: rename temp over dest. Same-filesystem rename is
        // atomic on all supported platforms.
        tokio::fs::rename(&tmp, dest)
            .await
            .map_err(|e| DirectoryError::Write {
                path: dest.display().to_string(),
                source: e,
            })?;

        Ok(DownloadedSnapshot {
            path: dest.to_path_buf(),
            bytes,
            sha256: digest,
            checksum_verified,
        })
    }
}

fn io_err(e: std::io::Error) -> DirectoryError {
    DirectoryError::Io(e.to_string())
}

/// Sibling temp path for an atomic download: `dest` + `.part-<pid>`.
fn temp_path_for(dest: &Path) -> std::path::PathBuf {
    let mut name = dest
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_else(|| "snapshot".into());
    name.push(format!(".part-{}", std::process::id()));
    dest.with_file_name(name)
}

/// Parse/normalize a user-supplied or sidecar checksum to lowercase hex.
fn normalize_sha256(input: &str) -> Result<String, DirectoryError> {
    let hex_part = input
        .split_whitespace()
        .next()
        .unwrap_or("")
        .trim()
        .to_lowercase();
    if hex_part.len() == 64 && hex_part.chars().all(|c| c.is_ascii_hexdigit()) {
        Ok(hex_part)
    } else {
        Err(DirectoryError::Checksum {
            message: format!("invalid sha256 digest '{input}'"),
        })
    }
}

/// Extract a sha256 hex digest from a `.sha256` sidecar body. Sidecars come
/// in two common shapes: bare hex, or `<hex>  <filename>` (sha256sum format).
/// Returns `None` when no plausible digest is present.
pub fn parse_sha256_sidecar(text: &str) -> Option<String> {
    let token = text.split_whitespace().next()?;
    if token.len() == 64 && token.chars().all(|c| c.is_ascii_hexdigit()) {
        Some(token.to_lowercase())
    } else {
        None
    }
}

/// Fetch `{url}.sha256` and parse it. Any failure (404, network, garbage)
/// yields `None` — a missing sidecar is not an error.
async fn fetch_sidecar_checksum(
    client: &reqwest::Client,
    url: &str,
    timeout: std::time::Duration,
) -> Option<String> {
    let sidecar_url = format!("{url}.sha256");
    let text = tokio::time::timeout(timeout, async {
        let res = client.get(&sidecar_url).send().await.ok()?;
        if !res.status().is_success() {
            return None;
        }
        res.text().await.ok()
    })
    .await
    .ok()
    .flatten()?;
    parse_sha256_sidecar(&text)
}

/// Pure checksum check over in-memory bytes (also used by tests).
pub fn verify_checksum(bytes: &[u8], expected_hex: &str) -> bool {
    use sha2::Digest;
    let Ok(expected) = normalize_sha256(expected_hex) else {
        return false;
    };
    let actual = hex::encode(sha2::Sha256::digest(bytes));
    actual == expected
}

/// Compute the hex SHA-256 of a file without loading it all at once.
async fn sha256_file_hex(path: &Path) -> Result<String, DirectoryError> {
    use sha2::Digest;
    use tokio::io::AsyncReadExt;
    let mut file = tokio::fs::File::open(path)
        .await
        .map_err(|e| DirectoryError::Io(e.to_string()))?;
    let mut hasher = sha2::Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .await
            .map_err(|e| DirectoryError::Io(e.to_string()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

#[derive(Debug, thiserror::Error)]
pub enum DirectoryError {
    #[error("read {path}: {source}")]
    Read {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("invalid UTF-8 in {path}")]
    Utf8 { path: String },
    #[error("invalid directory snapshot {path}: {source}")]
    Parse {
        path: String,
        #[source]
        source: serde_json::Error,
    },
    #[error("download {url} failed: {message}")]
    Download { url: String, message: String },
    #[error("download {url} exceeded size limit ({bytes} > {max} bytes)")]
    TooLarge { url: String, bytes: u64, max: u64 },
    #[error("checksum error: {message}")]
    Checksum { message: String },
    #[error("write {path}: {source}")]
    Write {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("io error: {0}")]
    Io(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_index() -> DirectoryIndex {
        let snapshot = Snapshot {
            version: 1,
            generated_at: Some("2026-12-16T00:00:00Z".into()),
            companies: vec![
                Company {
                    id: "c1".into(),
                    slug: "anil-soap".into(),
                    company_name: "Anil Soap Industries".into(),
                    company_type: Some("supplier".into()),
                    location: Some("Mumbai, India".into()),
                    country: Some("IN".into()),
                    state_code: Some("MH".into()),
                    city: Some("Mumbai".into()),
                    categories: vec!["hotel soap toiletries".into()],
                    products: vec!["Bath Soap".into(), "Hand Wash".into()],
                    website: Some("https://www.anilsoapindustries.co.in".into()),
                    phone: Some("+91 12345 67890".into()),
                    email: None,
                    verified: Some(true),
                    rating: Some(4.5),
                    rating_count: Some(12),
                    source: Some("exa".into()),
                    description: None,
                    url: None,
                    scraped_at: None,
                    created_at: None,
                },
                Company {
                    id: "c2".into(),
                    slug: "tropical-products".into(),
                    company_name: "Tropical Products, Inc.".into(),
                    company_type: Some("supplier".into()),
                    location: Some("Salem, MA, USA".into()),
                    country: Some("US".into()),
                    state_code: Some("MA".into()),
                    city: Some("Salem".into()),
                    categories: vec!["hotel soap toiletries".into()],
                    products: vec!["shampoos".into(), "castile soaps".into()],
                    website: Some("https://tropicalproducts.com".into()),
                    phone: None,
                    email: None,
                    verified: Some(true),
                    rating: None,
                    rating_count: Some(0),
                    source: Some("exa".into()),
                    description: None,
                    url: None,
                    scraped_at: None,
                    created_at: None,
                },
                Company {
                    id: "c3".into(),
                    slug: "berenz-packaging".into(),
                    company_name: "Berenz Packaging Corporation".into(),
                    company_type: Some("supplier".into()),
                    location: Some("Menomonee Falls, WI, USA".into()),
                    country: Some("US".into()),
                    state_code: Some("WI".into()),
                    city: Some("Menomonee Falls".into()),
                    categories: vec!["corrugated packaging boxes".into()],
                    products: vec!["Boxes".into(), "Cartons".into()],
                    website: Some("https://berenzpackaging.com".into()),
                    phone: None,
                    email: None,
                    verified: Some(false),
                    rating: None,
                    rating_count: Some(0),
                    source: Some("exa".into()),
                    description: None,
                    url: None,
                    scraped_at: None,
                    created_at: None,
                },
                Company {
                    id: "c4".into(),
                    slug: "test-buyer".into(),
                    company_name: "Test Buyer LLC".into(),
                    company_type: Some("buyer".into()),
                    country: Some("IN".into()),
                    ..Default::default()
                },
            ],
        };
        DirectoryIndex::from_snapshot(snapshot)
    }

    #[test]
    fn search_ranks_name_match_first_and_respects_country() {
        let index = sample_index();
        let results = index.search(&SearchQuery {
            text: "soap".into(),
            country: Some("US".into()),
            limit: 10,
            ..Default::default()
        });
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].id, "c2");
    }

    #[test]
    fn search_matches_products_and_category() {
        let index = sample_index();
        let results = index.search(&SearchQuery {
            text: "cartons".into(),
            limit: 10,
            ..Default::default()
        });
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].id, "c3");

        let results = index.search(&SearchQuery {
            text: "soap".into(),
            category: Some("packaging".into()),
            limit: 10,
            ..Default::default()
        });
        assert!(results.is_empty());
    }

    #[test]
    fn search_empty_text_returns_companies_deterministically() {
        let index = sample_index();
        let results = index.search(&SearchQuery {
            text: String::new(),
            country: Some("US".into()),
            limit: 2,
            ..Default::default()
        });
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].company_name, "Berenz Packaging Corporation");
        assert_eq!(results[1].company_name, "Tropical Products, Inc.");
    }

    #[test]
    fn search_offset_pages_and_filters_by_company_type() {
        let index = sample_index();

        let page1 = index.search(&SearchQuery {
            text: String::new(),
            country: Some("US".into()),
            limit: 1,
            ..Default::default()
        });
        let page2 = index.search(&SearchQuery {
            text: String::new(),
            country: Some("US".into()),
            limit: 1,
            offset: 1,
            ..Default::default()
        });
        assert_eq!(page1.len(), 1);
        assert_eq!(page2.len(), 1);
        assert_ne!(page1[0].id, page2[0].id);

        let suppliers = index.search(&SearchQuery {
            text: String::new(),
            company_type: Some("supplier".into()),
            limit: 10,
            ..Default::default()
        });
        assert_eq!(suppliers.len(), 3);

        let buyers = index.search(&SearchQuery {
            text: String::new(),
            company_type: Some("buyer".into()),
            limit: 10,
            ..Default::default()
        });
        assert_eq!(buyers.len(), 1);
        assert_eq!(buyers[0].id, "c4");
    }

    #[test]
    fn lookup_by_id_slug_and_domain() {
        let index = sample_index();
        assert_eq!(
            index.get("c1").unwrap().company_name,
            "Anil Soap Industries"
        );
        assert_eq!(index.get("anil-soap").unwrap().id, "c1");
        assert_eq!(
            index
                .get("https://www.tropicalproducts.com/about")
                .unwrap()
                .id,
            "c2"
        );
        assert!(index.get("nobody").is_none());
    }

    #[test]
    fn loads_gzip_snapshot() {
        let snapshot = Snapshot {
            version: 1,
            generated_at: Some("2026-12-16T00:00:00Z".into()),
            companies: vec![Company {
                id: "gzip-1".into(),
                slug: "gzip-one".into(),
                company_name: "Gzip One".into(),
                ..Default::default()
            }],
        };
        let json = serde_json::to_string(&snapshot).unwrap();
        let path = std::env::temp_dir().join(format!(
            "rawmate-directory-test-{}.json.gz",
            std::process::id()
        ));
        let gz = flate2::Compression::default();
        {
            let file = std::fs::File::create(&path).unwrap();
            let mut encoder = flate2::write::GzEncoder::new(file, gz);
            std::io::Write::write_all(&mut encoder, json.as_bytes()).unwrap();
            encoder.finish().unwrap();
        }

        let index = DirectoryIndex::load(&path).unwrap();
        assert_eq!(index.len(), 1);
        assert_eq!(index.get("gzip-1").unwrap().company_name, "Gzip One");
        assert_eq!(index.search(&SearchQuery::new("gzip")).len(), 1);

        std::fs::remove_file(&path).ok();
    }

    // ---------- snapshot download helpers (pure logic, no network) ----------

    #[test]
    fn parse_sha256_sidecar_accepts_bare_and_sum_formats() {
        let hex = "a".repeat(64);
        assert_eq!(parse_sha256_sidecar(&hex).as_deref(), Some(hex.as_str()));
        assert_eq!(
            parse_sha256_sidecar(&format!("{hex}  snapshot.json.gz")).as_deref(),
            Some(hex.as_str())
        );
        // uppercase normalizes to lowercase
        let upper = "AB".repeat(32);
        assert_eq!(
            parse_sha256_sidecar(&upper).as_deref(),
            Some(upper.to_lowercase().as_str())
        );
        assert!(parse_sha256_sidecar("").is_none());
        assert!(parse_sha256_sidecar("not-a-checksum").is_none());
        assert!(parse_sha256_sidecar(&"g".repeat(64)).is_none());
    }

    #[test]
    fn verify_checksum_matches_sha256() {
        let bytes = b"hello rawmate";
        use sha2::Digest;
        let digest = hex::encode(sha2::Sha256::digest(bytes));
        assert!(verify_checksum(bytes, &digest));
        assert!(verify_checksum(bytes, &digest.to_uppercase()));
        assert!(!verify_checksum(bytes, &"0".repeat(64)));
        assert!(!verify_checksum(bytes, "garbage"));
    }

    #[test]
    fn temp_path_for_is_sibling_with_part_suffix() {
        let dest = Path::new("/data/snapshots/dir.json.gz");
        let tmp = temp_path_for(dest);
        assert_eq!(tmp.parent(), dest.parent());
        let name = tmp.file_name().unwrap().to_string_lossy();
        assert!(name.starts_with("dir.json.gz.part-"));
    }

    #[test]
    fn download_options_default_is_bounded() {
        let opts = DownloadOptions::default();
        assert_eq!(opts.max_bytes, DEFAULT_MAX_SNAPSHOT_BYTES);
        assert!(opts.fetch_sidecar_checksum);
        assert!(opts.sha256.is_none());
    }

    async fn spawn_http_response(status: &str, content_type: &str, body: Vec<u8>) -> String {
        use tokio::io::AsyncWriteExt;
        let status = status.to_string();
        let content_type = content_type.to_string();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = tokio::io::AsyncReadExt::read(&mut socket, &mut buf).await;
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.write_all(&body).await;
            }
        });
        format!("http://{addr}/snapshot.json")
    }

    #[tokio::test]
    async fn download_snapshot_writes_atomically_and_verifies_checksum() {
        let body = b"{\"version\":1,\"companies\":[]}".to_vec();
        use sha2::Digest;
        let digest = hex::encode(sha2::Sha256::digest(&body));
        let url = spawn_http_response("200 OK", "application/json", body.clone()).await;

        let dir = std::env::temp_dir().join(format!(
            "rawmate-dir-dl-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("snapshot.json");
        let opts = DownloadOptions {
            max_bytes: 1024 * 1024,
            sha256: Some(digest.clone()),
            fetch_sidecar_checksum: false,
            timeout: std::time::Duration::from_secs(5),
        };

        let out = DirectoryIndex::download_snapshot(&url, &dest, &opts)
            .await
            .unwrap();
        assert_eq!(out.bytes, body.len() as u64);
        assert_eq!(out.sha256, digest);
        assert!(out.checksum_verified);
        assert_eq!(std::fs::read(&dest).unwrap(), body);
        // temp file cleaned up (atomic rename moved it)
        assert!(!temp_path_for(&dest).exists());

        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn download_snapshot_rejects_oversize_and_leaves_no_dest() {
        let body = vec![b'x'; 128];
        let url = spawn_http_response("200 OK", "application/octet-stream", body).await;
        let dir = std::env::temp_dir().join(format!(
            "rawmate-dir-dl-big-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("snapshot.json");
        let opts = DownloadOptions {
            max_bytes: 64,
            sha256: None,
            fetch_sidecar_checksum: false,
            timeout: std::time::Duration::from_secs(5),
        };

        let err = DirectoryIndex::download_snapshot(&url, &dest, &opts)
            .await
            .unwrap_err();
        match err {
            DirectoryError::TooLarge { max, .. } => assert_eq!(max, 64),
            other => panic!("expected TooLarge, got {other:?}"),
        }
        assert!(!dest.exists(), "oversize download must not create dest");
        assert!(
            !temp_path_for(&dest).exists(),
            "oversize download must remove temp file"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn download_snapshot_rejects_checksum_mismatch_and_leaves_no_dest() {
        let body = b"{\"version\":1,\"companies\":[]}".to_vec();
        let url = spawn_http_response("200 OK", "application/json", body).await;
        let dir = std::env::temp_dir().join(format!(
            "rawmate-dir-dl-badsum-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("snapshot.json");
        let opts = DownloadOptions {
            max_bytes: 1024 * 1024,
            sha256: Some("0".repeat(64)),
            fetch_sidecar_checksum: false,
            timeout: std::time::Duration::from_secs(5),
        };

        let err = DirectoryIndex::download_snapshot(&url, &dest, &opts)
            .await
            .unwrap_err();
        match err {
            DirectoryError::Checksum { message } => assert!(message.contains("mismatch")),
            other => panic!("expected Checksum, got {other:?}"),
        }
        assert!(!dest.exists(), "checksum failure must not create dest");
        assert!(
            !temp_path_for(&dest).exists(),
            "checksum failure must remove temp file"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn download_snapshot_rejects_http_error_status() {
        let url = spawn_http_response("404 Not Found", "text/plain", b"nope".to_vec()).await;
        let dir = std::env::temp_dir().join(format!(
            "rawmate-dir-dl-404-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("snapshot.json");
        let opts = DownloadOptions {
            max_bytes: 1024,
            sha256: None,
            fetch_sidecar_checksum: false,
            timeout: std::time::Duration::from_secs(5),
        };

        let err = DirectoryIndex::download_snapshot(&url, &dest, &opts)
            .await
            .unwrap_err();
        match err {
            DirectoryError::Download { message, .. } => assert!(message.contains("404")),
            other => panic!("expected Download error, got {other:?}"),
        }
        assert!(!dest.exists());
        std::fs::remove_dir_all(&dir).ok();
    }
}
