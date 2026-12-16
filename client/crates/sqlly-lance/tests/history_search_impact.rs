#[allow(dead_code)]
mod common;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arrow_array::{FixedSizeListArray, Float32Array, Int32Array, RecordBatchIterator};
use common::snapshot;
use lance::Dataset;
use lance::dataset::{WriteDestination, WriteMode, WriteParams};
use sqlly_lance::history::*;
use sqlly_lance::*;
use tempfile::TempDir;

struct Fixture {
    _temp: TempDir,
    root: PathBuf,
    dataset: PathBuf,
}

/// v1: ids 1..=5 on a line. v2: id 2's embedding replaced far away, id 6 added near id 1.
/// v3: v1's rows written again, standing in for a restore of v1.
async fn fixture() -> Fixture {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().to_path_buf();
    let connection = lancedb::connect(root.to_str().unwrap())
        .execute()
        .await
        .unwrap();
    connection
        .create_table("items", reader(version_one()))
        .execute()
        .await
        .unwrap();
    let dataset = root.join("items.lance");
    overwrite(&dataset, version_two()).await;
    overwrite(&dataset, version_one()).await;
    Fixture {
        _temp: temp,
        root,
        dataset,
    }
}

fn version_one() -> RecordBatch {
    batch(&[1, 2, 3, 4, 5], &[1.0, 2.0, 3.0, 4.0, 5.0])
}

fn version_two() -> RecordBatch {
    batch(&[1, 2, 3, 4, 5, 6], &[1.0, 100.0, 3.0, 4.0, 5.0, 0.5])
}

fn batch(ids: &[i32], x: &[f32]) -> RecordBatch {
    let element = Arc::new(Field::new("item", DataType::Float32, true));
    let values = x.iter().flat_map(|x| [*x, 0.0]).collect::<Vec<_>>();
    let vectors = FixedSizeListArray::try_new(
        element.clone(),
        2,
        Arc::new(Float32Array::from(values)),
        None,
    )
    .unwrap();
    let schema = Schema::new(vec![
        Field::new("id", DataType::Int32, false),
        Field::new("embedding", DataType::FixedSizeList(element, 2), true),
    ]);
    RecordBatch::try_new(
        Arc::new(schema),
        vec![
            Arc::new(Int32Array::from_iter_values(ids.iter().copied())),
            Arc::new(vectors),
        ],
    )
    .unwrap()
}

fn reader(batch: RecordBatch) -> Box<dyn arrow_array::RecordBatchReader + Send> {
    let schema = batch.schema();
    Box::new(RecordBatchIterator::new(vec![Ok(batch)], schema))
}

async fn overwrite(path: &Path, batch: RecordBatch) {
    let dataset = Dataset::open(path.to_str().unwrap()).await.unwrap();
    Dataset::write(
        reader(batch),
        WriteDestination::Dataset(Arc::new(dataset)),
        Some(WriteParams {
            mode: WriteMode::Overwrite,
            ..Default::default()
        }),
    )
    .await
    .unwrap();
}

fn request(versions: Vec<u64>, query: VersionSearchQuery) -> VersionSearchRequest {
    VersionSearchRequest {
        table: "items".into(),
        versions,
        vector_column: "embedding".into(),
        id_column: "id".into(),
        query,
        k: 3,
        metric: DistanceMetric::L2,
        mode: SearchMode::Exact,
        filter: None,
    }
}

