use sqlly_lance::{BackendKind, DistanceMetric, SdkVersions};
use sqlly_retrieval::WarmState;

use super::*;
use crate::index_lab::{
    BenchmarkContext, BenchmarkTarget, ExactBudgetReport, FrontierPolicy, HardwareContext,
    IndexLabConfiguration, LatencyPolicy, LatencySummary, QueryCounts, SeededQuerySet,
};

const MS: f64 = 1_000_000.0;

fn completed(id: &str, recall: f64, p95_ms: f64) -> ConfigurationReport {
    ConfigurationReport {
        configuration: if id == "exact" {
            IndexLabConfiguration::exact()
        } else {
            IndexLabConfiguration::approximate(id)
        },
        outcome: ConfigurationOutcome::Completed,
        skip_reason: None,
        queries: Vec::new(),
        counts: QueryCounts {
            total: 4,
            succeeded: 4,
            failed: 0,
            cancelled: 0,
            censored: 0,
            skipped_unsupported: 0,
            quality_excluded: 0,
            source: StatSource::Derived,
        },
        recall_at_k: SourcedMetric::available(recall, StatSource::Derived),
        latency: LatencySummary {
            p50_nanos: SourcedMetric::available(p95_ms * MS / 2.0, StatSource::Derived),
            p95_nanos: SourcedMetric::available(p95_ms * MS, StatSource::Derived),
            measured_sample_count: 20,
            sample_source: StatSource::Measured,
        },
    }
}

fn report(configurations: Vec<ConfigurationReport>) -> IndexLabReport {
    IndexLabReport {
        schema_version: 1,
        target: BenchmarkTarget {
            table: "items".into(),
            requested_version: None,
            resolved_version: SourcedMetric::available(1, StatSource::Engine),
            vector_column: "vector".into(),
            id_column: "id".into(),
            filter: None,
            prefilter: true,
            k: 10,
            metric: DistanceMetric::L2,
        },
        query_set: SeededQuerySet {
            seed: 7,
            candidate_count: 4,
            max_queries: 4,
            queries: Vec::new(),
        },
        repetitions: 5,
        exact_budget: ExactBudgetReport {
            max_scans: 4,
            scans_used: 4,
            source: StatSource::Measured,
        },
        latency_policy: LatencyPolicy::default(),
        frontier_policy: FrontierPolicy::default(),
        context: BenchmarkContext {
            backend: BackendKind::EmbeddedLanceDb,
            sdk: SdkVersions {
                arrow: "test".into(),
                datafusion: "test".into(),
                lance: "test".into(),
                lancedb: None,
            },
            engine_source: StatSource::Engine,
            captured_at: chrono::Utc::now(),
            captured_at_source: StatSource::Measured,
            warm_state: WarmState::Unknown,
            cache_state: SourcedMetric::not_applicable("unknown"),
            hardware: HardwareContext {
                operating_system: SourcedMetric::not_applicable("test"),
                architecture: SourcedMetric::not_applicable("test"),
                logical_cpu_count: SourcedMetric::not_applicable("test"),
                cpu_model: SourcedMetric::not_applicable("test"),
                memory_bytes: SourcedMetric::not_applicable("test"),
            },
        },
        configurations,
        frontier: Vec::new(),
        caveats: Vec::new(),
    }
}

fn recall_objective(ms: f64) -> TuningObjective {
    TuningObjective {
        kind: ObjectiveKind::MaximizeRecallWithinP95Latency,
        threshold: ms,
    }
}

fn latency_objective(recall: f64) -> TuningObjective {
    TuningObjective {
        kind: ObjectiveKind::MinimizeP95LatencyWithRecallFloor,
        threshold: recall,
    }
}

fn chosen_id(recommendation: &ObjectiveRecommendation) -> Option<&str> {
    recommendation
        .chosen()
        .map(|candidate| candidate.configuration_id.as_str())
}

