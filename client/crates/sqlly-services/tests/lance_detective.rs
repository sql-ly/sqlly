#![cfg(not(target_arch = "wasm32"))]

use std::collections::BTreeMap;
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use arrow_array::{
    FixedSizeListArray, Float32Array, RecordBatch, RecordBatchIterator, RecordBatchReader,
    StringArray,
};
use arrow_schema::{DataType, Field, Schema};
use lancedb::index::{Index, vector::IvfFlatIndexBuilder};
use sqlly_lance::{CancellationToken, LanceAdapter};
use sqlly_retrieval::detective::{
    CHECK_ANN_CANDIDATES, CHECK_ANN_EXACT_VS_ANN, CHECK_ANN_INDEX_COVERAGE,
    CHECK_DUPLICATE_CROWDING, CHECK_EXACT_RANK, CHECK_FILTER_STAGE_EFFECT, CHECK_FTS,
    CHECK_METADATA_FILTERS, CHECK_RERANKER, CHECK_RERANKER_DEMOTION, CHECK_STABLE_ID,
    CHECK_TARGET_EXISTS, CHECK_TARGET_TEXT, CHECK_TARGET_VECTOR, CounterfactualQueryKind,
    DetectiveCase, DetectiveLimits, DetectiveReport, DetectiveStage, DetectiveTarget,
};
use sqlly_retrieval::{
    CorpusEmbeddingRef, DatasetId, DatasetRef, DatasetSelector, DiagnosticEvidence,
    EmbeddingSpaceId, EvidenceSource, EvidenceStatus, EvidenceUnavailable, ExecutionMode,
    FilterSpec, FilterStage, Modality, ModelId, ModelRef, QueryId, RecordId, RerankerConfig,
    ResolvedDataset, RunId, RunProvenance, SearchHit, SearchIntent, SearchOutcome, SearchRun,
    VectorMetric, VectorNormalization,
};
use sqlly_services::retrieval_lab::detective::{diagnose_lance, target_filter_acceptance};
use tempfile::TempDir;

#[derive(Clone, Copy)]
enum Backend {
    Raw,
    Embedded,
}

struct Fixture {
    _temp: TempDir,
    root: PathBuf,
    adapter: LanceAdapter,
    version: u64,
}

#[derive(Clone, Copy)]
struct Row {
    id: &'static str,
    text: Option<&'static str>,
    category: &'static str,
    vector: [f32; 2],
}

