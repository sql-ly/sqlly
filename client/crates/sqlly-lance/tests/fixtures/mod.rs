//! A small disposable `items` table (id, label, embedding) shared by the versioning,
//! schema/merge, and maintenance tests.

use std::path::PathBuf;
use std::sync::Arc;

use arrow_array::{
    FixedSizeListArray, Float32Array, Int32Array, RecordBatch, RecordBatchIterator, StringArray,
};
use arrow_schema::{DataType, Field, Schema};
use futures::TryStreamExt;
use sqlly_lance::{BackendKind, CancellationToken, LanceAdapter, MutationIntent, ScanRequest};
use tempfile::TempDir;

pub struct Fixture {
    pub _temp: TempDir,
    pub root: PathBuf,
    pub dataset: PathBuf,
}

/// Creates `items` at version 1 with ids 1..=3.
pub async fn fixture() -> Fixture {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("db");
    std::fs::create_dir(&root).unwrap();
    let connection = lancedb::connect(root.to_str().unwrap())
        .execute()
        .await
        .unwrap();
    connection
        .create_table("items", reader(batch(&[1, 2, 3], &["one", "two", "three"])))
        .execute()
        .await
        .unwrap();
    Fixture {
        dataset: root.join("items.lance"),
        root,
        _temp: temp,
    }
}

pub fn schema() -> Arc<Schema> {
    let item = Arc::new(Field::new("item", DataType::Float32, true));
    Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int32, true),
        Field::new("label", DataType::Utf8, true),
        Field::new("embedding", DataType::FixedSizeList(item, 2), true),
    ]))
}

pub fn batch(ids: &[i32], labels: &[&str]) -> RecordBatch {
    batch_with_nullable_ids(&ids.iter().copied().map(Some).collect::<Vec<_>>(), labels)
}

pub fn batch_with_nullable_ids(ids: &[Option<i32>], labels: &[&str]) -> RecordBatch {
    let item = Arc::new(Field::new("item", DataType::Float32, true));
    let values = Float32Array::from_iter_values(
        ids.iter()
            .flat_map(|id| [id.unwrap_or(0) as f32, 1.0])
            .collect::<Vec<_>>(),
    );
    let vectors = FixedSizeListArray::try_new(item, 2, Arc::new(values), None).unwrap();
    RecordBatch::try_new(
        schema(),
        vec![
            Arc::new(Int32Array::from(ids.to_vec())),
            Arc::new(StringArray::from(
                labels.iter().map(|label| Some(*label)).collect::<Vec<_>>(),
            )),
            Arc::new(vectors),
        ],
    )
    .unwrap()
}

pub fn reader(batch: RecordBatch) -> Box<dyn arrow_array::RecordBatchReader + Send> {
    let schema = batch.schema();
    Box::new(RecordBatchIterator::new(vec![Ok(batch)], schema))
}

pub async fn writable(fixture: &Fixture, backend: BackendKind) -> LanceAdapter {
    match backend {
        BackendKind::RawLance => LanceAdapter::open_writable_raw(&fixture.dataset, true)
            .await
            .unwrap(),
        BackendKind::EmbeddedLanceDb => LanceAdapter::open_writable_embedded(&fixture.root, true)
            .await
            .unwrap(),
    }
}

pub async fn read_only(fixture: &Fixture, backend: BackendKind) -> LanceAdapter {
    match backend {
        BackendKind::RawLance => LanceAdapter::open_raw(&fixture.dataset).await.unwrap(),
        BackendKind::EmbeddedLanceDb => LanceAdapter::open_embedded(&fixture.root).await.unwrap(),
    }
}

/// Every batch of `table` at `version` (head when `None`).
pub async fn all_batches(adapter: &LanceAdapter, version: Option<u64>) -> Vec<RecordBatch> {
    let mut request = ScanRequest::new("items");
    request.version = version;
    request.limit = 10_000;
    adapter
        .scan(request, CancellationToken::new())
        .await
        .unwrap()
        .stream
        .try_collect()
        .await
        .unwrap()
}

/// Sorted `(id, label)` pairs; null labels read as "".
pub async fn rows(adapter: &LanceAdapter, version: Option<u64>) -> Vec<(Option<i32>, String)> {
    let mut rows = all_batches(adapter, version)
        .await
        .iter()
        .flat_map(|batch| {
            let ids = batch
                .column_by_name("id")
                .unwrap()
                .as_any()
                .downcast_ref::<Int32Array>()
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
                .map(move |row| {
                    (
                        (!arrow_array::Array::is_null(&ids, row)).then(|| ids.value(row)),
                        labels.value(row).to_owned(),
                    )
                })
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    rows.sort();
    rows
}

/// Previews, approves, and commits `intent`.
pub async fn commit(adapter: &LanceAdapter, intent: MutationIntent) -> sqlly_lance::CommitReceipt {
    let cancel = CancellationToken::new();
    let preview = adapter
        .preview_mutation(intent.clone(), &cancel)
        .await
        .unwrap();
    let approval = adapter.approve_mutation(&preview).unwrap();
    adapter
        .commit_mutation(approval, intent, &cancel)
        .await
        .unwrap()
}
