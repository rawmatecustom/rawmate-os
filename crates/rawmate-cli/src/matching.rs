//! `rawmate matching rank` — deterministic company ranking over a directory
//! snapshot.
//!
//! The snapshot is loaded exactly like the existing `rawmate directory`
//! command (`[directory] snapshot_path` in the config file, or
//! `RAWMATE_DIRECTORY_SNAPSHOT`), or from `--snapshot` when given. Criteria
//! come from a JSON file parsed by `rawmate_matching::parse_criteria_json`
//! (the same parser the matching library exposes).
//!
//! Ranking uses [`DirectoryIndex::rank_all`], the library's full deterministic
//! ordering (score desc, then name asc) which keeps hard-filtered companies
//! at the end with their `exclusion_reasons`. `--limit/--offset` slice that
//! single ranking, so pages concatenate to the full order with no duplicates
//! or gaps. `rank_page` would drop excluded companies, which is why this
//! command uses `rank_all` and reports `eligible_total` separately.
//!
//! Output is a single JSON document on stdout: stable field order, 1-based
//! `rank` in the full ranking, `score` rounded to 2 decimals, per-criterion
//! status/evidence, and the library's `reasons()` strings. Exit code 0 on
//! success (including empty pages), 1 on usage/file/parse errors.

use std::path::{Path, PathBuf};

use anyhow::{anyhow, Context, Result};
use rawmate_config::Config;
use rawmate_directory::DirectoryIndex;
use rawmate_matching::{parse_criteria_json, CriterionResult, MatchCriteria, MatchResult};
use serde::Serialize;
use serde_json::Value;

// ---------------------------------------------------------------- output types

#[derive(Serialize)]
pub struct WeightsEcho {
    vertical: f32,
    product: f32,
    capability: f32,
    keyword: f32,
    certification: f32,
}

#[derive(Serialize)]
pub struct CriteriaEcho {
    countries: Vec<String>,
    states: Vec<String>,
    company_types: Vec<String>,
    verticals: Vec<String>,
    products: Vec<String>,
    capabilities: Vec<String>,
    certifications: Vec<String>,
    keywords: Vec<String>,
    weights: WeightsEcho,
}

impl CriteriaEcho {
    fn new(criteria: &MatchCriteria) -> Self {
        Self {
            countries: criteria.countries.clone(),
            states: criteria.states.clone(),
            company_types: criteria.company_types.clone(),
            verticals: criteria.verticals.clone(),
            products: criteria.products.clone(),
            capabilities: criteria.capabilities.clone(),
            certifications: criteria.certifications.clone(),
            keywords: criteria.keywords.clone(),
            weights: WeightsEcho {
                vertical: criteria.weights.vertical,
                product: criteria.weights.product,
                capability: criteria.weights.capability,
                keyword: criteria.weights.keyword,
                certification: criteria.weights.certification,
            },
        }
    }
}

#[derive(Serialize)]
pub struct EvidenceEcho {
    field: String,
    value: String,
    matched_term: String,
    provenance: String,
}

#[derive(Serialize)]
pub struct CriterionEcho {
    kind: String,
    status: String,
    requested: Vec<String>,
    matched_terms: Vec<String>,
    missing_terms: Vec<String>,
    weight: f32,
    contribution: f32,
    evidence: Vec<EvidenceEcho>,
}

fn criterion_echo(criterion: &CriterionResult) -> CriterionEcho {
    CriterionEcho {
        kind: enum_wire(&criterion.kind),
        status: enum_wire(&criterion.status),
        requested: criterion.requested.clone(),
        matched_terms: criterion.matched_terms.clone(),
        missing_terms: criterion.missing_terms.clone(),
        weight: criterion.weight,
        contribution: criterion.contribution,
        evidence: criterion
            .evidence
            .iter()
            .map(|evidence| EvidenceEcho {
                field: evidence.field.clone(),
                value: evidence.value.clone(),
                matched_term: evidence.matched_term.clone(),
                provenance: enum_wire(&evidence.provenance),
            })
            .collect(),
    }
}

