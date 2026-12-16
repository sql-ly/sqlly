#[allow(dead_code)]
mod common;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arrow_array::{
    ArrayRef, FixedSizeListArray, Float32Array, Float64Array, Int32Array, Int64Array,
    RecordBatchIterator, StringArray, TimestampMicrosecondArray,
};
use common::snapshot;
use lance::Dataset;
use lance::dataset::{WriteDestination, WriteMode, WriteParams};
use sqlly_lance::*;
use tempfile::TempDir;

use sqlly_lance::history::*;

struct Fixture {
    _temp: TempDir,
    root: PathBuf,
    dataset: PathBuf,
}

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
    overwrite(&dataset, version_three()).await;
    Fixture {
        _temp: temp,
        root,
        dataset,
    }
}

async fn bad_key_fixture(ids: Vec<Option<i32>>) -> Fixture {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().to_path_buf();
    let connection = lancedb::connect(root.to_str().unwrap())
        .execute()
        .await
        .unwrap();
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int32, true),
        Field::new("label", DataType::Utf8, true),
    ]));
    let labels = (0..ids.len())
        .map(|index| Some(index.to_string()))
        .collect::<Vec<_>>();
    let batch = RecordBatch::try_new(
        schema.clone(),
        vec![
            Arc::new(Int32Array::from(ids)),
            Arc::new(StringArray::from(labels)),
        ],
    )
    .unwrap();
    connection
        .create_table("items", reader(batch))
        .execute()
        .await
        .unwrap();
    let dataset = root.join("items.lance");
    Fixture {
        _temp: temp,
        root,
        dataset,
    }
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

fn reader(batch: RecordBatch) -> Box<dyn arrow_array::RecordBatchReader + Send> {
    let schema = batch.schema();
    Box::new(RecordBatchIterator::new(
        vec![Ok(batch)].into_iter(),
        schema,
    ))
}

fn version_one() -> RecordBatch {
    history_batch(
        &[1, 2, 3, 5],
        &[Some("same"), Some("before"), Some("remove"), None],
        &[0.0, 0.0, 1.0, 0.0, 2.0, 0.0, 5.0, 0.0],
        &[
            Some(f64::from_bits(0x7ff8_0000_0000_0001)),
            Some(1.0),
            Some(3.0),
            Some(5.0),
        ],
        None,
        "history-fixture",
    )
}

fn version_two() -> RecordBatch {
    history_batch(
        &[1, 2, 4, 6],
        &[Some("same"), Some("after"), Some("four"), Some("six")],
        &[0.0, 0.0, 1.0, 1.0, 4.0, 0.0, 6.0, 0.0],
        &[
            Some(f64::from_bits(0x7ff8_0000_0000_0001)),
            Some(2.0),
            Some(4.0),
            Some(6.0),
        ],
        None,
        "history-fixture",
    )
}

fn version_three() -> RecordBatch {
    history_batch(
        &[1, 2, 4, 6],
        &[Some("same"), Some("after"), Some("four"), Some("six")],
        &[0.0, 0.0, 1.0, 1.0, 4.0, 0.0, 6.0, 0.0],
        &[
            Some(f64::from_bits(0x7ff8_0000_0000_0001)),
            Some(2.0),
            Some(4.0),
            Some(6.0),
        ],
        Some(&[None, Some("new"), None, None]),
        "history-schema-v3",
    )
}

fn appended_version_three() -> RecordBatch {
    history_batch(
        &[7],
        &[Some("seven")],
        &[7.0, 0.0],
        &[Some(7.0)],
        Some(&[None]),
        "history-schema-v3",
    )
}

