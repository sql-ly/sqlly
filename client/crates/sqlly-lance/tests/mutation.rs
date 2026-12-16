#[allow(dead_code)]
mod common;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use arrow_array::{
    ArrayRef, FixedSizeListArray, Float32Array, Int32Array, Int64Array, RecordBatch,
    RecordBatchIterator, StringArray,
};
use arrow_schema::{DataType, Field, Schema};
use common::{Snapshot, snapshot};
use futures::TryStreamExt;
use sqlly_lance::*;
use tempfile::TempDir;

struct Fixture {
    _temp: TempDir,
    root: PathBuf,
    dataset: PathBuf,
}

async fn fixture(_backend: BackendKind) -> Fixture {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().to_path_buf();
    let connection = lancedb::connect(root.to_str().unwrap())
        .execute()
        .await
        .unwrap();
    connection
        .create_table(
            "items",
            reader(batch(
                &[1, 2, 3],
                &["one", "two", "three"],
                &[0.0, 0.0, 1.0, 0.0, 0.0, 2.0],
                2,
            )),
        )
        .execute()
        .await
        .unwrap();
    Fixture {
        dataset: root.join("items.lance"),
        _temp: temp,
        root,
    }
}

fn batch(ids: &[i32], labels: &[&str], vectors: &[f32], dimensions: i32) -> RecordBatch {
    let vector_element = Arc::new(Field::new("item", DataType::Float32, true));
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int32, false),
        Field::new("label", DataType::Utf8, true),
        Field::new(
            "embedding",
            DataType::FixedSizeList(vector_element.clone(), dimensions),
            true,
        ),
    ]));
    let values = Arc::new(Float32Array::from_iter_values(vectors.iter().copied()));
    let vectors = FixedSizeListArray::try_new(vector_element, dimensions, values, None).unwrap();
    RecordBatch::try_new(
        schema,
        vec![
            Arc::new(Int32Array::from_iter_values(ids.iter().copied())),
            Arc::new(StringArray::from(
                labels.iter().map(|label| Some(*label)).collect::<Vec<_>>(),
            )),
            Arc::new(vectors),
        ],
    )
    .unwrap()
}

fn reader(batch: RecordBatch) -> Box<dyn arrow_array::RecordBatchReader + Send> {
    let schema = batch.schema();
    Box::new(RecordBatchIterator::new(
        vec![Ok(batch)].into_iter(),
        schema,
    ))
}

async fn writable(fixture: &Fixture, backend: BackendKind) -> LanceAdapter {
    match backend {
        BackendKind::RawLance => LanceAdapter::open_writable_raw(&fixture.dataset, true)
            .await
            .unwrap(),
        BackendKind::EmbeddedLanceDb => LanceAdapter::open_writable_embedded(&fixture.root, true)
            .await
            .unwrap(),
    }
}

async fn read_only(fixture: &Fixture, backend: BackendKind) -> LanceAdapter {
    match backend {
        BackendKind::RawLance => LanceAdapter::open_raw(&fixture.dataset).await.unwrap(),
        BackendKind::EmbeddedLanceDb => LanceAdapter::open_embedded(&fixture.root).await.unwrap(),
    }
}

