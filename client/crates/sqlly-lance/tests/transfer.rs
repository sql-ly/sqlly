#![forbid(unsafe_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use arrow_array::{
    Array, ArrayRef, BinaryArray, Decimal128Array, FixedSizeListArray, Float32Array, Int32Array,
    Int64Array, RecordBatch, RecordBatchIterator, StringArray, StructArray,
};
use arrow_schema::{DataType, Field, Fields, Schema, SchemaRef};
use futures::TryStreamExt;
use sqlly_lance::*;
use tempfile::TempDir;

struct Fixture {
    _temp: TempDir,
    root: PathBuf,
    dataset: PathBuf,
    expected: RecordBatch,
}

async fn fixture(format: TransferFormat) -> Fixture {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join(format!("{format:?}"));
    fs::create_dir(&root).unwrap();
    let expected = transfer_batch();
    create_lance_table(&root, expected.clone()).await;
    Fixture {
        dataset: root.join("items.lance"),
        root,
        _temp: temp,
        expected,
    }
}

fn transfer_batch() -> RecordBatch {
    let struct_fields = Fields::from(vec![
        Field::new("category", DataType::Utf8, true),
        Field::new("rank", DataType::Int64, true),
    ]);
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int32, false),
        Field::new("text", DataType::Utf8, true),
        Field::new("amount", DataType::Decimal128(20, 2), true),
        Field::new("payload", DataType::Binary, true),
        Field::new("attributes", DataType::Struct(struct_fields.clone()), true),
        Field::new(
            "embedding",
            DataType::FixedSizeList(Arc::new(Field::new("item", DataType::Float32, true)), 2),
            true,
        ),
    ]));
    let decimals = Decimal128Array::from(vec![Some(12_345), Some(-50), None])
        .with_precision_and_scale(20, 2)
        .unwrap();
    let payload = BinaryArray::from(vec![Some(&[0, 1, 255][..]), Some(&[][..]), None]);
    let attributes = StructArray::new(
        struct_fields,
        vec![
            Arc::new(StringArray::from(vec![Some("α"), None, Some("東京")])) as ArrayRef,
            Arc::new(Int64Array::from(vec![Some(7), Some(8), None])) as ArrayRef,
        ],
        None,
    );
    let vector_element = Arc::new(Field::new("item", DataType::Float32, true));
    let vectors = FixedSizeListArray::try_new(
        vector_element,
        2,
        Arc::new(Float32Array::from(vec![0.0, 1.0, 2.0, 3.0, 4.0, 5.0])),
        None,
    )
    .unwrap();
    RecordBatch::try_new(
        schema,
        vec![
            Arc::new(Int32Array::from(vec![1, 2, 3])),
            Arc::new(StringArray::from(vec![Some("hello 世界"), Some(""), None])),
            Arc::new(decimals),
            Arc::new(payload),
            Arc::new(attributes),
            Arc::new(vectors),
        ],
    )
    .unwrap()
}

fn simple_batch(rows: i32) -> RecordBatch {
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int32, false),
        Field::new("text", DataType::Utf8, true),
    ]));
    RecordBatch::try_new(
        schema,
        vec![
            Arc::new(Int32Array::from_iter_values(1..=rows)),
            Arc::new(StringArray::from(
                (1..=rows)
                    .map(|id| match id {
                        2 => Some("".to_owned()),
                        3 => None,
                        _ => Some(format!("row {id} 世界")),
                    })
                    .collect::<Vec<_>>(),
            )),
        ],
    )
    .unwrap()
}

