#![cfg(not(target_arch = "wasm32"))]

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::future::Future;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use arrow_array::{
    FixedSizeListArray, Float32Array, Int32Array, RecordBatch, RecordBatchIterator,
    RecordBatchReader,
};
use arrow_schema::{DataType, Field, Schema};
use lancedb::index::{Index, vector::IvfFlatIndexBuilder};
use sqlly_lance::{CancellationToken, LanceAdapter, SearchExecution};
use sqlly_retrieval::MetricStatus;
use sqlly_services::index_lab::*;
use tempfile::TempDir;

#[derive(Clone, Debug)]
struct Row {
    id: i32,
    group_id: i32,
    vector: [f32; 2],
}

struct Fixture {
    _temp: TempDir,
    root: PathBuf,
    dataset: PathBuf,
    rows: Vec<Row>,
}

impl Fixture {
    async fn new(with_vector_index: bool) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        let rows = (1..=12)
            .map(|id| Row {
                id,
                group_id: id % 2,
                vector: [id as f32, (id % 3) as f32],
            })
            .collect::<Vec<_>>();
        let connection = lancedb::connect(root.to_str().unwrap())
            .execute()
            .await
            .unwrap();
        connection
            .create_table("items", reader(batch(&rows)))
            .execute()
            .await
            .unwrap();
        if with_vector_index {
            let table = connection.open_table("items").execute().await.unwrap();
            table
                .create_index(
                    &["embedding"],
                    Index::IvfFlat(IvfFlatIndexBuilder::default().num_partitions(1)),
                )
                .name("embedding_ivf".to_owned())
                .execute()
                .await
                .unwrap();
        }
        drop(connection);
        let dataset = root.join("items.lance");
        Self {
            _temp: temp,
            root,
            dataset,
            rows,
        }
    }

    async fn adapter(&self) -> LanceAdapter {
        LanceAdapter::open_raw(&self.dataset).await.unwrap()
    }
}

fn batch(rows: &[Row]) -> RecordBatch {
    let ids = Arc::new(Int32Array::from_iter_values(rows.iter().map(|row| row.id)));
    let groups = Arc::new(Int32Array::from_iter_values(
        rows.iter().map(|row| row.group_id),
    ));
    let vector_values = Arc::new(Float32Array::from_iter_values(
        rows.iter().flat_map(|row| row.vector),
    ));
    let vector_element = Arc::new(Field::new("item", DataType::Float32, true));
    let vectors = Arc::new(
        FixedSizeListArray::try_new(vector_element.clone(), 2, vector_values, None).unwrap(),
    );
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int32, false),
        Field::new("group_id", DataType::Int32, false),
        Field::new(
            "embedding",
            DataType::FixedSizeList(vector_element, 2),
            false,
        ),
    ]));
    RecordBatch::try_new(schema, vec![ids, groups, vectors]).unwrap()
}

fn reader(batch: RecordBatch) -> Box<dyn RecordBatchReader + Send> {
    let schema = batch.schema();
    Box::new(RecordBatchIterator::new(
        vec![Ok(batch)].into_iter(),
        schema,
    ))
}

fn query_set(vectors: &[[f32; 2]]) -> SeededQuerySet {
    let candidates = vectors
        .iter()
        .enumerate()
        .map(|(index, vector)| BenchmarkQuery::new(format!("q{index}"), vector.to_vec()))
        .collect();
    SeededQuerySet::from_candidates(candidates, 0x5eed, vectors.len()).unwrap()
}

fn request(vectors: &[[f32; 2]]) -> IndexLabRequest {
    let query_set = query_set(vectors);
    let mut request = IndexLabRequest::new("items", "embedding", "id", query_set);
    request.k = 3;
    request.repetitions = 2;
    request.exact_scan_budget.max_scans = vectors.len() * request.repetitions;
    request
}