#[derive(Serialize)]
pub struct ResultEcho {
    rank: usize,
    company_id: String,
    company_name: String,
    company_type: Option<String>,
    country: Option<String>,
    state_code: Option<String>,
    city: Option<String>,
    website: Option<String>,
    verified: Option<bool>,
    score: f64,
    excluded: bool,
    exclusion_reasons: Vec<String>,
    criteria: Vec<CriterionEcho>,
    reasons: Vec<String>,
}

fn result_echo(index: usize, result: &MatchResult) -> ResultEcho {
    ResultEcho {
        rank: index,
        company_id: result.company.id.clone(),
        company_name: result.company.company_name.clone(),
        company_type: result.company.company_type.clone(),
        country: result.company.country.clone(),
        state_code: result.company.state_code.clone(),
        city: result.company.city.clone(),
        website: result.company.website.clone(),
        verified: result.company.verified,
        score: round2(result.score),
        excluded: result.excluded,
        exclusion_reasons: result.exclusion_reasons.clone(),
        criteria: result.criteria.iter().map(criterion_echo).collect(),
        reasons: result.reasons(),
    }
}

fn round2(value: f32) -> f64 {
    (f64::from(value) * 100.0).round() / 100.0
}

fn enum_wire<T: Serialize>(value: &T) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|value| value.as_str().map(str::to_string))
        .unwrap_or_default()
}

// ---------------------------------------------------------------- ranking

#[derive(Serialize)]
pub struct RankedOutput {
    pub snapshot_path: String,
    pub snapshot_version: u32,
    pub snapshot_generated_at: Option<String>,
    pub criteria_file: String,
    pub criteria: CriteriaEcho,
    /// Full ranking length, including hard-filtered companies at the end.
    pub total: usize,
    /// Non-excluded matches (`DirectoryIndex::rank(...).len()`).
    pub eligible_total: usize,
    pub excluded_total: usize,
    pub offset: usize,
    /// 0 means unbounded (--all or --limit 0).
    pub limit: usize,
    pub all: bool,
    pub count: usize,
    pub has_more: bool,
    pub results: Vec<ResultEcho>,
}

/// Rank the snapshot, then apply the requested page. Pure (no I/O) so it can
/// be unit-tested directly.
pub fn rank_index(
    index: &DirectoryIndex,
    criteria: &MatchCriteria,
    snapshot_path: &str,
    criteria_file: &str,
    limit: usize,
    offset: usize,
    all: bool,
) -> RankedOutput {
    let ranked = index.rank_all(criteria);
    let eligible_total = ranked.iter().filter(|result| !result.excluded).count();
    let excluded_total = ranked.len() - eligible_total;

    let page: Vec<&MatchResult> = if all {
        ranked.iter().skip(offset).collect()
    } else {
        let take = if limit == 0 { usize::MAX } else { limit };
        ranked.iter().skip(offset).take(take).collect()
    };

    let results: Vec<ResultEcho> = page
        .iter()
        .enumerate()
        .map(|(index, result)| result_echo(offset + index + 1, result))
        .collect();
    let count = results.len();
    let has_more = !all && offset + count < ranked.len();

    RankedOutput {
        snapshot_path: snapshot_path.to_string(),
        snapshot_version: index.version(),
        snapshot_generated_at: index.generated_at().map(str::to_string),
        criteria_file: criteria_file.to_string(),
        criteria: CriteriaEcho::new(criteria),
        total: ranked.len(),
        eligible_total,
        excluded_total,
        offset,
        limit,
        all,
        count,
        has_more,
        results,
    }
}

// ---------------------------------------------------------------- command