async fn create_lance_table(root: &Path, batch: RecordBatch) {
    let connection = lancedb::connect(root.to_str().unwrap())
        .execute()
        .await
        .unwrap();
    connection
        .create_table("items", reader(batch))
        .execute()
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

async fn scan(adapter: &LanceAdapter) -> Vec<RecordBatch> {
    let mut request = ScanRequest::new("items");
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

fn review(
    inspection: ImportInspection,
    schema: SchemaRef,
    policy: RejectionPolicy,
) -> ReviewedImport {
    let mapping = inspection.identity_mapping();
    inspection
        .review(ImportReview {
            table: "items".to_owned(),
            schema,
            mapping,
            rejection_policy: policy,
        })
        .unwrap()
}

async fn real_lance_roundtrip(format: TransferFormat) {
    let fixture = fixture(format).await;
    let adapter = LanceAdapter::open_raw(&fixture.dataset).await.unwrap();
    let mut request = ScanRequest::new("items");
    request.limit = 10_000;
    let scan_result = adapter
        .scan(request, CancellationToken::new())
        .await
        .unwrap();
    let output = fixture.root.join(match format {
        TransferFormat::Csv => "records.csv",
        TransferFormat::JsonLines => "records.jsonl",
        TransferFormat::ArrowIpc => "records.arrow",
        TransferFormat::Parquet => "records.parquet",
    });
    let progress = AtomicUsize::new(0);
    let exported = export_batches(
        &fixture.root,
        &output,
        format,
        fixture.expected.schema(),
        scan_result.stream,
        ExportOptions {
            batch_rows: 2,
            ..Default::default()
        },
        &CancellationToken::new(),
        |_| {
            progress.fetch_add(1, Ordering::Relaxed);
        },
    )
    .await
    .unwrap();
    assert_eq!(exported.status, ExportStatus::Completed);
    assert_eq!(exported.rows, 3);
    assert_eq!(exported.batches, 2);
    assert_eq!(exported.bytes, fs::metadata(&output).unwrap().len());
    assert!(progress.load(Ordering::Relaxed) >= 2);

    let inspected = inspect_import(
        &fixture.root,
        &output,
        format,
        ImportInspectionOptions::default(),
        &CancellationToken::new(),
        |_| {},
    )
    .unwrap();
    let inspection_id = inspected.inspection_id;
    assert_eq!(inspected.sampled_rows, 3);
    let reviewed = review(
        inspected,
        fixture.expected.schema(),
        RejectionPolicy::RejectImport,
    );
    let planned = plan_import(
        &reviewed,
        ImportOptions {
            batch_rows: 2,
            ..Default::default()
        },
        &CancellationToken::new(),
        |_| {},
    )
    .unwrap();
    assert_eq!(planned.report.inspection_id, inspection_id);
    assert_eq!(planned.report.status, ImportStatus::Ready);
    assert_eq!(planned.report.accepted_rows, 3);
    assert_eq!(planned.report.rejected_rows, 0);
    let (report, intent) = planned.into_parts();
    assert!(report.is_ready());
    let intent = intent.unwrap();
    let MutationIntent::Append { table, batches } = &intent else {
        panic!("import did not produce an append")
    };
    assert_eq!(table, "items");
    let imported = arrow::compute::concat_batches(
        &fixture.expected.schema(),
        batches.iter().collect::<Vec<_>>(),
    )
    .unwrap();
    assert_eq!(
        imported, fixture.expected,
        "roundtrip changed {format:?} values"
    );

    let writable = LanceAdapter::open_writable_raw(&fixture.dataset, true)
        .await
        .unwrap();
    let preview = writable
        .preview_mutation(intent.clone(), &CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(preview.affected_rows, 3);
    let approval = writable.approve_mutation(&preview).unwrap();
    let receipt = writable
        .commit_mutation(approval, intent, &CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(receipt.affected_rows, 3);
    assert_eq!(
        scan(&writable)
            .await
            .iter()
            .map(RecordBatch::num_rows)
            .sum::<usize>(),
        6
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn json_lines_real_lance_roundtrip_preserves_arrow_values() {
    real_lance_roundtrip(TransferFormat::JsonLines).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn arrow_ipc_real_lance_roundtrip_preserves_arrow_values() {
    real_lance_roundtrip(TransferFormat::ArrowIpc).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn parquet_real_lance_roundtrip_preserves_arrow_values() {
    real_lance_roundtrip(TransferFormat::Parquet).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn csv_export_is_chunked_bounded_and_explicitly_lossy() {
    let temp = tempfile::tempdir().unwrap();
    create_lance_table(temp.path(), simple_batch(5)).await;
    let dataset = temp.path().join("items.lance");
    let adapter = LanceAdapter::open_raw(&dataset).await.unwrap();
    let mut request = ScanRequest::new("items");
    request.limit = 100;
    let scan = adapter
        .scan(request, CancellationToken::new())
        .await
        .unwrap();
    let output = temp.path().join("limited.csv");
    let report = export_batches(
        temp.path(),
        &output,
        TransferFormat::Csv,
        scan.schema,
        scan.stream,
        ExportOptions {
            max_rows: 3,
            batch_rows: 2,
            ..Default::default()
        },
        &CancellationToken::new(),
        |_| {},
    )
    .await
    .unwrap();
    assert_eq!(report.status, ExportStatus::RowLimitReached);
    assert_eq!(report.rows, 3);
    assert_eq!(report.batches, 2);
    assert!(!report.is_complete());
    assert!(
        report
            .warnings
            .iter()
            .any(|warning| warning.code == "csv_lossy")
    );
    assert!(report.warnings[0].message.contains("null and empty"));
    let text = fs::read_to_string(&output).unwrap().replace("\r\n", "\n");
    assert_eq!(text.lines().count(), 4);
    assert!(text.contains("世界"));
}

#[tokio::test]
async fn export_stops_polling_the_source_at_the_row_limit() {
    let temp = tempfile::tempdir().unwrap();
    let output = temp.path().join("streamed.jsonl");
    let schema = simple_batch(1).schema();
    let batches = futures::stream::iter(vec![
        Ok(simple_batch(5)),
        Err(LanceError::InvalidInput {
            parameter: "batches",
            reason: "stream was polled past the row limit".to_owned(),
        }),
    ]);
    let report = export_batches(
        temp.path(),
        &output,
        TransferFormat::JsonLines,
        schema,
        batches,
        ExportOptions {
            max_rows: 3,
            batch_rows: 2,
            ..Default::default()
        },
        &CancellationToken::new(),
        |_| {},
    )
    .await
    .unwrap();
    assert_eq!(report.status, ExportStatus::RowLimitReached);
    assert_eq!(report.rows, 3);
    assert_eq!(report.batches, 2);
}

#[tokio::test]
async fn export_byte_cap_and_cancellation_leave_no_published_or_temporary_file() {
    let temp = tempfile::tempdir().unwrap();
    let batch = simple_batch(20);
    let schema = batch.schema();
    let output = temp.path().join("capped.jsonl");
    let report = export_batches(
        temp.path(),
        &output,
        TransferFormat::JsonLines,
        schema.clone(),
        futures::stream::iter(vec![Ok(batch.clone())]),
        ExportOptions {
            max_bytes: 64,
            batch_rows: 2,
            ..Default::default()
        },
        &CancellationToken::new(),
        |_| {},
    )
    .await
    .unwrap();
    assert_eq!(report.status, ExportStatus::ByteLimitReached);
    assert!(report.path.is_none());
    assert!(!output.exists());
    assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 0);

    let cancelled_output = temp.path().join("cancelled.arrow");
    let cancellation = CancellationToken::new();
    cancellation.cancel();
    let report = export_batches(
        temp.path(),
        &cancelled_output,
        TransferFormat::ArrowIpc,
        schema,
        futures::stream::iter(vec![Ok(batch)]),
        ExportOptions::default(),
        &cancellation,
        |_| {},
    )
    .await
    .unwrap();
    assert_eq!(report.status, ExportStatus::Cancelled);
    assert!(report.path.is_none());
    assert!(!cancelled_output.exists());
    assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 0);
}

#[tokio::test]
async fn malformed_import_is_identified_and_has_no_partial_append() {
    let temp = tempfile::tempdir().unwrap();
    create_lance_table(temp.path(), simple_batch(2)).await;
    let dataset = temp.path().join("items.lance");
    let adapter = LanceAdapter::open_raw(&dataset).await.unwrap();
    let before = scan(&adapter)
        .await
        .iter()
        .map(RecordBatch::num_rows)
        .sum::<usize>();
    let source = temp.path().join("bad.jsonl");
    fs::write(
        &source,
        b"{\"id\":1,\"text\":\"ok\"}\n{\"id\":\"bad\",\"text\":\"no\"}\n",
    )
    .unwrap();
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int32, false),
        Field::new("text", DataType::Utf8, true),
    ]));
    let inspection = inspect_import(
        temp.path(),
        &source,
        TransferFormat::JsonLines,
        ImportInspectionOptions {
            sample_rows: 1,
            batch_rows: 1,
            ..Default::default()
        },
        &CancellationToken::new(),
        |_| {},
    )
    .unwrap();
    let id = inspection.inspection_id;
    let reviewed = review(inspection, schema, RejectionPolicy::QuarantineRows);
    let planned = plan_import(
        &reviewed,
        ImportOptions::default(),
        &CancellationToken::new(),
        |_| {},
    )
    .unwrap();
    assert_eq!(planned.report.inspection_id, id);
    assert_eq!(planned.report.status, ImportStatus::Aborted);
    assert!(planned.mutation_intent().is_none());
    assert!(
        planned
            .report
            .failure
            .as_ref()
            .unwrap()
            .contains("decoding failed")
    );
    assert!(planned.into_mutation_intent().is_err());
    assert_eq!(
        scan(&adapter)
            .await
            .iter()
            .map(RecordBatch::num_rows)
            .sum::<usize>(),
        before
    );
}

#[tokio::test]
async fn nonfinite_vectors_are_rejected_or_explicitly_quarantined() {
    let temp = tempfile::tempdir().unwrap();
    let vector_element = Arc::new(Field::new("item", DataType::Float32, true));
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int32, false),
        Field::new(
            "embedding",
            DataType::FixedSizeList(vector_element.clone(), 2),
            true,
        ),
    ]));
    let vectors = FixedSizeListArray::try_new(
        vector_element,
        2,
        Arc::new(Float32Array::from(vec![0.0, 1.0, f32::NAN, 2.0, 3.0, 4.0])),
        None,
    )
    .unwrap();
    let batch = RecordBatch::try_new(
        schema.clone(),
        vec![Arc::new(Int32Array::from(vec![1, 2, 3])), Arc::new(vectors)],
    )
    .unwrap();
    let source = temp.path().join("vectors.arrow");
    let exported = export_batches(
        temp.path(),
        &source,
        TransferFormat::ArrowIpc,
        schema.clone(),
        futures::stream::iter(vec![Ok(batch)]),
        ExportOptions::default(),
        &CancellationToken::new(),
        |_| {},
    )
    .await
    .unwrap();
    assert!(exported.is_complete());

    let inspection = inspect_import(
        temp.path(),
        &source,
        TransferFormat::ArrowIpc,
        ImportInspectionOptions::default(),
        &CancellationToken::new(),
        |_| {},
    )
    .unwrap();
    let reviewed = review(inspection, schema.clone(), RejectionPolicy::QuarantineRows);
    let planned = plan_import(
        &reviewed,
        ImportOptions::default(),
        &CancellationToken::new(),
        |_| {},
    )
    .unwrap();
    assert_eq!(planned.report.status, ImportStatus::ReadyWithRejections);
    assert_eq!(planned.report.accepted_rows, 2);
    assert_eq!(planned.report.rejected_rows, 1);
    assert_eq!(planned.report.quarantined_rows, 1);
    assert_eq!(planned.report.rejections[0].row, 2);
    assert_eq!(
        planned.report.rejections[0].column.as_deref(),
        Some("embedding")
    );
    assert_eq!(
        planned.report.rejections[0].reason,
        RejectionReason::NonFiniteVector
    );
    assert!(
        planned
            .report
            .warnings
            .iter()
            .any(|warning| warning.code == "partial_import")
    );
    let MutationIntent::Append { batches, .. } = planned.mutation_intent().unwrap() else {
        panic!("expected append")
    };
    assert_eq!(batches.iter().map(RecordBatch::num_rows).sum::<usize>(), 2);

    let inspection = inspect_import(
        temp.path(),
        &source,
        TransferFormat::ArrowIpc,
        ImportInspectionOptions::default(),
        &CancellationToken::new(),
        |_| {},
    )
    .unwrap();
    let reviewed = review(inspection, schema, RejectionPolicy::RejectImport);
    let planned = plan_import(
        &reviewed,
        ImportOptions::default(),
        &CancellationToken::new(),
        |_| {},
    )
    .unwrap();
    assert_eq!(planned.report.status, ImportStatus::Rejected);
    assert!(planned.mutation_intent().is_none());
    assert_eq!(planned.report.accepted_rows, 0);

    let inspection = inspect_import(
        temp.path(),
        &source,
        TransferFormat::ArrowIpc,
        ImportInspectionOptions::default(),
        &CancellationToken::new(),
        |_| {},
    )
    .unwrap();
    let wrong_schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int32, false),
        Field::new(
            "embedding",
            DataType::FixedSizeList(Arc::new(Field::new("item", DataType::Float32, true)), 3),
            true,
        ),
    ]));
    let mapping = inspection.identity_mapping();
    let error = inspection
        .review(ImportReview {
            table: "items".to_owned(),
            schema: wrong_schema,
            mapping,
            rejection_policy: RejectionPolicy::RejectImport,
        })
        .unwrap_err();
    assert!(matches!(
        error,
        LanceError::VectorDimension {
            expected: 3,
            actual: 2,
            ..
        }
    ));
}

