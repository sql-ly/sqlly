use sqlly_lance::{BackendKind, SdkVersions};
use sqlly_retrieval::WarmState;
use sqlly_services::index_lab::{
    BenchmarkContext, BenchmarkTarget, ExactBudgetReport, FrontierEntry, HardwareContext,
    LatencySummary, SourcedMetric,
};

use super::*;

fn schema() -> LabSchema {
    LabSchema {
        resolved_version: 7,
        columns: Vec::new(),
        vector_columns: vec![
            SearchVectorColumn {
                path: "vector".into(),
                dimensions: 8,
            },
            SearchVectorColumn {
                path: "image_vector".into(),
                dimensions: 16,
            },
        ],
        id_columns: vec!["id".into(), "sku".into()],
        text_columns: vec!["id".into(), "sku".into()],
        binary_columns: vec![],
        scalar_columns: vec!["id".into(), "sku".into()],
    }
}

fn form() -> IndexLabForm {
    let mut form = IndexLabForm::default();
    form.set_schema(&schema(), Some("sku"));
    form
}

pub(in crate::lance::index_lab) fn report(
    recalls: [f64; 3],
    latencies_ms: [f64; 3],
) -> IndexLabReport {
    let configurations = ["exact", "ann_current", "ann_nprobes_1"]
        .into_iter()
        .zip(recalls)
        .zip(latencies_ms)
        .map(|((id, recall), latency_ms)| ConfigurationReport {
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
                source: StatSource::Measured,
            },
            recall_at_k: SourcedMetric::available(recall, StatSource::Measured),
            latency: LatencySummary {
                p50_nanos: SourcedMetric::available(latency_ms * 1_000_000.0, StatSource::Measured),
                p95_nanos: SourcedMetric::available(latency_ms * 2_000_000.0, StatSource::Measured),
                measured_sample_count: 12,
                sample_source: StatSource::Measured,
            },
        })
        .collect();
    IndexLabReport {
        schema_version: 1,
        target: BenchmarkTarget {
            table: "items".into(),
            requested_version: None,
            resolved_version: SourcedMetric::available(7, StatSource::Engine),
            vector_column: "vector".into(),
            id_column: "id".into(),
            filter: None,
            prefilter: true,
            k: 10,
            metric: DistanceMetric::L2,
        },
        query_set: sqlly_services::index_lab::SeededQuerySet {
            seed: 42,
            candidate_count: 4,
            max_queries: 4,
            queries: Vec::new(),
        },
        repetitions: 3,
        exact_budget: ExactBudgetReport {
            max_scans: 12,
            scans_used: 12,
            source: StatSource::Measured,
        },
        latency_policy: LatencyPolicy::default(),
        frontier_policy: FrontierPolicy::default(),
        context: BenchmarkContext {
            backend: BackendKind::EmbeddedLanceDb,
            sdk: SdkVersions {
                arrow: "59.3.3".into(),
                datafusion: "55.3.0".into(),
                lance: "15.0.0".into(),
                lancedb: Some("0.42.1".into()),
            },
            engine_source: StatSource::Engine,
            captured_at: chrono::Utc::now(),
            captured_at_source: StatSource::Measured,
            warm_state: WarmState::Unknown,
            cache_state: SourcedMetric::not_applicable("unknown"),
            hardware: HardwareContext {
                operating_system: SourcedMetric::available("macos".into(), StatSource::Environment),
                architecture: SourcedMetric::available("aarch64".into(), StatSource::Environment),
                logical_cpu_count: SourcedMetric::available("10".into(), StatSource::Environment),
                cpu_model: SourcedMetric::not_applicable("no probe"),
                memory_bytes: SourcedMetric::not_applicable("no probe"),
            },
        },
        configurations,
        frontier: Vec::new(),
        caveats: Vec::new(),
    }
}

#[test]
fn schema_selection_prefers_the_requested_id_column_and_first_vector() {
    let mut form = IndexLabForm::default();
    form.set_schema(&schema(), Some("sku"));
    assert_eq!(form.vector_column.as_deref(), Some("vector"));
    assert_eq!(form.id_column.as_deref(), Some("sku"));
    form.set_schema(&schema(), Some("id"));
    assert_eq!(
        form.id_column.as_deref(),
        Some("sku"),
        "existing selections are kept"
    );
}

