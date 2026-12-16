#[allow(dead_code)]
mod common;

use arrow_array::{Array, Int32Array};
use common::embedded_fixture;
use futures::TryStreamExt;
use sqlly_lance::*;

async fn exported_ids(adapter: &LanceAdapter, scope: &ExportScope) -> (Vec<i32>, Option<u64>) {
    let source = adapter
        .open_export_source("items", None, scope, CancellationToken::new())
        .await
        .unwrap();
    let batches: Vec<RecordBatch> = source.stream.try_collect().await.unwrap();
    let mut ids = batches
        .iter()
        .flat_map(|batch| {
            let column = batch
                .column(batch.schema().index_of("id").unwrap())
                .as_any()
                .downcast_ref::<Int32Array>()
                .unwrap()
                .clone();
            (0..column.len()).map(move |row| column.value(row))
        })
        .collect::<Vec<_>>();
    ids.sort_unstable();
    (ids, source.resolved_version)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exports_read_the_table_a_filter_selected_keys_or_a_query() {
    let fixture = embedded_fixture().await;
    let adapter = LanceAdapter::open_embedded(&fixture.root).await.unwrap();

    let (all, head) = exported_ids(&adapter, &ExportScope::Table).await;
    assert_eq!(all, vec![1, 2, 3, 4, 5]);
    assert!(head.is_some());

    let (filtered, version) = exported_ids(
        &adapter,
        &ExportScope::Filter {
            predicate: "group_id = 2".into(),
        },
    )
    .await;
    assert_eq!(filtered, vec![3, 4, 5]);
    assert_eq!(version, head);

    let (selected, _) = exported_ids(
        &adapter,
        &ExportScope::Keys {
            key_column: "id".into(),
            keys: vec![ExportKey::Int(2), ExportKey::Int(5), ExportKey::Int(99)],
        },
    )
    .await;
    assert_eq!(selected, vec![2, 5]);

    let (queried, _) = exported_ids(
        &adapter,
        &ExportScope::Query {
            sql: "SELECT id, text FROM items WHERE id < 3".into(),
        },
    )
    .await;
    assert_eq!(queried, vec![1, 2]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn export_queries_must_be_one_select_over_the_table() {
    let fixture = embedded_fixture().await;
    let adapter = LanceAdapter::open_embedded(&fixture.root).await.unwrap();
    for sql in [
        "EXPLAIN SELECT * FROM items",
        "DELETE FROM items",
        "SELECT 1; SELECT 2",
        "SELECT * FROM lookup",
    ] {
        let result = adapter
            .open_export_source(
                "items",
                None,
                &ExportScope::Query { sql: sql.into() },
                CancellationToken::new(),
            )
            .await;
        assert!(result.is_err(), "`{sql}` should be refused");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn filtered_exports_write_only_the_subset_and_keep_vectors() {
    let fixture = embedded_fixture().await;
    let adapter = LanceAdapter::open_embedded(&fixture.root).await.unwrap();
    let out = tempfile::tempdir().unwrap();
    let source = adapter
        .open_export_source(
            "items",
            None,
            &ExportScope::Filter {
                predicate: "id >= 4".into(),
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let report = export_batches(
        out.path(),
        "subset.arrow",
        TransferFormat::ArrowIpc,
        source.schema.clone(),
        source.stream,
        ExportOptions::default(),
        &CancellationToken::new(),
        |_| {},
    )
    .await
    .unwrap();
    assert!(report.is_complete());
    assert_eq!(report.rows, 2);
    assert!(report.warnings.is_empty());
    let vector = source.schema.field_with_name("embedding").unwrap();
    assert!(matches!(vector.data_type(), DataType::FixedSizeList(_, 2)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn filter_scope_allows_semicolons_in_string_literals_and_rejects_multi_statements() {
    let fixture = embedded_fixture().await;
    let adapter = LanceAdapter::open_embedded(&fixture.root).await.unwrap();

    let (ids, _) = exported_ids(
        &adapter,
        &ExportScope::Filter {
            predicate: "text = 'no;match' OR id = 2".into(),
        },
    )
    .await;
    assert_eq!(ids, vec![2]);

    let injection = adapter
        .open_export_source(
            "items",
            None,
            &ExportScope::Filter {
                predicate: "1 = 1; DROP TABLE items".into(),
            },
            CancellationToken::new(),
        )
        .await;
    assert!(injection.is_err());
}
