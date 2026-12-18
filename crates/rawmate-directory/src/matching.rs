//! Deterministic, explainable matching for the RawMate directory.
//!
//! This module is the single home for matching logic. It lives here (rather
//! than in `rawmate-matching`) so `rawmate-directory` can expose
//! [`crate::DirectoryIndex::rank`] / [`crate::DirectoryIndex::rank_page`] with
//! no dependency cycle: `rawmate-matching` depends on this crate, so the
//! reverse dependency is impossible.
//!
//! Pipeline:
//! 1. **Hard filters** — `countries`, `states`, `company_types` exclude
//!    candidates outright (recorded in `MatchResult::exclusion_reasons`).
//! 2. **Soft criteria** — `verticals`, `products`, `capabilities`,
//!    `certifications`, `keywords` each produce a [`CriterionResult`] with a
//!    matched/partial/missing status, per-term evidence, and a contribution
//!    to the total score.
//!
//! Scoring is a weighted additive model: each soft criterion contributes
//! `weight * (matched_terms / requested_terms)` and the total is scaled to
//! 0..=100. Weights default to vertical .30, product .30, capability .15,
//! keyword .15, certification .10 (see [`ScoreWeights`]).
//!
//! Provenance: the directory snapshot has no per-field provenance, so field
//! membership established by exact/token equality is reported as
//! [`MatchProvenance::VerifiedSource`] (the snapshot is the source of truth)
//! while substring-only matches are [`MatchProvenance::Inferred`]. The
//! company-level `verified` flag is surfaced as
//! [`MatchResult::company_verified`].
//!
//! The snapshot `Company` has no certifications, size, or tier fields.
//! `certifications` and `capabilities` therefore match against descriptive
//! text (categories, products, name, location); `states` match `state_code`
//! only. Treat certification hits as weaker evidence.
//!
//! Embedding similarity is intentionally out of scope. The
//! [`SemanticStage`] trait is the marked extension point: a future stage
//! receives the deterministic [`MatchResult`]s and may adjust scores before
//! ranking via [`rank_semantic`] or
//! [`crate::DirectoryIndex::rank_semantic`].

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{Company, DirectoryIndex};

/// What the buyer/agent is looking for. Every field is a list of terms;
/// within a criterion each term contributes equally (partial credit).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MatchCriteria {
    /// ISO country codes or names, matched case-insensitively against
    /// `Company::country`. Hard filter.
    #[serde(default, deserialize_with = "de_string_or_vec")]
    pub countries: Vec<String>,
    /// US state codes (e.g. "MA"), matched against `Company::state_code`.
    /// Hard filter.
    #[serde(default, deserialize_with = "de_string_or_vec")]
    pub states: Vec<String>,
    /// e.g. "supplier"/"buyer", matched against `Company::company_type`.
    /// Hard filter.
    #[serde(default, deserialize_with = "de_string_or_vec")]
    pub company_types: Vec<String>,
    /// Matched against `Company::categories`.
    #[serde(
        default,
        alias = "vertical",
        alias = "categories",
        deserialize_with = "de_string_or_vec"
    )]
    pub verticals: Vec<String>,
    /// Matched against `Company::products`.
    #[serde(default, deserialize_with = "de_string_or_vec")]
    pub products: Vec<String>,
    /// Matched against categories + products text.
    #[serde(default, deserialize_with = "de_string_or_vec")]
    pub capabilities: Vec<String>,
    /// Matched against descriptive text only — the snapshot has no
    /// certifications field, so hits are weaker evidence.
    #[serde(default, deserialize_with = "de_string_or_vec")]
    pub certifications: Vec<String>,
    /// Free-text terms matched against name, location, categories, products.
    #[serde(default, deserialize_with = "de_string_or_vec")]
    pub keywords: Vec<String>,
    /// Per-criterion weights. Defaults sum to 1.0; renormalized at scoring
    /// time if a custom set does not.
    #[serde(default)]
    pub weights: ScoreWeights,
}

/// Per-criterion weights for the additive score. Defaults sum to 1.0.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct ScoreWeights {
    #[serde(default = "default_vertical")]
    pub vertical: f32,
    #[serde(default = "default_product")]
    pub product: f32,
    #[serde(default = "default_capability")]
    pub capability: f32,
    #[serde(default = "default_keyword")]
    pub keyword: f32,
    #[serde(default = "default_certification")]
    pub certification: f32,
}