#[test]
fn estimated_work_counts_exact_scans_and_ann_searches() {
    let mut form = form();
    assert_eq!(form.row_budget, "5000");
    form.add_nprobes_sweep();
    let work = form.estimated_work().unwrap();
    assert_eq!(work.sampled_queries, 25);
    assert_eq!(work.exact_scans, 75);
    assert_eq!(work.ann_searches, 75 * 6);
    assert_eq!(work.rows_read_at_most, 5000);
}

#[test]
fn budget_order_and_bounds_are_rejected() {
    let mut form = form();
    form.query_budget = "200".into();
    form.candidate_budget = "128".into();
    assert_eq!(
        form.estimated_work().err(),
        Some(IndexLabValidation::BudgetOrder)
    );
    form.query_budget = "0".into();
    assert_eq!(
        form.estimated_work().err(),
        Some(IndexLabValidation::QueryBudget)
    );
    form.query_budget = "25".into();
    form.candidate_budget = "999999".into();
    assert_eq!(
        form.estimated_work().err(),
        Some(IndexLabValidation::CandidateBudget)
    );
}

#[test]
fn request_builds_one_exact_lane_plus_every_ann_lane() {
    let mut form = form();
    form.lanes.push(AnnLaneDraft {
        id: "ann_fast".into(),
        name: String::new(),
        nprobes: " 4 ".into(),
        refine_factor: "2".into(),
        ef: "64".into(),
    });
    let request = form.request("items", None, &schema()).unwrap();
    assert_eq!(request.sample.table, "items");
    assert_eq!(request.sample.version, 7);
    assert_eq!(request.sample.vector_column, "vector");
    assert_eq!(request.sample.id_column, "sku");
    assert_eq!(request.sample.dimensions, 8);
    assert_eq!(request.configurations.len(), 3);
    assert_eq!(request.configurations[0].mode, IndexLabMode::Exact);
    assert_eq!(request.configurations[2].ann.nprobes, Some(4));
    assert_eq!(request.configurations[2].ann.refine_factor, Some(2));
    assert_eq!(request.configurations[2].ann.ef, Some(64));
    assert_eq!(request.exact_scan_budget.max_scans, 75);
    assert!(request.filter.is_none());
}

#[test]
fn request_rejects_historical_checkouts_same_column_and_bad_lanes() {
    let mut form = form();
    assert_eq!(
        form.request("items", Some(7), &schema()).err(),
        Some(IndexLabValidation::HistoricalCheckout)
    );
    form.id_column = Some("vector".into());
    assert_eq!(
        form.request("items", None, &schema()).err(),
        Some(IndexLabValidation::SameColumn)
    );
    form.id_column = Some("sku".into());
    form.lanes[0].nprobes = "0".into();
    assert_eq!(
        form.request("items", None, &schema()).err(),
        Some(IndexLabValidation::LaneParameter {
            lane: "ann_current".into(),
            parameter: AnnLaneParameter::Nprobes
        })
    );
    form.lanes[0].nprobes = "8".into();
    form.lanes.push(AnnLaneDraft {
        id: "ann_current".into(),
        ..AnnLaneDraft::current()
    });
    assert_eq!(
        form.request("items", None, &schema()).err(),
        Some(IndexLabValidation::LaneIdDuplicate("ann_current".into()))
    );
}

/// A named lane runs and reports under its name, a blank name keeps the
/// built-in one, and no two lanes (the exact one included) share a name.
#[test]
fn lanes_run_under_their_own_names() {
    let mut form = form();
    assert!(form.add_lane());
    form.lanes[0].name = "  ".into();
    form.lanes[1].name = " Nightly rebuild ".into();
    let request = form.request("items", None, &schema()).unwrap();
    assert_eq!(request.configurations[1].id, "ann_current");
    assert_eq!(request.configurations[2].id, "Nightly rebuild");

    form.lanes[0].name = "Nightly rebuild".into();
    assert_eq!(
        form.request("items", None, &schema()).err(),
        Some(IndexLabValidation::LaneIdDuplicate(
            "Nightly rebuild".into()
        ))
    );
    form.lanes[0].name = "nightly REBUILD".into();
    assert_eq!(
        form.request("items", None, &schema()).err(),
        Some(IndexLabValidation::LaneIdDuplicate(
            "Nightly rebuild".into()
        ))
    );
    // The exact lane's displayed name is taken as well.
    let exact = crate::lance::index_lab::text::configuration_label("exact");
    form.lanes[0].name = exact.clone();
    assert_eq!(
        form.request("items", None, &schema()).err(),
        Some(IndexLabValidation::LaneIdDuplicate(exact))
    );
    for reserved in ["exact", "ann_nprobes_8", "v1/fast"] {
        form.lanes[0].name = reserved.into();
        assert_eq!(
            form.request("items", None, &schema()).err(),
            Some(IndexLabValidation::LaneNameReserved(reserved.into()))
        );
    }
    form.lanes[0].name = "Fast".into();
    form.lanes[0].nprobes = "0".into();
    assert_eq!(
        form.request("items", None, &schema()).err(),
        Some(IndexLabValidation::LaneParameter {
            lane: "Fast".into(),
            parameter: AnnLaneParameter::Nprobes
        })
    );
}

