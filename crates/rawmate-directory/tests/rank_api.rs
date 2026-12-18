//! Integration tests for the directory ranking API:
//! [`rawmate_directory::DirectoryIndex::rank`], `rank_all`, `rank_page` and
//! `rank_semantic`, plus a regression check that the existing `search`
//! pagination is unchanged.

use std::cell::RefCell;
use std::rc::Rc;

use rawmate_directory::{
    parse_criteria_json, rank as rank_free, rank_all as rank_all_free, Company, DirectoryIndex,
    MatchCriteria, MatchResult, SemanticStage, Snapshot,
};

/// Build a synthetic company. (Allows the fixture helper to stay flat; this
/// is test-only and the arity is not a design concern.)
#[allow(clippy::too_many_arguments)]
fn company(
    id: &str,
    name: &str,
    country: &str,
    state: &str,
    company_type: &str,
    categories: &[&str],
    products: &[&str],
    verified: bool,
) -> Company {
    Company {
        id: id.into(),
        slug: id.into(),
        company_name: name.into(),
        company_type: Some(company_type.into()),
        location: Some(format!("{state}, {country}, USA")),
        country: Some(country.into()),
        state_code: Some(state.into()),
        categories: categories.iter().map(|s| (*s).to_string()).collect(),
        products: products.iter().map(|s| (*s).to_string()).collect(),
        verified: Some(verified),
        ..Default::default()
    }
}

fn index(companies: Vec<Company>) -> DirectoryIndex {
    DirectoryIndex::from_snapshot(Snapshot {
        version: 1,
        generated_at: None,
        companies,
    })
}

/// Six synthetic suppliers/buyers: `a`/`b` tie on every soft criterion, `c`
/// matches but is in a different state, `d` is foreign, `e` is a buyer, and
/// `f` has only a partial vocabulary overlap ("valve fittings" vs "valves").
fn sample_index() -> DirectoryIndex {
    index(vec![
        company(
            "a",
            "AAA Valves LLC",
            "US",
            "MA",
            "supplier",
            &["industrial valves"],
            &["Gate Valves"],
            true,
        ),
        company(
            "b",
            "MMM Valves Inc.",
            "US",
            "MA",
            "supplier",
            &["industrial valves"],
            &["Gate Valves"],
            false,
        ),
        company(
            "c",
            "ZZZ Valves Corp",
            "US",
            "WI",
            "supplier",
            &["industrial valves"],
            &["Gate Valves"],
            true,
        ),
        company(
            "d",
            "IN Pipes Pvt",
            "IN",
            "MH",
            "supplier",
            &["industrial valves"],
            &["Pipes"],
            true,
        ),
        company(
            "e",
            "US Buyer Co",
            "US",
            "MA",
            "buyer",
            &["industrial valves"],
            &["Valves"],
            true,
        ),
        company(
            "f",
            "Fittings Ltd",
            "US",
            "MA",
            "supplier",
            &["valve fittings"],
            &["Bolts"],
            true,
        ),
    ])
}

fn ids(results: &[MatchResult]) -> Vec<&str> {
    results.iter().map(|r| r.company.id.as_str()).collect()
}

fn valves_criteria() -> MatchCriteria {
    MatchCriteria {
        verticals: vec!["valves".into()],
        ..Default::default()
    }
}

/// Soft criterion plus the hard filters that isolate the US suppliers from
/// the foreign company and the buyer.
fn valves_us_supplier_criteria() -> MatchCriteria {
    MatchCriteria {
        countries: vec!["US".into()],
        company_types: vec!["supplier".into()],
        verticals: vec!["valves".into()],
        ..Default::default()
    }
}