fn default_vertical() -> f32 {
    0.30
}
fn default_product() -> f32 {
    0.30
}
fn default_capability() -> f32 {
    0.15
}
fn default_keyword() -> f32 {
    0.15
}
fn default_certification() -> f32 {
    0.10
}

impl Default for ScoreWeights {
    fn default() -> Self {
        Self {
            vertical: default_vertical(),
            product: default_product(),
            capability: default_capability(),
            keyword: default_keyword(),
            certification: default_certification(),
        }
    }
}

impl ScoreWeights {
    fn total(&self) -> f32 {
        (self.vertical + self.product + self.capability + self.keyword + self.certification)
            .max(f32::EPSILON)
    }
}

/// Which soft criterion produced a [`CriterionResult`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CriterionKind {
    Vertical,
    Product,
    Capability,
    Certification,
    Keyword,
}

/// Outcome of one criterion for one company.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CriterionStatus {
    /// Every requested term matched.
    Matched,
    /// Some but not all requested terms matched.
    Partial,
    /// No requested term matched.
    Missing,
}

/// How a match was established. The snapshot carries no per-field
/// provenance, so exact/token-equality field membership is
/// `VerifiedSource`; substring-only matches are `Inferred`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MatchProvenance {
    /// Exact or token-level equality against a snapshot field.
    VerifiedSource,
    /// Substring/containment match — plausible but not confirmed.
    Inferred,
}

/// One concrete piece of evidence for a criterion: which company field
/// value satisfied which requested term, and how.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Evidence {
    /// Snapshot field the value came from, e.g. "categories", "products",
    /// "company_name", "location".
    pub field: String,
    /// The company's actual field value.
    pub value: String,
    /// The requested term this value satisfied.
    pub matched_term: String,
    pub provenance: MatchProvenance,
}

/// Explainable per-criterion result.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CriterionResult {
    pub kind: CriterionKind,
    pub status: CriterionStatus,
    /// Requested terms for this criterion (verbatim).
    pub requested: Vec<String>,
    /// Requested terms that matched at least once.
    pub matched_terms: Vec<String>,
    /// Requested terms with no match.
    pub missing_terms: Vec<String>,
    /// Concrete field-value evidence for the matches.
    pub evidence: Vec<Evidence>,
    /// Configured weight (unnormalized).
    pub weight: f32,
    /// `weight * matched/requested` — this criterion's share of the score.
    pub contribution: f32,
}

/// Match output for one candidate company.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MatchResult {
    pub company: Company,
    /// 0..=100 weighted additive score over the soft criteria. `0.0` when
    /// `excluded` is true.
    pub score: f32,
    /// True when a hard filter rejected the company.
    pub excluded: bool,
    /// Human-readable reasons the hard filters rejected this company.
    pub exclusion_reasons: Vec<String>,
    /// The company-level `verified` flag from the snapshot, if present.
    pub company_verified: Option<bool>,
    /// Per-criterion explanations (populated even for excluded companies so
    /// callers can see what would have matched).
    pub criteria: Vec<CriterionResult>,
}

impl MatchResult {
    /// A candidate is usable when no hard filter excluded it.
    pub fn is_match(&self) -> bool {
        !self.excluded
    }

    /// One-line-per-criterion human/agent-readable reasons.
    pub fn reasons(&self) -> Vec<String> {
        let mut out = Vec::new();
        for r in &self.exclusion_reasons {
            out.push(format!("excluded: {r}"));
        }
        for c in &self.criteria {
            let prov = if c
                .evidence
                .iter()
                .any(|e| e.provenance == MatchProvenance::Inferred)
            {
                " (contains inferred evidence)"
            } else {
                ""
            };
            out.push(format!(
                "{:?}: {:?} {}/{} terms{prov}",
                c.kind,
                c.status,
                c.matched_terms.len(),
                c.requested.len(),
            ));
        }
        out
    }
}

/// Future semantic-similarity stage (embedding similarity). Not yet
/// implemented — there is no embeddings infrastructure. A stage receives
/// the deterministic results and may mutate scores/explanations before
/// ranking via [`rank_semantic`].
pub trait SemanticStage {
    /// Adjust `result.score` (and optionally append to `result.criteria`)
    /// for a non-excluded candidate. Implementations must not resurrect
    /// excluded companies.
    fn adjust(&self, criteria: &MatchCriteria, result: &mut MatchResult);
}