#[tokio::test]
async fn import_limits_and_cancellation_never_return_an_append() {
    let temp = tempfile::tempdir().unwrap();
    let batch = simple_batch(3);
    let schema = batch.schema();
    let source = temp.path().join("rows.arrow");
    export_batches(
        temp.path(),
        &source,
        TransferFormat::ArrowIpc,
        schema.clone(),
        futures::stream::iter(vec![Ok(batch)]),
        ExportOptions::default(),
        &CancellationToken::new(),
        |_| {},
    )
    .await
    .unwrap();

    for (options, expected) in [
        (
            ImportOptions {
                max_rows: 1,
                ..Default::default()
            },
            ImportStatus::RowLimitReached,
        ),
        (
            ImportOptions {
                max_memory_bytes: 1,
                ..Default::default()
            },
            ImportStatus::MemoryLimitReached,
        ),
    ] {
        let inspection = inspect_import(
            temp.path(),
            &source,
            TransferFormat::ArrowIpc,
            ImportInspectionOptions::default(),
            &CancellationToken::new(),
            |_| {},
        )
        .unwrap();
        let reviewed = review(inspection, schema.clone(), RejectionPolicy::QuarantineRows);
        let planned = plan_import(&reviewed, options, &CancellationToken::new(), |_| {}).unwrap();
        assert_eq!(planned.report.status, expected);
        assert!(planned.mutation_intent().is_none());
    }

    let inspection = inspect_import(
        temp.path(),
        &source,
        TransferFormat::ArrowIpc,
        ImportInspectionOptions::default(),
        &CancellationToken::new(),
        |_| {},
    )
    .unwrap();
    let reviewed = review(inspection, schema, RejectionPolicy::RejectImport);
    let cancellation = CancellationToken::new();
    cancellation.cancel();
    let planned = plan_import(&reviewed, ImportOptions::default(), &cancellation, |_| {}).unwrap();
    assert_eq!(planned.report.status, ImportStatus::Cancelled);
    assert!(planned.mutation_intent().is_none());
}

#[tokio::test]
async fn paths_are_local_bounded_and_source_review_is_not_stale() {
    let temp = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let external = outside.path().join("external.csv");
    fs::write(&external, b"id\n1\n").unwrap();
    assert!(matches!(
        inspect_import(
            temp.path(),
            &external,
            TransferFormat::Csv,
            ImportInspectionOptions::default(),
            &CancellationToken::new(),
            |_| {},
        ),
        Err(LanceError::InvalidPath { .. })
    ));
    assert!(matches!(
        inspect_import(
            temp.path(),
            Path::new("https://example.com/records.csv"),
            TransferFormat::Csv,
            ImportInspectionOptions::default(),
            &CancellationToken::new(),
            |_| {},
        ),
        Err(LanceError::InvalidPath { .. })
    ));

    let source = temp.path().join("rows.csv");
    fs::write(&source, b"id\n1\n2\n").unwrap();
    assert!(matches!(
        inspect_import(
            temp.path(),
            &source,
            TransferFormat::Csv,
            ImportInspectionOptions {
                max_file_bytes: 2,
                ..Default::default()
            },
            &CancellationToken::new(),
            |_| {},
        ),
        Err(LanceError::InvalidPath { .. })
    ));
    let inspection = inspect_import(
        temp.path(),
        &source,
        TransferFormat::Csv,
        ImportInspectionOptions::default(),
        &CancellationToken::new(),
        |_| {},
    )
    .unwrap();
    let schema = Arc::new(Schema::new(vec![Field::new("id", DataType::Int64, false)]));
    let reviewed = review(inspection, schema, RejectionPolicy::RejectImport);
    fs::write(&source, b"id\n3\n").unwrap();
    assert!(matches!(
        plan_import(
            &reviewed,
            ImportOptions::default(),
            &CancellationToken::new(),
            |_| {},
        ),
        Err(LanceError::InvalidInput {
            parameter: "source",
            ..
        })
    ));

    let output = temp.path().join("rows.csv");
    let batch = simple_batch(1);
    let error = export_batches(
        temp.path(),
        &output,
        TransferFormat::Csv,
        batch.schema(),
        futures::stream::iter(vec![Ok(batch)]),
        ExportOptions::default(),
        &CancellationToken::new(),
        |_| {},
    )
    .await
    .unwrap_err();
    assert!(matches!(error, LanceError::InvalidPath { .. }));
}

#[test]
fn invalid_review_dimensions_and_limits_are_rejected_before_reading() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("rows.csv");
    fs::write(&source, b"id\n1\n").unwrap();
    let inspection = inspect_import(
        temp.path(),
        Path::new("rows.csv"),
        TransferFormat::Csv,
        ImportInspectionOptions::default(),
        &CancellationToken::new(),
        |_| {},
    )
    .unwrap();
    let schema = Arc::new(Schema::new(vec![Field::new(
        "embedding",
        DataType::FixedSizeList(Arc::new(Field::new("item", DataType::Float32, true)), 0),
        true,
    )]));
    let error = inspection
        .review(ImportReview {
            table: "items".to_owned(),
            schema,
            mapping: vec![ImportColumnMapping {
                source: "id".to_owned(),
                target: "embedding".to_owned(),
            }],
            rejection_policy: RejectionPolicy::RejectImport,
        })
        .unwrap_err();
    assert!(matches!(error, LanceError::InvalidInput { .. }));
    assert!(validate_options_are_bounded().is_err());
}

fn validate_options_are_bounded() -> Result<()> {
    let temp = tempfile::tempdir().unwrap();
    let batch = simple_batch(1);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    runtime.block_on(async {
        export_batches(
            temp.path(),
            temp.path().join("invalid.csv"),
            TransferFormat::Csv,
            batch.schema(),
            futures::stream::iter(vec![Ok(batch)]),
            ExportOptions {
                batch_rows: 0,
                ..Default::default()
            },
            &CancellationToken::new(),
            |_| {},
        )
        .await
        .map(|_| ())
    })
}

fn scored_batch() -> RecordBatch {
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int32, false),
        Field::new("text", DataType::Utf8, true),
        Field::new("_distance", DataType::Float32, true),
        Field::new("_score", DataType::Float32, true),
    ]));
    RecordBatch::try_new(
        schema,
        vec![
            Arc::new(Int32Array::from(vec![1, 2])),
            Arc::new(StringArray::from(vec![Some(""), None])),
            Arc::new(Float32Array::from(vec![0.25, 0.5])),
            Arc::new(Float32Array::from(vec![Some(1.0), None])),
        ],
    )
    .unwrap()
}

#[tokio::test]
async fn score_fields_are_kept_by_default_and_dropped_on_request() {
    let temp = tempfile::tempdir().unwrap();
    let batch = scored_batch();
    for (name, include) in [("kept.arrow", true), ("dropped.arrow", false)] {
        let report = export_batches(
            temp.path(),
            name,
            TransferFormat::ArrowIpc,
            batch.schema(),
            futures::stream::iter(vec![Ok(batch.clone())]),
            ExportOptions {
                include_score_fields: include,
                ..Default::default()
            },
            &CancellationToken::new(),
            |_| {},
        )
        .await
        .unwrap();
        assert!(report.is_complete());
        let file = fs::File::open(temp.path().join(name)).unwrap();
        let reader = arrow_ipc::reader::FileReader::try_new(file, None).unwrap();
        let names = reader
            .schema()
            .fields()
            .iter()
            .map(|field| field.name().clone())
            .collect::<Vec<_>>();
        if include {
            assert!(report.omitted_columns.is_empty());
            assert_eq!(names, ["id", "text", "_distance", "_score"]);
        } else {
            assert_eq!(report.omitted_columns, ["_distance", "_score"]);
            assert_eq!(names, ["id", "text"]);
        }
    }
    assert!(ExportOptions::default().include_score_fields);
    assert_eq!(
        SCORE_FIELD_NAMES,
        ["_distance", "_score", "_relevance_score"]
    );

    let only_scores = Arc::new(Schema::new(vec![Field::new(
        "_distance",
        DataType::Float32,
        true,
    )]));
    let error = export_batches(
        temp.path(),
        "nothing.arrow",
        TransferFormat::ArrowIpc,
        only_scores,
        futures::stream::iter(Vec::<Result<RecordBatch>>::new()),
        ExportOptions {
            include_score_fields: false,
            ..Default::default()
        },
        &CancellationToken::new(),
        |_| {},
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("no columns"), "{error}");
}