#[test]
fn hard_filters_exclude_and_keep_explanations() {
    let index = sample_index();
    let criteria = MatchCriteria {
        countries: vec!["US".into()],
        states: vec!["MA".into()],
        company_types: vec!["supplier".into()],
        verticals: vec!["valves".into()],
        ..Default::default()
    };

    let ranked = index.rank(&criteria);
    assert_eq!(ids(&ranked), ["a", "b", "f"]);
    assert!(ranked.iter().all(|r| !r.excluded));
    assert!(ranked.iter().all(|r| (0.0..=100.0).contains(&r.score)));

    let all = index.rank_all(&criteria);
    assert_eq!(ids(&all), ["a", "b", "f", "d", "e", "c"]);

    let excluded: Vec<_> = all.iter().filter(|r| r.excluded).collect();
    assert_eq!(excluded.len(), 3);
    assert!(excluded.iter().all(|r| r.score == 0.0));
    assert!(excluded.iter().all(|r| !r.exclusion_reasons.is_empty()));

    let by_id: std::collections::HashMap<&str, &MatchResult> = excluded
        .iter()
        .map(|r| (r.company.id.as_str(), *r))
        .collect();

    // Foreign country and wrong state.
    assert!(by_id["d"]
        .exclusion_reasons
        .iter()
        .any(|r| r.contains("country")));
    assert!(by_id["d"]
        .exclusion_reasons
        .iter()
        .any(|r| r.contains("state")));
    // Buyer, not a supplier.
    assert!(by_id["e"]
        .exclusion_reasons
        .iter()
        .any(|r| r.contains("company_type")));
    // Wrong state only (country is US).
    assert!(by_id["c"]
        .exclusion_reasons
        .iter()
        .any(|r| r.contains("state")));
    assert!(!by_id["c"]
        .exclusion_reasons
        .iter()
        .any(|r| r.contains("country")));

    // Exclusion must not erase the soft-criteria explanation: `d` still
    // matches the vertical, but scores 0 because it was hard-filtered.
    let d = &by_id["d"];
    assert_eq!(d.criteria.len(), 1);
    assert_eq!(d.criteria[0].matched_terms, vec!["valves"]);
    assert_eq!(
        d.criteria[0].kind,
        rawmate_directory::CriterionKind::Vertical
    );
}

#[test]
fn score_ties_break_by_name_and_are_input_order_independent() {
    let forward = sample_index();
    let mut reversed_companies: Vec<Company> = forward.companies().cloned().collect();
    reversed_companies.reverse();
    let reversed = index(reversed_companies);

    let criteria = valves_us_supplier_criteria();
    let ranked = forward.rank(&criteria);
    assert_eq!(ids(&ranked), ["a", "b", "c", "f"]);

    // `a`, `b`, `c` all match every term and must tie exactly; `f` misses.
    assert_eq!(ranked[0].score, ranked[1].score);
    assert_eq!(ranked[1].score, ranked[2].score);
    assert_eq!(
        ranked[0].score, 30.0,
        "only vertical is requested (0.30 weight)"
    );
    assert_eq!(ranked[3].score, 0.0);
    assert_eq!(
        ranked[3].criteria[0].status,
        rawmate_directory::CriterionStatus::Missing
    );

    // Reversing snapshot order must not change the ordering: the tie-break is
    // the company name, not insertion order.
    let reversed_ranked = reversed.rank(&criteria);
    assert_eq!(ids(&reversed_ranked), ids(&ranked));
    assert_eq!(
        reversed_ranked.iter().map(|r| r.score).collect::<Vec<_>>(),
        ranked.iter().map(|r| r.score).collect::<Vec<_>>()
    );

    // Free function and inherent API agree.
    assert_eq!(
        ids(&rank_free(&criteria, forward.companies())),
        ids(&ranked)
    );
    assert_eq!(
        ids(&rank_all_free(&criteria, forward.companies())),
        ids(&forward.rank_all(&criteria))
    );
}

#[test]
fn rank_page_pages_through_all_results_without_gaps_or_duplicates() {
    let companies: Vec<Company> = (0..75)
        .map(|i| Company {
            id: format!("c{i:03}"),
            slug: format!("c{i:03}"),
            company_name: format!("Company {i:03}"),
            company_type: Some("supplier".into()),
            country: Some("US".into()),
            state_code: Some("MA".into()),
            categories: vec!["industrial valves".into()],
            products: vec!["Gate Valves".into()],
            verified: Some(true),
            ..Default::default()
        })
        .collect();
    let index = index(companies);
    let criteria = valves_criteria();

    let full = index.rank(&criteria);
    assert_eq!(full.len(), 75);
    // All scores tie, so the order is entirely name-driven and deterministic.
    let names: Vec<&str> = full
        .iter()
        .map(|r| r.company.company_name.as_str())
        .collect();
    let mut sorted_names = names.clone();
    sorted_names.sort_unstable();
    assert_eq!(names, sorted_names);

    let page_size = 10;
    let mut collected = Vec::new();
    let mut offset = 0usize;
    let mut pages = 0;
    loop {
        let page = index.rank_page(&criteria, page_size, offset);
        assert_eq!(page.total, 75);
        assert_eq!(page.offset, offset);
        assert_eq!(page.limit, page_size);
        assert!(!page.is_empty());
        collected.extend(page.results.iter().map(|r| r.company.id.clone()));
        pages += 1;
        if !page.has_more() {
            break;
        }
        offset += page.len();
        assert!(pages < 100, "pagination did not terminate");
    }

    assert_eq!(collected.len(), 75);
    assert_eq!(
        collected,
        full.iter()
            .map(|r| r.company.id.clone())
            .collect::<Vec<_>>()
    );
    assert_eq!(pages, 8); // 7 * 10 + 5
}

