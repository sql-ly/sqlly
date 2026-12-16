use std::collections::BTreeMap;

use sqlly_retrieval::{
    RankingList, RecordId, VectorError, VectorMetric, cosine_distance, dot_product,
    euclidean_distance, exact_neighbors, reciprocal_rank_fusion, tie_inclusive_ann_recall,
};

fn id(value: &str) -> RecordId {
    RecordId::from(value)
}

fn vectors(entries: &[(&str, &[f64])]) -> BTreeMap<RecordId, Vec<f64>> {
    entries
        .iter()
        .map(|(id, vector)| (RecordId::from(*id), vector.to_vec()))
        .collect()
}

#[test]
fn hand_computed_distances_and_dot_ranking() {
    assert_eq!(euclidean_distance(&[0.0, 0.0], &[3.0, 4.0]).unwrap(), 5.0);
    assert_eq!(cosine_distance(&[1.0, 0.0], &[0.0, 1.0]).unwrap(), 1.0);
    assert_eq!(dot_product(&[1.0, 2.0], &[3.0, 4.0]).unwrap(), 11.0);

    let corpus = vectors(&[("B", &[1.0, 1.0]), ("C", &[3.0, 3.0]), ("A", &[3.0, 4.0])]);
    let ranking = exact_neighbors(&[1.0, 2.0], &corpus, VectorMetric::DotProduct, 3).unwrap();
    let ids: Vec<_> = ranking
        .iter()
        .map(|neighbor| neighbor.record_id.as_str())
        .collect();
    assert_eq!(ids, ["A", "C", "B"]);
    assert_eq!(ranking[0].metric_value, 11.0);
}

#[test]
fn invalid_vectors_are_errors_not_zero_scores() {
    assert_eq!(
        euclidean_distance(&[], &[]).unwrap_err(),
        VectorError::EmptyVector
    );
    assert_eq!(
        dot_product(&[1.0], &[1.0, 2.0]).unwrap_err(),
        VectorError::DimensionMismatch { left: 1, right: 2 }
    );
    assert_eq!(
        cosine_distance(&[f64::NAN], &[1.0]).unwrap_err(),
        VectorError::NonFiniteValue {
            vector: "left",
            index: 0
        }
    );
    assert_eq!(
        dot_product(&[f64::INFINITY], &[1.0]).unwrap_err(),
        VectorError::NonFiniteValue {
            vector: "left",
            index: 0
        }
    );
    assert_eq!(
        cosine_distance(&[0.0, 0.0], &[1.0, 1.0]).unwrap_err(),
        VectorError::ZeroNorm { vector: "left" }
    );
    assert_eq!(
        cosine_distance(&[1.0, 1.0], &[0.0, 0.0]).unwrap_err(),
        VectorError::ZeroNorm { vector: "right" }
    );
    assert_eq!(
        euclidean_distance(&[f64::MAX], &[-f64::MAX]).unwrap_err(),
        VectorError::NonFiniteComputation
    );
    assert_eq!(
        dot_product(&[f64::MAX], &[f64::MAX]).unwrap_err(),
        VectorError::NonFiniteComputation
    );
    assert_eq!(
        dot_product(&[0.0, f64::INFINITY], &[1.0, 0.0]).unwrap_err(),
        VectorError::NonFiniteValue {
            vector: "left",
            index: 1
        }
    );
    assert_eq!(
        euclidean_distance(&[f64::NAN], &[1.0, 2.0]).unwrap_err(),
        VectorError::NonFiniteValue {
            vector: "left",
            index: 0
        }
    );
}

#[test]
fn cosine_distance_handles_extreme_scales_without_overflow_or_underflow() {
    let expected = 1.0 - std::f64::consts::FRAC_1_SQRT_2;
    for scale in [1e-160_f64, 1e160_f64, f64::MAX] {
        let distance = cosine_distance(&[scale, scale], &[scale, 0.0]).unwrap();
        assert!(
            (distance - expected).abs() <= 1e-12,
            "scale={scale:e}: got {distance}, expected {expected}"
        );
    }
    let mixed = cosine_distance(&[f64::MAX, f64::MAX], &[1.0, 0.0]).unwrap();
    assert!((mixed - expected).abs() <= 1e-12);

    // 4-way unrolled + remainder dimensions for all metrics.
    for dims in 1..=11 {
        let left: Vec<f64> = (1..=dims).map(|v| v as f64).collect();
        let right: Vec<f64> = (1..=dims).map(|v| (v * 2) as f64).collect();
        assert!(cosine_distance(&left, &right).unwrap().abs() <= 1e-12);
        let expected_dot: f64 = left.iter().zip(&right).map(|(a, b)| a * b).sum();
        assert!((dot_product(&left, &right).unwrap() - expected_dot).abs() <= 1e-12);
        let expected_l2: f64 = left
            .iter()
            .zip(&right)
            .map(|(a, b)| (a - b) * (a - b))
            .sum::<f64>()
            .sqrt();
        assert!((euclidean_distance(&left, &right).unwrap() - expected_l2).abs() <= 1e-12);
    }
}

