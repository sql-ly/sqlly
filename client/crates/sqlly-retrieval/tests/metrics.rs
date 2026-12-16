use std::collections::BTreeMap;

use sqlly_retrieval::{
    HIT_AT_K, MRR_AT_K, MetricSet, MetricStatus, NDCG_AT_K, PRECISION_AT_K, QUALITY_METRICS,
    RECALL_AT_K, RecordId, SearchHit, evaluate_hits, ndcg_at_k,
};

fn id(value: &str) -> RecordId {
    RecordId::from(value)
}

fn judgments(entries: &[(&str, u32)]) -> BTreeMap<RecordId, sqlly_retrieval::Judgment> {
    entries
        .iter()
        .map(|(record_id, grade)| {
            (
                RecordId::from(*record_id),
                sqlly_retrieval::Judgment::human(*grade),
            )
        })
        .collect()
}

fn hits(ids: &[&str]) -> Vec<SearchHit> {
    ids.iter()
        .map(|id| SearchHit::unranked_score(RecordId::from(*id)))
        .collect()
}

fn value(evaluation: &sqlly_retrieval::QueryMetricEvaluation, name: &str) -> f64 {
    evaluation.metrics.get(name).value.unwrap()
}

fn close(actual: f64, expected: f64) {
    assert!(
        (actual - expected).abs() <= 1.0e-12,
        "actual={actual:.17}, expected={expected:.17}"
    );
}

#[test]
fn hand_computed_hit_precision_recall_and_mrr() {
    let evaluation = evaluate_hits(
        &judgments(&[("A", 1), ("B", 0), ("C", 1)]),
        &hits(&["A", "B"]),
        5,
    )
    .unwrap();
    close(value(&evaluation, PRECISION_AT_K), 0.2);
    close(value(&evaluation, RECALL_AT_K), 0.5);
    close(value(&evaluation, MRR_AT_K), 1.0);
    close(value(&evaluation, HIT_AT_K), 1.0);
}

#[test]
fn mrr_respects_the_k_cutoff() {
    let judgments = judgments(&[("C", 1)]);
    let hits = hits(&["A", "B", "C"]);
    close(
        value(&evaluate_hits(&judgments, &hits, 2).unwrap(), MRR_AT_K),
        0.0,
    );
    close(
        value(&evaluate_hits(&judgments, &hits, 3).unwrap(), MRR_AT_K),
        1.0 / 3.0,
    );
}

#[test]
fn ndcg_matches_the_hand_computed_dcg_idcg_and_ratio() {
    let judgments = judgments(&[("A", 1), ("B", 3), ("C", 0), ("D", 2)]);
    let hits = hits(&["A", "B", "C", "D"]);
    let components = ndcg_at_k(&judgments, &hits, 2).unwrap().value.unwrap();
    close(components.dcg, 5.4165082750002025);
    // DCG@2 = (2^1-1)/log2(2) + (2^3-1)/log2(3); IDCG@2 uses the best two
    // judged grades (3, 2): (2^3-1)/log2(2) + (2^2-1)/log2(3).
    close(components.idcg, 7.0 + 3.0 / 3.0_f64.log2());
    close(components.idcg, 8.892789260714373);
    close(components.ndcg, 0.6090899172578711);

    let evaluation = evaluate_hits(&judgments, &hits, 2).unwrap();
    close(value(&evaluation, NDCG_AT_K), 0.6090899172578711);
}

#[test]
fn ndcg_is_one_when_the_best_k_documents_lead_even_with_more_positives_than_k() {
    let judgments = judgments(&[("A", 3), ("B", 2), ("C", 1), ("D", 1)]);
    let hits = hits(&["A", "B", "C"]);
    let components = ndcg_at_k(&judgments, &hits, 2).unwrap().value.unwrap();
    close(components.ndcg, 1.0);
    close(components.dcg, components.idcg);
}

#[test]
fn ndcg_with_fewer_hits_than_k_keeps_the_k_slot_ideal() {
    // Only one hit returned for K = 3 with three positives judged: IDCG still
    // counts three ideal slots, so the short list is penalized.
    let judgments = judgments(&[("A", 1), ("B", 1), ("C", 1)]);
    let components = ndcg_at_k(&judgments, &hits(&["A"]), 3)
        .unwrap()
        .value
        .unwrap();
    let idcg = 1.0 + 1.0 / 3.0_f64.log2() + 1.0 / 4.0_f64.log2();
    close(components.dcg, 1.0);
    close(components.idcg, idcg);
    close(components.ndcg, 1.0 / idcg);
}

#[test]
fn ndcg_with_tied_grades_is_order_independent_within_the_tie() {
    let judgments = judgments(&[("A", 2), ("B", 2), ("C", 2)]);
    let first = ndcg_at_k(&judgments, &hits(&["A", "B"]), 2).unwrap();
    let second = ndcg_at_k(&judgments, &hits(&["C", "A"]), 2).unwrap();
    close(first.value.unwrap().ndcg, 1.0);
    close(second.value.unwrap().ndcg, 1.0);
}

#[test]
fn empty_results_with_positives_are_zero_not_na() {
    let evaluation = evaluate_hits(&judgments(&[("A", 1)]), &[], 5).unwrap();
    for name in QUALITY_METRICS {
        let metric = evaluation.metrics.get(name);
        assert_eq!(metric.status, MetricStatus::Available, "{name}");
        assert_eq!(metric.value, Some(0.0), "{name}");
    }
}

#[test]
fn no_positive_judgments_make_relevance_na() {
    let evaluation = evaluate_hits(&judgments(&[("A", 0)]), &hits(&["A"]), 5).unwrap();
    for name in QUALITY_METRICS {
        assert!(evaluation.metrics.get(name).is_not_applicable(), "{name}");
    }
}

#[test]
fn unjudged_hits_mark_metrics_incomplete_without_becoming_irrelevant() {
    let judgments = judgments(&[("A", 1)]);
    let evaluation = evaluate_hits(&judgments, &hits(&["A", "B"]), 2).unwrap();
    assert_eq!(evaluation.coverage.unjudged_hit_count, 1);
    assert_eq!(evaluation.coverage.unjudged_hit_ids, [id("B")]);
    assert!(!judgments.contains_key(&id("B")));
    for name in QUALITY_METRICS {
        assert_eq!(
            evaluation.metrics.get(name).status,
            MetricStatus::Incomplete,
            "{name}"
        );
    }
    close(value(&evaluation, PRECISION_AT_K), 0.5);
}

#[test]
fn unknown_metrics_are_na() {
    let metric = MetricSet::default().get("metric_from_a_newer_version");
    assert_eq!(metric.status, MetricStatus::NotApplicable);
    assert_eq!(metric.value, None);
    assert!(
        MetricSet::default()
            .get_ref("metric_from_a_newer_version")
            .is_none()
    );
}

#[test]
fn ndcg_high_grades_use_exact_gains_and_reject_overflow() {
    let exact_53 = ndcg_at_k(&judgments(&[("A", 53)]), &hits(&["A"]), 1)
        .unwrap()
        .value
        .unwrap();
    assert_eq!(exact_53.dcg, ((1_u64 << 53) - 1) as f64);
    assert_eq!(exact_53.ndcg, 1.0);

    let max_finite = ndcg_at_k(&judgments(&[("A", 1023)]), &hits(&["A"]), 1)
        .unwrap()
        .value
        .unwrap();
    assert!(max_finite.dcg.is_finite());
    assert_eq!(max_finite.ndcg, 1.0);

    assert!(ndcg_at_k(&judgments(&[("A", 1024)]), &hits(&["A"]), 1).is_err());
}
