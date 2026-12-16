use std::collections::BTreeMap;

use proptest::prelude::*;
use sqlly_retrieval::{
    Judgment, QUALITY_METRICS, RecordId, SearchHit, VectorMetric, evaluate_hits, exact_neighbors,
};

proptest! {
    #[test]
    fn quality_metrics_are_bounded_and_deterministic(
        rows in prop::collection::vec((prop::option::of(0_u8..=3), any::<bool>()), 0..8),
        top_k in 1_usize..=8,
    ) {
        let mut judgments = BTreeMap::new();
        let mut hits = Vec::new();
        for (index, (grade, returned)) in rows.into_iter().enumerate() {
            let record_id = RecordId::from(format!("r{index}"));
            if let Some(grade) = grade {
                judgments.insert(record_id.clone(), Judgment::human(u32::from(grade)));
            }
            if returned {
                hits.push(SearchHit::unranked_score(record_id));
            }
        }
        let first = evaluate_hits(&judgments, &hits, top_k).unwrap();
        let second = evaluate_hits(&judgments, &hits, top_k).unwrap();
        prop_assert_eq!(&first, &second);
        for name in QUALITY_METRICS {
            let metric = first.metrics.get(name);
            if let Some(value) = metric.value {
                prop_assert!(value.is_finite(), "{name} was not finite");
                prop_assert!((0.0..=1.0).contains(&value), "{name}={value}");
            } else {
                prop_assert!(metric.is_not_applicable());
            }
        }
    }

    #[test]
    fn exact_order_is_deterministic_and_ties_use_record_ids(
        vectors in prop::collection::vec((-3_i8..=3, -3_i8..=3), 1..8),
        top_k in 1_usize..=8,
    ) {
        let corpus: BTreeMap<_, _> = vectors
            .into_iter()
            .enumerate()
            .map(|(index, (x, y))| {
                (RecordId::from(format!("r{index}")), vec![f64::from(x), f64::from(y)])
            })
            .collect();
        let first = exact_neighbors(&[0.0, 0.0], &corpus, VectorMetric::Euclidean, top_k).unwrap();
        let second = exact_neighbors(&[0.0, 0.0], &corpus, VectorMetric::Euclidean, top_k).unwrap();
        prop_assert_eq!(&first, &second);
        for pair in first.windows(2) {
            let left = &pair[0];
            let right = &pair[1];
            prop_assert!(left.metric_value.total_cmp(&right.metric_value).is_le());
            if left.metric_value == right.metric_value {
                prop_assert!(left.record_id < right.record_id);
            }
        }
    }
}
