//! Per-query candidate-vs-baseline deltas, checked against hand-computed
//! nDCG@2 and MRR@2 values. Judgments are binary (A relevant, B and C judged
//! irrelevant), so with one relevant document the ideal DCG@2 is 1 and
//! nDCG@2 is 1 at rank 1, 1/log2(3) at rank 2 and 0 when absent.

use std::collections::BTreeMap;

use sqlly_retrieval::{
    DELTA_RANKING_METRIC, DatasetId, DatasetRef, DatasetSelector, EngineProvenance,
    EvaluationSuite, ExecutionMode, ExecutionStatus, JudgedQuery, Judgment, MRR_AT_K, MetricStatus,
    NDCG_AT_K, QueryId, RecordId, ResolvedDataset, RunId, RunProvenance, SearchHit, SearchInput,
    SearchIntent, SearchOutcome, SearchRun, SuiteId, evaluate_suite,
};

const K: usize = 2;

fn dataset() -> DatasetRef {
    DatasetRef::new(
        DatasetId::from("dataset"),
        "connection".into(),
        "chunks",
        DatasetSelector::Version(7),
    )
}

fn run(query: &str, side: &str, outcome: SearchOutcome) -> SearchRun {
    SearchRun::new(
        RunId::from(format!("{side}-{query}")),
        QueryId::from(query),
        SearchIntent::full_text(dataset(), query, K),
        ResolvedDataset::new(DatasetId::from("dataset"), 7),
        RunProvenance::Engine(EngineProvenance::new(
            "test-engine",
            "1.0.0",
            "test-adapter",
            "1.0.0",
            ExecutionMode::Exact,
        )),
        None,
        outcome,
        Vec::new(),
    )
    .unwrap()
}

fn judged(query: &str, relevant: bool) -> JudgedQuery {
    let mut judged = JudgedQuery::new(
        QueryId::from(query),
        DatasetId::from("dataset"),
        SearchInput::Text(query.into()),
        K,
    );
    let grades = [("A", u32::from(relevant)), ("B", 0), ("C", 0)];
    for (id, grade) in grades {
        judged
            .judgments
            .insert(RecordId::from(id), Judgment::human(grade));
    }
    judged
}

fn hits(ids: &[&str]) -> SearchOutcome {
    SearchOutcome::succeeded(
        ids.iter()
            .enumerate()
            .map(|(index, id)| SearchHit::new(RecordId::from(*id), Some(1.0 - index as f64 * 0.1)))
            .collect(),
    )
}

fn close(actual: f64, expected: f64) {
    assert!(
        (actual - expected).abs() < 1e-9,
        "expected {expected}, got {actual}"
    );
}

/// (query, has a relevant label, baseline hits, candidate hits or failure)
type Case = (
    &'static str,
    bool,
    &'static [&'static str],
    Option<&'static [&'static str]>,
);

#[test]
fn deltas_rank_improvements_and_regressions_with_hand_computed_values() {
    let rank_two = 1.0 / 3.0_f64.log2();
    let cases: [Case; 8] = [
        // A drops from rank 1 to rank 2.
        ("q-down", true, &["A", "B"], Some(&["B", "A"])),
        // Fewer than K results, then no results at all.
        ("q-gone", true, &["A"], Some(&[])),
        ("q-up", true, &["B", "C"], Some(&["A", "B"])),
        // Two identical improvements: tie broken by query ID.
        ("q-tie-b", true, &["B", "A"], Some(&["A"])),
        ("q-tie-a", true, &["B", "A"], Some(&["A"])),
        ("q-same", true, &["A", "B"], Some(&["A", "B"])),
        // No positive labels: nDCG is N/A on both sides.
        ("q-nolabels", false, &["A", "B"], Some(&["B"])),
        // Candidate failed: the delta is N/A, never zero.
        ("q-failed", true, &["A"], None),
    ];
    let suite = EvaluationSuite::new(
        SuiteId::from("suite"),
        "deltas",
        cases
            .iter()
            .map(|(id, relevant, _, _)| judged(id, *relevant))
            .collect(),
    );
    let mut baseline = BTreeMap::new();
    let mut candidate = BTreeMap::new();
    for (id, _, before, after) in cases {
        baseline.insert(QueryId::from(id), run(id, "baseline", hits(before)));
        let outcome = match after {
            Some(after) => hits(after),
            None => SearchOutcome::failed("engine error"),
        };
        candidate.insert(QueryId::from(id), run(id, "candidate", outcome));
    }

    let evaluation = evaluate_suite(&suite, &candidate, &baseline).unwrap();
    let deltas = evaluation.query_deltas.as_ref().expect("baseline supplied");
    assert_eq!(deltas.ranking_metric, DELTA_RANKING_METRIC);
    assert_eq!(DELTA_RANKING_METRIC, NDCG_AT_K);

    let regressions: Vec<_> = deltas
        .largest_regressions
        .iter()
        .map(|entry| entry.query_id.as_str())
        .collect();
    assert_eq!(regressions, ["q-gone", "q-down"]);
    close(deltas.largest_regressions[0].delta, -1.0);
    close(deltas.largest_regressions[0].baseline, 1.0);
    close(deltas.largest_regressions[0].candidate, 0.0);
    close(deltas.largest_regressions[1].delta, rank_two - 1.0);
    assert_eq!(
        deltas.largest_regressions[1].status,
        MetricStatus::Available
    );

    let improvements: Vec<_> = deltas
        .largest_improvements
        .iter()
        .map(|entry| entry.query_id.as_str())
        .collect();
    assert_eq!(improvements, ["q-up", "q-tie-a", "q-tie-b"]);
    close(deltas.largest_improvements[0].delta, 1.0);
    close(deltas.largest_improvements[1].delta, 1.0 - rank_two);
    close(deltas.largest_improvements[2].delta, 1.0 - rank_two);

    assert_eq!(deltas.unchanged, [QueryId::from("q-same")]);
    assert_eq!(deltas.not_comparable.len(), 2);
    assert!(deltas.not_comparable[&QueryId::from("q-failed")].starts_with("candidate is N/A"));
    assert!(deltas.not_comparable[&QueryId::from("q-nolabels")].contains("no positive"));

    // Every quality metric has its own delta; MRR@2 for q-down is 1/2 - 1.
    let down = &deltas.per_query[&QueryId::from("q-down")];
    close(down.metrics[MRR_AT_K].delta.value.unwrap(), -0.5);
    let failed = &deltas.per_query[&QueryId::from("q-failed")];
    assert_eq!(failed.candidate_status, ExecutionStatus::Failed);
    assert_eq!(failed.baseline_status, ExecutionStatus::Succeeded);
    assert!(failed.metrics[NDCG_AT_K].delta.value.is_none());
    assert!(failed.metrics[NDCG_AT_K].delta.is_not_applicable());
}