#[test]
fn rank_page_offset_and_limit_match_full_rank_slices() {
    let index = sample_index();
    let criteria = valves_criteria();
    let full = index.rank(&criteria);

    let page = index.rank_page(&criteria, 2, 3);
    assert_eq!(page.total, full.len());
    assert_eq!(page.len(), 2);
    assert_eq!(
        ids(&page.results),
        ids(&full[3..5]),
        "page must be a stable slice of the full ranking"
    );
    assert!(page.has_more());

    // Offset past the end: empty page, still reports the true total.
    let past_end = index.rank_page(&criteria, 5, 1_000);
    assert!(past_end.is_empty());
    assert_eq!(past_end.total, full.len());
    assert!(!past_end.has_more());

    // limit == 0 means "everything from offset onward".
    let unbounded = index.rank_page(&criteria, 0, 2);
    assert_eq!(ids(&unbounded.results), ids(&full[2..]));
    assert_eq!(unbounded.limit, unbounded.len());
    assert!(!unbounded.has_more());
}

#[test]
fn rank_semantic_applies_stage_and_never_sees_excluded_companies() {
    let index = sample_index();
    let seen = Rc::new(RefCell::new(Vec::new()));

    struct BoostB(Rc<RefCell<Vec<String>>>);
    impl SemanticStage for BoostB {
        fn adjust(&self, _criteria: &MatchCriteria, result: &mut MatchResult) {
            self.0.borrow_mut().push(result.company.id.clone());
            if result.company.id == "b" {
                result.score += 25.0;
            }
        }
    }

    // Hard-filter out `d` (country) and `e` (company type) so the stage must
    // never observe them.
    let criteria = MatchCriteria {
        countries: vec!["US".into()],
        states: vec!["MA".into()],
        company_types: vec!["supplier".into()],
        verticals: vec!["valves".into()],
        ..Default::default()
    };

    let plain = index.rank(&criteria);
    assert_eq!(ids(&plain), ["a", "b", "f"]);
    assert!(plain.iter().all(|r| !r.excluded));

    let semantic = index.rank_semantic(&criteria, &BoostB(Rc::clone(&seen)));
    assert_eq!(ids(&semantic), ["b", "a", "f"]);
    assert_eq!(semantic[0].company.id, "b");
    assert!(semantic[0].score > plain[0].score);
    assert_eq!(semantic.len(), plain.len());

    assert_eq!(
        &*seen.borrow(),
        &["a".to_string(), "b".to_string(), "f".to_string()][..],
        "semantic stage must only see non-excluded companies"
    );
}

#[test]
fn criteria_json_drives_ranking_and_explanations() {
    let index = sample_index();
    let criteria = parse_criteria_json(&serde_json::json!({
        "countries": ["US"],
        "states": ["MA"],
        "company_types": "supplier",
        "verticals": ["valves"]
    }))
    .expect("criteria JSON should parse");

    let ranked = index.rank(&criteria);
    assert_eq!(ids(&ranked), ["a", "b", "f"]);

    let vertical = &ranked[0].criteria;
    assert_eq!(vertical.len(), 1);
    assert_eq!(vertical[0].kind, rawmate_directory::CriterionKind::Vertical);
    assert_eq!(
        vertical[0].status,
        rawmate_directory::CriterionStatus::Matched
    );
    assert_eq!(vertical[0].matched_terms, vec!["valves"]);
    assert_eq!(vertical[0].evidence[0].field, "categories");
    assert_eq!(vertical[0].evidence[0].value, "industrial valves");
    assert_eq!(
        vertical[0].evidence[0].provenance,
        rawmate_directory::MatchProvenance::VerifiedSource
    );
    assert_eq!(vertical[0].contribution, 0.30);
    assert_eq!(ranked[0].score, 30.0);
}