pub fn cmd_matching_rank(
    cfg: &Config,
    criteria_path: &Path,
    snapshot: Option<&Path>,
    limit: usize,
    offset: usize,
    all: bool,
) -> Result<()> {
    let snapshot_path = match snapshot {
        Some(path) => path.to_path_buf(),
        None => super::directory_snapshot_path(cfg).ok_or_else(|| {
            anyhow!(
                "no directory snapshot: pass --snapshot or set [directory] snapshot_path / RAWMATE_DIRECTORY_SNAPSHOT"
            )
        })?,
    };
    if !snapshot_path.is_file() {
        anyhow::bail!(
            "directory snapshot not found: {} (pass --snapshot or check [directory] snapshot_path / RAWMATE_DIRECTORY_SNAPSHOT)",
            snapshot_path.display()
        );
    }
    let index = DirectoryIndex::load(&snapshot_path).map_err(|error| {
        anyhow!(
            "cannot load directory snapshot {}: {error}",
            snapshot_path.display()
        )
    })?;

    let text = std::fs::read_to_string(criteria_path)
        .with_context(|| format!("cannot read criteria file {}", criteria_path.display()))?;
    let value: Value = serde_json::from_str(&text).with_context(|| {
        format!(
            "criteria file {} is not valid JSON",
            criteria_path.display()
        )
    })?;
    let parsed: MatchCriteria = parse_criteria_json(&value)
        .map_err(|error| anyhow!("invalid criteria in {}: {error}", criteria_path.display()))?;

    let output = rank_index(
        &index,
        &parsed,
        &snapshot_path.display().to_string(),
        &criteria_path.display().to_string(),
        limit,
        offset,
        all,
    );
    println!("{}", serde_json::to_string_pretty(&output)?);
    Ok(())
}

/// `rawmate matching <subcommand> ...`
#[derive(clap::Subcommand)]
pub enum MatchingAction {
    /// Rank companies against criteria JSON using a directory snapshot
    Rank {
        /// Criteria JSON file (the criteria object itself)
        #[arg(long, value_name = "CRITERIA_FILE")]
        criteria: PathBuf,
        /// Snapshot path; defaults to [directory] snapshot_path / RAWMATE_DIRECTORY_SNAPSHOT
        #[arg(long)]
        snapshot: Option<PathBuf>,
        /// Page size (default 10); 0 means unbounded
        #[arg(long, default_value_t = 10)]
        limit: usize,
        /// 0-based offset into the full ranking (default 0)
        #[arg(long, default_value_t = 0)]
        offset: usize,
        /// Return the full ranking instead of one page
        #[arg(long)]
        all: bool,
    },
}

pub fn run_command(cfg: &Config, action: MatchingAction) -> Result<()> {
    match action {
        MatchingAction::Rank {
            criteria,
            snapshot,
            limit,
            offset,
            all,
        } => cmd_matching_rank(cfg, &criteria, snapshot.as_deref(), limit, offset, all),
    }
}