fn text_values(batches: &[RecordBatch]) -> Vec<Option<String>> {
    batches
        .iter()
        .flat_map(|batch| {
            let text = batch
                .column_by_name("text")
                .unwrap()
                .as_any()
                .downcast_ref::<StringArray>()
                .unwrap();
            (0..text.len())
                .map(|row| text.is_valid(row).then(|| text.value(row).to_owned()))
                .collect::<Vec<_>>()
        })
        .collect()
}

/// Lossless formats keep `""` and null apart; CSV cannot, and says so.
#[tokio::test]
async fn exports_preserve_null_versus_empty_string_except_csv() {
    let temp = tempfile::tempdir().unwrap();
    let batch = simple_batch(3);
    for (format, name) in [
        (TransferFormat::JsonLines, "values.jsonl"),
        (TransferFormat::ArrowIpc, "values.arrow"),
        (TransferFormat::Parquet, "values.parquet"),
        (TransferFormat::Csv, "values.csv"),
    ] {
        let report = export_batches(
            temp.path(),
            name,
            format,
            batch.schema(),
            futures::stream::iter(vec![Ok(batch.clone())]),
            ExportOptions::default(),
            &CancellationToken::new(),
            |_| {},
        )
        .await
        .unwrap();
        assert!(report.is_complete());
        let inspected = inspect_import(
            temp.path(),
            name,
            format,
            ImportInspectionOptions::default(),
            &CancellationToken::new(),
            |_| {},
        )
        .unwrap();
        let values = text_values(&inspected.sample);
        if format == TransferFormat::Csv {
            assert!(
                report
                    .warnings
                    .iter()
                    .any(|warning| warning.code == "csv_lossy")
            );
            assert_eq!(
                values[1], values[2],
                "CSV unexpectedly kept \"\" and null apart"
            );
        } else {
            assert!(report.warnings.is_empty());
            assert_eq!(
                values,
                vec![Some("row 1 世界".to_owned()), Some(String::new()), None],
                "{format:?}"
            );
        }
    }
}

/// CSV has no list cells: vectors and other nested values are written as
/// their JSON text instead of failing the whole export.
#[tokio::test]
async fn csv_export_writes_vectors_and_lists_as_json_text() {
    let temp = tempfile::tempdir().unwrap();
    let item = Arc::new(Field::new("item", DataType::Float32, true));
    let vectors = FixedSizeListArray::try_new(
        item.clone(),
        2,
        Arc::new(Float32Array::from(vec![0.25, -1.0, 0.0, 0.0, 3.5, 4.0])),
        Some(vec![true, false, true].into()),
    )
    .unwrap();
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int32, false),
        Field::new("vector", DataType::FixedSizeList(item, 2), true),
    ]));
    let batch = RecordBatch::try_new(
        schema.clone(),
        vec![
            Arc::new(Int32Array::from(vec![1, 2, 3])),
            Arc::new(vectors) as ArrayRef,
        ],
    )
    .unwrap();
    let report = export_batches(
        temp.path(),
        "vectors.csv",
        TransferFormat::Csv,
        schema,
        futures::stream::iter(vec![Ok(batch)]),
        ExportOptions::default(),
        &CancellationToken::new(),
        |_| {},
    )
    .await
    .unwrap();
    assert!(report.is_complete());
    assert_eq!(report.rows, 3);
    let text = fs::read_to_string(temp.path().join("vectors.csv"))
        .unwrap()
        .replace("\r\n", "\n");
    let lines = text.lines().collect::<Vec<_>>();
    assert_eq!(lines[0], "id,vector");
    let cell = |line: &str| -> Vec<f64> {
        let json = line
            .split_once(',')
            .unwrap()
            .1
            .trim_matches('"')
            .replace("\"\"", "\"");
        serde_json::from_str(&json).unwrap()
    };
    assert_eq!(cell(lines[1]), vec![0.25, -1.0]);
    assert_eq!(lines[2], "2,", "a null vector stays an empty cell");
    assert_eq!(cell(lines[3]), vec![3.5, 4.0]);
}

#[tokio::test]
async fn nulls_in_required_columns_are_rejected_per_row() {
    let temp = tempfile::tempdir().unwrap();
    fs::write(
        temp.path().join("rows.jsonl"),
        b"{\"id\":1,\"text\":\"a\"}\n{\"id\":null,\"text\":\"b\"}\n{\"id\":3,\"text\":null}\n",
    )
    .unwrap();
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int32, false),
        Field::new("text", DataType::Utf8, true),
    ]));
    for policy in [
        RejectionPolicy::QuarantineRows,
        RejectionPolicy::RejectImport,
    ] {
        let inspection = inspect_import(
            temp.path(),
            "rows.jsonl",
            TransferFormat::JsonLines,
            ImportInspectionOptions::default(),
            &CancellationToken::new(),
            |_| {},
        )
        .unwrap();
        let reviewed = review(inspection, schema.clone(), policy);
        let planned = plan_import(
            &reviewed,
            ImportOptions::default(),
            &CancellationToken::new(),
            |_| {},
        )
        .unwrap();
        assert_eq!(planned.report.rejected_rows, 1);
        assert_eq!(planned.report.rejections[0].row, 2);
        assert_eq!(
            planned.report.rejections[0].reason,
            RejectionReason::NullViolation
        );
        if policy == RejectionPolicy::QuarantineRows {
            assert_eq!(planned.report.status, ImportStatus::ReadyWithRejections);
            let MutationIntent::Append { batches, .. } = planned.mutation_intent().unwrap() else {
                panic!("expected an append");
            };
            assert_eq!(batches[0].schema(), schema);
            assert_eq!(batches[0].num_rows(), 2);
        } else {
            assert_eq!(planned.report.status, ImportStatus::Rejected);
            assert!(planned.mutation_intent().is_none());
        }
    }
}

fn recipe(source: DatasetFormat, target: RecipeFormat) -> TransferRecipe {
    TransferRecipe {
        columns: Some(vec!["id".to_owned(), "quote\"and\\slash\nline".to_owned()]),
        batch_rows: 512,
        ..TransferRecipe::new(source, target)
    }
}