#[test]
fn run_requires_a_prepared_sample_and_exact_scan_consent() {
    let mut form = form();
    assert_eq!(
        form.run_gate(false).err(),
        Some(IndexLabValidation::NotPrepared)
    );
    assert_eq!(
        form.run_gate(true).err(),
        Some(IndexLabValidation::ConsentRequired)
    );
    form.exact_scan_consent = true;
    assert!(form.run_gate(true).is_ok());
}

#[test]
fn sweep_adds_each_probe_once_and_respects_the_configuration_limit() {
    let mut form = form();
    assert_eq!(form.add_nprobes_sweep(), 5);
    assert_eq!(form.add_nprobes_sweep(), 0);
    while form.add_lane() {}
    assert_eq!(form.lanes.len(), MAX_CONFIGURATIONS - 1);
    let ids: Vec<_> = form.lanes.iter().map(|lane| lane.id.as_str()).collect();
    assert!(ids.contains(&"ann_nprobes_16"));
}

#[test]
fn configuration_rows_and_chart_points_follow_recorded_metrics() {
    let mut report = report([1.0, 0.75, 0.9], [4.0, 0.5, 0.8]);
    report.frontier = vec![
        FrontierEntry {
            configuration_id: "exact".into(),
            included: true,
            pareto_optimal: true,
            dominated_by: Vec::new(),
            exclusion_reason: None,
            source: StatSource::Measured,
        },
        FrontierEntry {
            configuration_id: "ann_current".into(),
            included: true,
            pareto_optimal: true,
            dominated_by: Vec::new(),
            exclusion_reason: None,
            source: StatSource::Measured,
        },
        FrontierEntry {
            configuration_id: "ann_nprobes_1".into(),
            included: true,
            pareto_optimal: false,
            dominated_by: vec!["ann_current".into()],
            exclusion_reason: None,
            source: StatSource::Measured,
        },
    ];
    let rows = configuration_rows(&report);
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0].id, "exact");
    assert_eq!(rows[0].mode, IndexLabMode::Exact);
    assert_eq!(rows[0].recall, Some(1.0));
    assert!((rows[0].p50_ms.unwrap() - 4.0).abs() < 1e-9);
    assert_eq!(rows[2].pareto, Some(false));
    assert_eq!(rows[2].dominated_by, vec!["ann_current".to_string()]);
    let points = chart_points(&report);
    assert_eq!(points.len(), 3);
    assert!(points[0].pareto);
    assert!(!points[2].pareto);
    assert_eq!(points[1].id, "ann_current");
}

#[test]
fn excluded_configurations_are_missing_from_the_chart() {
    let mut report = report([1.0, 0.75, 0.9], [4.0, 0.5, 0.8]);
    report.frontier = vec![FrontierEntry {
        configuration_id: "exact".into(),
        included: false,
        pareto_optimal: false,
        dominated_by: Vec::new(),
        exclusion_reason: Some("censored".into()),
        source: StatSource::Measured,
    }];
    assert!(chart_points(&report).is_empty());
    assert_eq!(
        configuration_rows(&report)[0].exclusion.as_deref(),
        Some("censored")
    );
    assert_eq!(configuration_rows(&report)[0].pareto, Some(false));
}

fn preview() -> CatalogPreview {
    CatalogPreview {
        preview_id: 7,
        backend: BackendKind::EmbeddedLanceDb,
        table: "items".into(),
        observed_version: Some(7),
        operation_hash: "abc123".into(),
        summary: "create index".into(),
        intent: sqlly_lance::ddl::CatalogIntent::CreateIndex {
            table: "items".into(),
            column: "vector".into(),
            name: None,
            spec: IndexBuildSpec::BTree,
        },
        created_at: chrono::Utc::now(),
    }
}

