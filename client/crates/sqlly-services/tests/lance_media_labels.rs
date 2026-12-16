#![cfg(not(target_arch = "wasm32"))]

//! Label correction from the media review queue: the intent built from
//! selected ids goes through preview, approval and commit on a writable
//! fixture, and only the selected rows change.

use std::sync::Arc;

use arrow_array::{RecordBatch, RecordBatchIterator, RecordBatchReader, StringArray};
use arrow_schema::{DataType, Field, Schema};
use futures::TryStreamExt;
use sqlly_lance::mutation::{ApprovalExpiry, MutationPreviewOptions};
use sqlly_lance::{CancellationToken, LanceAdapter, LanceError, ScanRequest};
use sqlly_services::media_lab::{
    IdLiteralKind, LabelChange, LabelCorrectionRequest, label_changes, label_update_intent,
};

fn reader(batch: RecordBatch) -> Box<dyn RecordBatchReader + Send> {
    let schema = batch.schema();
    Box::new(RecordBatchIterator::new(
        vec![Ok(batch)].into_iter(),
        schema,
    ))
}

async fn labels(adapter: &LanceAdapter) -> Vec<(String, String)> {
    let mut request = ScanRequest::new("media");
    request.limit = 100;
    let result = adapter
        .scan(request, CancellationToken::new())
        .await
        .unwrap();
    let batches: Vec<RecordBatch> = result.stream.try_collect().await.unwrap();
    let mut rows: Vec<(String, String)> = batches
        .iter()
        .flat_map(|batch| {
            let ids = batch
                .column_by_name("item_id")
                .unwrap()
                .as_any()
                .downcast_ref::<StringArray>()
                .unwrap()
                .clone();
            let labels = batch
                .column_by_name("label")
                .unwrap()
                .as_any()
                .downcast_ref::<StringArray>()
                .unwrap()
                .clone();
            (0..batch.num_rows())
                .map(move |row| (ids.value(row).to_owned(), labels.value(row).to_owned()))
        })
        .collect();
    rows.sort();
    rows
}

fn options() -> MutationPreviewOptions {
    MutationPreviewOptions {
        sample_limit: 50,
        approval_expiry: ApprovalExpiry::NonExpiring,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn label_correction_previews_and_commits_only_selected_rows() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let conn = lancedb::connect(root.to_str().unwrap())
        .execute()
        .await
        .unwrap();
    let schema = Arc::new(Schema::new(vec![
        Field::new("item_id", DataType::Utf8, false),
        Field::new("label", DataType::Utf8, false),
    ]));
    let batch = RecordBatch::try_new(
        schema,
        vec![
            Arc::new(StringArray::from(vec!["m1", "m2", "o'brien", "m4"])),
            Arc::new(StringArray::from(vec!["bag", "bag", "shoe", "hat"])),
        ],
    )
    .unwrap();
    conn.create_table("media", reader(batch))
        .execute()
        .await
        .unwrap();
    let adapter = LanceAdapter::open_writable_embedded(root, true)
        .await
        .unwrap();
    let cancel = CancellationToken::new();

    let request = LabelCorrectionRequest {
        table: "media".into(),
        id_column: "item_id".into(),
        id_kind: IdLiteralKind::Text,
        label_column: "label".into(),
        new_label: "boot's".into(),
        ids: vec!["o'brien".into(), "m2".into(), "o'brien".into()],
    };
    let intent = label_update_intent(&request).unwrap();
    let preview = adapter
        .preview_mutation_with_options(intent.clone(), options(), &cancel)
        .await
        .unwrap();
    assert_eq!(preview.affected_rows, 2);
    let mut changes = label_changes(
        &preview.samples.before,
        &preview.samples.after,
        "item_id",
        "label",
    );
    changes.sort_by(|left, right| left.id.cmp(&right.id));
    assert_eq!(
        changes,
        vec![
            LabelChange {
                id: "m2".into(),
                before: Some("bag".into()),
                after: Some("boot's".into()),
            },
            LabelChange {
                id: "o'brien".into(),
                before: Some("shoe".into()),
                after: Some("boot's".into()),
            },
        ]
    );
    // Previewing wrote nothing.
    assert_eq!(
        labels(&adapter).await,
        vec![
            ("m1".to_owned(), "bag".to_owned()),
            ("m2".to_owned(), "bag".to_owned()),
            ("m4".to_owned(), "hat".to_owned()),
            ("o'brien".to_owned(), "shoe".to_owned()),
        ]
    );

    let approval = adapter.approve_mutation(&preview).unwrap();
    let receipt = adapter
        .commit_mutation(approval, intent, &cancel)
        .await
        .unwrap();
    assert_eq!(receipt.affected_rows, 2);
    assert!(receipt.new_version > receipt.old_version);
    assert_eq!(
        labels(&adapter).await,
        vec![
            ("m1".to_owned(), "bag".to_owned()),
            ("m2".to_owned(), "boot's".to_owned()),
            ("m4".to_owned(), "hat".to_owned()),
            ("o'brien".to_owned(), "boot's".to_owned()),
        ]
    );

    // A preview taken before another write cannot be committed afterwards.
    let first = label_update_intent(&LabelCorrectionRequest {
        ids: vec!["m1".into()],
        new_label: "tote".into(),
        ..request.clone()
    })
    .unwrap();
    let stale_preview = adapter
        .preview_mutation_with_options(first.clone(), options(), &cancel)
        .await
        .unwrap();
    let other = label_update_intent(&LabelCorrectionRequest {
        ids: vec!["m4".into()],
        new_label: "cap".into(),
        ..request.clone()
    })
    .unwrap();
    let other_preview = adapter
        .preview_mutation_with_options(other.clone(), options(), &cancel)
        .await
        .unwrap();
    let other_approval = adapter.approve_mutation(&other_preview).unwrap();
    adapter
        .commit_mutation(other_approval, other, &cancel)
        .await
        .unwrap();
    let stale_approval = adapter.approve_mutation(&stale_preview).unwrap();
    let stale = adapter
        .commit_mutation(stale_approval, first, &cancel)
        .await
        .unwrap_err();
    assert!(
        matches!(stale, LanceError::StaleHead { .. }),
        "unexpected error: {stale:?}"
    );
    assert_eq!(
        labels(&adapter).await[0],
        ("m1".to_owned(), "bag".to_owned())
    );

    // Ids that match fewer rows than selected are rejected at preview.
    let missing = label_update_intent(&LabelCorrectionRequest {
        ids: vec!["m1".into(), "not-there".into()],
        ..request
    })
    .unwrap();
    let error = adapter
        .preview_mutation_with_options(missing, options(), &cancel)
        .await
        .unwrap_err();
    assert!(
        matches!(error, LanceError::ExpectedRowCount { .. }),
        "unexpected error: {error:?}"
    );
}