fn brute_force_ids(rows: &[Row], query: &[f32; 2], k: usize) -> Vec<String> {
    let mut distances = rows
        .iter()
        .filter(|row| row.group_id == 1)
        .map(|row| {
            let x = row.vector[0] - query[0];
            let y = row.vector[1] - query[1];
            (row.id, x * x + y * y)
        })
        .collect::<Vec<_>>();
    distances.sort_by(|left, right| {
        left.1
            .total_cmp(&right.1)
            .then_with(|| left.0.cmp(&right.0))
    });
    distances
        .into_iter()
        .take(k)
        .map(|(id, _)| id.to_string())
        .collect()
}

fn attempt_ids(
    configuration: &ConfigurationReport,
    query_index: usize,
    attempt: usize,
) -> Vec<String> {
    configuration.queries[query_index].attempts[attempt]
        .hits
        .iter()
        .map(|hit| hit.id.clone())
        .collect()
}

fn recall_vector(configuration: &ConfigurationReport) -> Vec<Option<f64>> {
    configuration
        .queries
        .iter()
        .map(|query| query.recall_at_k.value)
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exact_baseline_matches_brute_force_and_json_roundtrips_without_writes() {
    let fixture = Fixture::new(false).await;
    let before = snapshot(&fixture.root);
    let adapter = fixture.adapter().await;
    let vectors = [[4.2, 0.4], [8.1, 1.7], [1.2, 0.8]];
    let mut request = request(&vectors);
    request.filter = Some("group_id = 1".into());
    let report = audit(&fixture.root, &before, async {
        run_index_lab(&adapter, &request, &IndexLabRunControl::default())
            .await
            .unwrap()
    })
    .await;

    assert_eq!(report.schema_version, INDEX_LAB_SCHEMA_VERSION);
    assert_eq!(report.target.resolved_version.source, StatSource::Engine);
    assert!(report.target.resolved_version.value.is_some());
    assert_eq!(report.exact_budget.scans_used, 6);
    let exact = report.configuration("exact").unwrap();
    let ann = report.configuration("ann_current").unwrap();
    assert_eq!(exact.outcome, ConfigurationOutcome::Completed);
    assert_eq!(ann.outcome, ConfigurationOutcome::Completed);
    for (query_index, query) in exact.queries.iter().enumerate() {
        let selected = report
            .query_set
            .queries
            .iter()
            .find(|selected| selected.id == query.query_id)
            .unwrap();
        let expected = brute_force_ids(
            &fixture.rows,
            &[selected.vector[0], selected.vector[1]],
            request.k,
        );
        assert_eq!(attempt_ids(exact, query_index, 0), expected);
        assert_eq!(attempt_ids(exact, query_index, 1), expected);
        assert_eq!(query.recall_at_k.value, Some(1.0));
        assert_eq!(query.recall_at_k.source, StatSource::Derived);
        assert_eq!(query.missed_ids, Vec::<String>::new());
        assert_eq!(ann.queries[query_index].recall_at_k.value, Some(1.0));
        assert_eq!(attempt_ids(ann, query_index, 0), expected);
        assert!(
            ann.queries[query_index]
                .attempts
                .iter()
                .all(|attempt| attempt.observed_execution == Some(SearchExecution::Exact))
        );
        assert!(
            ann.queries[query_index]
                .attempts
                .iter()
                .all(|attempt| attempt.raw_engine_plan.is_some())
        );
    }
    assert!(exact.latency.p50_nanos.value.is_some());
    assert_eq!(exact.latency.p50_nanos.source, StatSource::Derived);
    assert_eq!(exact.latency.p95_nanos.status, MetricStatus::NotApplicable);
    assert!(exact.latency.p95_nanos.value.is_none());
    assert_eq!(
        report.context.warm_state,
        sqlly_retrieval::WarmState::Unknown
    );
    assert_eq!(
        report.context.cache_state.status,
        MetricStatus::NotApplicable
    );
    assert_eq!(
        report.context.hardware.cpu_model.status,
        MetricStatus::NotApplicable
    );

    let json = report.to_json_pretty().unwrap();
    let decoded: IndexLabReport = serde_json::from_str(&json).unwrap();
    assert_eq!(decoded, report);
    assert!(!json.contains("fixture_declared"));
    assert_eq!(snapshot(&fixture.root), before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn indexed_ann_has_stable_ids_and_deterministic_recall_across_runs() {
    let fixture = Fixture::new(true).await;
    let before = snapshot(&fixture.root);
    let adapter = fixture.adapter().await;
    let request = request(&[[2.1, 0.2], [6.4, 1.1], [10.2, 0.3]]);
    let (first, second) = audit(&fixture.root, &before, async {
        let first = run_index_lab(&adapter, &request, &IndexLabRunControl::default())
            .await
            .unwrap();
        let second = run_index_lab(&adapter, &request, &IndexLabRunControl::default())
            .await
            .unwrap();
        (first, second)
    })
    .await;

    let first_ann = first.configuration("ann_current").unwrap();
    let second_ann = second.configuration("ann_current").unwrap();
    assert_eq!(recall_vector(first_ann), recall_vector(second_ann));
    assert!(
        first_ann
            .queries
            .iter()
            .all(|query| query.recall_at_k.value == Some(1.0))
    );
    for query_index in 0..first_ann.queries.len() {
        assert_eq!(
            attempt_ids(first_ann, query_index, 0),
            attempt_ids(first_ann, query_index, 1)
        );
        assert_eq!(
            attempt_ids(first_ann, query_index, 0),
            attempt_ids(second_ann, query_index, 0)
        );
        assert!(
            first_ann.queries[query_index]
                .attempts
                .iter()
                .all(|attempt| attempt.observed_execution == Some(SearchExecution::Ann))
        );
        assert!(
            first_ann.queries[query_index]
                .attempts
                .iter()
                .all(|attempt| attempt.raw_engine_plan.is_some())
        );
    }
    assert_eq!(snapshot(&fixture.root), before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tuned_sweep_parameters_execute_and_are_audited_without_writes() {
    let fixture = Fixture::new(true).await;
    let before = snapshot(&fixture.root);
    let adapter = fixture.adapter().await;
    let mut request = request(&[[3.0, 0.0], [9.0, 0.0]]);
    request.configurations.push(
        IndexLabConfiguration::approximate("ann_tuned").with_ann_parameters(AnnSweepParameters {
            nprobes: Some(8),
            refine_factor: Some(2),
            ef: None,
            fast_search: false,
        }),
    );
    let report = audit(&fixture.root, &before, async {
        run_index_lab(&adapter, &request, &IndexLabRunControl::default())
            .await
            .unwrap()
    })
    .await;

    let tuned = report.configuration("ann_tuned").unwrap();
    assert_eq!(tuned.outcome, ConfigurationOutcome::Completed);
    assert_eq!(tuned.counts.succeeded, 2);
    assert_eq!(tuned.counts.skipped_unsupported, 0);
    assert!(tuned.skip_reason.is_none());
    assert!(tuned.queries.iter().all(|query| {
        query.status == QueryBenchmarkStatus::Succeeded
            && query.attempts.len() == 2
            && query
                .attempts
                .iter()
                .all(|attempt| attempt.status == AttemptStatus::Succeeded)
            && query
                .attempts
                .iter()
                .all(|attempt| attempt.observed_execution == Some(SearchExecution::Ann))
            && query
                .attempts
                .iter()
                .all(|attempt| attempt.raw_engine_plan.is_some())
            && query.recall_at_k.value == Some(1.0)
    }));
    assert_eq!(tuned.latency.measured_sample_count, 4);
    assert!(tuned.latency.p50_nanos.value.is_some());
    let frontier = report
        .frontier
        .iter()
        .find(|entry| entry.configuration_id == "ann_tuned")
        .unwrap();
    assert!(frontier.included);
    assert_eq!(snapshot(&fixture.root), before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn censored_and_failed_queries_do_not_fabricate_recall_or_latency() {
    let fixture = Fixture::new(false).await;
    let before = snapshot(&fixture.root);
    let adapter = fixture.adapter().await;
    let mut censored_request = request(&[[2.0, 0.0], [4.0, 0.0], [6.0, 0.0]]);
    censored_request.repetitions = 1;
    censored_request.exact_scan_budget.max_scans = 1;
    let mut failed_request = IndexLabRequest::new(
        "items",
        "embedding",
        "id",
        SeededQuerySet::from_candidates(
            vec![
                BenchmarkQuery::new("bad0", vec![0.0, 1.0, 2.0]),
                BenchmarkQuery::new("bad1", vec![3.0, 4.0, 5.0]),
            ],
            7,
            2,
        )
        .unwrap(),
    );
    failed_request.k = 2;
    failed_request.repetitions = 1;
    let (censored, failed) = audit(&fixture.root, &before, async {
        let censored = run_index_lab(&adapter, &censored_request, &IndexLabRunControl::default())
            .await
            .unwrap();
        let failed = run_index_lab(&adapter, &failed_request, &IndexLabRunControl::default())
            .await
            .unwrap();
        (censored, failed)
    })
    .await;

    let exact = censored.configuration("exact").unwrap();
    assert_eq!(exact.counts.succeeded, 1);
    assert_eq!(exact.counts.censored, 2);
    assert_eq!(censored.exact_budget.scans_used, 1);
    assert!(exact.queries.iter().skip(1).all(|query| {
        query.status == QueryBenchmarkStatus::Censored
            && query.attempts.is_empty()
            && query.recall_at_k.value.is_none()
    }));
    assert_eq!(exact.latency.measured_sample_count, 1);
    assert!(exact.latency.p50_nanos.value.is_none());
    assert!(exact.latency.p95_nanos.value.is_none());
    let ann = censored.configuration("ann_current").unwrap();
    assert_eq!(ann.counts.succeeded, 3);
    assert_eq!(ann.counts.quality_excluded, 2);
    assert_eq!(
        ann.queries
            .iter()
            .filter(|query| query.recall_at_k.value.is_some())
            .count(),
        1
    );
    assert!(censored.frontier.iter().all(|entry| !entry.included));

    for configuration in &failed.configurations {
        assert_eq!(configuration.counts.failed, 2);
        assert_eq!(configuration.counts.succeeded, 0);
        assert_eq!(configuration.latency.measured_sample_count, 0);
        assert!(configuration.recall_at_k.value.is_none());
        assert!(configuration.latency.p50_nanos.value.is_none());
        assert!(configuration.latency.p95_nanos.value.is_none());
        assert!(configuration.queries.iter().all(|query| {
            query.status == QueryBenchmarkStatus::Failed
                && query.recall_at_k.value.is_none()
                && query.missed_ids.is_empty()
        }));
    }
    assert!(failed.frontier.iter().all(|entry| !entry.included));
    assert!(
        !failed
            .to_json_pretty()
            .unwrap()
            .contains("fixture_declared")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn partial_ground_truth_and_cutoff_ties_carry_explicit_caveats() {
    let fixture = Fixture::new(false).await;
    let before = snapshot(&fixture.root);
    let adapter = fixture.adapter().await;
    let mut partial_request = request(&[[1.0, 1.0]]);
    partial_request.filter = Some("id = 1".into());
    let tie_request = request(&[[4.0, 1.0]]);
    let (partial, tie) = audit(&fixture.root, &before, async {
        let partial = run_index_lab(&adapter, &partial_request, &IndexLabRunControl::default())
            .await
            .unwrap();
        let tie = run_index_lab(&adapter, &tie_request, &IndexLabRunControl::default())
            .await
            .unwrap();
        (partial, tie)
    })
    .await;

    for configuration in &partial.configurations {
        let query = &configuration.queries[0];
        assert_eq!(query.exact_reference_count, Some(1));
        assert_eq!(query.recall_at_k.value, Some(1.0));
        assert!(
            query
                .caveats
                .iter()
                .any(|caveat| caveat.contains("fewer than K=3"))
        );
    }
    for configuration in &tie.configurations {
        let query = &configuration.queries[0];
        assert!(query.caveats.iter().any(|caveat| {
            caveat.contains("equal distances") || caveat.contains("tie straddling")
        }));
        assert!(
            query
                .caveats
                .iter()
                .any(|caveat| caveat.contains("equal distances"))
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancellation_and_stale_generations_return_only_cancelled_outcomes() {
    let fixture = Fixture::new(true).await;
    let before = snapshot(&fixture.root);
    let adapter = fixture.adapter().await;
    let request = request(&[[1.0, 0.0], [5.0, 1.0]]);
    let token = CancellationToken::new();
    token.cancel();
    let cancelled_control = IndexLabGeneration::default().control(token);
    let generation = IndexLabGeneration::default();
    let stale_control = generation.control(CancellationToken::new());
    generation.invalidate();
    let (cancelled, stale) = audit(&fixture.root, &before, async {
        let cancelled = run_index_lab(&adapter, &request, &cancelled_control)
            .await
            .unwrap();
        let stale = run_index_lab(&adapter, &request, &stale_control)
            .await
            .unwrap();
        (cancelled, stale)
    })
    .await;

    for (report, expected) in [
        (&cancelled, BenchmarkCancellation::Requested),
        (&stale, BenchmarkCancellation::Superseded),
    ] {
        assert_eq!(report.exact_budget.scans_used, 0);
        assert_eq!(
            report.target.resolved_version.status,
            MetricStatus::NotApplicable
        );
        for configuration in &report.configurations {
            assert_eq!(configuration.outcome, ConfigurationOutcome::Cancelled);
            assert_eq!(configuration.counts.cancelled, 2);
            assert_eq!(configuration.latency.measured_sample_count, 0);
            assert!(configuration.recall_at_k.value.is_none());
            assert!(configuration.queries.iter().all(|query| {
                query.status == QueryBenchmarkStatus::Cancelled
                    && query.cancellation == Some(expected)
                    && query.attempts.is_empty()
                    && query.recall_at_k.value.is_none()
            }));
        }
        assert!(report.frontier.iter().all(|entry| !entry.included));
    }
    assert_eq!(snapshot(&fixture.root), before);
}

#[test]
fn seeded_selection_is_bounded_and_deterministic() {
    let candidates = (0..20)
        .map(|index| BenchmarkQuery::new(format!("q{index}"), vec![index as f32]))
        .collect::<Vec<_>>();
    let first = SeededQuerySet::from_candidates(candidates.clone(), 42, 5).unwrap();
    let second = SeededQuerySet::from_candidates(candidates, 42, 5).unwrap();
    assert_eq!(first, second);
    assert_eq!(first.candidate_count, 20);
    assert_eq!(first.queries.len(), 5);
    assert_eq!(
        first
            .queries
            .iter()
            .map(|query| &query.id)
            .collect::<BTreeSet<_>>()
            .len(),
        5
    );
    assert!(SeededQuerySet::from_candidates(Vec::new(), 42, 5).is_err());
}

#[test]
fn dominated_and_incomplete_frontier_points_are_explicit() {
    fn point(id: &str, recall: f64, latency: f64) -> FrontierPoint {
        FrontierPoint {
            configuration_id: id.into(),
            recall_at_k: SourcedMetric::available(recall, StatSource::FixtureDeclared),
            latency_nanos: SourcedMetric::available(latency, StatSource::FixtureDeclared),
            exclusion_reason: None,
        }
    }

    let mut incomplete = point("incomplete", 1.0, 1.0);
    incomplete.exclusion_reason = Some("failed queries were excluded".into());
    let entries = compare_frontier(&[
        point("balanced", 0.95, 10.0),
        point("dominated", 0.90, 20.0),
        point("quality", 0.99, 30.0),
        incomplete,
    ]);
    let by_id = entries
        .iter()
        .map(|entry| (entry.configuration_id.as_str(), entry))
        .collect::<BTreeMap<_, _>>();
    assert!(by_id["balanced"].pareto_optimal);
    assert!(by_id["quality"].pareto_optimal);
    assert_eq!(by_id["dominated"].dominated_by, vec!["balanced"]);
    assert!(!by_id["dominated"].pareto_optimal);
    assert!(!by_id["incomplete"].included);
    assert_eq!(
        by_id["incomplete"].exclusion_reason.as_deref(),
        Some("failed queries were excluded")
    );
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Fingerprint {
    kind: &'static str,
    len: u64,
    modified: SystemTime,
    content_hash: u64,
}

type Snapshot = BTreeMap<PathBuf, Fingerprint>;

fn snapshot(root: &Path) -> Snapshot {
    let mut files = BTreeMap::new();
    collect_files(root, root, &mut files);
    files
}

fn collect_files(root: &Path, directory: &Path, files: &mut Snapshot) {
    let mut entries = fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect::<Vec<_>>();
    entries.sort();
    for path in entries {
        let metadata = fs::symlink_metadata(&path).unwrap();
        let relative = path.strip_prefix(root).unwrap().to_path_buf();
        if metadata.is_dir() {
            files.insert(
                relative,
                Fingerprint {
                    kind: "directory",
                    len: 0,
                    modified: metadata.modified().unwrap(),
                    content_hash: 0,
                },
            );
            collect_files(root, &path, files);
        } else {
            let contents = fs::read(&path).unwrap();
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            contents.hash(&mut hasher);
            files.insert(
                relative,
                Fingerprint {
                    kind: "file",
                    len: contents.len() as u64,
                    modified: metadata.modified().unwrap(),
                    content_hash: hasher.finish(),
                },
            );
        }
    }
}

async fn audit<F, T>(root: &Path, before: &Snapshot, operation: F) -> T
where
    F: Future<Output = T>,
{
    let result = operation.await;
    assert_eq!(&snapshot(root), before, "benchmark modified {root:?}");
    result
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn candidate_indexes_build_on_disposable_copies_and_never_touch_the_source() {
    let fixture = Fixture::new(false).await;
    let before = snapshot(&fixture.root);
    let adapter = fixture.adapter().await;
    let workspace_parent = tempfile::tempdir().unwrap();
    let workspace = workspace_parent.path().join("candidates");
    let candidate = |id: &str, partitions: u32| CandidateIndexSpec {
        id: id.to_owned(),
        column: "embedding".to_owned(),
        name: Some(format!("{id}_idx")),
        spec: sqlly_lance::ddl::IndexBuildSpec::IvfFlat {
            num_partitions: partitions,
            metric: sqlly_lance::DistanceMetric::L2,
        },
    };
    let request = CandidateBuildRequest {
        table: "items".to_owned(),
        workspace: workspace.clone(),
        capacity_limit_bytes: DEFAULT_CANDIDATE_CAPACITY_BYTES,
        candidates: vec![candidate("p1", 1), candidate("p2", 2)],
        benchmark: request(&[[2.1, 0.2], [6.4, 1.1], [10.2, 0.3]]),
    };

    let cancel = CancellationToken::new();
    let preview = preview_candidate_cost(&adapter, &request, &cancel)
        .await
        .unwrap();
    assert!(preview.source_bytes > 0);
    assert_eq!(preview.total_copy_bytes, preview.source_bytes * 2);
    assert!(preview.within_capacity);
    assert!(preview.measured_copy_bytes_per_second.is_some());

    let mut tiny = request.clone();
    tiny.capacity_limit_bytes = 1;
    let refused = compare_candidate_indexes(&adapter, &tiny, &IndexLabRunControl::default()).await;
    assert!(matches!(refused, Err(IndexLabError::InvalidInput(_))));

    let mut inside = request.clone();
    inside.workspace = fixture.dataset.join("scratch");
    assert!(
        preview_candidate_cost(&adapter, &inside, &cancel)
            .await
            .is_err()
    );

    let comparison = compare_candidate_indexes(&adapter, &request, &IndexLabRunControl::default())
        .await
        .unwrap();
    assert!(comparison.source_unchanged);
    assert_eq!(comparison.failed_candidates, 0, "{:?}", comparison.outcomes);
    assert_eq!(comparison.outcomes.len(), 2);
    for outcome in &comparison.outcomes {
        assert!(outcome.build_seconds.is_some());
        let report = outcome.report.as_ref().unwrap();
        let ann = report.configuration("ann_current").unwrap();
        assert_eq!(ann.outcome, ConfigurationOutcome::Completed);
        assert!(outcome.copy_root.starts_with(&workspace));
    }
    assert!(
        comparison
            .frontier
            .iter()
            .any(|entry| entry.configuration_id == "p1/ann_current")
    );
    // The original dataset is byte-for-byte unchanged and still unindexed.
    assert_eq!(snapshot(&fixture.root), before);
    let indexes = adapter.indexes("items", None, &cancel).await.unwrap();
    assert!(indexes.indices.is_empty());

    discard_candidate_workspace(&workspace).unwrap();
    assert!(!workspace.exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fragment_statistics_report_deletions_from_public_metadata() {
    let fixture = Fixture::new(false).await;
    let connection = lancedb::connect(fixture.root.to_str().unwrap())
        .execute()
        .await
        .unwrap();
    let table = connection.open_table("items").execute().await.unwrap();
    table
        .add(reader(batch(&[Row {
            id: 13,
            group_id: 1,
            vector: [13.0, 1.0],
        }])))
        .execute()
        .await
        .unwrap();
    table.delete("id <= 3").await.unwrap();
    drop(connection);

    let adapter = fixture.adapter().await;
    let cancel = CancellationToken::new();
    let stats = fragment_statistics(&adapter, "items", None, &cancel)
        .await
        .unwrap();
    assert_eq!(stats.fragment_count, 2);
    assert_eq!(stats.total_physical_rows, 13);
    assert_eq!(stats.total_deleted_rows, 3);
    assert_eq!(stats.total_live_rows, 10);
    assert!(stats.total_data_bytes.is_some_and(|bytes| bytes > 0));
    let spread = stats.live_row_spread.unwrap();
    assert_eq!((spread.min, spread.max), (1, 9));

    let mut estimate_request = VectorDistributionRequest::new("items", "embedding");
    estimate_request.sample_size = 8;
    estimate_request.partitions = 2;
    estimate_request.neighbors = 2;
    let first = estimate_vector_distribution(&adapter, &estimate_request, &cancel)
        .await
        .unwrap();
    let second = estimate_vector_distribution(&adapter, &estimate_request, &cancel)
        .await
        .unwrap();
    assert_eq!(first, second, "seeded estimates rerun identically");
    assert_eq!(first.sample_size, 8);
    assert_eq!(
        first
            .skew
            .as_ref()
            .unwrap()
            .cluster_sizes
            .iter()
            .sum::<usize>(),
        8
    );
    assert!(first.caveats.iter().any(|c| c.contains("not the layout")));
    assert!(first.density.unwrap().caveat.starts_with("Estimate"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn engine_ann_plan_parses_into_index_facts_and_keeps_raw_text() {
    let fixture = Fixture::new(true).await;
    let adapter = fixture.adapter().await;
    let mut search = sqlly_lance::SearchRequest::new("items", "embedding", vec![2.0, 0.0]);
    search.mode = sqlly_lance::SearchMode::Approximate;
    search.k = 3;
    let result = adapter
        .search(search, CancellationToken::new())
        .await
        .unwrap();
    let raw = result.provenance.execution_plan.clone().unwrap();
    let plan = parse_execution_plan(&raw);
    assert_eq!(plan.raw, raw);
    assert_eq!(plan.facts.vector_index_used, Some(true), "{raw}");
    assert!(!plan.nodes.is_empty());
    for operator in &plan.unknown_operators {
        assert!(raw.contains(operator.as_str()));
    }
}