#[test]
fn rehearsal_candidate_validates_partitions_name_and_copy_limit() {
    let mut form = RehearsalForm {
        index_name: "items_vector_ivf".into(),
        ..RehearsalForm::default()
    };
    let candidate = form.candidate("vector").unwrap();
    assert_eq!(candidate.column, "vector");
    assert_eq!(candidate.name.as_deref(), Some("items_vector_ivf"));
    assert_eq!(
        candidate.spec,
        IndexBuildSpec::IvfFlat {
            num_partitions: 16,
            metric: DistanceMetric::L2,
        }
    );
    assert_eq!(form.max_copy_bytes(), Ok(2048 * 1024 * 1024));
    form.num_partitions = "0".into();
    assert_eq!(
        form.candidate("vector").err(),
        Some(RehearsalValidation::Partitions)
    );
    form.num_partitions = "16".into();
    form.index_name = "drop table items; --".into();
    assert_eq!(
        form.candidate("vector").err(),
        Some(RehearsalValidation::IndexName)
    );
    form.index_name = String::new();
    form.copy_limit_mib = "999999".into();
    assert_eq!(form.max_copy_bytes(), Err(RehearsalValidation::CopyLimit));
}

#[test]
fn apply_review_needs_the_typed_hash_and_a_one_time_approval() {
    let mut review = ApplyReview::new(preview());
    assert!(!review.can_commit());
    review.one_time_approval = true;
    assert!(!review.can_commit(), "approval alone is not enough");
    review.typed_confirmation = "abc12".into();
    assert!(!review.can_commit());
    review.typed_confirmation = " abc123 ".into();
    assert!(review.can_commit());
}

#[test]
fn candidate_intent_targets_the_table_with_the_rehearsed_spec() {
    let form = RehearsalForm::default();
    let candidate = form.candidate("vector").unwrap();
    assert_eq!(
        candidate.intent("items"),
        sqlly_lance::ddl::CatalogIntent::CreateIndex {
            table: "items".into(),
            column: "vector".into(),
            name: None,
            spec: IndexBuildSpec::IvfFlat {
                num_partitions: 16,
                metric: DistanceMetric::L2,
            },
        }
    );
}

#[test]
fn chart_scale_fits_a_log_axis_and_rejects_unplottable_latencies() {
    let points = [
        ChartPoint {
            id: "fast".into(),
            recall: 0.9,
            latency_ms: 0.5,
            pareto: true,
        },
        ChartPoint {
            id: "slow".into(),
            recall: 1.0,
            latency_ms: 50.0,
            pareto: true,
        },
        ChartPoint {
            id: "broken".into(),
            recall: 0.1,
            latency_ms: f64::NAN,
            pareto: false,
        },
    ];
    let scale = ChartScale::fit(&points);
    assert_eq!(scale.x(0.5), Some(0.0));
    assert_eq!(scale.x(50.0), Some(1.0));
    assert!((scale.x(5.0).unwrap() - 0.5).abs() < 1e-9);
    assert_eq!(scale.x(f64::NAN), None);
    assert_eq!(scale.x(0.0), None);
    assert!((scale.latency_at(0.5) - 5.0).abs() < 1e-9);
    assert_eq!(ChartScale::fit(&[]), ChartScale::EMPTY);
    let single = ChartScale::fit(&points[..1]);
    assert_eq!(single.x(0.5), Some(0.5));
    // Close latencies sit close together: the axis spans at least 2x.
    let close = ChartScale::fit(&[
        ChartPoint {
            id: "exact".into(),
            recall: 1.0,
            latency_ms: 6.5,
            pareto: true,
        },
        ChartPoint {
            id: "ann".into(),
            recall: 1.0,
            latency_ms: 7.8,
            pareto: false,
        },
    ]);
    assert!((close.latency_at(1.0) / close.latency_at(0.0) - 2.0).abs() < 1e-9);
    let gap = close.x(7.8).unwrap() - close.x(6.5).unwrap();
    assert!(gap > 0.2 && gap < 0.3, "{gap}");
    assert_eq!(RecallScale::FULL.y(1.4), 1.0);
    assert_eq!(RecallScale::FULL.y(f64::NAN), 0.0);
}