async fn rows(adapter: &LanceAdapter) -> Vec<(i32, String)> {
    let mut request = ScanRequest::new("items");
    request.limit = 100;
    let result = adapter
        .scan(request, CancellationToken::new())
        .await
        .unwrap();
    let batches: Vec<RecordBatch> = result.stream.try_collect().await.unwrap();
    let mut rows = batches
        .iter()
        .flat_map(|batch| {
            let ids = batch
                .column_by_name("id")
                .unwrap()
                .as_any()
                .downcast_ref::<Int32Array>()
                .unwrap();
            let labels = batch
                .column_by_name("label")
                .unwrap()
                .as_any()
                .downcast_ref::<StringArray>()
                .unwrap();
            (0..batch.num_rows())
                .map(|row| (ids.value(row), labels.value(row).to_owned()))
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    rows.sort_unstable();
    rows
}

async fn commit(
    adapter: &LanceAdapter,
    intent: MutationIntent,
) -> (CommitReceipt, ApprovedMutation) {
    let preview = adapter
        .preview_mutation(intent.clone(), &CancellationToken::new())
        .await
        .unwrap();
    let approval = adapter.approve_mutation(&preview).unwrap();
    let replay = approval.clone();
    let receipt = adapter
        .commit_mutation(approval, intent, &CancellationToken::new())
        .await
        .unwrap();
    (receipt, replay)
}

async fn roundtrip(backend: BackendKind) {
    let fixture = fixture(backend).await;
    let adapter = writable(&fixture, backend).await;
    assert!(adapter.is_writable());
    assert_eq!(
        adapter
            .capabilities()
            .get(CapabilityKind::Mutations)
            .unwrap()
            .state,
        CapabilityState::Supported
    );
    let initial = rows(&adapter).await;
    assert_eq!(
        initial,
        vec![
            (1, "one".to_owned()),
            (2, "two".to_owned()),
            (3, "three".to_owned()),
        ]
    );

    let append = MutationIntent::append("items", vec![batch(&[4], &["four"], &[0.0, 4.0], 2)]);
    let preview = adapter
        .preview_mutation_with_options(
            append.clone(),
            MutationPreviewOptions {
                sample_limit: 1,
                approval_expiry: ApprovalExpiry::NonExpiring,
            },
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(preview.affected_rows, 1);
    assert_eq!(preview.observed_head_version, 1);
    assert_eq!(preview.operation_hash.len(), 64);
    assert_eq!(preview.samples.after[0].num_rows(), 1);
    assert!(preview.samples.before.is_empty());
    assert!(preview.expires_at.is_none());
    let approval = adapter.approve_mutation(&preview).unwrap();
    assert!(adapter.approve_mutation(&preview).is_err());
    let replay = approval.clone();
    let appended = adapter
        .commit_mutation(approval, append.clone(), &CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(appended.old_version, 1);
    assert!(appended.new_version > appended.old_version);
    assert_eq!(appended.outcome, MutationOutcome::Committed);
    assert_eq!(appended.affected_rows, 1);
    let replay_error = adapter
        .commit_mutation(replay, append, &CancellationToken::new())
        .await
        .unwrap_err();
    assert!(matches!(replay_error, LanceError::InvalidApproval { .. }));
    assert_eq!(
        rows(&adapter).await,
        vec![
            (1, "one".to_owned()),
            (2, "two".to_owned()),
            (3, "three".to_owned()),
            (4, "four".to_owned()),
        ]
    );

    let update = MutationIntent::update(
        "items",
        "id = 2",
        BTreeMap::from([("label".to_owned(), "'two updated'".to_owned())]),
        1,
    );
    let preview = adapter
        .preview_mutation(update.clone(), &CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(preview.affected_rows, 1);
    assert_eq!(preview.samples.before[0].num_rows(), 1);
    assert_eq!(preview.samples.after[0].num_rows(), 1);
    let approval = adapter.approve_mutation(&preview).unwrap();
    let updated = adapter
        .commit_mutation(approval, update, &CancellationToken::new())
        .await
        .unwrap();
    assert!(updated.new_version > appended.new_version);
    assert_eq!(
        rows(&adapter).await,
        vec![
            (1, "one".to_owned()),
            (2, "two updated".to_owned()),
            (3, "three".to_owned()),
            (4, "four".to_owned()),
        ]
    );

    let delete = MutationIntent::delete("items", "id = 3", 1);
    let preview = adapter
        .preview_mutation(delete.clone(), &CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(preview.affected_rows, 1);
    assert_eq!(preview.samples.before[0].num_rows(), 1);
    assert!(preview.samples.after.is_empty());
    let approval = adapter.approve_mutation(&preview).unwrap();
    let deleted = adapter
        .commit_mutation(approval, delete, &CancellationToken::new())
        .await
        .unwrap();
    assert!(deleted.new_version > updated.new_version);
    assert_eq!(
        rows(&adapter).await,
        vec![
            (1, "one".to_owned()),
            (2, "two updated".to_owned()),
            (4, "four".to_owned()),
        ]
    );

    let restore = MutationIntent::restore("items", 1);
    let preview = adapter
        .preview_mutation(restore.clone(), &CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(preview.affected_rows, 3);
    assert_eq!(
        preview
            .samples
            .before
            .iter()
            .map(RecordBatch::num_rows)
            .sum::<usize>(),
        3
    );
    assert_eq!(
        preview
            .samples
            .after
            .iter()
            .map(RecordBatch::num_rows)
            .sum::<usize>(),
        3
    );
    let approval = adapter.approve_mutation(&preview).unwrap();
    let restored = adapter
        .commit_mutation(approval, restore, &CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(restored.old_version, deleted.new_version);
    assert!(restored.new_version > deleted.new_version);
    assert_eq!(restored.outcome, MutationOutcome::Restored);
    assert_eq!(restored.restored_version, Some(1));
    assert_eq!(rows(&adapter).await, initial);
    let versions = adapter
        .versions("items", &CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(versions.resolved_version, restored.new_version);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn raw_dataset_safe_mutation_roundtrip() {
    roundtrip(BackendKind::RawLance).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn embedded_database_safe_mutation_roundtrip() {
    roundtrip(BackendKind::EmbeddedLanceDb).await;
}

async fn rejection_guards(backend: BackendKind) {
    let fixture = fixture(backend).await;
    let adapter = writable(&fixture, backend).await;
    let before = snapshot(&fixture.root);

    let bounded = adapter
        .preview_mutation_with_options(
            MutationIntent::append(
                "items",
                vec![
                    batch(&[4], &["four"], &[0.0, 4.0], 2),
                    batch(&[5], &["five"], &[0.0, 5.0], 2),
                ],
            ),
            MutationPreviewOptions {
                sample_limit: 1,
                approval_expiry: ApprovalExpiry::NonExpiring,
            },
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(bounded.affected_rows, 2);
    assert!(bounded.samples.truncated);
    assert_eq!(
        bounded
            .samples
            .after
            .iter()
            .map(RecordBatch::num_rows)
            .sum::<usize>(),
        1
    );
    assert_eq!(snapshot(&fixture.root), before);

    let invalid_dimensions =
        MutationIntent::append("items", vec![batch(&[4], &["four"], &[4.0], 1)]);
    let error = adapter
        .preview_mutation(invalid_dimensions, &CancellationToken::new())
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        LanceError::VectorDimension {
            expected: 2,
            actual: 1,
            ..
        }
    ));
    assert_eq!(snapshot(&fixture.root), before);

    let non_finite =
        MutationIntent::append("items", vec![batch(&[4], &["four"], &[f32::NAN, 4.0], 2)]);
    let error = adapter
        .preview_mutation(non_finite, &CancellationToken::new())
        .await
        .unwrap_err();
    assert!(matches!(error, LanceError::NonFiniteDataVector { .. }));
    assert_eq!(snapshot(&fixture.root), before);

    let mut wrong_type = batch(&[4], &["four"], &[0.0, 4.0], 2);
    let columns: Vec<ArrayRef> = vec![
        Arc::new(Int64Array::from(vec![4_i64])),
        wrong_type.column(1).clone(),
        wrong_type.column(2).clone(),
    ];
    let schema = Arc::new(Schema::new(vec![
        Arc::new(Field::new("id", DataType::Int64, false)),
        wrong_type.schema().field(1).clone().into(),
        wrong_type.schema().field(2).clone().into(),
    ]));
    wrong_type = RecordBatch::try_new(schema, columns).unwrap();
    let error = adapter
        .preview_mutation(
            MutationIntent::append("items", vec![wrong_type]),
            &CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert!(matches!(error, LanceError::InvalidInput { .. }));
    assert_eq!(snapshot(&fixture.root), before);

    for predicate in ["id = 999", "id > 1"] {
        let error = adapter
            .preview_mutation(
                MutationIntent::delete("items", predicate, 1),
                &CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert!(matches!(error, LanceError::ExpectedRowCount { .. }));
        assert_eq!(snapshot(&fixture.root), before);
    }

    let error = adapter
        .preview_mutation(
            MutationIntent::delete("items", "id = 1 OR random() >= 0.0", 1),
            &CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert!(matches!(error, LanceError::InvalidInput { .. }));
    assert_eq!(snapshot(&fixture.root), before);

    let stale_intent = MutationIntent::delete("items", "id = 1", 1);
    let stale_preview = adapter
        .preview_mutation(stale_intent.clone(), &CancellationToken::new())
        .await
        .unwrap();
    let stale_approval = adapter.approve_mutation(&stale_preview).unwrap();
    let second = writable(&fixture, backend).await;
    let (_, _) = commit(
        &second,
        MutationIntent::append("items", vec![batch(&[4], &["four"], &[0.0, 4.0], 2)]),
    )
    .await;
    let error = adapter
        .commit_mutation(stale_approval, stale_intent, &CancellationToken::new())
        .await
        .unwrap_err();
    assert!(matches!(error, LanceError::StaleHead { .. }));
    assert!(rows(&second).await.iter().any(|row| row.0 == 1));

    let approved = second
        .preview_mutation(
            MutationIntent::delete("items", "id = 2", 1),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    let approval = second.approve_mutation(&approved).unwrap();
    let reader = read_only(&fixture, backend).await;
    let error = reader
        .commit_mutation(
            approval.clone(),
            MutationIntent::delete("items", "id = 2", 1),
            &CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert!(matches!(error, LanceError::MutationPermissionDenied { .. }));
    let error = reader
        .preview_mutation(
            MutationIntent::delete("items", "id = 2", 1),
            &CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert!(matches!(error, LanceError::MutationPermissionDenied { .. }));

    let error = second
        .commit_mutation(
            approval,
            MutationIntent::delete("items", "id = 3", 1),
            &CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert!(matches!(error, LanceError::InvalidApproval { .. }));
    assert!(rows(&second).await.iter().any(|row| row.0 == 2));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn raw_dataset_rejects_unsafe_mutations_without_writes() {
    rejection_guards(BackendKind::RawLance).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn embedded_database_rejects_unsafe_mutations_without_writes() {
    rejection_guards(BackendKind::EmbeddedLanceDb).await;
}

#[tokio::test]
async fn writable_open_requires_profile_opt_in_and_expiry_is_enforced() {
    let fixture = fixture(BackendKind::RawLance).await;
    let before: Snapshot = snapshot(&fixture.root);
    assert!(
        LanceAdapter::open_writable_raw(&fixture.dataset, false)
            .await
            .is_err()
    );
    assert_eq!(snapshot(&fixture.root), before);

    let adapter = writable(&fixture, BackendKind::RawLance).await;
    let preview = adapter
        .preview_mutation_with_options(
            MutationIntent::delete("items", "id = 1", 1),
            MutationPreviewOptions {
                sample_limit: 1,
                approval_expiry: ApprovalExpiry::ExpiresAfter(Duration::from_millis(1)),
            },
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(matches!(
        adapter.approve_mutation(&preview),
        Err(LanceError::ApprovalExpired { .. })
    ));
    assert_eq!(snapshot(&fixture.root), before);
}