#[test]
fn parse_accepts_units_and_rejects_bad_thresholds() {
    let latency = ObjectiveKind::MaximizeRecallWithinP95Latency;
    let recall = ObjectiveKind::MinimizeP95LatencyWithRecallFloor;
    assert_eq!(
        TuningObjective::parse(latency, " 12.5 ").unwrap().threshold,
        12.5
    );
    assert_eq!(
        TuningObjective::parse(latency, "8ms").unwrap().threshold,
        8.0
    );
    assert_eq!(
        TuningObjective::parse(recall, "0.9").unwrap().threshold,
        0.9
    );
    assert_eq!(
        TuningObjective::parse(recall, "95 %").unwrap().threshold,
        0.95
    );
    assert_eq!(TuningObjective::parse(recall, "1").unwrap().threshold, 1.0);

    assert_eq!(
        TuningObjective::parse(latency, "   "),
        Err(ObjectiveInputError::Empty)
    );
    assert_eq!(
        TuningObjective::parse(latency, "fast"),
        Err(ObjectiveInputError::NotANumber)
    );
    assert_eq!(
        TuningObjective::parse(latency, "0"),
        Err(ObjectiveInputError::LatencyNotPositive)
    );
    assert_eq!(
        TuningObjective::parse(latency, "-3"),
        Err(ObjectiveInputError::LatencyNotPositive)
    );
    assert_eq!(
        TuningObjective::parse(latency, "inf"),
        Err(ObjectiveInputError::LatencyNotPositive)
    );
    assert_eq!(
        TuningObjective::parse(recall, "1.2"),
        Err(ObjectiveInputError::RecallOutOfRange)
    );
    assert_eq!(
        TuningObjective::parse(recall, "120%"),
        Err(ObjectiveInputError::RecallOutOfRange)
    );
    assert_eq!(
        TuningObjective::parse(recall, "NaN"),
        Err(ObjectiveInputError::RecallOutOfRange)
    );
    assert_eq!(
        TuningObjective::parse(recall, "high"),
        Err(ObjectiveInputError::NotANumber)
    );
}

