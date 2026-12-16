mod common;

use common::{audit, embedded_fixture, raw_fixture, snapshot};
use sqlly_lance::ddl::VectorElementType;
use sqlly_lance::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn catalog_actions_require_write_permission_and_one_time_approval() {
    let raw = raw_fixture().await;
    let raw_before = snapshot(&raw.root);
    let writable_raw = LanceAdapter::open_writable_raw(&raw.dataset, true)
        .await
        .unwrap();
    let cancel = CancellationToken::new();
    let raw_unsupported = audit(
        &raw.root,
        &raw_before,
        writable_raw.preview_catalog_action(
            CatalogIntent::CompactTable {
                table: "items".to_owned(),
            },
            &cancel,
        ),
    )
    .await
    .unwrap_err();
    assert!(matches!(
        raw_unsupported,
        LanceError::UnsupportedOperation { .. }
    ));

    let fixture = embedded_fixture().await;
    let read_only = LanceAdapter::open_embedded(&fixture.root).await.unwrap();

    let denied = read_only
        .preview_catalog_action(
            CatalogIntent::CreateTable {
                table: "created_items".to_owned(),
                columns: vec![ColumnSpec::new("id", ColumnTypeSpec::Utf8, false)],
                table_metadata: Default::default(),
            },
            &cancel,
        )
        .await
        .unwrap_err();
    assert!(matches!(
        denied,
        LanceError::MutationPermissionDenied { .. }
    ));

    let writable = LanceAdapter::open_writable_embedded(&fixture.root, true)
        .await
        .unwrap();

    let create_preview = writable
        .preview_catalog_action(
            CatalogIntent::CreateTable {
                table: "created_items".to_owned(),
                columns: vec![
                    ColumnSpec::new("doc_id", ColumnTypeSpec::Utf8, false),
                    ColumnSpec::new(
                        "vec",
                        ColumnTypeSpec::FixedFloat32Vector { dimensions: 4 },
                        false,
                    ),
                ],
                table_metadata: Default::default(),
            },
            &cancel,
        )
        .await
        .unwrap();

    let wrong_hash = writable
        .commit_catalog_action(
            ApprovedCatalogAction {
                preview_id: create_preview.preview_id,
                operation_hash: "tampered".to_owned(),
            },
            &cancel,
        )
        .await
        .unwrap_err();
    assert!(matches!(wrong_hash, LanceError::InvalidApproval { .. }));

    let receipt = writable
        .commit_catalog_action(
            ApprovedCatalogAction {
                preview_id: create_preview.preview_id,
                operation_hash: create_preview.operation_hash.clone(),
            },
            &cancel,
        )
        .await
        .unwrap();
    assert_eq!(receipt.table, "created_items");
    assert!(receipt.new_version.is_some());

    let replay = writable
        .commit_catalog_action(
            ApprovedCatalogAction {
                preview_id: create_preview.preview_id,
                operation_hash: create_preview.operation_hash,
            },
            &cancel,
        )
        .await
        .unwrap_err();
    assert!(matches!(replay, LanceError::InvalidApproval { .. }));

    let index_preview = writable
        .preview_catalog_action(
            CatalogIntent::CreateIndex {
                table: "items".to_owned(),
                column: "group_id".to_owned(),
                name: Some("items_group_btree".to_owned()),
                spec: IndexBuildSpec::BTree,
            },
            &cancel,
        )
        .await
        .unwrap();
    writable
        .commit_catalog_action(
            ApprovedCatalogAction {
                preview_id: index_preview.preview_id,
                operation_hash: index_preview.operation_hash,
            },
            &cancel,
        )
        .await
        .unwrap();

    let indexes = writable.indexes("items", None, &cancel).await.unwrap();
    assert!(
        indexes
            .indices
            .iter()
            .any(|idx| idx.name == "items_group_btree")
    );

    let compact_preview = writable
        .preview_catalog_action(
            CatalogIntent::CompactTable {
                table: "items".to_owned(),
            },
            &cancel,
        )
        .await
        .unwrap();
    writable
        .commit_catalog_action(
            ApprovedCatalogAction {
                preview_id: compact_preview.preview_id,
                operation_hash: compact_preview.operation_hash,
            },
            &cancel,
        )
        .await
        .unwrap();

    let versions = writable.versions("items", &cancel).await.unwrap();
    assert!(versions.versions.iter().any(|v| v.version == 1));

    let drop_index_preview = writable
        .preview_catalog_action(
            CatalogIntent::DropIndex {
                table: "items".to_owned(),
                index_name: "items_group_btree".to_owned(),
            },
            &cancel,
        )
        .await
        .unwrap();
    writable
        .commit_catalog_action(
            ApprovedCatalogAction {
                preview_id: drop_index_preview.preview_id,
                operation_hash: drop_index_preview.operation_hash,
            },
            &cancel,
        )
        .await
        .unwrap();

    let drop_table_preview = writable
        .preview_catalog_action(
            CatalogIntent::DropTable {
                table: "created_items".to_owned(),
            },
            &cancel,
        )
        .await
        .unwrap();
    writable
        .commit_catalog_action(
            ApprovedCatalogAction {
                preview_id: drop_table_preview.preview_id,
                operation_hash: drop_table_preview.operation_hash,
            },
            &cancel,
        )
        .await
        .unwrap();

    assert!(
        writable
            .schema("created_items", None, &cancel)
            .await
            .is_err()
    );
}