// ---------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;
    use rawmate_directory::{Company, Snapshot};

    fn company(
        id: &str,
        name: &str,
        country: &str,
        categories: &[&str],
        products: &[&str],
    ) -> Company {
        Company {
            id: id.into(),
            slug: id.into(),
            company_name: name.into(),
            company_type: Some("supplier".into()),
            location: Some(format!("{country} HQ")),
            country: Some(country.into()),
            state_code: None,
            city: None,
            categories: categories.iter().map(|value| value.to_string()).collect(),
            products: products.iter().map(|value| value.to_string()).collect(),
            website: None,
            phone: None,
            email: None,
            verified: Some(true),
            rating: None,
            rating_count: None,
            source: None,
            description: None,
            url: None,
            scraped_at: None,
            created_at: None,
        }
    }

    fn index() -> DirectoryIndex {
        DirectoryIndex::from_snapshot(Snapshot {
            version: 1,
            generated_at: Some("2026-12-18T00:00:00Z".into()),
            companies: vec![
                company("c1", "Alpha Soap", "IN", &["soap", "hotel"], &["bar soap"]),
                company("c2", "Beta Soap", "IN", &["soap"], &["liquid soap"]),
                company("c3", "Alpha Metal", "US", &["metal"], &["sheeting"]),
                company("c4", "Zulu Metal", "US", &["metal"], &["sheeting"]),
            ],
        })
    }

    fn criteria() -> MatchCriteria {
        parse_criteria_json(&serde_json::json!({
            "countries": ["IN"],
            "verticals": ["soap"],
            "products": ["soap"],
            "keywords": ["soap"]
        }))
        .expect("criteria")
    }

    #[test]
    fn eligible_ranking_excludes_non_matching_countries_and_scores_desc() {
        let output = rank_index(
            &index(),
            &criteria(),
            "snap.json",
            "criteria.json",
            10,
            0,
            false,
        );
        assert_eq!(output.total, 4);
        assert_eq!(output.eligible_total, 2);
        assert_eq!(output.excluded_total, 2);
        assert_eq!(output.count, 4); // default page shows the full ranking incl. excluded
        assert_eq!(output.results[0].company_id, "c1");
        assert_eq!(output.results[1].company_id, "c2");
        assert!(output.results[0].score >= output.results[1].score);
        assert!(output.results[0].score > 0.0);
        // Excluded companies sort last and carry reasons.
        assert!(output.results[2].excluded);
        assert_eq!(output.results[2].company_id, "c3");
        assert!(output.results[2]
            .exclusion_reasons
            .iter()
            .any(|reason| reason.contains("country")));
        assert!(output.results[3].excluded);
        assert!(output.results[3]
            .exclusion_reasons
            .iter()
            .any(|reason| reason.contains("country")));
        assert_eq!(output.results[0].rank, 1);
        assert_eq!(output.results[3].rank, 4);
    }

    #[test]
    fn paging_slices_the_full_ranking_without_gaps() {
        let full = rank_index(&index(), &criteria(), "s", "c", 10, 0, true);
        let first = rank_index(&index(), &criteria(), "s", "c", 2, 0, false);
        let second = rank_index(&index(), &criteria(), "s", "c", 2, 2, false);

        assert_eq!(first.count, 2);
        assert!(first.has_more);
        assert_eq!(first.results[0].company_id, "c1");
        assert_eq!(first.results[1].company_id, "c2");
        assert_eq!(first.results[0].rank, 1);
        assert_eq!(first.results[1].rank, 2);

        assert_eq!(second.count, 2);
        assert!(!second.has_more);
        assert_eq!(second.results[0].company_id, "c3");
        assert_eq!(second.results[0].rank, 3);

        let mut concatenated: Vec<String> = first
            .results
            .iter()
            .map(|result| result.company_id.clone())
            .collect();
        concatenated.extend(
            second
                .results
                .iter()
                .map(|result| result.company_id.clone()),
        );
        let expected: Vec<String> = full
            .results
            .iter()
            .map(|result| result.company_id.clone())
            .collect();
        assert_eq!(concatenated, expected);

        // Unbounded limit behaves like --all for a single page.
        let unbounded = rank_index(&index(), &criteria(), "s", "c", 0, 0, false);
        assert_eq!(unbounded.count, full.total);
        assert!(!unbounded.has_more);
    }

    #[test]
    fn all_returns_every_row() {
        let output = rank_index(&index(), &criteria(), "s", "c", 10, 0, true);
        assert!(output.all);
        assert_eq!(output.count, output.total);
        assert_eq!(output.results.len(), 4);
        assert!(!output.has_more);
        assert_eq!(output.results[0].rank, 1);
        assert_eq!(output.results[3].rank, 4);
    }

    #[test]
    fn offset_past_the_end_is_empty_and_stable() {
        let output = rank_index(&index(), &criteria(), "s", "c", 10, 99, false);
        assert_eq!(output.count, 0);
        assert!(output.results.is_empty());
        assert!(!output.has_more);
        assert_eq!(output.offset, 99);
    }

    #[test]
    fn criteria_round_trip_through_json() {
        let parsed = parse_criteria_json(&serde_json::json!({
            "countries": "IN",
            "vertical": "soap",
            "weights": { "vertical": 0.5 }
        }))
        .expect("string and alias fields parse");
        assert_eq!(parsed.countries, vec!["IN".to_string()]);
        assert_eq!(parsed.verticals, vec!["soap".to_string()]);
        assert!((parsed.weights.vertical - 0.5).abs() < f32::EPSILON);
    }
}