#[test]
fn recall_objective_picks_the_best_recall_inside_the_latency_limit() {
    let report = report(vec![
        completed("exact", 1.0, 1.0),
        completed("ann_a", 0.80, 2.0),
        completed("ann_b", 0.92, 5.0),
        completed("ann_c", 0.99, 20.0),
    ]);
    let recommendation = recommend_configuration(&report, recall_objective(6.0));
    assert_eq!(chosen_id(&recommendation), Some("ann_b"));
    let flags = recommendation
        .candidates
        .iter()
        .map(|candidate| {
            (
                candidate.configuration_id.as_str(),
                candidate.meets_objective,
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        flags,
        vec![("ann_a", true), ("ann_b", true), ("ann_c", false)]
    );
    // The exact lane is the recall reference, never a candidate, even
    // though its recorded numbers would win.
    assert_eq!(
        recommendation.excluded_count(RecommendationExclusion::ExactReference),
        1
    );
}

#[test]
fn latency_objective_picks_the_fastest_run_above_the_recall_floor() {
    let report = report(vec![
        completed("ann_a", 0.80, 2.0),
        completed("ann_b", 0.92, 5.0),
        completed("ann_c", 0.99, 20.0),
    ]);
    let recommendation = recommend_configuration(&report, latency_objective(0.9));
    assert_eq!(chosen_id(&recommendation), Some("ann_b"));
    // The limit is inclusive.
    let recommendation = recommend_configuration(&report, latency_objective(0.99));
    assert_eq!(chosen_id(&recommendation), Some("ann_c"));
}

#[test]
fn dominated_configurations_are_labelled_on_p95_and_never_chosen() {
    let report = report(vec![
        completed("ann_a", 0.90, 3.0),
        // Slower and no better than ann_a.
        completed("ann_b", 0.90, 4.0),
        // Worse on both axes.
        completed("ann_c", 0.85, 6.0),
        completed("ann_d", 0.97, 9.0),
    ]);
    let recommendation = recommend_configuration(&report, latency_objective(0.85));
    let dominated = recommendation
        .candidates
        .iter()
        .map(|candidate| {
            (
                candidate.configuration_id.as_str(),
                candidate.dominated_by.clone(),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        dominated,
        vec![
            ("ann_a", vec![]),
            ("ann_b", vec!["ann_a".to_string()]),
            ("ann_c", vec!["ann_a".to_string(), "ann_b".to_string()]),
            ("ann_d", vec![]),
        ]
    );
    let chosen = recommendation.chosen().expect("a run meets the floor");
    assert_eq!(chosen.configuration_id, "ann_a");
    assert!(!chosen.dominated());
}

#[test]
fn ties_break_deterministically() {
    // Equal recall: the lower p95 wins, then the configuration id.
    let report_a = report(vec![
        completed("ann_z", 0.95, 4.0),
        completed("ann_y", 0.95, 3.0),
        completed("ann_x", 0.95, 3.0),
    ]);
    let recommendation = recommend_configuration(&report_a, recall_objective(10.0));
    assert_eq!(chosen_id(&recommendation), Some("ann_x"));
    // Equal p95: the higher recall wins, then the configuration id.
    let report_b = report(vec![
        completed("ann_z", 0.97, 3.0),
        completed("ann_b", 0.95, 3.0),
        completed("ann_a", 0.97, 3.0),
    ]);
    let recommendation = recommend_configuration(&report_b, latency_objective(0.9));
    assert_eq!(chosen_id(&recommendation), Some("ann_a"));
    // Input order does not change the answer.
    let mut reversed = report_b.clone();
    reversed.configurations.reverse();
    assert_eq!(
        recommend_configuration(&reversed, latency_objective(0.9)),
        recommendation
    );
}

#[test]
fn failed_censored_and_unmeasured_runs_are_excluded_and_counted() {
    let mut partial = completed("ann_partial", 0.99, 1.0);
    partial.outcome = ConfigurationOutcome::Partial;
    partial.counts.succeeded = 3;
    partial.counts.failed = 1;
    let mut censored = completed("ann_censored", 0.99, 1.0);
    censored.outcome = ConfigurationOutcome::Censored;
    censored.counts.succeeded = 0;
    censored.counts.censored = 4;
    let mut cancelled = completed("ann_cancelled", 0.99, 1.0);
    cancelled.outcome = ConfigurationOutcome::Cancelled;
    cancelled.counts.succeeded = 2;
    cancelled.counts.cancelled = 2;
    let mut skipped = completed("ann_skipped", 0.99, 1.0);
    skipped.outcome = ConfigurationOutcome::SkippedUnsupported;
    skipped.skip_reason = Some("refine factor unsupported".into());
    skipped.counts.succeeded = 0;
    skipped.counts.skipped_unsupported = 4;
    let mut no_p95 = completed("ann_no_p95", 0.99, 1.0);
    no_p95.latency.p95_nanos = SourcedMetric::not_applicable("only 3 samples");
    let mut no_recall = completed("ann_no_recall", 0.99, 1.0);
    no_recall.counts.quality_excluded = 1;
    let report = report(vec![
        partial,
        censored,
        cancelled,
        skipped,
        no_p95,
        no_recall,
        completed("ann_ok", 0.70, 9.0),
    ]);
    let recommendation = recommend_configuration(&report, recall_objective(10.0));
    // The excluded runs all record better numbers, yet the only complete
    // run is the one recommended.
    assert_eq!(chosen_id(&recommendation), Some("ann_ok"));
    assert_eq!(recommendation.candidates.len(), 1);
    for (reason, count) in [
        (RecommendationExclusion::Partial, 1),
        (RecommendationExclusion::Censored, 1),
        (RecommendationExclusion::Cancelled, 1),
        (RecommendationExclusion::SkippedUnsupported, 1),
        (RecommendationExclusion::P95NotMeasured, 1),
        (RecommendationExclusion::RecallNotMeasured, 1),
        (RecommendationExclusion::ExactReference, 0),
    ] {
        assert_eq!(recommendation.excluded_count(reason), count, "{reason:?}");
    }
    assert_eq!(
        recommendation.excluded_queries,
        ExcludedQueryCounts {
            failed: 1,
            cancelled: 2,
            censored: 4,
            skipped_unsupported: 4,
        }
    );
    assert_eq!(recommendation.excluded_queries.total(), 11);
    let ids = recommendation
        .excluded
        .iter()
        .map(|excluded| excluded.configuration_id.as_str())
        .collect::<Vec<_>>();
    let mut sorted = ids.clone();
    sorted.sort_unstable();
    assert_eq!(ids, sorted);
    assert_eq!(
        recommendation
            .excluded
            .iter()
            .find(|excluded| excluded.configuration_id == "ann_no_p95")
            .and_then(|excluded| excluded.detail.as_deref()),
        Some("only 3 samples")
    );
}

#[test]
fn no_configuration_meets_the_objective_is_explicit() {
    let report = report(vec![
        completed("ann_a", 0.80, 2.0),
        completed("ann_b", 0.92, 5.0),
    ]);
    let recommendation = recommend_configuration(&report, recall_objective(1.5));
    assert_eq!(
        recommendation.outcome,
        RecommendationOutcome::NoConfigurationMeetsObjective
    );
    assert!(recommendation.chosen().is_none());
    assert_eq!(recommendation.candidates.len(), 2);
    let recommendation = recommend_configuration(&report, latency_objective(0.95));
    assert_eq!(
        recommendation.outcome,
        RecommendationOutcome::NoConfigurationMeetsObjective
    );
}

#[test]
fn reports_without_complete_approximate_runs_have_no_eligible_runs() {
    let mut censored = completed("ann_a", 0.9, 2.0);
    censored.outcome = ConfigurationOutcome::Censored;
    let report = report(vec![completed("exact", 1.0, 1.0), censored]);
    let recommendation = recommend_configuration(&report, recall_objective(100.0));
    assert_eq!(
        recommendation.outcome,
        RecommendationOutcome::NoEligibleRuns
    );
    assert!(recommendation.candidates.is_empty());
    assert_eq!(recommendation.excluded.len(), 2);
}
