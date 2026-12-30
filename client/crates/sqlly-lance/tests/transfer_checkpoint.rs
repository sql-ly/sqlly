#![forbid(unsafe_code)]

mod transfer_support;

use std::fs;
use std::path::Path;
use std::sync::Arc;

use arrow_array::RecordBatchIterator;
use arrow_schema::{DataType, Field, Schema, SchemaRef};
use sqlly_lance::*;
use transfer_support::*;

fn schema() -> SchemaRef {
    Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int32, false),
        Field::new("text", DataType::Utf8, true),
    ]))
}

fn reviewed(root: &Path, policy: RejectionPolicy) -> ReviewedImport {
    let inspection = inspect_import(
        root,
        "source.jsonl",
        TransferFormat::JsonLines,
        ImportInspectionOptions::default(),
        &CancellationToken::new(),
        |_| {},
    )
    .unwrap();
    let mapping = inspection.identity_mapping();
    inspection
        .review(ImportReview {
            table: "imported".to_owned(),
            schema: schema(),
            mapping,
            rejection_policy: policy,
        })
        .unwrap()
}

fn options() -> ChunkedImportOptions {
    ChunkedImportOptions {
        batch_rows: 2,
        checkpoint_rows: 2,
        ..Default::default()
    }
}

/// Runs until the first checkpoint is written, then cancels.
async fn cancelled_after_first_checkpoint(reviewed: &ReviewedImport) -> ChunkedImportReport {
    let cancellation = CancellationToken::new();
    let cancel = cancellation.clone();
    let report = start_chunked_import(reviewed, options(), &cancellation, move |update| {
        if update.batches >= 1 {
            cancel.cancel();
        }
    })
    .await
    .unwrap();
    assert_eq!(report.status, ChunkedImportStatus::Cancelled, "{report:#?}");
    assert_eq!(report.checkpoints, 1);
    assert_eq!(report.source_rows, 2);
    report
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn chunked_import_commits_checkpoints_and_publishes_a_new_dataset() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    write_jsonl(&root.join("source.jsonl"), 1..=10);
    let reviewed = reviewed(root, RejectionPolicy::RejectImport);
    let mut updates = Vec::new();
    let report = start_chunked_import(&reviewed, options(), &CancellationToken::new(), |update| {
        updates.push(update.rows)
    })
    .await
    .unwrap();
    assert_eq!(report.status, ChunkedImportStatus::Published, "{report:#?}");
    assert_eq!(report.accepted_rows, 10);
    assert_eq!(report.source_rows, 10);
    assert_eq!(report.checkpoints, 5);
    assert_eq!(report.resumed_from_rows, 0);
    assert_eq!(updates.last(), Some(&10));
    let dataset = root.canonicalize().unwrap().join("imported.lance");
    assert_eq!(report.dataset.as_deref(), Some(dataset.as_path()));
    assert_eq!(
        int32_column(&read_lance(&dataset).await, "id"),
        (1..=10).collect::<Vec<_>>()
    );
    assert!(list_partial_imports(root).unwrap().is_empty());
    assert!(entries(&root.join(IMPORT_STAGING_DIRECTORY)).is_empty());

    // A second run cannot overwrite the published dataset.
    let reviewed = self::reviewed(root, RejectionPolicy::RejectImport);
    assert!(
        start_chunked_import(&reviewed, options(), &CancellationToken::new(), |_| {})
            .await
            .is_err()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelled_import_is_listed_and_resumes_without_duplicates() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    write_jsonl(&root.join("source.jsonl"), 1..=10);
    let first =
        cancelled_after_first_checkpoint(&reviewed(root, RejectionPolicy::RejectImport)).await;
    assert!(first.dataset.is_none());
    assert!(!root.join("imported.lance").exists());

    let partial = list_partial_imports(root).unwrap();
    assert_eq!(partial.len(), 1);
    let partial = &partial[0];
    assert_eq!(partial.run_id, first.run_id);
    assert_eq!(partial.state, Some(RunState::InProgress));
    assert_eq!(partial.committed_source_rows, 2);
    assert_eq!(partial.accepted_rows, 2);
    assert!(!partial.source_changed);
    assert_eq!(
        partial.actions,
        vec![RecoveryAction::Resume, RecoveryAction::Discard]
    );

    // Resume needs a fresh inspection and the identical review.
    let resumed = resume_chunked_import(
        &reviewed(root, RejectionPolicy::RejectImport),
        &first.run_id,
        options(),
        &CancellationToken::new(),
        |_| {},
    )
    .await
    .unwrap();
    assert_eq!(
        resumed.status,
        ChunkedImportStatus::Published,
        "{resumed:#?}"
    );
    assert_eq!(resumed.resumed_from_rows, 2);
    assert_eq!(resumed.rolled_back_version, None);
    assert_eq!(resumed.accepted_rows, 10);
    let ids = int32_column(&read_lance(&root.join("imported.lance")).await, "id");
    assert_eq!(ids, (1..=10).collect::<Vec<_>>());
    assert!(list_partial_imports(root).unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_commit_without_a_checkpoint_is_rolled_back_before_resuming() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    write_jsonl(&root.join("source.jsonl"), 1..=10);
    let first =
        cancelled_after_first_checkpoint(&reviewed(root, RejectionPolicy::RejectImport)).await;
    // Simulate a crash between a chunk commit and its checkpoint write: the
    // staging dataset gains a version the checkpoint never recorded.
    let staging = root
        .join(IMPORT_STAGING_DIRECTORY)
        .join(format!("{}.lance", first.run_id));
    let mut dataset = lance::Dataset::open(staging.to_str().unwrap())
        .await
        .unwrap();
    let orphan = simple_batch(4);
    let orphan = arrow_array::RecordBatch::try_new(schema(), orphan.columns().to_vec()).unwrap();
    dataset
        .append(
            RecordBatchIterator::new(vec![Ok(orphan)].into_iter(), schema()),
            None,
        )
        .await
        .unwrap();
    let orphan_version = dataset.version().version;
    assert_eq!(Some(orphan_version - 1), first.staging_version);

    let resumed = resume_chunked_import(
        &reviewed(root, RejectionPolicy::RejectImport),
        &first.run_id,
        options(),
        &CancellationToken::new(),
        |_| {},
    )
    .await
    .unwrap();
    assert_eq!(
        resumed.status,
        ChunkedImportStatus::Published,
        "{resumed:#?}"
    );
    assert_eq!(resumed.rolled_back_version, Some(orphan_version));
    let ids = int32_column(&read_lance(&root.join("imported.lance")).await, "id");
    assert_eq!(ids, (1..=10).collect::<Vec<_>>());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn changed_source_or_review_blocks_resume_and_discard_cleans_up() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    write_jsonl(&root.join("source.jsonl"), 1..=10);
    let first =
        cancelled_after_first_checkpoint(&reviewed(root, RejectionPolicy::RejectImport)).await;

    let different_policy = reviewed(root, RejectionPolicy::QuarantineRows);
    let error = resume_chunked_import(
        &different_policy,
        &first.run_id,
        options(),
        &CancellationToken::new(),
        |_| {},
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("review differs"), "{error}");

    write_jsonl(&root.join("source.jsonl"), 1..=12);
    let partial = list_partial_imports(root).unwrap();
    assert!(partial[0].source_changed);
    assert_eq!(partial[0].actions, vec![RecoveryAction::Discard]);
    let error = resume_chunked_import(
        &reviewed(root, RejectionPolicy::RejectImport),
        &first.run_id,
        options(),
        &CancellationToken::new(),
        |_| {},
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("source changed"), "{error}");

    for bad in ["../x", "imp-../../x", "IMP-1", ""] {
        assert!(discard_partial_import(root, bad).is_err());
    }
    discard_partial_import(root, &first.run_id).unwrap();
    assert!(list_partial_imports(root).unwrap().is_empty());
    assert!(entries(&root.join(IMPORT_STAGING_DIRECTORY)).is_empty());
    assert!(discard_partial_import(root, &first.run_id).is_err());
    assert!(root.join("source.jsonl").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejected_rows_stop_the_run_or_are_quarantined() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let mut text = String::new();
    for id in 1..=8 {
        if id == 5 {
            text.push_str("{\"id\":null,\"text\":\"missing id\"}\n");
        } else {
            text.push_str(&format!("{{\"id\":{id},\"text\":\"row {id}\"}}\n"));
        }
    }
    fs::write(root.join("source.jsonl"), text).unwrap();

    let stopped = start_chunked_import(
        &reviewed(root, RejectionPolicy::RejectImport),
        options(),
        &CancellationToken::new(),
        |_| {},
    )
    .await
    .unwrap();
    assert_eq!(
        stopped.status,
        ChunkedImportStatus::Rejected,
        "{stopped:#?}"
    );
    assert_eq!(stopped.rejected_rows, 1);
    assert_eq!(stopped.rejections[0].row, 5);
    assert!(!root.join("imported.lance").exists());
    let partial = list_partial_imports(root).unwrap();
    assert_eq!(partial[0].state, Some(RunState::Failed));
    assert_eq!(partial[0].actions, vec![RecoveryAction::Discard]);
    assert!(
        resume_chunked_import(
            &reviewed(root, RejectionPolicy::RejectImport),
            &stopped.run_id,
            options(),
            &CancellationToken::new(),
            |_| {},
        )
        .await
        .is_err()
    );
    discard_partial_import(root, &stopped.run_id).unwrap();

    let quarantined = start_chunked_import(
        &reviewed(root, RejectionPolicy::QuarantineRows),
        options(),
        &CancellationToken::new(),
        |_| {},
    )
    .await
    .unwrap();
    assert_eq!(quarantined.status, ChunkedImportStatus::Published);
    assert_eq!(quarantined.accepted_rows, 7);
    assert_eq!(quarantined.rejected_rows, 1);
    assert!(
        quarantined
            .warnings
            .iter()
            .any(|warning| warning.code == "partial_import")
    );
    let ids = int32_column(&read_lance(&root.join("imported.lance")).await, "id");
    assert_eq!(ids, vec![1, 2, 3, 4, 6, 7, 8]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn chunked_options_and_row_limits_are_enforced() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    write_jsonl(&root.join("source.jsonl"), 1..=10);
    let reviewed = reviewed(root, RejectionPolicy::RejectImport);
    for invalid in [
        ChunkedImportOptions {
            checkpoint_rows: 0,
            ..options()
        },
        ChunkedImportOptions {
            batch_rows: 0,
            ..options()
        },
        ChunkedImportOptions {
            max_rows: MAX_CHUNKED_IMPORT_ROWS + 1,
            ..options()
        },
        ChunkedImportOptions {
            max_chunk_memory_bytes: 0,
            ..options()
        },
    ] {
        assert!(
            start_chunked_import(&reviewed, invalid, &CancellationToken::new(), |_| {})
                .await
                .is_err()
        );
    }
    let limited = start_chunked_import(
        &reviewed,
        ChunkedImportOptions {
            max_rows: 5,
            ..options()
        },
        &CancellationToken::new(),
        |_| {},
    )
    .await
    .unwrap();
    assert_eq!(limited.status, ChunkedImportStatus::RowLimitReached);
    assert!(!root.join("imported.lance").exists());
    assert_eq!(
        list_partial_imports(root).unwrap()[0].actions,
        vec![RecoveryAction::Discard]
    );
}

/// Finishes every chunk but finds the destination taken at publish time, so
/// the run stays `Completed` and unpublished.
async fn completed_but_unpublished(root: &Path) -> ChunkedImportReport {
    write_jsonl(&root.join("source.jsonl"), 1..=10);
    let blocker = root.join("imported.lance");
    let reviewed = reviewed(root, RejectionPolicy::RejectImport);
    let report = start_chunked_import(&reviewed, options(), &CancellationToken::new(), {
        let blocker = blocker.clone();
        move |_| {
            let _ = fs::create_dir(&blocker);
        }
    })
    .await
    .unwrap();
    assert_eq!(report.status, ChunkedImportStatus::Aborted, "{report:#?}");
    assert!(report.failure.as_deref().unwrap().contains("appeared"));
    report
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn completed_runs_publish_only_when_safe() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let report = completed_but_unpublished(root).await;
    let partial = list_partial_imports(root).unwrap();
    assert_eq!(partial[0].state, Some(RunState::Completed));
    assert_eq!(
        partial[0].actions,
        vec![RecoveryAction::Publish, RecoveryAction::Discard]
    );

    // The destination is still taken.
    let error = publish_partial_import(root, &report.run_id)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("already exists"), "{error}");
    fs::remove_dir(root.join("imported.lance")).unwrap();

    let published = publish_partial_import(root, &report.run_id).await.unwrap();
    assert_eq!(
        published,
        root.canonicalize().unwrap().join("imported.lance")
    );
    assert_eq!(
        int32_column(&read_lance(&published).await, "id"),
        (1..=10).collect::<Vec<_>>()
    );
    assert!(list_partial_imports(root).unwrap().is_empty());
    assert!(publish_partial_import(root, &report.run_id).await.is_err());
    assert!(publish_partial_import(root, "../x").await.is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn publish_refuses_in_progress_moved_or_tampered_runs() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    write_jsonl(&root.join("source.jsonl"), 1..=10);
    let cancelled =
        cancelled_after_first_checkpoint(&reviewed(root, RejectionPolicy::RejectImport)).await;
    let error = publish_partial_import(root, &cancelled.run_id)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("all committed"), "{error}");
    discard_partial_import(root, &cancelled.run_id).unwrap();

    let report = completed_but_unpublished(root).await;
    fs::remove_dir(root.join("imported.lance")).unwrap();
    let directory = root.join(IMPORT_STAGING_DIRECTORY);
    let checkpoint = directory.join(format!("{}.json", report.run_id));
    let original = fs::read_to_string(&checkpoint).unwrap();

    // A checkpoint whose table name would leave the root is refused.
    fs::write(
        &checkpoint,
        original.replace("\"table\": \"imported\"", "\"table\": \"../escaped\""),
    )
    .unwrap();
    assert!(publish_partial_import(root, &report.run_id).await.is_err());
    assert!(!temp.path().parent().unwrap().join("escaped.lance").exists());
    fs::write(&checkpoint, &original).unwrap();

    // A commit the checkpoint never recorded blocks publishing.
    let staging = directory.join(format!("{}.lance", report.run_id));
    let mut dataset = lance::Dataset::open(staging.to_str().unwrap())
        .await
        .unwrap();
    let extra =
        arrow_array::RecordBatch::try_new(schema(), simple_batch(1).columns().to_vec()).unwrap();
    dataset
        .append(
            RecordBatchIterator::new(vec![Ok(extra)].into_iter(), schema()),
            None,
        )
        .await
        .unwrap();
    let error = publish_partial_import(root, &report.run_id)
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("checkpointed version"),
        "{error}"
    );
    assert!(!root.join("imported.lance").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn parquet_chunked_import_resume_skips_committed_row_groups() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let parquet_path = root.join("multi_rg.parquet");
    // Write 3 separate row groups of 4 rows each (12 rows total).
    {
        let file = fs::File::create(&parquet_path).unwrap();
        let props = parquet::file::properties::WriterProperties::builder()
            .set_max_row_group_row_count(Some(4))
            .build();
        let mut writer =
            parquet::arrow::ArrowWriter::try_new(file, simple_schema(), Some(props)).unwrap();
        for start in [1_i32, 5, 9] {
            let batch = arrow_array::RecordBatch::try_new(
                simple_schema(),
                vec![
                    std::sync::Arc::new(arrow_array::Int32Array::from_iter_values(
                        start..start + 4,
                    )),
                    std::sync::Arc::new(arrow_array::StringArray::from_iter_values(
                        (start..start + 4).map(|i| format!("row-{i}")),
                    )),
                ],
            )
            .unwrap();
            writer.write(&batch).unwrap();
        }
        writer.close().unwrap();
    }

    let inspect_and_review = || {
        let inspection = inspect_import(
            root,
            "multi_rg.parquet",
            TransferFormat::Parquet,
            ImportInspectionOptions::default(),
            &CancellationToken::new(),
            |_| {},
        )
        .unwrap();
        inspection
            .review(ImportReview {
                table: "parquet_resumed".into(),
                schema: schema(),
                mapping: vec![
                    ImportColumnMapping {
                        source: "id".into(),
                        target: "id".into(),
                    },
                    ImportColumnMapping {
                        source: "text".into(),
                        target: "text".into(),
                    },
                ],
                rejection_policy: RejectionPolicy::RejectImport,
            })
            .unwrap()
    };

    let cancel = CancellationToken::new();
    let cancel_in_cb = cancel.clone();
    let first = start_chunked_import(
        &inspect_and_review(),
        ChunkedImportOptions {
            batch_rows: 2,
            checkpoint_rows: 6,
            ..Default::default()
        },
        &cancel,
        move |progress| {
            if progress.batches >= 1 {
                cancel_in_cb.cancel();
            }
        },
    )
    .await
    .unwrap();
    assert_eq!(first.status, ChunkedImportStatus::Cancelled);
    assert_eq!(first.accepted_rows, 6);

    let resumed = resume_chunked_import(
        &inspect_and_review(),
        &first.run_id,
        ChunkedImportOptions {
            batch_rows: 2,
            checkpoint_rows: 6,
            ..Default::default()
        },
        &CancellationToken::new(),
        |_| {},
    )
    .await
    .unwrap();
    assert_eq!(resumed.status, ChunkedImportStatus::Published);
    assert_eq!(resumed.resumed_from_rows, 6);
    assert_eq!(resumed.accepted_rows, 12);

    let batches = read_lance(&root.join("parquet_resumed.lance")).await;
    let mut ids: Vec<i32> = batches
        .iter()
        .flat_map(|batch| {
            batch
                .column(0)
                .as_any()
                .downcast_ref::<arrow_array::Int32Array>()
                .unwrap()
                .values()
                .iter()
                .copied()
        })
        .collect();
    ids.sort_unstable();
    assert_eq!(ids, (1..=12).collect::<Vec<_>>());
}

/// Regression: once vector columns were recognized, an import started before
/// that no longer matched its own review and could not be resumed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_started_with_text_vectors_resumes_with_the_text_review() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let mut csv = String::from("id,vector\n");
    for id in 1..=10 {
        csv.push_str(&format!("{id},\"[0.5, {id}]\"\n"));
    }
    std::fs::write(root.join("source.csv"), csv).unwrap();
    let review = |vectors: bool| {
        let inspection = inspect_import(
            root,
            "source.csv",
            TransferFormat::Csv,
            ImportInspectionOptions::default(),
            &CancellationToken::new(),
            |_| {},
        )
        .unwrap();
        let schema = if vectors {
            inspection
                .schema_with_vectors(&CancellationToken::new())
                .unwrap()
        } else {
            inspection.suggested_schema.clone()
        };
        let mapping = inspection.identity_mapping();
        inspection
            .review(ImportReview {
                table: "imported".to_owned(),
                schema,
                mapping,
                rejection_policy: RejectionPolicy::QuarantineRows,
            })
            .unwrap()
    };
    for vectors in [false, true] {
        let first = cancelled_after_first_checkpoint(&review(vectors)).await;
        assert!(review_matches_run(&review(vectors), &first.run_id).unwrap());
        assert!(!review_matches_run(&review(!vectors), &first.run_id).unwrap());
        let resumed = resume_chunked_import(
            &review(vectors),
            &first.run_id,
            options(),
            &CancellationToken::new(),
            |_| {},
        )
        .await
        .unwrap();
        assert_eq!(resumed.status, ChunkedImportStatus::Published);
        assert_eq!(resumed.accepted_rows, 10);
        assert_eq!(resumed.rejected_rows, 0);
        std::fs::remove_dir_all(root.join("imported.lance")).unwrap();
    }
}