fn history_batch(
    ids: &[i32],
    labels: &[Option<&str>],
    vectors: &[f32],
    scores: &[Option<f64>],
    extra: Option<&[Option<&str>]>,
    schema_marker: &str,
) -> RecordBatch {
    let vector_element = Arc::new(Field::new("item", DataType::Float32, true));
    let vector_values = Arc::new(Float32Array::from_iter_values(vectors.iter().copied()));
    let vectors =
        FixedSizeListArray::try_new(vector_element.clone(), 2, vector_values, None).unwrap();
    let mut fields = vec![
        Field::new("id", DataType::Int32, false),
        Field::new("label", DataType::Utf8, true),
        Field::new(
            "embedding",
            DataType::FixedSizeList(vector_element, 2),
            true,
        )
        .with_metadata(HashMap::from([(
            "embedding.model".to_owned(),
            "history-test-v1".to_owned(),
        )])),
        Field::new("score", DataType::Float64, true),
    ];
    let mut columns: Vec<ArrayRef> = vec![
        Arc::new(Int32Array::from_iter_values(ids.iter().copied())),
        Arc::new(StringArray::from(labels.to_vec())),
        Arc::new(vectors),
        Arc::new(Float64Array::from(scores.to_vec())),
    ];
    if let Some(extra) = extra {
        fields.push(Field::new("extra", DataType::Utf8, true));
        columns.push(Arc::new(StringArray::from(extra.to_vec())));
    }
    let schema = Schema::new(fields).with_metadata(HashMap::from([(
        "fixture".to_owned(),
        schema_marker.to_owned(),
    )]));
    RecordBatch::try_new(Arc::new(schema), columns).unwrap()
}

fn compare_request(before: u64, after: u64) -> HistoryCompareRequest {
    let mut request = HistoryCompareRequest::new("items", before, after, vec!["id".to_owned()]);
    request.options = HistoryCompareOptions::full(100);
    request
}

async fn open(fixture: &Fixture) -> LanceAdapter {
    LanceAdapter::open_raw(&fixture.dataset).await.unwrap()
}

async fn writable(fixture: &Fixture) -> LanceAdapter {
    LanceAdapter::open_writable_raw(&fixture.dataset, true)
        .await
        .unwrap()
}

fn key_id(record: &HistoryRecordDiff) -> String {
    record.key.values[0].to_string()
}