#[test]
fn generated_transfer_code_is_versioned_escaped_and_path_free() {
    let sources = [
        DatasetFormat::Lance,
        DatasetFormat::Parquet,
        DatasetFormat::ArrowIpc,
    ];
    let targets = [
        RecipeFormat::Lance,
        RecipeFormat::Parquet,
        RecipeFormat::ArrowIpc,
        RecipeFormat::Csv,
        RecipeFormat::JsonLines,
    ];
    for source in sources {
        for target in targets {
            for language in [TransferCodeLanguage::Python, TransferCodeLanguage::Rust] {
                let recipe = recipe(source, target);
                let generated = generate_transfer_code(&recipe, language);
                if source == DatasetFormat::Lance && target == RecipeFormat::Lance {
                    assert!(generated.is_err());
                    continue;
                }
                let generated = generated.unwrap();
                let decoded: TransferRecipe = serde_json::from_str(&generated.config).unwrap();
                assert_eq!(decoded, recipe);
                assert!(generated.config.contains("\"config_version\": 1"));
                let code = &generated.code;
                assert!(code.contains("512"));
                assert!(code.contains("already exists"));
                assert!(!code.contains("/Users/") && !code.contains("://"));
                match language {
                    TransferCodeLanguage::Python => {
                        assert!(code.contains(r#""quote\"and\\slash\nline""#), "{code}");
                        assert_python_parses(code);
                    }
                    TransferCodeLanguage::Rust => {
                        assert!(code.contains(r#""quote\"and\\slash\nline""#), "{code}");
                        assert!(code.contains("lance = \"=15.0.0\""));
                        assert!(code.contains("BufWriter"), "{code}");
                        if source == DatasetFormat::Lance {
                            assert!(code.contains("scanner.project(columns)"), "{code}");
                        }
                        if source == DatasetFormat::ArrowIpc {
                            assert!(code.contains("BufReader"), "{code}");
                        }
                        assert_eq!(code.matches('{').count(), code.matches('}').count());
                    }
                }
                assert_eq!(
                    generated.warnings.is_empty(),
                    !matches!(target, RecipeFormat::Csv | RecipeFormat::JsonLines)
                );
            }
        }
    }
    let mut bad = recipe(DatasetFormat::Parquet, RecipeFormat::Lance);
    bad.config_version = 2;
    assert!(generate_transfer_code(&bad, TransferCodeLanguage::Python).is_err());
    bad.config_version = 1;
    bad.columns = Some(Vec::new());
    assert!(generate_transfer_code(&bad, TransferCodeLanguage::Rust).is_err());
    bad.columns = None;
    bad.batch_rows = 0;
    assert!(generate_transfer_code(&bad, TransferCodeLanguage::Rust).is_err());
}

/// Parses generated Python with the local interpreter when one exists; the
/// check is skipped on machines without `python3`.
fn assert_python_parses(code: &str) {
    let temp = tempfile::tempdir().unwrap();
    let script = temp.path().join("generated.py");
    fs::write(&script, code).unwrap();
    let Ok(output) = std::process::Command::new("python3")
        .args([
            "-I",
            "-c",
            "import ast, sys; ast.parse(open(sys.argv[1], encoding='utf-8').read())",
        ])
        .arg(&script)
        .output()
    else {
        return;
    };
    assert!(
        output.status.success(),
        "generated Python does not parse: {}\n{code}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[tokio::test]
async fn nested_struct_fields_map_to_top_level_columns() {
    let temp = tempfile::tempdir().unwrap();
    let batch = transfer_batch();
    let schema = batch.schema();
    let stream = futures::stream::iter(vec![Ok(batch)]);
    export_batches(
        temp.path(),
        "nested.parquet",
        TransferFormat::Parquet,
        schema,
        stream,
        ExportOptions::default(),
        &CancellationToken::new(),
        |_| {},
    )
    .await
    .unwrap();
    let inspection = inspect_import(
        temp.path(),
        "nested.parquet",
        TransferFormat::Parquet,
        ImportInspectionOptions::default(),
        &CancellationToken::new(),
        |_| {},
    )
    .unwrap();
    assert!(source_field(&inspection.source_schema, "attributes.rank").is_some());
    assert!(source_field(&inspection.source_schema, "attributes.missing").is_none());
    let target = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int32, false),
        Field::new("category", DataType::Utf8, true),
        Field::new("rank", DataType::Int64, true),
    ]));
    let mapping = |source: &str, target: &str| ImportColumnMapping {
        source: source.into(),
        target: target.into(),
    };
    let reviewed = inspection
        .review(ImportReview {
            table: "items".into(),
            schema: target.clone(),
            mapping: vec![
                mapping("id", "id"),
                mapping("attributes.category", "category"),
                mapping("attributes.rank", "rank"),
            ],
            rejection_policy: RejectionPolicy::RejectImport,
        })
        .unwrap();
    let planned = plan_import(
        &reviewed,
        ImportOptions::default(),
        &CancellationToken::new(),
        |_| {},
    )
    .unwrap();
    assert!(planned.report.is_ready(), "{:?}", planned.report.failure);
    let (_, intent) = planned.into_parts();
    let Some(MutationIntent::Append { batches, .. }) = intent else {
        panic!("nested import did not produce an append")
    };
    let imported = arrow::compute::concat_batches(&batches[0].schema(), &batches).unwrap();
    let category = imported
        .column(1)
        .as_any()
        .downcast_ref::<StringArray>()
        .unwrap();
    assert_eq!(category.value(0), "α");
    assert!(category.is_null(1));
    assert_eq!(category.value(2), "東京");
    let rank = imported
        .column(2)
        .as_any()
        .downcast_ref::<Int64Array>()
        .unwrap();
    assert_eq!(rank.value(0), 7);
    assert!(rank.is_null(2));
}

#[tokio::test]
async fn csv_export_hex_encodes_binary_columns() {
    let temp = tempfile::tempdir().unwrap();
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int32, false),
        Field::new("raw", DataType::Binary, true),
        Field::new("large", DataType::LargeBinary, true),
        Field::new("fixed", DataType::FixedSizeBinary(2), true),
    ]));
    let batch = RecordBatch::try_new(
        schema.clone(),
        vec![
            Arc::new(Int32Array::from(vec![1, 2])),
            Arc::new(BinaryArray::from(vec![
                Some(&[0x00_u8, 0xab, 0xff][..]),
                None,
            ])),
            Arc::new(arrow_array::LargeBinaryArray::from(vec![
                Some(&[0xde_u8, 0xad][..]),
                Some(&[][..]),
            ])),
            Arc::new(
                arrow_array::FixedSizeBinaryArray::try_from_sparse_iter_with_size(
                    vec![Some(&[0x01_u8, 0x0f][..]), None].into_iter(),
                    2,
                )
                .unwrap(),
            ),
        ],
    )
    .unwrap();
    let output = temp.path().join("binary.csv");
    let report = export_batches(
        temp.path(),
        &output,
        TransferFormat::Csv,
        schema,
        futures::stream::iter(vec![Ok(batch)]),
        ExportOptions::default(),
        &CancellationToken::new(),
        |_| {},
    )
    .await
    .unwrap();
    assert!(report.is_complete());
    assert_eq!(report.rows, 2);
    let text = fs::read_to_string(&output).unwrap().replace("\r\n", "\n");
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines[0], "id,raw,large,fixed");
    assert_eq!(lines[1], "1,00abff,dead,010f");
    assert_eq!(lines[2], "2,,,");
}

#[tokio::test]
async fn import_projection_pushdown_reads_only_mapped_columns() {
    let temp = tempfile::tempdir().unwrap();
    let batch = transfer_batch();
    let schema = batch.schema();
    for (format, name) in [
        (TransferFormat::Parquet, "wide.parquet"),
        (TransferFormat::ArrowIpc, "wide.arrow"),
    ] {
        export_batches(
            temp.path(),
            name,
            format,
            schema.clone(),
            futures::stream::iter(vec![Ok(batch.clone())]),
            ExportOptions::default(),
            &CancellationToken::new(),
            |_| {},
        )
        .await
        .unwrap();
        let inspection = inspect_import(
            temp.path(),
            name,
            format,
            ImportInspectionOptions::default(),
            &CancellationToken::new(),
            |_| {},
        )
        .unwrap();
        let target = Arc::new(Schema::new(vec![
            Field::new("doc_text", DataType::Utf8, true),
            Field::new("doc_id", DataType::Int32, false),
        ]));
        let reviewed = inspection
            .review(ImportReview {
                table: "narrow".into(),
                schema: target.clone(),
                mapping: vec![
                    ImportColumnMapping {
                        source: "text".into(),
                        target: "doc_text".into(),
                    },
                    ImportColumnMapping {
                        source: "id".into(),
                        target: "doc_id".into(),
                    },
                ],
                rejection_policy: RejectionPolicy::RejectImport,
            })
            .unwrap();
        let planned = plan_import(
            &reviewed,
            ImportOptions::default(),
            &CancellationToken::new(),
            |_| {},
        )
        .unwrap();
        assert!(planned.report.is_ready(), "{:?}", planned.report.failure);
        assert_eq!(planned.report.accepted_rows, 3);
        let (_, intent) = planned.into_parts();
        let Some(MutationIntent::Append { batches, .. }) = intent else {
            panic!("projected import did not produce an append");
        };
        let combined = arrow::compute::concat_batches(&target, &batches).unwrap();
        let ids = combined
            .column(1)
            .as_any()
            .downcast_ref::<Int32Array>()
            .unwrap();
        assert_eq!(ids.values(), &[1, 2, 3]);
    }
}

#[tokio::test]
async fn import_reordered_same_type_mapping_preserves_column_values() {
    let temp = tempfile::tempdir().unwrap();
    let source_schema = Arc::new(Schema::new(vec![
        Field::new("a", DataType::Int32, false),
        Field::new("b", DataType::Int32, false),
    ]));
    let batch = RecordBatch::try_new(
        source_schema.clone(),
        vec![
            Arc::new(Int32Array::from(vec![10, 20, 30])),
            Arc::new(Int32Array::from(vec![100, 200, 300])),
        ],
    )
    .unwrap();
    export_batches(
        temp.path(),
        "same_type.parquet",
        TransferFormat::Parquet,
        source_schema,
        futures::stream::iter(vec![Ok(batch)]),
        ExportOptions::default(),
        &CancellationToken::new(),
        |_| {},
    )
    .await
    .unwrap();

    let inspection = inspect_import(
        temp.path(),
        "same_type.parquet",
        TransferFormat::Parquet,
        ImportInspectionOptions::default(),
        &CancellationToken::new(),
        |_| {},
    )
    .unwrap();

    // Target schema declares (first, second) while mapping lists second before first.
    let target = Arc::new(Schema::new(vec![
        Field::new("first", DataType::Int32, false),
        Field::new("second", DataType::Int32, false),
    ]));
    let reviewed = inspection
        .review(ImportReview {
            table: "same_type_out".into(),
            schema: target.clone(),
            mapping: vec![
                ImportColumnMapping {
                    source: "b".into(),
                    target: "second".into(),
                },
                ImportColumnMapping {
                    source: "a".into(),
                    target: "first".into(),
                },
            ],
            rejection_policy: RejectionPolicy::RejectImport,
        })
        .unwrap();

    let planned = plan_import(
        &reviewed,
        ImportOptions::default(),
        &CancellationToken::new(),
        |_| {},
    )
    .unwrap();
    assert!(planned.report.is_ready(), "{:?}", planned.report.failure);
    let (_, intent) = planned.into_parts();
    let Some(MutationIntent::Append { batches, .. }) = intent else {
        panic!("expected Append intent");
    };
    let combined = arrow::compute::concat_batches(&target, &batches).unwrap();
    let first = combined
        .column(0)
        .as_any()
        .downcast_ref::<Int32Array>()
        .unwrap();
    let second = combined
        .column(1)
        .as_any()
        .downcast_ref::<Int32Array>()
        .unwrap();
    assert_eq!(first.values(), &[10, 20, 30]);
    assert_eq!(second.values(), &[100, 200, 300]);
}

