//! Local directory snapshot: load, search, and look up companies.
//!
//! The snapshot is the same read-only export the production directory serves:
//! JSON (or gzipped JSON) with a `companies` array. This crate never invents
//! records — an empty result or a failed lookup means "not in this snapshot".

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::Path;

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
}