impl Row {
    fn new(id: &'static str, vector: [f32; 2]) -> Self {
        Self {
            id,
            text: Some("populated"),
            category: "allowed",
            vector,
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missing_record_is_checked_at_the_frozen_version() {
    let fixture = create_fixture(
        Backend::Raw,
        &[
            vec![Row::new("near", [0.0, 0.0])],
            vec![Row::new("target", [1.0, 0.0])],
        ],
        false,
    )
    .await;
    assert_eq!(fixture.version, 2);
    let case = case(
        1,
        "target",
        1,
        &["near"],
        DetectiveTarget::new("target".into(), "stable\"id"),
    );
    let report = diagnose(&fixture, case).await;

    let existence = check(&report, CHECK_TARGET_EXISTS, EvidenceStatus::Suspected);
    assert_eq!(existence.actual.as_ref().unwrap()["exists"], false);
    assert_eq!(existence.actual.as_ref().unwrap()["dataset_version"], 1);
    assert_eq!(existence.source, Some(EvidenceSource::Counterfactual));
    check(&report, CHECK_TARGET_VECTOR, EvidenceStatus::NotAvailable);
    check(&report, CHECK_EXACT_RANK, EvidenceStatus::NotAvailable);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quoted_identifiers_literals_and_rejecting_filters_use_real_scoped_sql() {
    let mut target = Row::new("target'row", [0.0, 0.0]);
    target.text = None;
    target.category = "blocked";
    let fixture = create_fixture(
        Backend::Raw,
        &[vec![target, Row::new("other", [1.0, 0.0])]],
        false,
    )
    .await;
    let run = raw_run_with("native-original", 1, 1, &["other"], |config| {
        config.filters.push(FilterSpec {
            expression: "category = 'allowed'".into(),
            stage: FilterStage::PreFilter,
        });
    });
    let case = DetectiveCase::new(
        run,
        DetectiveTarget::new("target'row".into(), "stable\"id").with_text_column("body"),
    )
    .unwrap();
    let report = diagnose(&fixture, case).await;

    check(&report, CHECK_TARGET_EXISTS, EvidenceStatus::Verified);
    check(&report, CHECK_STABLE_ID, EvidenceStatus::Verified);
    check(&report, CHECK_TARGET_TEXT, EvidenceStatus::Suspected);
    let filters = check(&report, CHECK_METADATA_FILTERS, EvidenceStatus::Suspected);
    assert_eq!(
        filters.actual.as_ref().unwrap()["filters"][0]["accepted"],
        false
    );
    let stage = check(
        &report,
        CHECK_FILTER_STAGE_EFFECT,
        EvidenceStatus::Suspected,
    );
    assert_eq!(stage.actual.as_ref().unwrap()["outcomes_changed"], true);
    assert_eq!(
        stage.actual.as_ref().unwrap()["runs"][0]["ordered_ids"],
        serde_json::json!(["other"])
    );
    assert_eq!(
        stage.actual.as_ref().unwrap()["runs"][1]["ordered_ids"],
        serde_json::json!([])
    );
    let lookup = report
        .counterfactual_queries()
        .iter()
        .find(|query| query.kind == CounterfactualQueryKind::TargetLookup)
        .unwrap();
    let sql = lookup.sql.as_deref().unwrap();
    assert!(sql.contains("\"stable\"\"id\""), "{sql}");
    assert!(sql.contains("'target''row'"), "{sql}");
    assert!(sql.contains("SELECT"), "{sql}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn malformed_filter_is_failed_evidence_not_verified_rejection() {
    let fixture =
        create_fixture(Backend::Raw, &[vec![Row::new("target", [0.0, 0.0])]], false).await;
    let run = raw_run_with("native-original", 1, 1, &[], |config| {
        config.filters.push(FilterSpec {
            expression: "category = (".into(),
            stage: FilterStage::PreFilter,
        });
    });
    let case =
        DetectiveCase::new(run, DetectiveTarget::new("target".into(), "stable\"id")).unwrap();
    let report = diagnose(&fixture, case).await;

    let filter = check(
        &report,
        CHECK_METADATA_FILTERS,
        EvidenceStatus::NotAvailable,
    );
    assert!(matches!(
        filter.unavailable,
        Some(EvidenceUnavailable::CheckFailed { .. })
    ));
    assert_ne!(filter.status, EvidenceStatus::Verified);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exact_rank_cutoff_and_replay_work_on_raw_and_embedded_lance() {
    for backend in [Backend::Raw, Backend::Embedded] {
        let fixture = create_fixture(
            backend,
            &[vec![
                Row::new("near", [0.0, 0.0]),
                Row::new("target", [2.0, 0.0]),
                Row::new("far", [3.0, 0.0]),
            ]],
            false,
        )
        .await;
        let original = raw_run(1, 1, &["near"]);
        let known_good = raw_run_with("native-known-good", 1, 1, &["target"], |_| {});
        let case = DetectiveCase::new(
            original,
            DetectiveTarget::new("target".into(), "stable\"id"),
        )
        .unwrap()
        .with_known_good(known_good)
        .unwrap();
        let report = diagnose(&fixture, case).await;

        check(&report, CHECK_TARGET_VECTOR, EvidenceStatus::Verified);
        let exact = check(&report, CHECK_EXACT_RANK, EvidenceStatus::Suspected);
        assert_eq!(exact.actual.as_ref().unwrap()["rank"], 2);
        assert_eq!(exact.actual.as_ref().unwrap()["original_top_k"], 1);
        assert_eq!(exact.source, Some(EvidenceSource::Counterfactual));
        assert!(
            exact
                .caveat
                .as_deref()
                .unwrap()
                .contains("not an embedding explanation")
        );
        assert!(report.known_good_comparison().is_some());

        let json = report.to_json_pretty().unwrap();
        let restored = DetectiveReport::from_json(&json).unwrap();
        assert_eq!(restored, report);
        assert_eq!(
            restored.case().original_run().outcome().observed_hits()[0].record_id,
            RecordId::from("near")
        );
        let case_json = restored.case().to_json_pretty().unwrap();
        let restored_case = DetectiveCase::from_json(&case_json).unwrap();
        assert_eq!(&restored_case, restored.case());
        let future = json.replacen("\"schema_version\": 1", "\"schema_version\": 99", 1);
        assert!(DetectiveReport::from_json(&future).is_err());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn non_finite_target_vector_is_suspected_without_invalid_json_numbers() {
    let fixture = create_fixture(
        Backend::Raw,
        &[vec![
            Row::new("target", [0.0, f32::NAN]),
            Row::new("near", [1.0, 0.0]),
        ]],
        false,
    )
    .await;
    let case = case(
        1,
        "target",
        1,
        &["near"],
        DetectiveTarget::new("target".into(), "stable\"id"),
    );
    let report = diagnose(&fixture, case).await;

    let vector = check(&report, CHECK_TARGET_VECTOR, EvidenceStatus::Suspected);
    assert_eq!(vector.actual.as_ref().unwrap()["valid"], false);
    assert_eq!(
        vector.actual.as_ref().unwrap()["matches"][0]["non_finite_component_indices"],
        serde_json::json!([1])
    );
    let json = report.to_json_pretty().unwrap();
    assert!(!json.contains("NaN"));
    assert!(!json.contains("Infinity"));
    DetectiveReport::from_json(&json).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn duplicate_stable_ids_expose_counterfactual_crowding() {
    let fixture = create_fixture(
        Backend::Raw,
        &[vec![
            Row::new("duplicate", [0.0, 0.0]),
            Row::new("duplicate", [0.0, 0.0]),
            Row::new("target", [1.0, 0.0]),
            Row::new("target", [1.0, 0.0]),
        ]],
        false,
    )
    .await;
    let case = case(
        1,
        "target",
        2,
        &["duplicate"],
        DetectiveTarget::new("target".into(), "stable\"id"),
    );
    let report = diagnose(&fixture, case).await;

    check(&report, CHECK_STABLE_ID, EvidenceStatus::Suspected);
    let duplicates = check(&report, CHECK_DUPLICATE_CROWDING, EvidenceStatus::Suspected);
    let actual = duplicates.actual.as_ref().unwrap();
    assert_eq!(actual["target_exact_rank"], 3);
    assert_eq!(actual["target_deduplicated_rank"], 2);
    assert_eq!(actual["target_enters_cutoff_after_deduplication"], true);
    assert_eq!(
        actual["deduplication_rule"],
        "first_occurrence_per_stable_id_or_exact_text_and_vector"
    );
    assert_eq!(duplicates.source, Some(EvidenceSource::Counterfactual));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn duplicate_vectors_with_distinct_stable_ids_expose_counterfactual_crowding() {
    let fixture = create_fixture(
        Backend::Raw,
        &[vec![
            Row::new("duplicate-a", [0.0, 0.0]),
            Row::new("duplicate-b", [0.0, 0.0]),
            Row::new("target", [1.0, 0.0]),
        ]],
        false,
    )
    .await;
    let case = case(
        1,
        "target",
        2,
        &["duplicate-a", "duplicate-b"],
        DetectiveTarget::new("target".into(), "stable\"id").with_text_column("body"),
    );
    let report = diagnose(&fixture, case).await;

    check(&report, CHECK_STABLE_ID, EvidenceStatus::Verified);
    let duplicates = check(&report, CHECK_DUPLICATE_CROWDING, EvidenceStatus::Suspected);
    let actual = duplicates.actual.as_ref().unwrap();
    assert_eq!(actual["duplicate_group_count"], 0);
    assert_eq!(actual["duplicate_content_group_count"], 1);
    assert_eq!(actual["duplicate_vector_group_count"], 1);
    assert_eq!(actual["target_exact_rank"], 3);
    assert_eq!(actual["target_deduplicated_rank"], 2);
    assert_eq!(actual["target_enters_cutoff_after_deduplication"], true);
    assert_eq!(
        actual["duplicate_vector_groups"][0]["record_ids"],
        serde_json::json!(["duplicate-a", "duplicate-b"])
    );
    let serialized = serde_json::to_string(actual).unwrap();
    assert!(!serialized.contains("0.0, 0.0"));
    assert!(!serialized.contains("populated"));
}

/// A record that came back cannot have been crowded out, so duplicate
/// groups in the ranking are reported but not suspected.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn duplicates_do_not_suspect_crowding_when_the_record_came_back() {
    let fixture = create_fixture(
        Backend::Raw,
        &[vec![
            Row::new("duplicate-a", [0.0, 0.0]),
            Row::new("duplicate-b", [0.0, 0.0]),
            Row::new("target", [1.0, 0.0]),
        ]],
        false,
    )
    .await;
    let case = case(
        1,
        "target",
        3,
        &["duplicate-a", "duplicate-b", "target"],
        DetectiveTarget::new("target".into(), "stable\"id").with_text_column("body"),
    );
    let report = diagnose(&fixture, case).await;

    let duplicates = check(&report, CHECK_DUPLICATE_CROWDING, EvidenceStatus::Verified);
    let actual = duplicates.actual.as_ref().unwrap();
    assert_eq!(actual["duplicate_vector_group_count"], 1);
    assert_eq!(actual["target_present_in_original"], true);
    assert!(
        report
            .tree()
            .blockers()
            .iter()
            .all(|check| check.check_id.as_str() != CHECK_DUPLICATE_CROWDING)
    );
}

/// Duplicates ranked below a missing record cannot have pushed it down.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn duplicates_below_a_missing_record_do_not_suspect_crowding() {
    let fixture = create_fixture(
        Backend::Raw,
        &[vec![
            Row::new("closest", [0.0, 0.0]),
            Row::new("target", [1.0, 0.0]),
            Row::new("duplicate-a", [2.0, 0.0]),
            Row::new("duplicate-b", [2.0, 0.0]),
        ]],
        false,
    )
    .await;
    let case = case(
        1,
        "target",
        1,
        &["closest"],
        DetectiveTarget::new("target".into(), "stable\"id").with_text_column("body"),
    );
    let report = diagnose(&fixture, case).await;

    let duplicates = check(&report, CHECK_DUPLICATE_CROWDING, EvidenceStatus::Verified);
    let actual = duplicates.actual.as_ref().unwrap();
    assert_eq!(actual["duplicate_vector_group_count"], 1);
    assert_eq!(actual["duplicate_rows_ahead_of_target"], 0);
    assert_eq!(actual["target_exact_rank"], 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ann_reranker_and_fts_do_not_invent_unavailable_evidence() {
    let fixture = create_fixture(
        Backend::Raw,
        &[vec![
            Row::new("near", [0.0, 0.0]),
            Row::new("target", [1.0, 0.0]),
        ]],
        true,
    )
    .await;
    let run = raw_run_with("native-original", fixture.version, 1, &["near"], |config| {
        config.execution = ExecutionMode::Approximate;
        config.reranker = Some(RerankerConfig {
            provider: "fixture-provider".into(),
            model_id: "fixture-reranker".into(),
            revision: "v1".into(),
            parameters: BTreeMap::new(),
        });
        config.fts_fields = vec!["body".into()];
    });
    let case =
        DetectiveCase::new(run, DetectiveTarget::new("target".into(), "stable\"id")).unwrap();
    let report = diagnose(&fixture, case).await;

    let candidates = check(&report, CHECK_ANN_CANDIDATES, EvidenceStatus::NotAvailable);
    assert!(matches!(
        candidates.unavailable,
        Some(EvidenceUnavailable::MissingCapability { .. })
    ));
    // Every row is indexed, so an index built from the version before its own
    // commit is not reported as a gap.
    let coverage = check(&report, CHECK_ANN_INDEX_COVERAGE, EvidenceStatus::Verified);
    let actual = coverage.actual.as_ref().unwrap();
    assert_eq!(actual["indexed_rows"], 2);
    assert_eq!(actual["unindexed_rows"], 0);
    check(&report, CHECK_RERANKER, EvidenceStatus::NotAvailable);
    check(&report, CHECK_FTS, EvidenceStatus::NotAvailable);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rows_added_after_the_index_are_reported_as_a_coverage_gap() {
    let mut fixture = create_fixture(
        Backend::Raw,
        &[vec![
            Row::new("near", [0.0, 0.0]),
            Row::new("target", [1.0, 0.0]),
        ]],
        true,
    )
    .await;
    let connection = lancedb::connect(fixture.root.to_str().unwrap())
        .execute()
        .await
        .unwrap();
    let table = connection.open_table("items").execute().await.unwrap();
    table
        .add(reader(batch(&[Row::new("late", [2.0, 0.0])])))
        .execute()
        .await
        .unwrap();
    fixture.adapter = LanceAdapter::open_raw(fixture.root.join("items.lance"))
        .await
        .unwrap();
    fixture.version = table.version().await.unwrap();
    let run = raw_run_with("native-original", fixture.version, 1, &["near"], |config| {
        config.execution = ExecutionMode::Approximate;
    });
    let case =
        DetectiveCase::new(run, DetectiveTarget::new("target".into(), "stable\"id")).unwrap();
    let report = diagnose(&fixture, case).await;

    let coverage = check(&report, CHECK_ANN_INDEX_COVERAGE, EvidenceStatus::Suspected);
    let actual = coverage.actual.as_ref().unwrap();
    assert_eq!(actual["indexed_rows"], 2);
    assert_eq!(actual["unindexed_rows"], 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn truncated_unfiltered_lookup_cannot_verify_filter_acceptance() {
    let fixture = create_fixture(
        Backend::Raw,
        &[vec![
            Row::new("target", [0.0, 0.0]),
            Row::new("target", [1.0, 0.0]),
        ]],
        false,
    )
    .await;
    let run = raw_run_with("native-original", 1, 1, &[], |config| {
        config.filters.push(FilterSpec {
            expression: "category = 'allowed'".into(),
            stage: FilterStage::PreFilter,
        });
    });
    let case = DetectiveCase::new(run, DetectiveTarget::new("target".into(), "stable\"id"))
        .unwrap()
        .with_limits(DetectiveLimits {
            max_target_matches: 1,
            ..DetectiveLimits::default()
        })
        .unwrap();
    let report = diagnose(&fixture, case).await;

    let filter = check(&report, CHECK_METADATA_FILTERS, EvidenceStatus::Suspected);
    assert_eq!(
        filter.actual.as_ref().unwrap()["filters"][0]["accepted"],
        false
    );
    assert_eq!(
        filter.actual.as_ref().unwrap()["filters"][0]["count_complete"],
        false
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bounded_exact_search_does_not_claim_verified_absence() {
    let fixture = create_fixture(
        Backend::Raw,
        &[vec![
            Row::new("near", [0.0, 0.0]),
            Row::new("next", [1.0, 0.0]),
            Row::new("target", [2.0, 0.0]),
        ]],
        false,
    )
    .await;
    let case = DetectiveCase::new(
        raw_run(1, 1, &["near"]),
        DetectiveTarget::new("target".into(), "stable\"id"),
    )
    .unwrap()
    .with_limits(DetectiveLimits {
        max_exact_rows: 2,
        ..DetectiveLimits::default()
    })
    .unwrap();
    let report = diagnose(&fixture, case).await;

    let exact = check(&report, CHECK_EXACT_RANK, EvidenceStatus::NotAvailable);
    assert_eq!(
        exact.actual.as_ref().unwrap()["rank"],
        serde_json::Value::Null
    );
    assert_eq!(
        exact.actual.as_ref().unwrap()["rank_is_lower_bound_when_null"],
        true
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reranker_demotion_is_named_by_rerunning_without_the_reranker() {
    let fixture = create_fixture(
        Backend::Raw,
        &[vec![
            Row::new("near", [0.0, 0.0]),
            Row::new("target", [1.0, 0.0]),
            Row::new("far", [5.0, 0.0]),
        ]],
        false,
    )
    .await;
    // The recorded reranked results replaced the target with `far`.
    let run = raw_run_with(
        "native-original",
        fixture.version,
        2,
        &["near", "far"],
        |config| {
            config.reranker = Some(RerankerConfig {
                provider: "fixture-provider".into(),
                model_id: "fixture-reranker".into(),
                revision: "v1".into(),
                parameters: BTreeMap::new(),
            });
        },
    );
    let case =
        DetectiveCase::new(run, DetectiveTarget::new("target".into(), "stable\"id")).unwrap();
    let report = diagnose(&fixture, case).await;

    let demotion = check(&report, CHECK_RERANKER_DEMOTION, EvidenceStatus::Suspected);
    assert_eq!(demotion.source, Some(EvidenceSource::Counterfactual));
    assert_eq!(
        demotion.actual.as_ref().unwrap()["rank_without_reranker"],
        2
    );
    assert_eq!(
        demotion.actual.as_ref().unwrap()["rank_in_original_reranked_results"],
        serde_json::Value::Null
    );
    assert!(
        demotion
            .caveat
            .as_deref()
            .unwrap()
            .contains("reranker demotion")
    );
    assert!(
        report
            .counterfactual_queries()
            .iter()
            .any(
                |query| query.kind == CounterfactualQueryKind::RerankerRemoved
                    && query.search.as_ref().unwrap().reranker.is_none()
            )
    );
    // The reranker's own trace remains unavailable, not invented.
    check(&report, CHECK_RERANKER, EvidenceStatus::NotAvailable);
    let tree = report.tree();
    let reranker = tree.stage(DetectiveStage::Reranker).unwrap();
    assert_eq!(reranker.status, EvidenceStatus::Suspected);
    assert!(
        tree.blockers()
            .iter()
            .any(|check| check.check_id.as_str() == CHECK_RERANKER_DEMOTION)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ann_miss_is_named_by_the_exact_versus_ann_counterfactual() {
    // Two well-separated clusters; the target sits between them but belongs
    // to the far partition, so a one-probe ANN search from the near side
    // misses the target that exact search ranks first.
    let near_cluster = [
        ("a0", [-3.0, 0.0]),
        ("a1", [-3.2, 0.0]),
        ("a2", [-2.8, 0.0]),
        ("a3", [-3.0, 0.2]),
        ("a4", [-3.0, -0.2]),
        ("a5", [-3.1, 0.1]),
        ("a6", [-2.9, -0.1]),
        ("a7", [-3.1, -0.1]),
    ];
    let far_cluster = [
        ("b0", [3.0, 0.0]),
        ("b1", [3.2, 0.0]),
        ("b2", [2.8, 0.0]),
        ("b3", [3.0, 0.2]),
        ("b4", [3.0, -0.2]),
        ("b5", [3.1, 0.1]),
        ("b6", [2.9, -0.1]),
        ("target", [1.2, 0.0]),
    ];
    let rows: Vec<Row> = near_cluster
        .iter()
        .chain(far_cluster.iter())
        .map(|&(id, vector)| Row::new(id, vector))
        .collect();
    let fixture = create_fixture_with_partitions(Backend::Raw, &[rows], Some(2)).await;
    let run = raw_run_with(
        "native-original",
        fixture.version,
        2,
        &["a2", "a6"],
        |config| {
            config.input = sqlly_retrieval::SearchInput::Vector(vec![-0.5, 0.0]);
            config.execution = ExecutionMode::Approximate;
            config.index_params = BTreeMap::from([("nprobes".into(), serde_json::json!(1))]);
        },
    );
    let case =
        DetectiveCase::new(run, DetectiveTarget::new("target".into(), "stable\"id")).unwrap();
    let report = diagnose(&fixture, case).await;

    let ann = check(&report, CHECK_ANN_EXACT_VS_ANN, EvidenceStatus::Suspected);
    let actual = ann.actual.as_ref().unwrap();
    assert_eq!(actual["exact_rank"], 1, "{actual:#}");
    assert_eq!(actual["ann_rank"], serde_json::Value::Null, "{actual:#}");
    assert_eq!(actual["ann_execution"], "ann");
    assert_eq!(ann.source, Some(EvidenceSource::Counterfactual));
    assert!(ann.caveat.as_deref().unwrap().starts_with("ANN miss"));
    // Internal candidates stay unavailable; the cause comes from the explicit
    // counterfactual comparison.
    check(&report, CHECK_ANN_CANDIDATES, EvidenceStatus::NotAvailable);
    assert_eq!(
        report
            .counterfactual_queries()
            .iter()
            .filter(|query| query.kind == CounterfactualQueryKind::AnnRankComparison)
            .count(),
        2
    );
    let tree = report.tree();
    assert_eq!(
        tree.stage(DetectiveStage::Ann).unwrap().status,
        EvidenceStatus::Suspected
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn edited_filter_value_is_checked_against_the_target_at_the_pinned_version() {
    let mut target = Row::new("target", [0.0, 0.0]);
    target.category = "blocked";
    let fixture = create_fixture(
        Backend::Raw,
        &[vec![target, Row::new("other", [1.0, 0.0])]],
        false,
    )
    .await;
    let run = raw_run_with("native-original", 1, 1, &["other"], |config| {
        config.filters.push(FilterSpec {
            expression: "category = 'allowed'".into(),
            stage: FilterStage::PreFilter,
        });
    });
    let case =
        DetectiveCase::new(run, DetectiveTarget::new("target".into(), "stable\"id")).unwrap();
    let before = snapshot(&fixture.root);
    let acceptance = target_filter_acceptance(
        &fixture.adapter,
        &case,
        &[
            "category = 'allowed'".into(),
            "category IN ('allowed', 'blocked')".into(),
        ],
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(snapshot(&fixture.root), before);
    assert_eq!(acceptance.dataset_version, 1);
    assert!(acceptance.target_exists());
    assert_eq!(acceptance.target_rows, 1);
    assert!(!acceptance.filters[0].accepted);
    assert_eq!(acceptance.filters[0].accepted_rows, 0);
    assert!(acceptance.filters[1].accepted);
    assert!(acceptance.filters[1].complete);
    assert!(
        acceptance.filters[1]
            .sql
            .contains("category IN ('allowed', 'blocked')")
    );

    let missing = DetectiveCase::new(
        raw_run(1, 1, &["other"]),
        DetectiveTarget::new("absent".into(), "stable\"id"),
    )
    .unwrap();
    let acceptance = target_filter_acceptance(
        &fixture.adapter,
        &missing,
        &["category = 'allowed'".into()],
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert!(!acceptance.target_exists());
    assert!(!acceptance.filters[0].accepted);

    let error = target_filter_acceptance(
        &fixture.adapter,
        &case,
        &["no_such_column = 1".into()],
        CancellationToken::new(),
    )
    .await
    .unwrap_err();
    assert!(!error.is_empty());
}

fn case(
    version: u64,
    _target: &str,
    top_k: usize,
    hits: &[&str],
    target: DetectiveTarget,
) -> DetectiveCase {
    DetectiveCase::new(raw_run(version, top_k, hits), target).unwrap()
}

fn raw_run(version: u64, top_k: usize, hits: &[&str]) -> SearchRun {
    raw_run_with("native-original", version, top_k, hits, |_| {})
}

fn raw_run_with(
    run_id: &str,
    version: u64,
    top_k: usize,
    hits: &[&str],
    configure: impl FnOnce(&mut SearchIntent),
) -> SearchRun {
    let dataset = DatasetRef::new(
        DatasetId::from("native-dataset"),
        "native-connection".into(),
        "items",
        DatasetSelector::Version(version),
    );
    let model = ModelRef::new(
        ModelId::from("native-model"),
        "fixture",
        "fixed-two-dimensional-vector",
        "v1",
        Modality::Text,
        2,
        VectorNormalization::None,
        EmbeddingSpaceId::from("native-space"),
    );
    let mut config = SearchIntent::raw_vector(
        dataset,
        model.clone(),
        "embedding",
        VectorMetric::Euclidean,
        vec![0.0, 0.0],
        top_k,
    );
    configure(&mut config);
    let resolved = ResolvedDataset::new(DatasetId::from("native-dataset"), version).with_corpus(
        "embedding",
        CorpusEmbeddingRef::new(model, "native-disposable-corpus"),
    );
    SearchRun::new(
        RunId::from(run_id),
        QueryId::from("native-query"),
        config,
        resolved,
        RunProvenance::FixtureDeclared {
            fixture_id: "real-lance-disposable-original-outcome".into(),
        },
        None,
        SearchOutcome::succeeded(
            hits.iter()
                .map(|id| SearchHit::unranked_score(RecordId::from(*id)))
                .collect(),
        ),
        Vec::new(),
    )
    .unwrap()
}

async fn create_fixture(backend: Backend, versions: &[Vec<Row>], vector_index: bool) -> Fixture {
    create_fixture_with_partitions(backend, versions, vector_index.then_some(1)).await
}

async fn create_fixture_with_partitions(
    backend: Backend,
    versions: &[Vec<Row>],
    partitions: Option<u32>,
) -> Fixture {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().to_path_buf();
    let connection = lancedb::connect(root.to_str().unwrap())
        .execute()
        .await
        .unwrap();
    let table = connection
        .create_table("items", reader(batch(&versions[0])))
        .execute()
        .await
        .unwrap();
    for rows in &versions[1..] {
        table.add(reader(batch(rows))).execute().await.unwrap();
    }
    if let Some(partitions) = partitions {
        table
            .create_index(
                &["embedding"],
                Index::IvfFlat(IvfFlatIndexBuilder::default().num_partitions(partitions)),
            )
            .name("embedding_ivf".to_owned())
            .execute()
            .await
            .unwrap();
    }
    drop(table);
    drop(connection);
    let adapter = match backend {
        Backend::Raw => LanceAdapter::open_raw(root.join("items.lance"))
            .await
            .unwrap(),
        Backend::Embedded => LanceAdapter::open_embedded(&root).await.unwrap(),
    };
    let version = adapter
        .schema("items", None, &CancellationToken::new())
        .await
        .unwrap()
        .resolved_version;
    Fixture {
        _temp: temp,
        root,
        adapter,
        version,
    }
}

fn batch(rows: &[Row]) -> RecordBatch {
    let ids = Arc::new(StringArray::from(
        rows.iter().map(|row| Some(row.id)).collect::<Vec<_>>(),
    ));
    let text = Arc::new(StringArray::from(
        rows.iter().map(|row| row.text).collect::<Vec<_>>(),
    ));
    let categories = Arc::new(StringArray::from(
        rows.iter()
            .map(|row| Some(row.category))
            .collect::<Vec<_>>(),
    ));
    let values = Arc::new(Float32Array::from_iter_values(
        rows.iter().flat_map(|row| row.vector),
    ));
    let element = Arc::new(Field::new("item", DataType::Float32, true));
    let vectors = Arc::new(FixedSizeListArray::try_new(element.clone(), 2, values, None).unwrap());
    let schema = Arc::new(Schema::new(vec![
        Field::new("stable\"id", DataType::Utf8, false),
        Field::new("body", DataType::Utf8, true),
        Field::new("category", DataType::Utf8, false),
        Field::new("embedding", DataType::FixedSizeList(element, 2), false),
    ]));
    RecordBatch::try_new(schema, vec![ids, text, categories, vectors]).unwrap()
}

fn reader(batch: RecordBatch) -> Box<dyn RecordBatchReader + Send> {
    let schema = batch.schema();
    Box::new(RecordBatchIterator::new(
        vec![Ok(batch)].into_iter(),
        schema,
    ))
}

async fn diagnose(fixture: &Fixture, case: DetectiveCase) -> DetectiveReport {
    let before = snapshot(&fixture.root);
    let report = tokio::time::timeout(
        Duration::from_secs(60),
        diagnose_lance(&fixture.adapter, case, CancellationToken::new()),
    )
    .await
    .expect("detective diagnosis timed out")
    .unwrap();
    assert_eq!(
        snapshot(&fixture.root),
        before,
        "diagnosis modified the fixture"
    );
    report.validate().unwrap();
    let json = report.to_json_pretty().unwrap();
    let root = fixture.root.to_string_lossy();
    assert!(!json.contains(root.as_ref()), "report leaked a local path");
    assert!(
        !json.contains(root.replace('\\', "\\\\").as_str()),
        "report leaked an escaped local path"
    );
    report
}

fn check<'a>(
    report: &'a DetectiveReport,
    check_id: &str,
    status: EvidenceStatus,
) -> &'a DiagnosticEvidence {
    let evidence = report.evidence_for(check_id).unwrap_or_else(|| {
        panic!("missing {check_id}: {:#?}", report.evidence());
    });
    assert_eq!(
        evidence.status, status,
        "unexpected {check_id}: {evidence:?}"
    );
    evidence
}

fn snapshot(root: &Path) -> BTreeMap<PathBuf, u64> {
    fn collect(root: &Path, directory: &Path, files: &mut BTreeMap<PathBuf, u64>) {
        let mut entries = fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect::<Vec<_>>();
        entries.sort();
        for path in entries {
            let metadata = fs::symlink_metadata(&path).unwrap();
            let relative = path.strip_prefix(root).unwrap().to_path_buf();
            if metadata.is_dir() {
                files.insert(relative, 0);
                collect(root, &path, files);
            } else {
                let contents = fs::read(&path).unwrap();
                let mut hasher = std::collections::hash_map::DefaultHasher::new();
                contents.hash(&mut hasher);
                files.insert(relative, hasher.finish());
            }
        }
    }

    let mut files = BTreeMap::new();
    collect(root, root, &mut files);
    files
}