#[test]
fn rrf_rejects_zero_rank_constant() {
    let rankings = vec![RankingList {
        channel: "vector".into(),
        ordered_ids: vec![id("A")],
    }];
    let error = reciprocal_rank_fusion(&rankings, 0).unwrap_err();
    assert!(error.to_string().contains("rank constant"));
}

#[test]
fn exact_ranking_breaks_metric_ties_by_stable_record_id() {
    let corpus = vectors(&[("B", &[1.0, 0.0]), ("A", &[0.0, 1.0]), ("C", &[2.0, 0.0])]);
    let ranking = exact_neighbors(&[0.0, 0.0], &corpus, VectorMetric::Euclidean, 3).unwrap();
    let ids: Vec<_> = ranking
        .iter()
        .map(|neighbor| neighbor.record_id.as_str())
        .collect();
    assert_eq!(ids, ["A", "B", "C"]);
    assert_eq!(ranking[0].metric_value, ranking[1].metric_value);
}

#[test]
fn ann_recall_includes_exact_neighbors_tied_at_the_cutoff() {
    let corpus = vectors(&[("D", &[2.0]), ("C", &[1.0]), ("B", &[1.0]), ("A", &[0.0])]);
    let ann = [id("A"), id("B")];
    let recall =
        tie_inclusive_ann_recall(&[0.0], &corpus, &ann, VectorMetric::Euclidean, 2).unwrap();
    assert_eq!(recall.recall.value, Some(1.0));
    let tied: Vec<_> = recall
        .tie_inclusive_ids
        .iter()
        .map(|record_id| record_id.as_str())
        .collect();
    assert_eq!(tied, ["A", "B", "C"]);
}

#[test]
fn ann_recall_is_perfect_when_ann_picks_any_members_of_a_tie_at_the_cutoff() {
    // Exact distances: A=0.1, then B, C and D all tied at 0.5; top_k = 2.
    let corpus = vectors(&[("A", &[0.1]), ("B", &[0.5]), ("C", &[0.5]), ("D", &[0.5])]);
    for second in ["B", "C", "D"] {
        let ann = [id("A"), id(second)];
        let recall =
            tie_inclusive_ann_recall(&[0.0], &corpus, &ann, VectorMetric::Euclidean, 2).unwrap();
        assert_eq!(recall.recall.value, Some(1.0), "ANN picked A and {second}");
        assert_eq!(recall.tie_inclusive_ids.len(), 4);
        assert_eq!(recall.exact_at_k.len(), 2);
    }
}

#[test]
fn ann_recall_counts_misses_against_k_exact_slots() {
    let corpus = vectors(&[
        ("A", &[0.1]),
        ("B", &[0.5]),
        ("C", &[0.5]),
        ("D", &[0.5]),
        ("E", &[0.9]),
    ]);
    let half = tie_inclusive_ann_recall(
        &[0.0],
        &corpus,
        &[id("B"), id("E")],
        VectorMetric::Euclidean,
        2,
    )
    .unwrap();
    assert_eq!(half.recall.value, Some(0.5));
    let none =
        tie_inclusive_ann_recall(&[0.0], &corpus, &[id("E")], VectorMetric::Euclidean, 2).unwrap();
    assert_eq!(none.recall.value, Some(0.0));
}

#[test]
fn ann_recall_with_fewer_corpus_rows_than_k_uses_the_available_rows() {
    let corpus = vectors(&[("A", &[0.1]), ("B", &[0.5])]);
    let recall = tie_inclusive_ann_recall(
        &[0.0],
        &corpus,
        &[id("A"), id("B")],
        VectorMetric::Euclidean,
        5,
    )
    .unwrap();
    assert_eq!(recall.recall.value, Some(1.0));
}

#[test]
fn rrf_fuses_vector_and_text_rankings_deterministically() {
    let rankings = vec![
        RankingList {
            channel: "vector".into(),
            ordered_ids: vec![id("A"), id("B")],
        },
        RankingList {
            channel: "text".into(),
            ordered_ids: vec![id("B"), id("C")],
        },
    ];
    let fused = reciprocal_rank_fusion(&rankings, 60).unwrap();
    let ids: Vec<_> = fused
        .iter()
        .map(|record| record.record_id.as_str())
        .collect();
    assert_eq!(ids, ["B", "A", "C"]);
    assert_eq!(fused[0].score, 1.0 / 61.0 + 1.0 / 62.0);
    assert_eq!(fused[1].score, 1.0 / 61.0);
    assert_eq!(fused[2].score, 1.0 / 62.0);
    assert_eq!(fused[0].component_ranks["vector"], 2);
    assert_eq!(fused[0].component_ranks["text"], 1);

    let reversed: Vec<_> = rankings.into_iter().rev().collect();
    assert_eq!(reciprocal_rank_fusion(&reversed, 60).unwrap(), fused);
}