#[test]
fn unjudged_hits_mark_the_delta_incomplete() {
    let suite = EvaluationSuite::new(SuiteId::from("suite"), "deltas", vec![judged("q", true)]);
    let baseline = BTreeMap::from([(QueryId::from("q"), run("q", "baseline", hits(&["A"])))]);
    // `Z` is unjudged: it is not declared irrelevant, so the delta is incomplete.
    let candidate =
        BTreeMap::from([(QueryId::from("q"), run("q", "candidate", hits(&["Z", "A"])))]);
    let evaluation = evaluate_suite(&suite, &candidate, &baseline).unwrap();
    let deltas = evaluation.query_deltas.unwrap();
    let entry = &deltas.largest_regressions[0];
    assert_eq!(entry.status, MetricStatus::Incomplete);
    close(entry.delta, 1.0 / 3.0_f64.log2() - 1.0);
}

#[test]
fn no_baseline_means_no_deltas_and_json_round_trips() {
    let suite = EvaluationSuite::new(SuiteId::from("suite"), "deltas", vec![judged("q", true)]);
    let candidate = BTreeMap::from([(QueryId::from("q"), run("q", "candidate", hits(&["A"])))]);
    let evaluation = evaluate_suite(&suite, &candidate, &BTreeMap::new()).unwrap();
    assert!(evaluation.query_deltas.is_none());
    let json = serde_json::to_string(&evaluation).unwrap();
    assert!(!json.contains("query_deltas"));
    let baseline = BTreeMap::from([(QueryId::from("q"), run("q", "baseline", hits(&["B"])))]);
    let evaluation = evaluate_suite(&suite, &candidate, &baseline).unwrap();
    let json = serde_json::to_string(&evaluation).unwrap();
    assert!(json.contains("\"largest_improvements\""));
    let decoded: sqlly_retrieval::EvaluationRun = serde_json::from_str(&json).unwrap();
    assert_eq!(decoded, evaluation);
}

#[test]
fn non_finite_metric_values_produce_na_deltas_rather_than_nan_rankings() {
    let suite = EvaluationSuite::new(SuiteId::from("suite"), "nan-guard", vec![judged("q", true)]);
    let candidate = BTreeMap::from([(QueryId::from("q"), run("q", "candidate", hits(&["A"])))]);
    let baseline = BTreeMap::from([(QueryId::from("q"), run("q", "baseline", hits(&["A"])))]);
    let mut eval = evaluate_suite(&suite, &candidate, &baseline).unwrap();
    eval.per_query
        .get_mut(&QueryId::from("q"))
        .unwrap()
        .metrics
        .insert(NDCG_AT_K, sqlly_retrieval::MetricValue::available(f64::NAN));
    let report = sqlly_retrieval::query_deltas(&eval.per_query, &eval.per_query);
    assert!(report.largest_improvements.is_empty());
    assert!(report.largest_regressions.is_empty());
    assert!(report.unchanged.is_empty());
    assert!(report.not_comparable.contains_key(&QueryId::from("q")));
}