/// Parse criteria from a JSON value. Accepts either a single string or an
/// array of strings per field, plus the documented aliases
/// (`vertical`/`categories`, `verticals`, etc.). Unknown fields are
/// ignored, so natural-language-ish payloads degrade gracefully.
pub fn parse_criteria_json(value: &Value) -> Result<MatchCriteria, MatchError> {
    serde_json::from_value(value.clone()).map_err(MatchError::Json)
}

type CriterionSpec<'a> = (CriterionKind, &'a [String], f32, Vec<(String, String)>);

/// Evaluate one company against the criteria. Always returns a result;
/// check [`MatchResult::is_match`] / `excluded`.
pub fn match_company(criteria: &MatchCriteria, company: &Company) -> MatchResult {
    let mut exclusion_reasons = Vec::new();
    check_hard_filters(criteria, company, &mut exclusion_reasons);

    let mut criterion_results = Vec::new();
    let mut score_sum = 0.0f32;
    let weight_total = criteria.weights.total();

    let specs: [CriterionSpec<'_>; 5] = [
        (
            CriterionKind::Vertical,
            &criteria.verticals,
            criteria.weights.vertical,
            criteria
                .verticals
                .is_empty()
                .then(Vec::new)
                .unwrap_or_else(|| category_fields(company)),
        ),
        (
            CriterionKind::Product,
            &criteria.products,
            criteria.weights.product,
            if criteria.products.is_empty() {
                Vec::new()
            } else {
                company
                    .products
                    .iter()
                    .map(|p| ("products".to_string(), p.clone()))
                    .collect()
            },
        ),
        (
            CriterionKind::Capability,
            &criteria.capabilities,
            criteria.weights.capability,
            if criteria.capabilities.is_empty() {
                Vec::new()
            } else {
                descriptive_fields(company)
            },
        ),
        (
            CriterionKind::Certification,
            &criteria.certifications,
            criteria.weights.certification,
            if criteria.certifications.is_empty() {
                Vec::new()
            } else {
                descriptive_fields(company)
            },
        ),
        (
            CriterionKind::Keyword,
            &criteria.keywords,
            criteria.weights.keyword,
            if criteria.keywords.is_empty() {
                Vec::new()
            } else {
                keyword_fields(company)
            },
        ),
    ];

    for (kind, requested, weight, fields) in specs {
        if requested.is_empty() {
            continue;
        }
        let result = eval_criterion(kind, requested, weight, weight_total, &fields);
        score_sum += result.contribution;
        criterion_results.push(result);
    }

    let raw_score = score_sum * 100.0;
    let score = if exclusion_reasons.is_empty() {
        (raw_score * 100.0).round() / 100.0
    } else {
        0.0
    };

    MatchResult {
        company: company.clone(),
        score,
        excluded: !exclusion_reasons.is_empty(),
        exclusion_reasons,
        company_verified: company.verified,
        criteria: criterion_results,
    }
}

/// Rank candidates: hard-filtered companies are dropped, the rest are
/// sorted by score desc then company name asc (deterministic).
pub fn rank<'a, I>(criteria: &MatchCriteria, companies: I) -> Vec<MatchResult>
where
    I: IntoIterator<Item = &'a Company>,
{
    rank_all(criteria, companies)
        .into_iter()
        .filter(MatchResult::is_match)
        .collect()
}

/// Like [`rank`] but keeps excluded companies (score 0.0) at the end —
/// useful for debugging "why was this company rejected".
pub fn rank_all<'a, I>(criteria: &MatchCriteria, companies: I) -> Vec<MatchResult>
where
    I: IntoIterator<Item = &'a Company>,
{
    let mut results: Vec<MatchResult> = companies
        .into_iter()
        .map(|c| match_company(criteria, c))
        .collect();
    results.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| {
                a.excluded.cmp(&b.excluded).then_with(|| {
                    a.company
                        .company_name
                        .to_lowercase()
                        .cmp(&b.company.company_name.to_lowercase())
                })
            })
    });
    results
}

/// Rank every company in a loaded [`DirectoryIndex`].
///
/// Same result as [`DirectoryIndex::rank`] (hard-filtered companies dropped,
/// score desc then name asc); kept as a free function for callers that hold
/// an index rather than a method receiver.
pub fn rank_index(criteria: &MatchCriteria, index: &DirectoryIndex) -> Vec<MatchResult> {
    rank(criteria, index.companies())
}