#[tokio::test]
async fn import_reordered_different_type_mapping_matches_schema_order() {
    let temp = tempfile::tempdir().unwrap();
    let batch = transfer_batch();
    let schema = batch.schema();
    export_batches(
        temp.path(),
        "diff_type.parquet",
        TransferFormat::Parquet,
        schema,
        futures::stream::iter(vec![Ok(batch)]),
        ExportOptions::default(),
        &CancellationToken::new(),
        |_| {},
    )
    .await
    .unwrap();

    let inspection = inspect_import(
        temp.path(),
        "diff_type.parquet",
        TransferFormat::Parquet,
        ImportInspectionOptions::default(),
        &CancellationToken::new(),
        |_| {},
    )
    .unwrap();

    // Target schema declares (doc_id: Int32, doc_text: Utf8) while mapping lists doc_text first.
    let target = Arc::new(Schema::new(vec![
        Field::new("doc_id", DataType::Int32, false),
        Field::new("doc_text", DataType::Utf8, true),
    ]));
    let reviewed = inspection
        .review(ImportReview {
            table: "diff_type_out".into(),
            schema: target.clone(),
            mapping: vec![
                ImportColumnMapping {
                    source: "text".into(),
                    target: "doc_text".into(),
                },
                ImportColumnMapping {
                    source: "id".into(),
                    target: "doc_id".into(),
                },
            ],
            rejection_policy: RejectionPolicy::RejectImport,
        })
        .unwrap();

    let planned = plan_import(
        &reviewed,
        ImportOptions::default(),
        &CancellationToken::new(),
        |_| {},
    )
    .unwrap();
    assert!(planned.report.is_ready(), "{:?}", planned.report.failure);
    let (_, intent) = planned.into_parts();
    let Some(MutationIntent::Append { batches, .. }) = intent else {
        panic!("expected Append intent");
    };
    let combined = arrow::compute::concat_batches(&target, &batches).unwrap();
    let ids = combined
        .column(0)
        .as_any()
        .downcast_ref::<Int32Array>()
        .unwrap();
    let texts = combined
        .column(1)
        .as_any()
        .downcast_ref::<StringArray>()
        .unwrap();
    assert_eq!(ids.values(), &[1, 2, 3]);
    assert_eq!(texts.value(0), "hello 世界");
    assert_eq!(texts.value(1), "");
    assert!(texts.is_null(2));
}

#[tokio::test]
async fn import_lifts_null_child_from_nullable_struct() {
    use arrow::buffer::NullBuffer;
    use arrow_array::NullArray;

    let temp = tempfile::tempdir().unwrap();
    let struct_fields = Fields::from(vec![
        Field::new("empty", DataType::Null, true),
        Field::new("rank", DataType::Int64, true),
    ]);
    let source_schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int32, false),
        Field::new("meta", DataType::Struct(struct_fields.clone()), true),
    ]));
    let meta = StructArray::new(
        struct_fields,
        vec![
            Arc::new(NullArray::new(3)) as ArrayRef,
            Arc::new(Int64Array::from(vec![Some(1), None, Some(3)])) as ArrayRef,
        ],
        Some(NullBuffer::from(vec![true, false, true])),
    );
    let batch = RecordBatch::try_new(
        source_schema.clone(),
        vec![Arc::new(Int32Array::from(vec![1, 2, 3])), Arc::new(meta)],
    )
    .unwrap();

    export_batches(
        temp.path(),
        "null_child.arrow",
        TransferFormat::ArrowIpc,
        source_schema,
        futures::stream::iter(vec![Ok(batch)]),
        ExportOptions::default(),
        &CancellationToken::new(),
        |_| {},
    )
    .await
    .unwrap();

    let inspection = inspect_import(
        temp.path(),
        "null_child.arrow",
        TransferFormat::ArrowIpc,
        ImportInspectionOptions::default(),
        &CancellationToken::new(),
        |_| {},
    )
    .unwrap();

    let target = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int32, false),
        Field::new("empty", DataType::Null, true),
    ]));
    let reviewed = inspection
        .review(ImportReview {
            table: "lifted_null".into(),
            schema: target.clone(),
            mapping: vec![
                ImportColumnMapping {
                    source: "id".into(),
                    target: "id".into(),
                },
                ImportColumnMapping {
                    source: "meta.empty".into(),
                    target: "empty".into(),
                },
            ],
            rejection_policy: RejectionPolicy::RejectImport,
        })
        .unwrap();

    let planned = plan_import(
        &reviewed,
        ImportOptions::default(),
        &CancellationToken::new(),
        |_| {},
    )
    .unwrap();
    assert!(planned.report.is_ready(), "{:?}", planned.report.failure);
    assert_eq!(planned.report.accepted_rows, 3);
    let (_, intent) = planned.into_parts();
    let Some(MutationIntent::Append { batches, .. }) = intent else {
        panic!("expected Append intent");
    };
    let combined = arrow::compute::concat_batches(&target, &batches).unwrap();
    assert_eq!(combined.num_rows(), 3);
    assert_eq!(combined.column(1).data_type(), &DataType::Null);
    assert_eq!(combined.column(1).logical_null_count(), 3);
}

#[tokio::test]
async fn parquet_export_wide_rows_enforces_tight_max_bytes() {
    use arrow_array::LargeBinaryArray;

    let temp = tempfile::tempdir().unwrap();
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int32, false),
        Field::new("blob", DataType::LargeBinary, false),
    ]));
    // Each batch has 4 rows x 8 KiB = 32 KiB of distinct bytes so Parquet
    // cannot collapse all rows into a single dictionary entry.
    let batches_produced = Arc::new(AtomicUsize::new(0));
    let produced_counter = batches_produced.clone();
    let stream_schema = schema.clone();
    let stream = futures::stream::iter((0..200_i32).map(move |batch_idx| {
        produced_counter.fetch_add(1, Ordering::Relaxed);
        let ids = Int32Array::from(vec![
            batch_idx * 4,
            batch_idx * 4 + 1,
            batch_idx * 4 + 2,
            batch_idx * 4 + 3,
        ]);
        let row_payloads: Vec<Vec<u8>> = (0..4_i32)
            .map(|row| {
                let seed = ((batch_idx * 4 + row) as u32).wrapping_mul(31);
                (0..8192_u32)
                    .map(|i| ((i.wrapping_add(seed)) % 251) as u8)
                    .collect()
            })
            .collect();
        let blobs = LargeBinaryArray::from(
            row_payloads
                .iter()
                .map(Vec::as_slice)
                .collect::<Vec<&[u8]>>(),
        );
        Ok(
            RecordBatch::try_new(stream_schema.clone(), vec![Arc::new(ids), Arc::new(blobs)])
                .unwrap(),
        )
    }));

    let report = export_batches(
        temp.path(),
        "wide.parquet",
        TransferFormat::Parquet,
        schema,
        stream,
        ExportOptions {
            max_bytes: 16 * 1024,
            batch_rows: 4,
            parquet_compression: ParquetCompression::Uncompressed,
            ..Default::default()
        },
        &CancellationToken::new(),
        |_| {},
    )
    .await
    .unwrap();

    assert_eq!(report.status, ExportStatus::ByteLimitReached);
    assert!(!temp.path().join("wide.parquet").exists());
    // Must stop early via row-group flush rather than buffering all 200 batches.
    assert!(
        batches_produced.load(Ordering::Relaxed) < 50,
        "expected early stop on tight max_bytes, produced {} batches",
        batches_produced.load(Ordering::Relaxed)
    );
}