#[test]
fn rank_preserves_explanations_and_score_bounds_for_every_result() {
    let index = sample_index();
    let criteria = MatchCriteria {
        verticals: vec!["valves".into(), "fittings".into()],
        products: vec!["Gate Valves".into()],
        ..Default::default()
    };

    for result in index.rank(&criteria) {
        assert!((0.0..=100.0).contains(&result.score), "score out of bounds");
        assert!(!result.excluded);
        assert!(!result.criteria.is_empty());
        for criterion in &result.criteria {
            assert_eq!(
                criterion.matched_terms.len() + criterion.missing_terms.len(),
                criterion.requested.len()
            );
            if criterion.matched_terms.is_empty() {
                assert_eq!(
                    criterion.status,
                    rawmate_directory::CriterionStatus::Missing
                );
            } else if criterion.matched_terms.len() == criterion.requested.len() {
                assert_eq!(
                    criterion.status,
                    rawmate_directory::CriterionStatus::Matched
                );
            } else {
                assert_eq!(
                    criterion.status,
                    rawmate_directory::CriterionStatus::Partial
                );
            }
            // Every match carries at least one evidence row naming the field.
            for evidence in &criterion.evidence {
                assert!(!evidence.field.is_empty());
                assert!(!evidence.value.is_empty());
                assert!(criterion.matched_terms.contains(&evidence.matched_term));
            }
        }
        // Sum of per-criterion contributions equals the score / 100.
        let sum: f32 = result.criteria.iter().map(|c| c.contribution).sum();
        assert!((sum - result.score / 100.0).abs() < 1e-3);
    }

    // `f` matches the second vertical term only → partial, not zero.
    let ranked = index.rank(&criteria);
    let fittings = ranked.iter().find(|r| r.company.id == "f").unwrap();
    let vertical = fittings
        .criteria
        .iter()
        .find(|c| c.kind == rawmate_directory::CriterionKind::Vertical)
        .unwrap();
    assert_eq!(vertical.status, rawmate_directory::CriterionStatus::Partial);
    assert_eq!(vertical.matched_terms, vec!["fittings"]);
    assert_eq!(vertical.missing_terms, vec!["valves"]);
}

#[test]
fn search_pagination_is_unaffected_by_ranking() {
    let index = sample_index();

    let full = index.search(&rawmate_directory::SearchQuery {
        text: "valves".into(),
        limit: 50,
        ..Default::default()
    });
    assert!(!full.is_empty());

    let mut paged = Vec::new();
    let mut offset = 0usize;
    loop {
        let page = index.search(&rawmate_directory::SearchQuery {
            text: "valves".into(),
            limit: 2,
            offset,
            ..Default::default()
        });
        assert_eq!(page.len(), 2.min(full.len() - offset));
        paged.extend(page.iter().map(|c| c.id.clone()));
        if page.len() < 2 {
            break;
        }
        offset += 2;
    }
    assert_eq!(paged, full.iter().map(|c| c.id.clone()).collect::<Vec<_>>());

    // Ranking must not mutate or reorder the underlying snapshot.
    let _ = index.rank(&valves_criteria());
    let after = index.search(&rawmate_directory::SearchQuery {
        text: "valves".into(),
        limit: 50,
        ..Default::default()
    });
    assert_eq!(full.len(), after.len());
    assert_eq!(
        full.iter().map(|c| c.id.clone()).collect::<Vec<_>>(),
        after.iter().map(|c| c.id.clone()).collect::<Vec<_>>()
    );
}

#[test]
fn empty_index_ranks_to_empty_pages() {
    let empty = index(Vec::new());
    let criteria = valves_criteria();

    assert!(empty.rank(&criteria).is_empty());
    assert!(empty.rank_all(&criteria).is_empty());

    let page = empty.rank_page(&criteria, 10, 0);
    assert!(page.is_empty());
    assert_eq!(page.total, 0);
    assert!(!page.has_more());
}