/// Deterministic ranking followed by an optional semantic stage. Excluded
/// companies never reach the stage and excluded results are filtered out.
pub fn rank_semantic<'a, I, S>(
    criteria: &MatchCriteria,
    companies: I,
    stage: &S,
) -> Vec<MatchResult>
where
    I: IntoIterator<Item = &'a Company>,
    S: SemanticStage,
{
    let mut results = rank_all(criteria, companies);
    results.retain(|r| r.is_match());
    for r in &mut results {
        stage.adjust(criteria, r);
    }
    results.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| {
                a.company
                    .company_name
                    .to_lowercase()
                    .cmp(&b.company.company_name.to_lowercase())
            })
    });
    results
}

/// One page of a deterministic ranking over a [`DirectoryIndex`].
///
/// Build pages with [`DirectoryIndex::rank_page`]; `results` is a stable slice
/// of the full ranking, `total` is the number of non-excluded matches, and
/// `offset`/`limit` describe the slice.
#[derive(Debug, Clone)]
pub struct RankedPage {
    /// The ranked companies on this page (already hard-filtered).
    pub results: Vec<MatchResult>,
    /// Total number of non-excluded matches across all pages.
    pub total: usize,
    /// 0-based index of the first result in this page.
    pub offset: usize,
    /// Page size used (equal to `results.len()` for an unbounded page).
    pub limit: usize,
}

impl RankedPage {
    pub(crate) fn new(ranked: &[MatchResult], limit: usize, offset: usize) -> Self {
        let total = ranked.len();
        let results: Vec<MatchResult> = if limit == 0 {
            ranked.iter().skip(offset).cloned().collect()
        } else {
            ranked.iter().skip(offset).take(limit).cloned().collect()
        };
        let effective_limit = if limit == 0 { results.len() } else { limit };
        Self {
            results,
            total,
            offset,
            limit: effective_limit,
        }
    }

    /// Number of results on this page.
    pub fn len(&self) -> usize {
        self.results.len()
    }

    /// Whether this page is empty.
    pub fn is_empty(&self) -> bool {
        self.results.is_empty()
    }

    /// Whether another page exists after this one.
    pub fn has_more(&self) -> bool {
        self.offset.saturating_add(self.results.len()) < self.total
    }
}

