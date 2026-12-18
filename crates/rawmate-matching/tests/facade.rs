//! Smoke tests for the `rawmate-matching` compatibility facade.
//!
//! The implementation lives in `rawmate-directory::matching` (so the directory
//! can rank without a dependency cycle); this crate re-exports it. These tests
//! pin the public surface so the facade cannot drift.

use rawmate_directory::{Company, DirectoryIndex, Snapshot};
use rawmate_matching::{
    match_company, parse_criteria_json, rank, rank_all, rank_index, rank_semantic, CriterionKind,
    MatchCriteria, MatchResult, ScoreWeights, SemanticStage,
};

fn company(id: &str, name: &str, country: &str, state: &str, kind: &str) -> Company {
    Company {
        id: id.into(),
        slug: id.into(),
        company_name: name.into(),
        company_type: Some(kind.into()),
        country: Some(country.into()),
        state_code: Some(state.into()),
        categories: vec!["industrial valves".into()],
        products: vec!["Gate Valves".into()],
        ..Default::default()
    }
}

fn index() -> DirectoryIndex {
    DirectoryIndex::from_snapshot(Snapshot {
        version: 1,
        generated_at: None,
        companies: vec![
            company("us-ma", "US MA Valves", "US", "MA", "supplier"),
            company("in-mh", "IN MH Valves", "IN", "MH", "supplier"),
        ],
    })
}

fn criteria() -> MatchCriteria {
    MatchCriteria {
        countries: vec!["US".into()],
        company_types: vec!["supplier".into()],
        verticals: vec!["valves".into()],
        ..Default::default()
    }
}

#[test]
fn facade_re_exports_ranking_api() {
    let index = index();
    let criteria = criteria();

    let via_facade = rank(&criteria, index.companies());
    let via_directory = rawmate_directory::rank(&criteria, index.companies());
    let facade_ids: Vec<&str> = via_facade.iter().map(|r| r.company.id.as_str()).collect();
    let directory_ids: Vec<&str> = via_directory
        .iter()
        .map(|r| r.company.id.as_str())
        .collect();
    assert_eq!(facade_ids, vec!["us-ma"]);
    assert_eq!(facade_ids, directory_ids);

    assert_eq!(rank_all(&criteria, index.companies()).len(), 2);
    assert_eq!(rank_index(&criteria, &index).len(), 1);

    struct Boost;
    impl SemanticStage for Boost {
        fn adjust(&self, _criteria: &MatchCriteria, result: &mut MatchResult) {
            result.score += 1.0;
        }
    }
    assert_eq!(rank_semantic(&criteria, index.companies(), &Boost).len(), 1);

    // Hard filtering and explanations are preserved through the facade.
    let excluded = match_company(&criteria, index.companies().nth(1).unwrap());
    assert!(excluded.excluded);
    assert!(excluded
        .exclusion_reasons
        .iter()
        .any(|r| r.contains("country")));
    assert_eq!(excluded.score, 0.0);
    assert_eq!(excluded.criteria[0].kind, CriterionKind::Vertical);

    let parsed = parse_criteria_json(&serde_json::json!({ "verticals": "valves" })).unwrap();
    assert_eq!(parsed.verticals, vec!["valves".to_string()]);
    assert!((ScoreWeights::default().vertical - 0.30).abs() < 1e-6);
}

#[test]
fn facade_rank_ordering_is_deterministic() {
    let index = index();
    let criteria = MatchCriteria {
        verticals: vec!["valves".into()],
        ..Default::default()
    };

    let first = rank(&criteria, index.companies());
    let second = rank(&criteria, index.companies());
    let a: Vec<&str> = first.iter().map(|r| r.company.id.as_str()).collect();
    let b: Vec<&str> = second.iter().map(|r| r.company.id.as_str()).collect();
    assert_eq!(a, b);
    assert_eq!(first[0].score, first[1].score);
    assert_eq!(first[0].score, 30.0);
}
