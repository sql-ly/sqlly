#![forbid(unsafe_code)]

mod transfer_support;

use std::fs;
use std::path::Path;

use arrow_array::{Array, RecordBatch};
use sqlly_lance::*;
use transfer_support::*;

async fn convert(
    root: &Path,
    source: &str,
    source_format: DatasetFormat,
    target: &str,
    target_format: DatasetFormat,
    options: ConvertOptions,
) -> Result<ConversionReport> {
    convert_dataset(
        root,
        source,
        source_format,
        target,
        target_format,
        options,
        &CancellationToken::new(),
        |_| {},
    )
    .await
}

fn small_batches() -> ConvertOptions {
    ConvertOptions {
        batch_rows: 2,
        ..Default::default()
    }
}

fn assert_validated(report: &ConversionReport) {
    assert_eq!(report.status, ConversionStatus::Validated, "{report:#?}");
    let validation = report.validation.as_ref().unwrap();
    assert!(validation.passed());
    assert!(validation.types_match);
    assert!(validation.row_count_matches);
    assert_eq!(validation.checksum_matches, Some(true));
    assert!(matches!(validation.source_checksum, RowChecksum::Sha256(_)));
    assert_eq!(validation.source_checksum, validation.output_checksum);
}

fn concat(batches: &[RecordBatch]) -> RecordBatch {
    arrow::compute::concat_batches(&batches[0].schema(), batches).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn parquet_ipc_and_lance_round_trip_values_with_validation() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let expected = rich_batch();
    write_parquet(&root.join("source.parquet"), &expected);

    let to_ipc = convert(
        root,
        "source.parquet",
        DatasetFormat::Parquet,
        "copy.arrow",
        DatasetFormat::ArrowIpc,
        small_batches(),
    )
    .await
    .unwrap();
    assert_validated(&to_ipc);
    assert_eq!(to_ipc.rows, 3);
    assert!(to_ipc.losses.is_empty(), "{:#?}", to_ipc.losses);
    assert_eq!(
        to_ipc.output.as_deref(),
        Some(root.canonicalize().unwrap().join("copy.arrow").as_path())
    );

    let to_lance = convert(
        root,
        "copy.arrow",
        DatasetFormat::ArrowIpc,
        "copy.lance",
        DatasetFormat::Lance,
        small_batches(),
    )
    .await
    .unwrap();
    assert_validated(&to_lance);
    let lance_rows = concat(&read_lance(&root.join("copy.lance")).await);
    assert_eq!(lance_rows.columns(), expected.columns());

    let back = convert(
        root,
        "copy.lance",
        DatasetFormat::Lance,
        "back.parquet",
        DatasetFormat::Parquet,
        small_batches(),
    )
    .await
    .unwrap();
    assert_validated(&back);
    assert!(back.source_version.is_some());
    let file = fs::File::open(root.join("back.parquet")).unwrap();
    let reader = parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder::try_new(file)
        .unwrap()
        .build()
        .unwrap();
    let round_tripped = concat(&reader.map(|batch| batch.unwrap()).collect::<Vec<_>>());
    assert_eq!(round_tripped.columns(), expected.columns());
    let text = round_tripped
        .column_by_name("text")
        .unwrap()
        .as_any()
        .downcast_ref::<arrow_array::StringArray>()
        .unwrap();
    assert_eq!(text.value(1), "");
    assert!(text.is_valid(1));
    assert!(text.is_null(2));

    // Lance 15 keeps schema and field metadata; the loss report is measured
    // from the reopened output, so an empty list is an observed result.
    assert!(to_lance.losses.is_empty(), "{:#?}", to_lance.losses);
    assert!(back.losses.is_empty(), "{:#?}", back.losses);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn metadata_survives_parquet_to_arrow_ipc() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    write_parquet(&root.join("source.parquet"), &rich_batch());
    let report = convert(
        root,
        "source.parquet",
        DatasetFormat::Parquet,
        "copy.arrow",
        DatasetFormat::ArrowIpc,
        ConvertOptions::default(),
    )
    .await
    .unwrap();
    assert!(report.losses.is_empty());
    let file = fs::File::open(root.join("copy.arrow")).unwrap();
    let reader = arrow_ipc::reader::FileReader::try_new(file, None).unwrap();
    let schema = reader.schema();
    assert_eq!(schema.metadata()["sqlly.fixture"], "rich");
    assert_eq!(
        schema.field_with_name("text").unwrap().metadata()["sqlly.note"],
        "document body"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lance_dataset_converts_to_arrow_ipc() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    create_lance_table(root, "items", simple_batch(5)).await;
    let report = convert(
        root,
        "items.lance",
        DatasetFormat::Lance,
        "items.arrow",
        DatasetFormat::ArrowIpc,
        small_batches(),
    )
    .await
    .unwrap();
    assert_validated(&report);
    assert_eq!(report.rows, 5);
    assert_eq!(report.source_version, Some(1));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn row_limit_and_cancellation_publish_nothing() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    write_parquet(&root.join("source.parquet"), &simple_batch(5));
    let before = entries(root);
    for (target, format) in [
        ("limited.arrow", DatasetFormat::ArrowIpc),
        ("limited.lance", DatasetFormat::Lance),
    ] {
        let report = convert(
            root,
            "source.parquet",
            DatasetFormat::Parquet,
            target,
            format,
            ConvertOptions {
                batch_rows: 2,
                max_rows: 3,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(report.status, ConversionStatus::RowLimitReached);
        assert!(report.output.is_none());
        assert!(report.validation.is_none());
        assert_eq!(entries(root), before, "{target} left files behind");

        let cancellation = CancellationToken::new();
        cancellation.cancel();
        let report = convert_dataset(
            root,
            "source.parquet",
            DatasetFormat::Parquet,
            target,
            format,
            ConvertOptions::default(),
            &cancellation,
            |_| {},
        )
        .await
        .unwrap();
        assert_eq!(report.status, ConversionStatus::Cancelled);
        assert_eq!(entries(root), before, "{target} left files behind");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn byte_limit_stops_file_output() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    // Highly repetitive text compresses well in Parquet but not in Arrow IPC.
    let repeated = RecordBatch::try_new(
        simple_schema(),
        vec![
            std::sync::Arc::new(arrow_array::Int32Array::from_iter_values(1..=2_000)),
            std::sync::Arc::new(arrow_array::StringArray::from(vec![
                Some(
                    "the same long sentence repeated in every single row"
                );
                2_000
            ])),
        ],
    )
    .unwrap();
    write_parquet(&root.join("source.parquet"), &repeated);
    let source_bytes = fs::metadata(root.join("source.parquet")).unwrap().len();
    assert!(source_bytes < 50_000);
    let report = convert(
        root,
        "source.parquet",
        DatasetFormat::Parquet,
        "small.arrow",
        DatasetFormat::ArrowIpc,
        ConvertOptions {
            max_file_bytes: source_bytes * 2,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(report.status, ConversionStatus::ByteLimitReached);
    assert!(!root.join("small.arrow").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unsafe_or_unsupported_conversions_are_refused() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    create_lance_table(root, "items", simple_batch(2)).await;
    write_parquet(&root.join("source.parquet"), &simple_batch(2));
    fs::write(root.join("taken.arrow"), b"existing").unwrap();

    let refused = [
        (
            "items.lance",
            DatasetFormat::Lance,
            "copy.lance",
            DatasetFormat::Lance,
        ),
        (
            "source.parquet",
            DatasetFormat::Parquet,
            "taken.arrow",
            DatasetFormat::ArrowIpc,
        ),
        (
            "source.parquet",
            DatasetFormat::Parquet,
            "../escape.arrow",
            DatasetFormat::ArrowIpc,
        ),
        (
            "source.parquet",
            DatasetFormat::Parquet,
            "no-suffix",
            DatasetFormat::Lance,
        ),
        (
            "../source.parquet",
            DatasetFormat::Parquet,
            "x.arrow",
            DatasetFormat::ArrowIpc,
        ),
        (
            "missing.lance",
            DatasetFormat::Lance,
            "x.arrow",
            DatasetFormat::ArrowIpc,
        ),
        (
            "s3://bucket/x.parquet",
            DatasetFormat::Parquet,
            "x.arrow",
            DatasetFormat::ArrowIpc,
        ),
    ];
    for (source, source_format, target, target_format) in refused {
        let result = convert(
            root,
            source,
            source_format,
            target,
            target_format,
            ConvertOptions::default(),
        )
        .await;
        assert!(result.is_err(), "{source} -> {target} was not refused");
    }
    assert_eq!(fs::read(root.join("taken.arrow")).unwrap(), b"existing");
    for options in [
        ConvertOptions {
            batch_rows: 0,
            ..Default::default()
        },
        ConvertOptions {
            max_rows: MAX_CONVERT_ROWS + 1,
            ..Default::default()
        },
        ConvertOptions {
            max_file_bytes: 0,
            ..Default::default()
        },
    ] {
        assert!(
            convert(
                root,
                "source.parquet",
                DatasetFormat::Parquet,
                "y.arrow",
                DatasetFormat::ArrowIpc,
                options,
            )
            .await
            .is_err()
        );
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn symlinked_lance_sources_are_refused() {
    let temp = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    create_lance_table(outside.path(), "secret", simple_batch(2)).await;
    std::os::unix::fs::symlink(
        outside.path().join("secret.lance"),
        temp.path().join("linked.lance"),
    )
    .unwrap();
    let error = convert(
        temp.path(),
        "linked.lance",
        DatasetFormat::Lance,
        "out.arrow",
        DatasetFormat::ArrowIpc,
        ConvertOptions::default(),
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("non-symlink"), "{error}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn metadata_only_validation_verifies_schema_and_row_count_without_row_checksum() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let expected = rich_batch();
    write_parquet(&root.join("source.parquet"), &expected);

    for (target, target_format) in [
        ("meta.lance", DatasetFormat::Lance),
        ("meta.arrow", DatasetFormat::ArrowIpc),
    ] {
        let report = convert(
            root,
            "source.parquet",
            DatasetFormat::Parquet,
            target,
            target_format,
            ConvertOptions {
                validation: ConvertValidationMode::MetadataOnly,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(report.status, ConversionStatus::Validated, "{report:#?}");
        assert!(report.warnings.is_empty(), "{:#?}", report.warnings);
        let validation = report.validation.as_ref().unwrap();
        assert!(validation.passed());
        assert!(validation.row_count_matches);
        assert!(validation.types_match);
        assert_eq!(validation.source_rows, 3);
        assert_eq!(validation.output_rows, 3);
        assert_eq!(validation.checksum_matches, None);
        assert!(matches!(
            validation.source_checksum,
            RowChecksum::Unavailable(_)
        ));
        assert!(matches!(
            validation.output_checksum,
            RowChecksum::Unavailable(_)
        ));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn write_batches_to_lance_publishes_directly_and_cleans_up_on_stop() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let batch = rich_batch();
    let schema = batch.schema();

    let report = write_batches_to_lance(
        root,
        "direct.lance",
        schema.clone(),
        futures::stream::iter(vec![Ok(batch.clone()), Ok(batch.clone())]),
        100,
        &CancellationToken::new(),
        |_| {},
    )
    .await
    .unwrap();
    assert!(report.is_complete());
    assert_eq!(report.rows, 6);
    assert_eq!(report.batches, 2);
    let published = report.output.unwrap();
    let rows = concat(&read_lance(&published).await);
    assert_eq!(rows.num_rows(), 6);

    // Row limit leaves nothing behind.
    let limited = write_batches_to_lance(
        root,
        "limited.lance",
        schema.clone(),
        futures::stream::iter(vec![Ok(batch.clone()), Ok(batch.clone())]),
        4,
        &CancellationToken::new(),
        |_| {},
    )
    .await
    .unwrap();
    assert_eq!(limited.status, ExportStatus::RowLimitReached);
    assert!(limited.output.is_none());
    assert!(!root.join("limited.lance").exists());

    // Cancellation leaves nothing behind.
    let cancel = CancellationToken::new();
    cancel.cancel();
    let cancelled = write_batches_to_lance(
        root,
        "cancelled.lance",
        schema,
        futures::stream::iter(vec![Ok(batch)]),
        100,
        &cancel,
        |_| {},
    )
    .await
    .unwrap();
    assert_eq!(cancelled.status, ExportStatus::Cancelled);
    assert!(cancelled.output.is_none());
    assert!(!root.join("cancelled.lance").exists());
}