#[derive(Debug, thiserror::Error)]
pub enum MatchError {
    #[error("invalid match criteria JSON: {0}")]
    Json(#[from] serde_json::Error),
}

fn check_hard_filters(criteria: &MatchCriteria, company: &Company, reasons: &mut Vec<String>) {
    if !criteria.countries.is_empty() {
        let ok = criteria
            .countries
            .iter()
            .any(|want| eq_field(want, company.country.as_deref()));
        if !ok {
            reasons.push(format!(
                "country {:?} not in required {:?}",
                company.country.as_deref().unwrap_or("<none>"),
                criteria.countries
            ));
        }
    }
    if !criteria.states.is_empty() {
        let ok = criteria
            .states
            .iter()
            .any(|want| eq_field(want, company.state_code.as_deref()));
        if !ok {
            reasons.push(format!(
                "state {:?} not in required {:?}",
                company.state_code.as_deref().unwrap_or("<none>"),
                criteria.states
            ));
        }
    }
    if !criteria.company_types.is_empty() {
        let ok = criteria
            .company_types
            .iter()
            .any(|want| eq_field(want, company.company_type.as_deref()));
        if !ok {
            reasons.push(format!(
                "company_type {:?} not in required {:?}",
                company.company_type.as_deref().unwrap_or("<none>"),
                criteria.company_types
            ));
        }
    }
}

fn eq_field(want: &str, have: Option<&str>) -> bool {
    have.map(|h| h.eq_ignore_ascii_case(want.trim()))
        .unwrap_or(false)
}

fn eval_criterion(
    kind: CriterionKind,
    requested: &[String],
    weight: f32,
    weight_total: f32,
    fields: &[(String, String)],
) -> CriterionResult {
    let mut matched_terms = Vec::new();
    let mut missing_terms = Vec::new();
    let mut evidence = Vec::new();

    for term in requested {
        let term = term.trim();
        if term.is_empty() {
            continue;
        }
        if let Some((provenance, ev)) = best_hit(term, fields) {
            matched_terms.push(term.to_string());
            evidence.push(Evidence {
                field: ev.0,
                value: ev.1,
                matched_term: term.to_string(),
                provenance,
            });
        } else {
            missing_terms.push(term.to_string());
        }
    }

    let considered = matched_terms.len() + missing_terms.len();
    let fraction = if considered == 0 {
        0.0
    } else {
        matched_terms.len() as f32 / considered as f32
    };
    let status = if fraction >= 1.0 {
        CriterionStatus::Matched
    } else if fraction > 0.0 {
        CriterionStatus::Partial
    } else {
        CriterionStatus::Missing
    };
    // Normalize by total weight so custom weight sets still sum to 1.0.
    let normalized_weight = weight / weight_total;

    CriterionResult {
        kind,
        status,
        requested: requested.to_vec(),
        matched_terms,
        missing_terms,
        evidence,
        weight,
        contribution: normalized_weight * fraction,
    }
}

/// Best provenance + (field, value) for a term across candidate fields.
/// Exact/token equality beats substring; earlier fields win ties.
fn best_hit(
    term: &str,
    fields: &[(String, String)],
) -> Option<(MatchProvenance, (String, String))> {
    let mut best: Option<(MatchProvenance, (String, String))> = None;
    for (field, value) in fields {
        if let Some(prov) = term_hit(term, value) {
            let better = matches!(
                (&best, prov),
                (None, _)
                    | (
                        Some((MatchProvenance::Inferred, _)),
                        MatchProvenance::VerifiedSource
                    )
            );
            if better {
                best = Some((prov, (field.clone(), value.clone())));
            }
        }
    }
    best
}

/// Classify how `term` matches a single field `value`.
fn term_hit(term: &str, value: &str) -> Option<MatchProvenance> {
    let term = term.trim();
    let value = value.trim();
    if term.is_empty() || value.is_empty() {
        return None;
    }
    if value.eq_ignore_ascii_case(term) {
        return Some(MatchProvenance::VerifiedSource);
    }
    let term_tokens = tokenize(term);
    let value_tokens = tokenize(value);
    if !term_tokens.is_empty()
        && term_tokens
            .iter()
            .all(|t| value_tokens.iter().any(|v| v == t))
    {
        return Some(MatchProvenance::VerifiedSource);
    }
    let term_l = term.to_lowercase();
    let value_l = value.to_lowercase();
    // Substring containment is weaker evidence. Require a minimum length
    // on the shorter side to avoid trivial hits like "a" in "abc".
    let shorter = term_l.len().min(value_l.len());
    if shorter >= 4 && (value_l.contains(&term_l) || term_l.contains(&value_l)) {
        return Some(MatchProvenance::Inferred);
    }
    None
}

fn tokenize(input: &str) -> Vec<String> {
    input
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .map(|t| t.to_lowercase())
        .collect()
}

fn category_fields(company: &Company) -> Vec<(String, String)> {
    company
        .categories
        .iter()
        .map(|c| ("categories".to_string(), c.clone()))
        .collect()
}

/// Capabilities/certifications have no dedicated snapshot fields, so they
/// search the descriptive text: categories and products.
fn descriptive_fields(company: &Company) -> Vec<(String, String)> {
    company
        .categories
        .iter()
        .map(|c| ("categories".to_string(), c.clone()))
        .chain(
            company
                .products
                .iter()
                .map(|p| ("products".to_string(), p.clone())),
        )
        .collect()
}

/// Keywords search the widest field set: name, location, categories,
/// products.
fn keyword_fields(company: &Company) -> Vec<(String, String)> {
    let mut fields = Vec::new();
    if !company.company_name.is_empty() {
        fields.push(("company_name".to_string(), company.company_name.clone()));
    }
    if let Some(loc) = company.location.as_deref() {
        if !loc.is_empty() {
            fields.push(("location".to_string(), loc.to_string()));
        }
    }
    fields.extend(descriptive_fields(company));
    fields
}

/// Accept `"key": "single string"` or `"key": ["a", "b"]` for Vec<String>
/// fields so loosely-structured criteria JSON still parses.
fn de_string_or_vec<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum OneOrMany {
        One(String),
        Many(Vec<String>),
    }
    Ok(match Option::<OneOrMany>::deserialize(deserializer)? {
        Some(OneOrMany::One(s)) => vec![s],
        Some(OneOrMany::Many(v)) => v,
        None => Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Company, Snapshot};

    fn company(id: &str, name: &str) -> Company {
        Company {
            id: id.into(),
            slug: id.into(),
            company_name: name.into(),
            ..Default::default()
        }
    }

    fn fixtures() -> Vec<Company> {
        vec![
            Company {
                id: "c1".into(),
                slug: "anil-soap".into(),
                company_name: "Anil Soap Industries".into(),
                company_type: Some("supplier".into()),
                location: Some("Mumbai, India".into()),
                country: Some("IN".into()),
                state_code: Some("MH".into()),
                categories: vec!["hotel soap toiletries".into()],
                products: vec!["Bath Soap".into(), "Hand Wash".into()],
                verified: Some(true),
                ..Default::default()
            },
            Company {
                id: "c2".into(),
                slug: "tropical".into(),
                company_name: "Tropical Products, Inc.".into(),
                company_type: Some("supplier".into()),
                location: Some("Salem, MA, USA".into()),
                country: Some("US".into()),
                state_code: Some("MA".into()),
                categories: vec!["hotel soap toiletries".into()],
                products: vec!["shampoos".into(), "castile soaps".into()],
                verified: Some(true),
                ..Default::default()
            },
            Company {
                id: "c3".into(),
                slug: "berenz".into(),
                company_name: "Berenz Packaging Corporation".into(),
                company_type: Some("supplier".into()),
                location: Some("Menomonee Falls, WI, USA".into()),
                country: Some("US".into()),
                state_code: Some("WI".into()),
                categories: vec!["corrugated packaging boxes".into()],
                products: vec!["Boxes".into(), "Cartons".into()],
                verified: Some(false),
                ..Default::default()
            },
        ]
    }

    #[test]
    fn hard_filters_exclude_and_explain() {
        let criteria = MatchCriteria {
            countries: vec!["US".into()],
            states: vec!["MA".into()],
            ..Default::default()
        };
        let results = rank_all(&criteria, &fixtures());
        assert_eq!(results.len(), 3);
        let excluded: Vec<_> = results.iter().filter(|r| r.excluded).collect();
        assert_eq!(excluded.len(), 2);
        assert!(excluded.iter().all(|r| !r.exclusion_reasons.is_empty()));

        let matches = rank(&criteria, &fixtures());
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].company.id, "c2");
    }

    #[test]
    fn hard_filter_company_type() {
        let criteria = MatchCriteria {
            company_types: vec!["buyer".into()],
            ..Default::default()
        };
        assert!(rank(&criteria, &fixtures()).is_empty());
        let r = match_company(&criteria, &fixtures()[0]);
        assert!(r.excluded);
        assert!(r.exclusion_reasons[0].contains("company_type"));
    }

    #[test]
    fn soft_criteria_score_and_explain() {
        let criteria = MatchCriteria {
            verticals: vec!["soap".into(), "packaging".into()],
            products: vec!["Bath Soap".into()],
            ..Default::default()
        };
        let c1 = match_company(&criteria, &fixtures()[0]);
        assert!(c1.is_match());
        assert!(c1.score > 0.0);

        let vertical = c1
            .criteria
            .iter()
            .find(|c| c.kind == CriterionKind::Vertical)
            .unwrap();
        // "soap" matched via token subset of "hotel soap toiletries";
        // "packaging" missing → partial.
        assert_eq!(vertical.status, CriterionStatus::Partial);
        assert_eq!(vertical.matched_terms, vec!["soap"]);
        assert_eq!(vertical.missing_terms, vec!["packaging"]);
        assert!(vertical
            .evidence
            .iter()
            .all(|e| e.provenance == MatchProvenance::VerifiedSource));
        assert_eq!(vertical.evidence[0].field, "categories");

        let product = c1
            .criteria
            .iter()
            .find(|c| c.kind == CriterionKind::Product)
            .unwrap();
        assert_eq!(product.status, CriterionStatus::Matched);
        assert_eq!(product.evidence[0].value, "Bath Soap");

        // Berenz: vertical "soap" misses, "packaging" hits → also partial
        // but on a different term; products all miss.
        let c3 = match_company(&criteria, &fixtures()[2]);
        let v3 = c3
            .criteria
            .iter()
            .find(|c| c.kind == CriterionKind::Vertical)
            .unwrap();
        assert_eq!(v3.matched_terms, vec!["packaging"]);
        assert!(c3.score < c1.score);
    }

    #[test]
    fn substring_match_is_inferred_provenance() {
        let criteria = MatchCriteria {
            keywords: vec!["works".into()],
            ..Default::default()
        };
        // "works" is a substring of "soapworks" but not a token in it, so
        // the hit is containment-only (Inferred).
        let mut c = company("cx", "Substring Co");
        c.products = vec!["soapworks liquid".into()];
        let r = match_company(&criteria, &c);
        let kw = &r.criteria[0];
        assert_eq!(kw.status, CriterionStatus::Matched);
        assert_eq!(kw.evidence[0].provenance, MatchProvenance::Inferred);
    }

    #[test]
    fn keyword_searches_name_and_location() {
        let criteria = MatchCriteria {
            keywords: vec!["salem".into()],
            ..Default::default()
        };
        let c2 = match_company(&criteria, &fixtures()[1]);
        let kw = &c2.criteria[0];
        assert_eq!(kw.status, CriterionStatus::Matched);
        assert_eq!(kw.evidence[0].field, "location");
    }

    #[test]
    fn capabilities_and_certifications_use_descriptive_text() {
        let criteria = MatchCriteria {
            capabilities: vec!["toiletries".into()],
            certifications: vec!["corrugated".into()],
            ..Default::default()
        };
        let c1 = match_company(&criteria, &fixtures()[0]);
        let cap = c1
            .criteria
            .iter()
            .find(|c| c.kind == CriterionKind::Capability)
            .unwrap();
        assert_eq!(cap.status, CriterionStatus::Matched);
        let cert = c1
            .criteria
            .iter()
            .find(|c| c.kind == CriterionKind::Certification)
            .unwrap();
        assert_eq!(cert.status, CriterionStatus::Missing);

        let c3 = match_company(&criteria, &fixtures()[2]);
        let cert3 = c3
            .criteria
            .iter()
            .find(|c| c.kind == CriterionKind::Certification)
            .unwrap();
        assert_eq!(cert3.status, CriterionStatus::Matched);
    }

    #[test]
    fn excluded_company_keeps_explained_criteria_and_zero_score() {
        let criteria = MatchCriteria {
            countries: vec!["US".into()],
            verticals: vec!["soap".into()],
            ..Default::default()
        };
        // c1 is IN (not US) but matches the vertical, so the exclusion must
        // not erase the soft-criteria explanation.
        let r = match_company(&criteria, &fixtures()[0]);
        assert!(r.excluded);
        assert!(!r.is_match());
        assert_eq!(r.score, 0.0);
        assert!(r.exclusion_reasons.iter().any(|x| x.contains("country")));
        assert_eq!(r.criteria.len(), 1);
        assert_eq!(r.criteria[0].kind, CriterionKind::Vertical);
        assert_eq!(r.criteria[0].status, CriterionStatus::Matched);

        let reasons = r.reasons();
        assert!(reasons.iter().any(|x| x.starts_with("excluded:")));
        assert!(reasons.iter().any(|x| x.contains("Vertical")));
    }

    #[test]
    fn score_is_bounded_and_weights_renormalize() {
        let criteria = MatchCriteria {
            verticals: vec!["soap".into()],
            products: vec!["Bath Soap".into(), "Hand Wash".into()],
            ..Default::default()
        };
        let c1 = match_company(&criteria, &fixtures()[0]);
        assert!(c1.score > 0.0 && c1.score <= 100.0);

        // All criteria matched → score equals sum of default weights*100.
        let full = MatchCriteria {
            verticals: vec!["soap".into()],
            products: vec!["Bath Soap".into()],
            capabilities: vec!["toiletries".into()],
            keywords: vec!["anil".into()],
            certifications: vec!["soap".into()],
            ..Default::default()
        };
        let r = match_company(&full, &fixtures()[0]);
        assert!((r.score - 100.0).abs() < 0.01, "score was {}", r.score);

        // Custom weights that don't sum to 1 still normalize: with only the
        // vertical weighted, a full match scores 100 regardless of its magnitude.
        let mut custom = MatchCriteria {
            verticals: vec!["soap".into()],
            ..Default::default()
        };
        custom.weights = ScoreWeights {
            vertical: 5.0,
            product: 0.0,
            capability: 0.0,
            keyword: 0.0,
            certification: 0.0,
        };
        let rc = match_company(&custom, &fixtures()[0]);
        assert!((rc.score - 100.0).abs() < 0.01, "score was {}", rc.score);

        // Relative weights are honored: partial vertical (1 of 2 terms) plus
        // full product, weighted 90/10 → 0.9*0.5 + 0.1*1.0 = 55.
        let mut weighted = MatchCriteria {
            verticals: vec!["soap".into(), "packaging".into()],
            products: vec!["Bath Soap".into()],
            ..Default::default()
        };
        weighted.weights = ScoreWeights {
            vertical: 0.9,
            product: 0.1,
            capability: 0.0,
            keyword: 0.0,
            certification: 0.0,
        };
        let rw = match_company(&weighted, &fixtures()[0]);
        assert!((rw.score - 55.0).abs() < 0.01, "score was {}", rw.score);
    }

    #[test]
    fn rank_orders_by_score_then_name() {
        let criteria = MatchCriteria {
            verticals: vec!["soap".into()],
            ..Default::default()
        };
        let ranked = rank(&criteria, &fixtures());
        // c1 and c2 match "soap" fully (equal score, name tie-break puts c1
        // first). c3 has no soap but is not hard-filtered, so rank keeps it
        // at 0.0 and last.
        assert_eq!(ranked.len(), 3);
        assert_eq!(ranked[0].company.id, "c1");
        assert_eq!(ranked[1].company.id, "c2");
        assert_eq!(ranked[2].company.id, "c3");
        assert_eq!(ranked[0].score, ranked[1].score);
        assert_eq!(ranked[2].score, 0.0);
        assert!(ranked[0]
            .criteria
            .iter()
            .all(|c| c.status == CriterionStatus::Matched));
    }

    #[test]
    fn parse_json_accepts_strings_and_aliases() {
        let json = serde_json::json!({
            "vertical": "hotel soap",
            "states": ["MA", "WI"],
            "keywords": "packaging"
        });
        let criteria = parse_criteria_json(&json).unwrap();
        assert_eq!(criteria.verticals, vec!["hotel soap"]);
        assert_eq!(criteria.states, vec!["MA", "WI"]);
        assert_eq!(criteria.keywords, vec!["packaging"]);

        // Categories alias also works.
        let json2 = serde_json::json!({ "categories": ["soap"] });
        let c2 = parse_criteria_json(&json2).unwrap();
        assert_eq!(c2.verticals, vec!["soap"]);
    }

    #[test]
    fn reasons_explain_match_and_miss() {
        let criteria = MatchCriteria {
            verticals: vec!["soap".into()],
            products: vec!["Boxes".into()],
            ..Default::default()
        };
        let c3 = match_company(&criteria, &fixtures()[2]);
        let reasons = c3.reasons();
        assert!(reasons.iter().any(|r| r.contains("Vertical")));
        assert!(reasons.iter().any(|r| r.contains("Product")));
    }

    #[test]
    fn rank_index_pages_through_snapshot() {
        let snapshot = Snapshot {
            version: 1,
            generated_at: None,
            companies: fixtures(),
        };
        let index = DirectoryIndex::from_snapshot(snapshot);
        let criteria = MatchCriteria {
            countries: vec!["US".into()],
            ..Default::default()
        };
        let ranked = rank_index(&criteria, &index);
        assert_eq!(ranked.len(), 2);
        assert!(ranked
            .iter()
            .all(|r| r.company.country.as_deref() == Some("US")));
    }

    #[test]
    fn rank_index_pages_through_all_results() {
        // More than one page (50/page) so the pagination offset is exercised.
        let companies: Vec<Company> = (0..75)
            .map(|i| Company {
                id: format!("id{i}"),
                slug: format!("slug{i}"),
                company_name: format!("Company {i:03}"),
                categories: vec!["soap".into()],
                ..Default::default()
            })
            .collect();
        let index = DirectoryIndex::from_snapshot(Snapshot {
            version: 1,
            generated_at: None,
            companies,
        });
        let criteria = MatchCriteria {
            verticals: vec!["soap".into()],
            ..Default::default()
        };
        let ranked = rank_index(&criteria, &index);
        assert_eq!(ranked.len(), 75);
        // All scores tie, so order is fully determined by the name tie-break.
        let names: Vec<String> = ranked
            .iter()
            .map(|r| r.company.company_name.clone())
            .collect();
        let mut sorted = names.clone();
        sorted.sort();
        assert_eq!(names, sorted);
    }

    #[test]
    fn semantic_stage_extension_point() {
        struct Boost;
        impl SemanticStage for Boost {
            fn adjust(&self, _criteria: &MatchCriteria, result: &mut MatchResult) {
                result.score += 10.0;
            }
        }
        let criteria = MatchCriteria {
            countries: vec!["US".into()],
            ..Default::default()
        };
        let plain = rank(&criteria, &fixtures());
        let boosted = rank_semantic(&criteria, &fixtures(), &Boost);
        assert_eq!(plain.len(), boosted.len());
        assert!(boosted[0].score > plain[0].score);
    }
}