#[test]
fn the_verdict_compares_the_best_ann_configuration_with_exact_search() {
    // ann_current keeps full recall but is slower than exact.
    let verdict = ann_verdict(&report([1.0, 1.0, 0.8], [6.5, 7.8, 2.0])).unwrap();
    assert_eq!(verdict.configuration, "ann_current");
    assert!((verdict.p50_delta_ms - 1.3).abs() < 1e-9);
    assert_eq!(verdict.recall_loss, 0.0);
    assert_eq!(verdict.case(), VerdictCase::SlowerLossless);
    assert_eq!(verdict.delta_text(), "1.3");
    // Faster but lossy.
    let verdict = ann_verdict(&report([1.0, 0.9, 0.8], [6.5, 2.0, 1.0])).unwrap();
    assert_eq!(verdict.configuration, "ann_current");
    assert_eq!(verdict.case(), VerdictCase::FasterLossy);
    assert_eq!(verdict.loss_text(), "0.1000");
    // No ANN lane measured: no verdict.
    let mut only_exact = report([1.0, 1.0, 1.0], [1.0, 1.0, 1.0]);
    only_exact.configurations.truncate(1);
    assert_eq!(ann_verdict(&only_exact), None);
}

#[test]
fn the_recall_axis_zooms_to_the_data_with_a_minimum_span() {
    let point = |recall| ChartPoint {
        id: "p".into(),
        recall,
        latency_ms: 1.0,
        pareto: true,
    };
    // All at 1.0: 0.90..1.00, labelled as zoomed.
    let top = RecallScale::fit(&[point(1.0), point(1.0)]);
    assert!((top.low - 0.9).abs() < 1e-9 && (top.high - 1.0).abs() < 1e-9);
    assert!(!top.is_full());
    assert_eq!(top.y(1.0), 1.0);
    // A wide spread keeps the data's 0.05-rounded range.
    let wide = RecallScale::fit(&[point(0.42), point(0.97)]);
    assert!((wide.low - 0.4).abs() < 1e-9 && (wide.high - 1.0).abs() < 1e-9);
    // Near zero stays inside 0..1.
    let low = RecallScale::fit(&[point(0.01)]);
    assert!((low.low - 0.0).abs() < 1e-9 && (low.high - 0.1).abs() < 1e-9);
    assert_eq!(RecallScale::fit(&[]), RecallScale::FULL);
    assert!(RecallScale::FULL.is_full());
}

#[test]
fn equal_recalls_drop_the_recall_axis() {
    let point = |recall| ChartPoint {
        id: "p".into(),
        recall,
        latency_ms: 1.0,
        pareto: true,
    };
    // Both at 1.0 (the autopsy sample): latency alone is plotted.
    assert_eq!(RecallScale::uniform(&[point(1.0), point(1.0)]), Some(1.0));
    // Equal to three decimals counts as equal.
    assert_eq!(
        RecallScale::uniform(&[point(0.95), point(0.9502)]),
        Some(0.95)
    );
    // A real difference keeps the axis.
    assert_eq!(RecallScale::uniform(&[point(0.9), point(1.0)]), None);
    // A missing recall keeps the axis, so it isn't drawn on the line.
    assert_eq!(RecallScale::uniform(&[point(1.0), point(f64::NAN)]), None);
    assert_eq!(RecallScale::uniform(&[]), None);
}

#[test]
fn problem_queries_come_first_and_form_a_prefix() {
    let row =
        |id: &str, status: QueryBenchmarkStatus, recall: Option<f64>, missed: &[&str]| QueryRow {
            query_id: id.into(),
            status,
            detail: None,
            recall,
            recall_status: MetricStatus::Available,
            missed_ids: missed.iter().map(|id| id.to_string()).collect(),
            caveats: Vec::new(),
        };
    let mut rows = vec![
        row("a", QueryBenchmarkStatus::Succeeded, Some(1.0), &[]),
        row("b", QueryBenchmarkStatus::Succeeded, Some(0.5), &["7"]),
        row("c", QueryBenchmarkStatus::Succeeded, Some(1.0), &[]),
        row("d", QueryBenchmarkStatus::Failed, None, &[]),
    ];
    assert!(!query_needs_attention(&rows[0]));
    assert!(query_needs_attention(&rows[1]));
    assert!(query_needs_attention(&rows[3]));
    rows.sort_by_key(|row| !query_needs_attention(row));
    let order: Vec<&str> = rows.iter().map(|row| row.query_id.as_str()).collect();
    assert_eq!(order, ["b", "d", "a", "c"]);
    assert_eq!(problem_query_count(&rows), 2);
    assert_eq!(problem_query_count(&rows[2..]), 0);
}
