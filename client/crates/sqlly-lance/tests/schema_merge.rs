#[allow(dead_code)]
mod common;
#[allow(dead_code)]
mod fixtures;

use arrow_array::{Array, Int32Array, Int64Array};
use common::snapshot;
use fixtures::{
    all_batches, batch, batch_with_nullable_ids, commit, fixture, read_only, rows, writable,
};
use sqlly_lance::*;

fn field_names(adapter_batches: &[RecordBatch]) -> Vec<String> {
    adapter_batches[0]
        .schema()
        .fields()
        .iter()
        .map(|field| field.name().clone())
        .collect()
}

async fn schema_evolution(backend: BackendKind) {
    let fixture = fixture().await;
    let adapter = writable(&fixture, backend).await;
    let cancel = CancellationToken::new();

    let mixed = adapter
        .preview_mutation(
            MutationIntent::add_columns(
                "items",
                vec![
                    NewColumn::expression("id_times_ten", "CAST(id AS BIGINT) * 10"),
                    NewColumn::nulls("note", DataType::Utf8),
                ],
            ),
            &cancel,
        )
        .await
        .unwrap_err();
    assert!(matches!(mixed, LanceError::InvalidInput { .. }));

    let add = MutationIntent::add_columns(
        "items",
        vec![NewColumn::expression(
            "id_times_ten",
            "CAST(id AS BIGINT) * 10",
        )],
    );
    let preview = adapter
        .preview_mutation(add.clone(), &cancel)
        .await
        .unwrap();
    assert_eq!(preview.affected_rows, 3);
    assert!(
        preview
            .warnings
            .contains(&MutationWarning::BackfillWritesEveryRow)
    );
    let computed = preview.samples.after[0]
        .column_by_name("id_times_ten")
        .unwrap()
        .as_any()
        .downcast_ref::<Int64Array>()
        .unwrap()
        .values()
        .to_vec();
    assert_eq!(computed, vec![10, 20, 30]);
    assert!(
        preview.samples.before[0]
            .column_by_name("id_times_ten")
            .is_none()
    );
    let approval = adapter.approve_mutation(&preview).unwrap();
    let receipt = adapter
        .commit_mutation(approval, add, &cancel)
        .await
        .unwrap();
    assert_eq!(receipt.operation, MutationKind::AddColumns);
    assert_eq!((receipt.old_version, receipt.new_version), (1, 2));

    let nulls =
        MutationIntent::add_columns("items", vec![NewColumn::nulls("note", DataType::Utf8)]);
    let preview = adapter
        .preview_mutation(nulls.clone(), &cancel)
        .await
        .unwrap();
    assert_eq!(
        preview.samples.after[0]
            .column_by_name("note")
            .unwrap()
            .null_count(),
        3
    );
    let receipt = commit(&adapter, nulls).await;
    assert_eq!((receipt.old_version, receipt.new_version), (2, 3));
    let names = field_names(&all_batches(&adapter, None).await);
    assert_eq!(names, ["id", "label", "embedding", "id_times_ten", "note"]);
    assert_eq!(field_names(&all_batches(&adapter, Some(1)).await).len(), 3);

    let duplicate = adapter
        .preview_mutation(
            MutationIntent::add_columns("items", vec![NewColumn::nulls("note", DataType::Utf8)]),
            &cancel,
        )
        .await
        .unwrap_err();
    assert!(matches!(duplicate, LanceError::InvalidInput { .. }));
    let volatile = adapter
        .preview_mutation(
            MutationIntent::add_columns("items", vec![NewColumn::expression("r", "random()")]),
            &cancel,
        )
        .await
        .unwrap_err();
    assert!(matches!(volatile, LanceError::InvalidInput { .. }));

    let rename =
        MutationIntent::alter_columns("items", vec![ColumnChange::rename("note", "remark")]);
    let preview = adapter
        .preview_mutation(rename.clone(), &cancel)
        .await
        .unwrap();
    assert!(preview.samples.after[0].column_by_name("remark").is_some());
    commit(&adapter, rename).await;

    let cast = MutationIntent::alter_columns(
        "items",
        vec![ColumnChange::cast("id_times_ten", DataType::Int32)],
    );
    let preview = adapter
        .preview_mutation(cast.clone(), &cancel)
        .await
        .unwrap();
    assert!(
        preview
            .warnings
            .contains(&MutationWarning::ColumnRewritten {
                column: "id_times_ten".to_owned()
            })
    );
    let cast_sample = preview.samples.after[0]
        .column_by_name("id_times_ten")
        .unwrap()
        .as_any()
        .downcast_ref::<Int32Array>()
        .unwrap()
        .value(0);
    assert_eq!(cast_sample, 10);
    commit(&adapter, cast).await;
    for impossible in [
        ColumnChange::cast("embedding", DataType::Boolean),
        ColumnChange::cast("id_times_ten", DataType::Utf8),
    ] {
        let error = adapter
            .preview_mutation(
                MutationIntent::alter_columns("items", vec![impossible]),
                &cancel,
            )
            .await
            .unwrap_err();
        assert!(matches!(error, LanceError::InvalidInput { .. }));
    }
    let collision = adapter
        .preview_mutation(
            MutationIntent::alter_columns("items", vec![ColumnChange::rename("remark", "label")]),
            &cancel,
        )
        .await
        .unwrap_err();
    assert!(matches!(collision, LanceError::InvalidInput { .. }));

    let drop = MutationIntent::drop_columns("items", vec!["remark".to_owned()]);
    let preview = adapter
        .preview_mutation(drop.clone(), &cancel)
        .await
        .unwrap();
    assert!(preview.warnings.iter().any(|warning| matches!(
        warning,
        MutationWarning::DroppedDataRetainedUntilCleanup { .. }
    )));
    assert!(preview.samples.after[0].column_by_name("remark").is_none());
    commit(&adapter, drop).await;
    assert_eq!(
        field_names(&all_batches(&adapter, None).await),
        ["id", "label", "embedding", "id_times_ten"]
    );
    assert_eq!(
        rows(&adapter, None).await.len(),
        3,
        "rows survive schema changes"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn raw_dataset_schema_evolution() {
    schema_evolution(BackendKind::RawLance).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn embedded_table_schema_evolution() {
    schema_evolution(BackendKind::EmbeddedLanceDb).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn read_only_profiles_reject_schema_changes_merges_and_renames() {
    let fixture = fixture().await;
    let before = snapshot(&fixture.root);
    let adapter = read_only(&fixture, BackendKind::EmbeddedLanceDb).await;
    let cancel = CancellationToken::new();
    for intent in [
        MutationIntent::add_columns("items", vec![NewColumn::nulls("x", DataType::Utf8)]),
        MutationIntent::drop_columns("items", vec!["label".to_owned()]),
        MutationIntent::alter_columns("items", vec![ColumnChange::rename("label", "l")]),
        MutationIntent::merge(
            "items",
            vec![batch(&[1], &["uno"])],
            MergeOptions::upsert(vec!["id".to_owned()]),
        ),
    ] {
        let error = adapter.preview_mutation(intent, &cancel).await.unwrap_err();
        assert!(matches!(error, LanceError::MutationPermissionDenied { .. }));
    }
    assert_eq!(snapshot(&fixture.root), before);

    let writable = writable(&fixture, BackendKind::EmbeddedLanceDb).await;
    let rename = writable
        .preview_catalog_action(
            CatalogIntent::RenameTable {
                table: "items".to_owned(),
                new_name: "things".to_owned(),
            },
            &cancel,
        )
        .await
        .unwrap_err();
    let LanceError::UnsupportedOperation { reason, .. } = rename else {
        panic!("rename must be a typed unsupported operation");
    };
    assert!(reason.contains("LanceDB Embedded"));
    assert_eq!(
        writable
            .capabilities()
            .get(CapabilityKind::RenameTable)
            .unwrap()
            .state,
        CapabilityState::Unsupported
    );
}

async fn upsert(backend: BackendKind) {
    let fixture = fixture().await;
    let adapter = writable(&fixture, backend).await;
    let cancel = CancellationToken::new();
    let source = vec![batch(&[2, 4], &["TWO", "four"])];
    let intent = MutationIntent::merge(
        "items",
        source.clone(),
        MergeOptions::upsert(vec!["id".to_owned()]),
    );
    let preview = adapter
        .preview_mutation(intent.clone(), &cancel)
        .await
        .unwrap();
    let counts = preview.merge_counts.clone().unwrap();
    assert_eq!(counts.source_rows, 2);
    assert_eq!(counts.matched_keys, 1);
    assert_eq!(counts.unmatched_source_rows, 1);
    assert_eq!((counts.expected_updates, counts.expected_inserts), (1, 1));
    assert_eq!(preview.affected_rows, 2);
    assert!(
        preview
            .warnings
            .contains(&MutationWarning::UniquenessNotEnforced {
                key_columns: vec!["id".to_owned()]
            })
    );
    let approval = adapter.approve_mutation(&preview).unwrap();
    let receipt = adapter
        .commit_mutation(approval, intent, &cancel)
        .await
        .unwrap();
    assert_eq!(receipt.operation, MutationKind::Merge);
    assert_eq!(receipt.affected_rows, 2);
    assert_eq!(
        rows(&adapter, None).await,
        vec![
            (Some(1), "one".to_owned()),
            (Some(2), "TWO".to_owned()),
            (Some(3), "three".to_owned()),
            (Some(4), "four".to_owned()),
        ]
    );

    let insert_only = MutationIntent::merge(
        "items",
        vec![batch(&[1, 5], &["ignored", "five"])],
        MergeOptions {
            when_matched: MergeMatched::DoNothing,
            ..MergeOptions::upsert(vec!["id".to_owned()])
        },
    );
    let preview = adapter
        .preview_mutation(insert_only.clone(), &cancel)
        .await
        .unwrap();
    assert_eq!(
        preview
            .merge_counts
            .as_ref()
            .map(|c| (c.expected_updates, c.expected_inserts)),
        Some((0, 1))
    );
    commit(&adapter, insert_only).await;
    let current = rows(&adapter, None).await;
    assert!(current.contains(&(Some(1), "one".to_owned())));
    assert!(current.contains(&(Some(5), "five".to_owned())));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn raw_dataset_keyed_upsert() {
    upsert(BackendKind::RawLance).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn embedded_table_keyed_upsert() {
    upsert(BackendKind::EmbeddedLanceDb).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn merge_policies_for_duplicate_null_and_non_unique_keys() {
    let fixture = fixture().await;
    let adapter = writable(&fixture, BackendKind::RawLance).await;
    let cancel = CancellationToken::new();
    let keys = || vec!["id".to_owned()];

    let duplicates = vec![batch(&[2, 2, 9], &["a", "b", "c"])];
    let rejected = adapter
        .preview_mutation(
            MutationIntent::merge("items", duplicates.clone(), MergeOptions::upsert(keys())),
            &cancel,
        )
        .await
        .unwrap_err();
    assert!(matches!(rejected, LanceError::InvalidInput { .. }));
    let keep_first = MutationIntent::merge(
        "items",
        duplicates,
        MergeOptions {
            duplicate_keys: DuplicateKeyPolicy::KeepFirst,
            ..MergeOptions::upsert(keys())
        },
    );
    let preview = adapter
        .preview_mutation(keep_first.clone(), &cancel)
        .await
        .unwrap();
    let counts = preview.merge_counts.clone().unwrap();
    assert_eq!(counts.duplicate_source_rows, 1);
    assert_eq!((counts.expected_updates, counts.expected_inserts), (1, 1));
    assert!(
        preview
            .warnings
            .contains(&MutationWarning::SourceDuplicatesSkipped { rows: 1 })
    );
    commit(&adapter, keep_first).await;
    assert!(
        rows(&adapter, None)
            .await
            .contains(&(Some(2), "a".to_owned()))
    );

    let nulls = vec![batch_with_nullable_ids(
        &[None, Some(3)],
        &["orphan", "THREE"],
    )];
    let rejected = adapter
        .preview_mutation(
            MutationIntent::merge("items", nulls.clone(), MergeOptions::upsert(keys())),
            &cancel,
        )
        .await
        .unwrap_err();
    assert!(matches!(rejected, LanceError::InvalidInput { .. }));
    let as_unmatched = MutationIntent::merge(
        "items",
        nulls,
        MergeOptions {
            null_keys: NullKeyPolicy::TreatAsUnmatched,
            ..MergeOptions::upsert(keys())
        },
    );
    let preview = adapter
        .preview_mutation(as_unmatched.clone(), &cancel)
        .await
        .unwrap();
    let counts = preview.merge_counts.clone().unwrap();
    assert_eq!(counts.null_key_source_rows, 1);
    assert_eq!((counts.expected_updates, counts.expected_inserts), (1, 1));
    commit(&adapter, as_unmatched).await;
    assert!(
        rows(&adapter, None)
            .await
            .contains(&(None, "orphan".to_owned()))
    );

    commit(
        &adapter,
        MutationIntent::append("items", vec![batch(&[1], &["one again"])]),
    )
    .await;
    let not_unique = adapter
        .preview_mutation(
            MutationIntent::merge(
                "items",
                vec![batch(&[1], &["x"])],
                MergeOptions::upsert(keys()),
            ),
            &cancel,
        )
        .await
        .unwrap_err();
    let LanceError::InvalidInput { reason, .. } = not_unique else {
        panic!("expected a uniqueness rejection");
    };
    assert!(reason.contains("does not enforce key uniqueness"));
}