#[test]
fn media_folder_scan_bounds_unrecognized_entries() {
    let temp = tempfile::tempdir().unwrap();
    for i in 0..120 {
        fs::write(temp.path().join(format!("note_{i:03}.txt")), b"plain text").unwrap();
    }
    let options = MediaFolderOptions {
        max_files: 5,
        ..Default::default()
    };
    let manifest =
        scan_media_folder(temp.path(), options, &CancellationToken::new(), |_| {}).unwrap();
    assert_eq!(manifest.status, MediaScanStatus::FileLimitReached);
    assert!(manifest.entries.is_empty());
    assert!(
        manifest.quarantined <= 50,
        "expected bounded quarantine count, got {}",
        manifest.quarantined
    );
    assert!(
        manifest
            .warnings
            .iter()
            .any(|warning| warning.code == "media_scan_limit")
    );
}

fn vector_and_tags_schema() -> SchemaRef {
    let number = Arc::new(Field::new("item", DataType::Float32, true));
    let tag = Arc::new(Field::new("item", DataType::Utf8, true));
    Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int32, false),
        Field::new("vector", DataType::FixedSizeList(number, 2), true),
        Field::new("tags", DataType::List(tag), true),
    ]))
}

fn inspect_csv(root: &Path, file: &str) -> ImportInspection {
    inspect_import(
        root,
        file,
        TransferFormat::Csv,
        ImportInspectionOptions::default(),
        &CancellationToken::new(),
        |_| {},
    )
    .unwrap()
}

fn appended(planned: &PlannedImport) -> RecordBatch {
    let MutationIntent::Append { batches, .. } = planned.mutation_intent().unwrap() else {
        panic!("expected append")
    };
    arrow::compute::concat_batches(&batches[0].schema(), batches).unwrap()
}

/// Regression: a table with a vector column could be exported to CSV but the
/// file could not be imported again, because CSV holds the vector as text.
#[tokio::test]
async fn csv_vectors_and_lists_survive_export_and_import_exactly() {
    let temp = tempfile::tempdir().unwrap();
    let schema = vector_and_tags_schema();
    let DataType::FixedSizeList(item, _) = schema.field(1).data_type() else {
        unreachable!()
    };
    let vectors = FixedSizeListArray::try_new(
        item.clone(),
        2,
        Arc::new(Float32Array::from(vec![
            0.1,
            -1.0e-7,
            0.0,
            0.0,
            f32::MAX,
            f32::MIN_POSITIVE,
        ])),
        Some(vec![true, false, true].into()),
    )
    .unwrap();
    let mut tags =
        arrow_array::builder::ListBuilder::new(arrow_array::builder::StringBuilder::new());
    tags.values().append_value("a, \"b\"");
    tags.values().append_value("世界");
    tags.append(true);
    tags.append(true);
    tags.append(false);
    let batch = RecordBatch::try_new(
        schema.clone(),
        vec![
            Arc::new(Int32Array::from(vec![1, 2, 3])),
            Arc::new(vectors) as ArrayRef,
            Arc::new(tags.finish()),
        ],
    )
    .unwrap();
    export_batches(
        temp.path(),
        "items.csv",
        TransferFormat::Csv,
        schema.clone(),
        futures::stream::iter(vec![Ok(batch.clone())]),
        ExportOptions::default(),
        &CancellationToken::new(),
        |_| {},
    )
    .await
    .unwrap();

    // One row per batch, so row numbers are covered as well.
    for batch_rows in [1, 1_000] {
        let planned = plan_import(
            &review(
                inspect_csv(temp.path(), "items.csv"),
                schema.clone(),
                RejectionPolicy::RejectImport,
            ),
            ImportOptions {
                batch_rows,
                ..ImportOptions::default()
            },
            &CancellationToken::new(),
            |_| {},
        )
        .unwrap();
        assert_eq!(
            planned.report.status,
            ImportStatus::Ready,
            "{:?}",
            planned.report
        );
        assert_eq!(appended(&planned), batch);
    }
}

#[test]
fn unreadable_csv_vectors_are_rejected_by_row_with_the_reason() {
    let temp = tempfile::tempdir().unwrap();
    fs::write(
        temp.path().join("items.csv"),
        "id,vector,tags\n\
         1,\"[0.5, 1]\",\"[\"\"x\"\"]\"\n\
         2,\"[0.5]\",\n\
         3,oops,\n\
         4,\"[1e40, 0]\",\n\
         5,\"[1, NaN]\",\n\
         6,\"[1, 2]\",\"[1}\"\n\
         7,\"[1, 2]\",\"{\"\"a\"\":1}\"\n\
         8,,\n",
    )
    .unwrap();
    let schema = vector_and_tags_schema();
    let plan = |policy| {
        plan_import(
            &review(
                inspect_csv(temp.path(), "items.csv"),
                schema.clone(),
                policy,
            ),
            ImportOptions {
                batch_rows: 3,
                ..ImportOptions::default()
            },
            &CancellationToken::new(),
            |_| {},
        )
        .unwrap()
    };
    let planned = plan(RejectionPolicy::QuarantineRows);
    assert_eq!(planned.report.status, ImportStatus::ReadyWithRejections);
    let rejected = planned
        .report
        .rejections
        .iter()
        .map(|rejection| (rejection.row, rejection.column.as_deref(), rejection.reason))
        .collect::<Vec<_>>();
    assert_eq!(
        rejected,
        vec![
            (2, Some("vector"), RejectionReason::VectorDimension),
            (3, Some("vector"), RejectionReason::InvalidValue),
            (4, Some("vector"), RejectionReason::NonFiniteVector),
            (5, Some("vector"), RejectionReason::NonFiniteVector),
            (6, Some("tags"), RejectionReason::InvalidValue),
            (7, Some("tags"), RejectionReason::InvalidValue),
        ]
    );
    let accepted = appended(&planned);
    assert_eq!(accepted.num_rows(), 2);
    assert!(accepted.column(1).is_null(1), "an empty cell is null");

    let refused = plan(RejectionPolicy::RejectImport);
    assert_eq!(refused.report.status, ImportStatus::Rejected);
    assert!(refused.mutation_intent().is_none());
}

/// A new table made from a CSV gets a searchable vector column, but only when
/// every cell in the file is a number array of one length.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn csv_vector_columns_are_recognized_and_imported_in_chunks() {
    let temp = tempfile::tempdir().unwrap();
    fs::write(
        temp.path().join("new.csv"),
        "id,vector,mixed,single,note\n\
         1,\"[0.5, 1]\",\"[1, 2]\",[1],hello\n\
         2,,\"[1, 2, 3]\",[2],\"[draft]\"\n\
         3,\"[2, 3]\",,[3],\n",
    )
    .unwrap();
    let inspection = inspect_csv(temp.path(), "new.csv");
    let schema = inspection
        .schema_with_vectors(&CancellationToken::new())
        .unwrap();
    let kinds = schema
        .fields()
        .iter()
        .map(|field| matches!(field.data_type(), DataType::FixedSizeList(_, 2)))
        .collect::<Vec<_>>();
    assert_eq!(kinds, vec![false, true, false, false, false]);
    assert_eq!(
        inspection.source_schema.field(1).data_type(),
        &DataType::Utf8
    );

    let report = start_chunked_import(
        &review(inspection, schema, RejectionPolicy::RejectImport),
        ChunkedImportOptions {
            batch_rows: 2,
            checkpoint_rows: 2,
            ..Default::default()
        },
        &CancellationToken::new(),
        |_| {},
    )
    .await
    .unwrap();
    assert_eq!(report.status, ChunkedImportStatus::Published, "{report:#?}");
    assert_eq!(report.accepted_rows, 3);
    let adapter = LanceAdapter::open_raw(report.dataset.unwrap())
        .await
        .unwrap();
    let rows = scan(&adapter).await;
    assert!(matches!(
        rows[0]
            .schema()
            .field_with_name("vector")
            .unwrap()
            .data_type(),
        DataType::FixedSizeList(_, 2)
    ));
    assert_eq!(rows.iter().map(RecordBatch::num_rows).sum::<usize>(), 3);
}