fn ids(result: &VersionSearchResult) -> Vec<&str> {
    result.hits.iter().map(|hit| hit.id.as_str()).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn same_search_runs_against_each_version_without_writing() {
    let fixture = fixture().await;
    let adapter = LanceAdapter::open_raw(&fixture.dataset).await.unwrap();
    let before = snapshot(&fixture.root);
    let query = VersionSearchQuery::Record {
        version: 1,
        id: "1".into(),
    };
    let run = search_versions(
        &adapter,
        request(vec![1, 2], query.clone()),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    let again = search_versions(
        &adapter,
        request(vec![1, 2], query),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(run, again, "the same search is deterministic");
    assert_eq!(snapshot(&fixture.root), before, "searching never writes");
    assert_eq!(run.query_dimension, 2);
    assert_eq!(ids(run.result(1).unwrap()), ["1", "2", "3"]);
    assert_eq!(ids(run.result(2).unwrap()), ["1", "6", "3"]);
    assert_eq!(run.result(1).unwrap().execution, SearchExecution::Exact);

    let diff = diff_search_results(run.result(1).unwrap(), run.result(2).unwrap());
    assert_eq!(diff.shared, 2);
    assert_eq!(diff.count(RankMovementKind::Entered), 1);
    assert_eq!(diff.count(RankMovementKind::Dropped), 1);
    assert_eq!(diff.count(RankMovementKind::Unchanged), 2);
    assert!(!diff.is_identical());
    assert_eq!(diff.overlap_ratio(), Some(2.0 / 3.0));
    let dropped = diff
        .movements
        .iter()
        .find(|movement| movement.kind() == RankMovementKind::Dropped)
        .unwrap();
    assert_eq!((dropped.id.as_str(), dropped.base_rank), ("2", Some(2)));

    let mut comparison_request = HistoryCompareRequest::new("items", 1, 2, vec!["id".to_owned()]);
    comparison_request.options = HistoryCompareOptions::full(100);
    let comparison = compare_versions(&adapter, comparison_request, CancellationToken::new())
        .await
        .unwrap();
    let record_changes = comparison
        .records
        .iter()
        .map(|record| (record.key.to_string(), record.change))
        .collect::<BTreeMap<_, _>>();
    let correlation =
        correlate_search_with_record_changes(&diff, &record_changes, comparison.is_complete());
    assert_eq!(correlation.result_changes, 2);
    assert!(correlation.record_diff_complete);
    let overlapping = correlation
        .overlapping
        .iter()
        .map(|item| (item.movement.id.as_str(), item.record_change))
        .collect::<Vec<_>>();
    assert_eq!(
        overlapping,
        [("6", HistoryChange::Added), ("2", HistoryChange::Changed)]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restore_verification_matches_only_the_restored_version() {
    let fixture = fixture().await;
    let adapter = LanceAdapter::open_raw(&fixture.dataset).await.unwrap();
    let run = search_versions(
        &adapter,
        request(vec![2, 1, 3], VersionSearchQuery::Vector(vec![1.0, 0.0])),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    let (v1, v2, v3) = (
        run.result(1).unwrap(),
        run.result(2).unwrap(),
        run.result(3).unwrap(),
    );
    let verified = verify_restore_search(v2, v1, v3);
    assert_eq!(
        verified.verdict,
        RestoreSearchVerdict::MatchesRestoredVersion
    );
    assert!(verified.against_restored.is_identical());
    assert!(!verified.before_after.is_identical());

    let wrong = verify_restore_search(v1, v2, v3);
    assert_eq!(
        wrong.verdict,
        RestoreSearchVerdict::DiffersFromRestoredVersion
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invalid_requests_and_missing_records_are_rejected() {
    let fixture = fixture().await;
    let adapter = LanceAdapter::open_raw(&fixture.dataset).await.unwrap();
    let missing = search_versions(
        &adapter,
        request(
            vec![1],
            VersionSearchQuery::Record {
                version: 1,
                id: "6".into(),
            },
        ),
        CancellationToken::new(),
    )
    .await
    .unwrap_err();
    assert!(missing.to_string().contains("not found"), "{missing}");

    for versions in [vec![], vec![1, 1], vec![0], vec![1, 2, 3, 4, 5]] {
        let error = search_versions(
            &adapter,
            request(versions, VersionSearchQuery::Vector(vec![1.0, 0.0])),
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
        assert!(matches!(error, HistoryError::InvalidRequest { .. }));
    }
    let mut zero_k = request(vec![1], VersionSearchQuery::Vector(vec![1.0, 0.0]));
    zero_k.k = 0;
    assert!(
        search_versions(&adapter, zero_k, CancellationToken::new())
            .await
            .is_err()
    );
    let non_finite = search_versions(
        &adapter,
        request(vec![1], VersionSearchQuery::Vector(vec![f32::NAN, 0.0])),
        CancellationToken::new(),
    )
    .await
    .unwrap_err();
    assert!(matches!(non_finite, HistoryError::InvalidRequest { .. }));
}

#[test]
fn rank_movements_report_direction_and_duplicates_keep_first_rank() {
    let hit = |id: &str, rank: usize| VersionSearchHit {
        id: id.into(),
        rank,
        distance: Some(rank as f32),
    };
    let base = VersionSearchResult {
        version: 1,
        execution: SearchExecution::Exact,
        hits: vec![hit("a", 1), hit("b", 2), hit("c", 3)],
    };
    let target = VersionSearchResult {
        version: 2,
        execution: SearchExecution::Exact,
        hits: vec![hit("c", 1), hit("a", 2), hit("a", 3)],
    };
    let diff = diff_search_results(&base, &target);
    let kinds = diff
        .movements
        .iter()
        .map(|movement| (movement.id.as_str(), movement.kind(), movement.rank_delta()))
        .collect::<Vec<_>>();
    assert_eq!(
        kinds,
        [
            ("c", RankMovementKind::MovedUp, Some(2)),
            ("a", RankMovementKind::MovedDown, Some(-1)),
            ("b", RankMovementKind::Dropped, None),
        ]
    );
    assert_eq!(diff.target_hits, 2);
    let empty = VersionSearchResult {
        version: 3,
        execution: SearchExecution::Exact,
        hits: Vec::new(),
    };
    assert_eq!(diff_search_results(&empty, &base).overlap_ratio(), None);

    let unchanged_only = BTreeMap::from([("c".to_owned(), HistoryChange::Unchanged)]);
    let correlation = correlate_search_with_record_changes(&diff, &unchanged_only, false);
    assert!(correlation.overlapping.is_empty());
    assert_eq!(correlation.diffed_records, 0);
    assert!(!correlation.record_diff_complete);
}