async fn head(adapter: &LanceAdapter) -> u64 {
    adapter
        .versions("items", &CancellationToken::new())
        .await
        .unwrap()
        .resolved_version
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keyed_comparison_is_deterministic_exact_and_read_only() {
    let fixture = fixture().await;
    let adapter = open(&fixture).await;
    let before = snapshot(&fixture.root);
    let first = compare_versions(&adapter, compare_request(1, 2), CancellationToken::new())
        .await
        .unwrap();
    let second = compare_versions(&adapter, compare_request(1, 2), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(first, second);
    assert_eq!(snapshot(&fixture.root), before);
    assert_eq!(head(&adapter).await, 3);
    assert_eq!(snapshot(&fixture.root), before);

    assert_eq!(first.status, HistoryComparisonStatus::Complete);
    assert_eq!(first.before_rows, 4);
    assert_eq!(first.after_rows, 4);
    assert_eq!(first.counts.matched(), 2);
    assert_eq!(
        first.counts,
        HistoryDiffCounts {
            added: 2,
            removed: 2,
            changed: 1,
            unchanged: 1,
        }
    );
    assert_eq!(
        first.records.iter().map(key_id).collect::<Vec<_>>(),
        ["2", "3", "4", "5", "6"]
    );
    let changed = &first.records[0];
    assert_eq!(changed.change, HistoryChange::Changed);
    assert_eq!(
        changed
            .fields
            .iter()
            .map(|field| field.column.as_str())
            .collect::<Vec<_>>(),
        ["embedding", "label", "score"]
    );
    let vector = &changed.fields[0];
    let before_vector = vector.before.as_ref().unwrap();
    let after_vector = vector.after.as_ref().unwrap();
    assert!(before_vector.is_vector());
    assert!(matches!(
        before_vector.data_type(),
        DataType::FixedSizeList(_, 2)
    ));
    assert_ne!(before_vector, after_vector);
    assert_ne!(before_vector.content_hash(), after_vector.content_hash());
    assert_eq!(before_vector.content_hash().len(), 64);

    let correlation = correlate_retrieval_regressions(&first, std::slice::from_ref(&changed.key));
    assert_eq!(
        correlation.interpretation,
        CorrelationOnly::CorrelationNotCausation
    );
    assert_eq!(correlation.overlapping_keys.len(), 1);
    assert_eq!(correlation.overlapping_keys[0], changed.key);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bounded_filtered_and_count_only_comparisons_report_coverage() {
    let fixture = fixture().await;
    let adapter = open(&fixture).await;
    let before = snapshot(&fixture.root);

    let mut bounded_request = compare_request(1, 2);
    bounded_request.options = HistoryCompareOptions {
        row_budget: 2,
        ..HistoryCompareOptions::default()
    };
    let bounded = compare_versions(&adapter, bounded_request, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(bounded.status, HistoryComparisonStatus::Partial);
    assert!(bounded.before_budget_exceeded);
    assert!(bounded.after_budget_exceeded);
    assert_eq!((bounded.before_rows, bounded.after_rows), (2, 2));
    assert_eq!(bounded.counts.changed, 1);
    assert_eq!(bounded.counts.unchanged, 1);
    assert_eq!(bounded.counts.added, 0);
    assert_eq!(bounded.counts.removed, 0);

    let mut filtered_request = compare_request(1, 2);
    filtered_request.options.filter = Some("id >= 2 AND id <= 4".to_owned());
    let filtered = compare_versions(&adapter, filtered_request, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(filtered.status, HistoryComparisonStatus::Complete);
    assert_eq!(
        filtered.counts,
        HistoryDiffCounts {
            added: 1,
            removed: 1,
            changed: 1,
            unchanged: 0,
        }
    );

    let mut count_only_request = compare_request(1, 2);
    count_only_request.options.diff_limit = 0;
    let count_only = compare_versions(&adapter, count_only_request, CancellationToken::new())
        .await
        .unwrap();
    assert!(count_only.records.is_empty());
    assert!(count_only.records_truncated);
    assert_eq!(count_only.counts.total(), 6);
    assert_eq!(count_only.counts.added, 2);
    assert_eq!(count_only.counts.removed, 2);
    assert_eq!(snapshot(&fixture.root), before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn schema_changes_and_canonical_values_are_deep_and_typed() {
    let fixture = fixture().await;
    let adapter = open(&fixture).await;
    let before = snapshot(&fixture.root);
    let comparison = compare_versions(&adapter, compare_request(2, 3), CancellationToken::new())
        .await
        .unwrap();
    let pure_schema = compare_schemas(
        version_two().schema().as_ref(),
        version_three().schema().as_ref(),
    );
    assert!(!pure_schema.is_unchanged());
    assert!(comparison.schema.fields.iter().any(|field| {
        field.path == "extra"
            && field.change == HistoryChange::Added
            && field.before.is_none()
            && field.after.is_some()
    }));
    assert!(comparison.schema.metadata.iter().any(|entry| {
        entry.key == "fixture"
            && entry.before.as_deref() == Some("history-fixture")
            && entry.after.as_deref() == Some("history-schema-v3")
    }));
    assert_eq!(comparison.counts.changed, 4);
    assert_eq!(comparison.counts.unchanged, 0);
    assert!(
        comparison.records[0]
            .fields
            .iter()
            .any(|field| field.column == "extra" && field.change == HistoryChange::Added)
    );
    assert_eq!(snapshot(&fixture.root), before);

    let int_null: ArrayRef = Arc::new(Int32Array::from(vec![None]));
    let other_int_null: ArrayRef = Arc::new(Int32Array::from(vec![None]));
    let wide_null: ArrayRef = Arc::new(Int64Array::from(vec![None]));
    assert_eq!(
        HistoryValue::from_arrow(&int_null, 0).unwrap(),
        HistoryValue::from_arrow(&other_int_null, 0).unwrap()
    );
    assert_ne!(
        HistoryValue::from_arrow(&int_null, 0).unwrap(),
        HistoryValue::from_arrow(&wide_null, 0).unwrap()
    );

    let nan: ArrayRef = Arc::new(Float32Array::from(vec![f32::from_bits(0x7fc0_0001)]));
    let same_nan: ArrayRef = Arc::new(Float32Array::from(vec![f32::from_bits(0x7fc0_0001)]));
    let other_nan: ArrayRef = Arc::new(Float32Array::from(vec![f32::from_bits(0x7fc0_0002)]));
    assert_eq!(
        HistoryValue::from_arrow(&nan, 0).unwrap(),
        HistoryValue::from_arrow(&same_nan, 0).unwrap()
    );
    assert_ne!(
        HistoryValue::from_arrow(&nan, 0).unwrap(),
        HistoryValue::from_arrow(&other_nan, 0).unwrap()
    );
    let positive_zero: ArrayRef = Arc::new(Float32Array::from(vec![0.0]));
    let negative_zero: ArrayRef = Arc::new(Float32Array::from(vec![-0.0]));
    assert_ne!(
        HistoryValue::from_arrow(&positive_zero, 0).unwrap(),
        HistoryValue::from_arrow(&negative_zero, 0).unwrap()
    );

    let utc: ArrayRef =
        Arc::new(TimestampMicrosecondArray::from(vec![Some(1_000_000)]).with_timezone("UTC"));
    let floating: ArrayRef = Arc::new(TimestampMicrosecondArray::from(vec![Some(1_000_000)]));
    assert_ne!(
        HistoryValue::from_arrow(&utc, 0).unwrap(),
        HistoryValue::from_arrow(&floating, 0).unwrap()
    );

    let left = version_one();
    let right = history_batch(
        &[9],
        &[Some("other")],
        &[0.0, 0.0],
        &[Some(9.0)],
        None,
        "history-fixture",
    );
    let left_vector =
        HistoryValue::from_arrow(left.column_by_name("embedding").unwrap(), 0).unwrap();
    let right_vector =
        HistoryValue::from_arrow(right.column_by_name("embedding").unwrap(), 0).unwrap();
    assert_eq!(left_vector, right_vector);
    assert_eq!(left_vector.content_hash(), right_vector.content_hash());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn duplicate_and_null_keys_are_rejected_without_head_mutation() {
    for (ids, duplicate) in [(vec![Some(1), Some(1)], true), (vec![Some(1), None], false)] {
        let fixture = bad_key_fixture(ids).await;
        let adapter = open(&fixture).await;
        let before = snapshot(&fixture.root);
        let error = compare_versions(&adapter, compare_request(1, 1), CancellationToken::new())
            .await
            .unwrap_err();
        if duplicate {
            assert!(matches!(
                error,
                HistoryError::DuplicateKey { version: 1, .. }
            ));
        } else {
            assert!(matches!(
                error,
                HistoryError::NullKey { version: 1, ref column } if column == "id"
            ));
        }
        assert_eq!(head(&adapter).await, 1);
        assert_eq!(snapshot(&fixture.root), before);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restore_rehearsal_rejects_stale_head_before_approval() {
    let fixture = fixture().await;
    let adapter = writable(&fixture).await;
    let mut request = RestoreRehearsalRequest::new("items", 1, vec!["id".to_owned()]);
    request.compare = HistoryCompareOptions::full(100);
    request.pre_restore_ref = Some("snapshot-before-restore-v3".to_owned());
    let rehearsal = prepare_restore_rehearsal(&adapter, request, CancellationToken::new())
        .await
        .unwrap();
    assert!(rehearsal.preview_delta.is_complete());
    assert!(rehearsal.target_retained);
    assert_eq!(rehearsal.observed_head_version(), 3);
    rehearsal.guard(3, true).unwrap();
    assert_eq!(
        rehearsal.guard(4, true),
        Err(RestoreGuardError::StaleHead {
            expected: 3,
            actual: 4,
        })
    );

    let second = writable(&fixture).await;
    let intent = MutationIntent::append("items", vec![appended_version_three()]);
    let preview = second
        .preview_mutation(intent.clone(), &CancellationToken::new())
        .await
        .unwrap();
    let approval = second.approve_mutation(&preview).unwrap();
    let appended = second
        .commit_mutation(approval, intent, &CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(appended.new_version, 4);

    let error = execute_restore_rehearsal(&adapter, rehearsal, CancellationToken::new())
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        HistoryError::RestoreGuard(RestoreGuardError::StaleHead {
            expected: 3,
            actual: 4,
        })
    ));
    assert_eq!(head(&second).await, 4);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restore_rehearsal_executes_once_and_verifies_resulting_head() {
    let fixture = fixture().await;
    let adapter = writable(&fixture).await;
    let mut request = RestoreRehearsalRequest::new("items", 1, vec!["id".to_owned()]);
    request.compare = HistoryCompareOptions::full(100);
    request.pre_restore_ref = Some("snapshot-before-restore-v3".to_owned());
    let rehearsal = prepare_restore_rehearsal(&adapter, request, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(rehearsal.preview_delta.before_version, 3);
    assert_eq!(rehearsal.preview_delta.after_version, 1);

    let execution = execute_restore_rehearsal(&adapter, rehearsal, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(execution.receipt.outcome, MutationOutcome::Restored);
    assert_eq!(execution.receipt.restored_version, Some(1));
    assert_eq!(execution.receipt.old_version, 3);
    assert_eq!(execution.receipt.new_version, 4);
    assert_eq!(execution.resulting_head_version, 4);
    assert!(execution.verification.is_complete());
    assert_eq!(execution.verification.counts.added, 0);
    assert_eq!(execution.verification.counts.removed, 0);
    assert_eq!(execution.verification.counts.changed, 0);
    assert_eq!(execution.verification.counts.unchanged, 4);
    assert!(execution.verification.schema.is_unchanged());
    assert_eq!(head(&adapter).await, 4);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restore_rehearsal_requires_complete_delta_and_pre_restore_reference() {
    let fixture = fixture().await;
    let adapter = writable(&fixture).await;
    let before = snapshot(&fixture.root);
    let mut missing_target = RestoreRehearsalRequest::new("items", 99, vec!["id".to_owned()]);
    missing_target.compare = HistoryCompareOptions::full(100);
    let error = prepare_restore_rehearsal(&adapter, missing_target, CancellationToken::new())
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        HistoryError::TargetNotRetained { version: 99, .. }
    ));
    assert_eq!(snapshot(&fixture.root), before);

    let mut missing_ref = RestoreRehearsalRequest::new("items", 1, vec!["id".to_owned()]);
    missing_ref.compare = HistoryCompareOptions::full(100);
    let mut rehearsal = prepare_restore_rehearsal(&adapter, missing_ref, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(
        rehearsal.warnings(),
        [RestoreRehearsalWarning::PreRestoreReferenceUnavailable { head_version: 3 }]
    );
    assert_eq!(
        rehearsal.guard(3, true),
        Err(RestoreGuardError::PreRestoreReferenceUnavailable { head_version: 3 })
    );
    rehearsal.allow_without_pre_restore_ref = true;
    rehearsal.guard(3, true).unwrap();

    let mut partial = RestoreRehearsalRequest::new("items", 1, vec!["id".to_owned()]);
    partial.compare = HistoryCompareOptions {
        row_budget: 1,
        ..HistoryCompareOptions::default()
    };
    partial.pre_restore_ref = Some("snapshot-before-restore-v3".to_owned());
    let rehearsal = prepare_restore_rehearsal(&adapter, partial, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(
        rehearsal.guard(3, true),
        Err(RestoreGuardError::IncompletePreviewDelta)
    );
    assert_eq!(snapshot(&fixture.root), before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn compare_versions_rejects_sql_filter_comment_and_clause_breakouts() {
    let fixture = fixture().await;
    let adapter = open(&fixture).await;
    for malicious in [
        "id > 0 -- comment out ORDER BY",
        "id > 0 /* comment */",
        "id > 0) UNION ALL SELECT * FROM history_source WHERE (1 = 1",
        "id > 0 UNION ALL SELECT * FROM history_source",
        "id > 0 ORDER BY id DESC",
        "id > 0 LIMIT 1",
    ] {
        let mut request = HistoryCompareRequest::new("items", 1, 2, vec!["id".to_owned()]);
        request.options.filter = Some(malicious.to_owned());
        let error = compare_versions(&adapter, request, CancellationToken::new())
            .await
            .unwrap_err();
        assert!(
            matches!(
                error,
                HistoryError::InvalidRequest {
                    parameter: "filter",
                    ..
                }
            ),
            "expected filter rejection for `{malicious}`, got {error:?}"
        );
    }
}