/// Anything a vector column cannot hold unchanged stays text, even when it
/// first appears after the inspected sample.
#[test]
fn csv_columns_stay_text_unless_every_cell_fits_a_vector() {
    let temp = tempfile::tempdir().unwrap();
    let mut csv = String::from("late_text,late_length,ids,precise,short\n");
    for row in 0..600 {
        let late_text = if row == 500 { "n/a" } else { "\"[0.5, 1.5]\"" };
        let late_length = if row == 599 {
            "\"[0.5, 1.5, 2.5]\""
        } else {
            "\"[0.5, 1.5]\""
        };
        csv.push_str(&format!(
            "{late_text},{late_length},\"[16777217, 5]\",\"[0.12345678901, 1.0]\",\"[0.1, -2e-3]\"\n"
        ));
    }
    fs::write(temp.path().join("wide.csv"), csv).unwrap();
    let schema = inspect_csv(temp.path(), "wide.csv")
        .schema_with_vectors(&CancellationToken::new())
        .unwrap();
    let vector = |number| DataType::FixedSizeList(Arc::new(Field::new("item", number, true)), 2);
    let kinds = schema
        .fields()
        .iter()
        .map(|field| field.data_type().clone())
        .collect::<Vec<_>>();
    assert_eq!(
        kinds,
        vec![
            DataType::Utf8,
            DataType::Utf8,
            DataType::Utf8,
            vector(DataType::Float64),
            vector(DataType::Float32),
        ]
    );
}

#[test]
fn csv_structs_and_lists_reject_unknown_keys_and_numbers_out_of_range() {
    let temp = tempfile::tempdir().unwrap();
    fs::write(
        temp.path().join("items.csv"),
        "meta,scores\n\
         \"{\"\"rank\"\":1,\"\"category\"\":\"\"a\"\"}\",\"[1.5]\"\n\
         \"{\"\"rank\"\":1,\"\"catgory\"\":\"\"a\"\"}\",\"[1.5]\"\n\
         \"{\"\"rank\"\":2}\",\"[1e40]\"\n",
    )
    .unwrap();
    let schema = Arc::new(Schema::new(vec![
        Field::new(
            "meta",
            DataType::Struct(
                vec![
                    Field::new("category", DataType::Utf8, true),
                    Field::new("rank", DataType::Int32, true),
                ]
                .into(),
            ),
            true,
        ),
        Field::new(
            "scores",
            DataType::List(Arc::new(Field::new("item", DataType::Float32, true))),
            true,
        ),
    ]));
    let planned = plan_import(
        &review(
            inspect_csv(temp.path(), "items.csv"),
            schema,
            RejectionPolicy::QuarantineRows,
        ),
        ImportOptions::default(),
        &CancellationToken::new(),
        |_| {},
    )
    .unwrap();
    let rejected = planned
        .report
        .rejections
        .iter()
        .map(|rejection| (rejection.row, rejection.column.as_deref()))
        .collect::<Vec<_>>();
    assert_eq!(rejected, vec![(2, Some("meta")), (3, Some("scores"))]);
    assert_eq!(appended(&planned).num_rows(), 1);
}

/// Regression: the JSON reader cut `[1.9]` to 1 for whole numbers and dropped
/// decimals without a word, so the stored value differed from the file.
#[test]
fn csv_numbers_a_type_cannot_hold_exactly_are_rejected() {
    let list = |item: DataType| DataType::List(Arc::new(Field::new("item", item, true)));
    let whole = list(DataType::Int64);
    let price = list(DataType::Decimal128(10, 2));
    let day = list(DataType::Date32);
    let pair = DataType::Struct(vec![Field::new("a", DataType::Int64, true)].into());
    for (cell, kind, is_accepted) in [
        ("[1, -2, 9007199254740993]", &whole, true),
        ("[5.0, 1e3, null, 0.0]", &whole, true),
        ("[1.9]", &whole, false),
        ("[1e-1]", &whole, false),
        (r#"["1.9"]"#, &whole, false),
        ("[9007199254740993.0]", &whole, false),
        ("[1.99, 2, 1.500]", &price, true),
        ("[1.999]", &price, false),
        ("[1.5]", &day, false),
        (r#"["2024-01-05"]"#, &day, true),
        (r#"{"a": 1}"#, &pair, true),
        (r#"{"a": 1.5}"#, &pair, false),
        (r#"{"a": 1, "a": 2}"#, &pair, false),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let quoted = cell.replace('"', "\"\"");
        fs::write(
            temp.path().join("items.csv"),
            format!("id,cell\n1,\"{quoted}\"\n"),
        )
        .unwrap();
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, true),
            Field::new("cell", kind.clone(), true),
        ]));
        let planned = plan_import(
            &review(
                inspect_csv(temp.path(), "items.csv"),
                schema,
                RejectionPolicy::QuarantineRows,
            ),
            ImportOptions::default(),
            &CancellationToken::new(),
            |_| {},
        )
        .unwrap();
        assert_eq!(
            planned.report.rejections.is_empty(),
            is_accepted,
            "{cell} as {kind}: {:?}",
            planned.report.rejections
        );
    }
}

/// Regression: a column that is empty in the inspected rows was imported as
/// all null, although the file has values for it further down.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn csv_columns_that_start_empty_keep_their_later_values() {
    let temp = tempfile::tempdir().unwrap();
    let mut csv = String::from("id,note,vector,gap,empty\n");
    for row in 0..600 {
        csv.push_str(&match row {
            590 => format!("{row},late,\"[0.5, 1.5]\",\"[0.5, null]\",\n"),
            _ => format!("{row},,,,\n"),
        });
    }
    fs::write(temp.path().join("late.csv"), csv).unwrap();
    let inspection = inspect_csv(temp.path(), "late.csv");
    let schema = inspection
        .schema_with_vectors(&CancellationToken::new())
        .unwrap();
    assert_eq!(schema.field(1).data_type(), &DataType::Utf8);
    assert!(matches!(
        schema.field(2).data_type(),
        DataType::FixedSizeList(_, 2)
    ));
    assert_eq!(
        schema.field(3).data_type(),
        &DataType::Utf8,
        "a vector with a gap stays text"
    );
    assert_eq!(schema.field(4).data_type(), &DataType::Null);

    let report = start_chunked_import(
        &review(inspection, schema, RejectionPolicy::RejectImport),
        ChunkedImportOptions::default(),
        &CancellationToken::new(),
        |_| {},
    )
    .await
    .unwrap();
    assert_eq!(report.status, ChunkedImportStatus::Published, "{report:#?}");
    let adapter = LanceAdapter::open_raw(report.dataset.unwrap())
        .await
        .unwrap();
    let rows = scan(&adapter).await;
    for column in ["note", "vector", "gap"] {
        let values: usize = rows
            .iter()
            .map(|batch| {
                let column = batch.column_by_name(column).unwrap();
                column.len() - column.null_count()
            })
            .sum();
        assert_eq!(values, 1, "{column}");
    }
}

/// Regression: NaN was exported as null, and came back as a missing number.
#[tokio::test]
async fn csv_vectors_with_nan_are_refused_on_import_not_changed() {
    let temp = tempfile::tempdir().unwrap();
    let item = Arc::new(Field::new("item", DataType::Float32, true));
    let schema = Arc::new(Schema::new(vec![Field::new(
        "vector",
        DataType::FixedSizeList(item.clone(), 2),
        true,
    )]));
    let vectors = FixedSizeListArray::new(
        item,
        2,
        Arc::new(Float32Array::from(vec![
            0.1,
            f32::NAN,
            f32::NEG_INFINITY,
            1.0,
            0.1,
            2.0,
        ])),
        None,
    );
    let batch = RecordBatch::try_new(schema.clone(), vec![Arc::new(vectors)]).unwrap();
    export_batches(
        temp.path(),
        "items.csv",
        TransferFormat::Csv,
        schema.clone(),
        futures::stream::iter(vec![Ok(batch)]),
        ExportOptions::default(),
        &CancellationToken::new(),
        |_| {},
    )
    .await
    .unwrap();
    let text = fs::read_to_string(temp.path().join("items.csv")).unwrap();
    assert!(text.contains("[0.1,NaN]"), "{text}");
    assert!(text.contains("[-Infinity,1]"), "{text}");
    let planned = plan_import(
        &review(
            inspect_csv(temp.path(), "items.csv"),
            schema,
            RejectionPolicy::QuarantineRows,
        ),
        ImportOptions::default(),
        &CancellationToken::new(),
        |_| {},
    )
    .unwrap();
    let rejected = planned
        .report
        .rejections
        .iter()
        .map(|rejection| (rejection.row, rejection.reason))
        .collect::<Vec<_>>();
    assert_eq!(
        rejected,
        vec![
            (1, RejectionReason::NonFiniteVector),
            (2, RejectionReason::NonFiniteVector),
        ]
    );
}