async fn create_table(
    adapter: &LanceAdapter,
    table: &str,
    columns: Vec<ColumnSpec>,
    table_metadata: std::collections::BTreeMap<String, String>,
) -> Result<CatalogReceipt> {
    let cancel = CancellationToken::new();
    let preview = adapter
        .preview_catalog_action(
            CatalogIntent::CreateTable {
                table: table.to_owned(),
                columns,
                table_metadata,
            },
            &cancel,
        )
        .await?;
    adapter
        .commit_catalog_action(
            ApprovedCatalogAction {
                preview_id: preview.preview_id,
                operation_hash: preview.operation_hash,
            },
            &cancel,
        )
        .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn create_table_writes_vector_element_types_and_metadata() {
    use std::collections::BTreeMap;

    let fixture = embedded_fixture().await;
    let writable = LanceAdapter::open_writable_embedded(&fixture.root, true)
        .await
        .unwrap();
    let metadata = BTreeMap::from([("embedding.model".to_owned(), "clip-vit".to_owned())]);
    create_table(
        &writable,
        "images",
        vec![
            ColumnSpec::new("id", ColumnTypeSpec::Int32, false),
            ColumnSpec::new("taken", ColumnTypeSpec::Date32, true),
            ColumnSpec::new(
                "embedding",
                ColumnTypeSpec::FixedVector {
                    dimensions: 3,
                    element: VectorElementType::Float16,
                },
                false,
            )
            .with_metadata(metadata.clone()),
        ],
        BTreeMap::from([("owner".to_owned(), "vision-team".to_owned())]),
    )
    .await
    .unwrap();

    let schema = writable
        .schema("images", None, &CancellationToken::new())
        .await
        .unwrap()
        .arrow_schema;
    assert_eq!(
        schema.metadata().get("owner").map(String::as_str),
        Some("vision-team")
    );
    let embedding = schema.field_with_name("embedding").unwrap();
    assert!(!embedding.is_nullable());
    assert_eq!(
        embedding
            .metadata()
            .get("embedding.model")
            .map(String::as_str),
        Some("clip-vit")
    );
    match embedding.data_type() {
        DataType::FixedSizeList(item, 3) => assert_eq!(item.data_type(), &DataType::Float16),
        other => panic!("unexpected vector type {other:?}"),
    }
    assert_eq!(
        schema.field_with_name("taken").unwrap().data_type(),
        &DataType::Date32
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn empty_schema_tables_are_created_and_invalid_specs_fail_before_writing() {
    use std::collections::BTreeMap;

    let fixture = embedded_fixture().await;
    let writable = LanceAdapter::open_writable_embedded(&fixture.root, true)
        .await
        .unwrap();
    let receipt = create_table(&writable, "blank", Vec::new(), BTreeMap::new())
        .await
        .unwrap();
    assert!(receipt.new_version.is_some());
    let schema = writable
        .schema("blank", None, &CancellationToken::new())
        .await
        .unwrap();
    assert!(schema.arrow_schema.fields().is_empty());

    let before = snapshot(&fixture.root);
    let invalid = [
        vec![ColumnSpec::new(
            "v",
            ColumnTypeSpec::FixedVector {
                dimensions: 0,
                element: VectorElementType::Float32,
            },
            false,
        )],
        vec![ColumnSpec::new(
            "v",
            ColumnTypeSpec::FixedVector {
                dimensions: 70_000,
                element: VectorElementType::UInt8,
            },
            false,
        )],
        vec![
            ColumnSpec::new("id", ColumnTypeSpec::Int64, false)
                .with_metadata(BTreeMap::from([("lance-encoding:x".into(), "y".into())])),
        ],
    ];
    for columns in invalid {
        let error = create_table(&writable, "bad", columns, BTreeMap::new())
            .await
            .unwrap_err();
        assert!(matches!(error, LanceError::InvalidInput { .. }), "{error}");
    }
    let error = create_table(
        &writable,
        "bad",
        vec![ColumnSpec::new("id", ColumnTypeSpec::Int64, false)],
        BTreeMap::from([(String::new(), "x".into())]),
    )
    .await
    .unwrap_err();
    assert!(matches!(error, LanceError::InvalidInput { .. }));
    assert_eq!(
        snapshot(&fixture.root),
        before,
        "a rejected create wrote files"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn drop_table_is_head_guarded_and_permanent() {
    let fixture = embedded_fixture().await;
    let writable = LanceAdapter::open_writable_embedded(&fixture.root, true)
        .await
        .unwrap();
    let cancel = CancellationToken::new();
    let preview = writable
        .preview_catalog_action(
            CatalogIntent::DropTable {
                table: "lookup".into(),
            },
            &cancel,
        )
        .await
        .unwrap();
    assert!(preview.observed_version.is_some());
    // Another writer moves the head between preview and commit.
    let connection = lancedb::connect(fixture.root.to_str().unwrap())
        .execute()
        .await
        .unwrap();
    let lookup = connection.open_table("lookup").execute().await.unwrap();
    lookup.delete("group_id = 1").await.unwrap();
    let stale = writable
        .commit_catalog_action(
            ApprovedCatalogAction {
                preview_id: preview.preview_id,
                operation_hash: preview.operation_hash,
            },
            &cancel,
        )
        .await
        .unwrap_err();
    assert!(matches!(stale, LanceError::StaleHead { .. }));
    assert!(
        writable.schema("lookup", None, &cancel).await.is_ok(),
        "a stale drop removed the table"
    );
}
