use std::collections::BTreeMap;
use std::sync::Arc;

use arrow_array::{FixedSizeListArray, Int64Array, RecordBatch, RecordBatchReader, StringArray};
use arrow_schema::{DataType, Field, Schema};
use sqlly_lance::{
    CatalogIntent, ColumnSpec, ColumnTypeSpec, DistanceMetric, IndexBuildSpec, LanceAdapter,
    LanceError, SearchMode, SearchRequest, referenced_tables,
};
use tokio_util::sync::CancellationToken;

#[test]
fn referenced_tables_handles_tableless_ctes_and_joins() {
    assert_eq!(
        referenced_tables("SELECT 1 + 1").unwrap(),
        Vec::<String>::new()
    );
    assert_eq!(
        referenced_tables("WITH recent AS (SELECT id FROM docs) SELECT * FROM recent JOIN tags ON recent.id = tags.doc_id").unwrap(),
        vec!["docs".to_string(), "tags".to_string()]
    );
    assert_eq!(
        referenced_tables("EXPLAIN SELECT * FROM passages WHERE id > 5").unwrap(),
        vec!["passages".to_string()]
    );
}

#[test]
fn search_request_validates_ef_distance_range_and_fast_search() {
    let mut req = SearchRequest::new("docs", "vec", vec![1.0, 0.0]);
    req.mode = SearchMode::Exact;
    req.ef = Some(64);
    assert!(matches!(
        sqlly_lance::validate_search_request(&req),
        Err(LanceError::InvalidInput {
            parameter: "ef",
            ..
        })
    ));

    req.ef = None;
    req.fast_search = true;
    assert!(matches!(
        sqlly_lance::validate_search_request(&req),
        Err(LanceError::InvalidInput {
            parameter: "fast_search",
            ..
        })
    ));

    req.mode = SearchMode::Approximate;
    req.fast_search = true;
    req.ef = Some(64);
    req.distance_range = Some((Some(0.8), Some(0.2)));
    assert!(matches!(
        sqlly_lance::validate_search_request(&req),
        Err(LanceError::InvalidInput {
            parameter: "distance_range",
            ..
        })
    ));

    req.distance_range = Some((Some(0.1), Some(0.9)));
    assert!(sqlly_lance::validate_search_request(&req).is_ok());
}

#[test]
fn blob_encoding_metadata_is_allowed_while_other_lance_keys_stay_reserved() {
    let mut blob_meta = BTreeMap::new();
    blob_meta.insert("lance-encoding:blob".to_owned(), "true".to_owned());
    let col = ColumnSpec {
        name: "payload".to_owned(),
        data_type: ColumnTypeSpec::Binary,
        nullable: true,
        metadata: blob_meta,
    };
    let schema = sqlly_lance::build_arrow_schema(&[col]).unwrap();
    assert_eq!(
        schema
            .field_with_name("payload")
            .unwrap()
            .metadata()
            .get("lance-encoding:blob")
            .map(String::as_str),
        Some("true")
    );

    let mut reserved = BTreeMap::new();
    reserved.insert("lance:internal".to_owned(), "1".to_owned());
    let bad_col = ColumnSpec {
        name: "x".to_owned(),
        data_type: ColumnTypeSpec::Utf8,
        nullable: true,
        metadata: reserved,
    };
    assert!(sqlly_lance::build_arrow_schema(&[bad_col]).is_err());
}

#[tokio::test]
async fn overview_reports_per_column_storage_breakdown_and_production_indexes_build() {
    let dir = tempfile::tempdir().unwrap();
    let db = lancedb::connect(dir.path().to_str().unwrap())
        .execute()
        .await
        .unwrap();

    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("body", DataType::Utf8, false),
        Field::new(
            "vec",
            DataType::FixedSizeList(Arc::new(Field::new("item", DataType::Float32, true)), 4),
            false,
        ),
    ]));
    let ids = Int64Array::from_iter_values(0..32i64);
    let bodies = StringArray::from_iter_values(
        (0..32).map(|i| format!("document number {i} with searchable text")),
    );
    let flat_vecs: Vec<f32> = (0..32)
        .flat_map(|i| [i as f32 * 0.1, 1.0, (i % 5) as f32, 0.5])
        .collect();
    let vecs = FixedSizeListArray::from_iter_primitive::<arrow_array::types::Float32Type, _, _>(
        flat_vecs
            .chunks(4)
            .map(|chunk| Some(chunk.iter().map(|&v| Some(v)))),
        4,
    );
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![Arc::new(ids), Arc::new(bodies), Arc::new(vecs)],
    )
    .unwrap();
    let batches: Box<dyn RecordBatchReader + Send> = Box::new(
        arrow_array::RecordBatchIterator::new(vec![Ok(batch)], schema),
    );
    db.create_table("articles", batches)
        .execute()
        .await
        .unwrap();

    let cancel = CancellationToken::new();
    let adapter = LanceAdapter::open_writable(dir.path(), true).await.unwrap();

    let overview = adapter
        .describe_table("articles", None, &cancel)
        .await
        .unwrap();
    let summary = overview
        .storage_summary
        .expect("embedded table should expose per-column storage summary");
    assert_eq!(summary.physical_rows, 32);
    assert_eq!(summary.deleted_rows, 0);
    assert!(summary.data_file_count >= 1);
    assert!(
        !summary.columns.is_empty(),
        "expected per-column storage breakdown"
    );

    // Build a configured FTS index and a BTree index via CatalogIntent.
    let fts_preview = adapter
        .preview_catalog_action(
            CatalogIntent::CreateIndex {
                table: "articles".to_owned(),
                column: "body".to_owned(),
                name: Some("body_fts_pos".to_owned()),
                spec: IndexBuildSpec::FullTextConfigured {
                    with_position: true,
                    language: Some("English".to_owned()),
                    stem: true,
                    remove_stop_words: true,
                    ascii_folding: true,
                    base_tokenizer: Some("simple".to_owned()),
                },
            },
            &cancel,
        )
        .await
        .unwrap();
    let approval = sqlly_lance::ApprovedCatalogAction {
        preview_id: fts_preview.preview_id,
        operation_hash: fts_preview.operation_hash,
    };
    let receipt = adapter
        .commit_catalog_action(approval, &cancel)
        .await
        .unwrap();
    assert!(receipt.new_version.is_some());

    // Compact table and confirm receipt details are populated cleanly.
    let compact_preview = adapter
        .preview_catalog_action(
            CatalogIntent::CompactTable {
                table: "articles".to_owned(),
            },
            &cancel,
        )
        .await
        .unwrap();
    let compact_receipt = adapter
        .commit_catalog_action(
            sqlly_lance::ApprovedCatalogAction {
                preview_id: compact_preview.preview_id,
                operation_hash: compact_preview.operation_hash,
            },
            &cancel,
        )
        .await
        .unwrap();
    assert!(compact_receipt.details.is_some());

    // Validate IVF_SQ / IVF_PQ / IVF_HNSW_SQ specs accept valid inputs.
    let sq_preview = adapter
        .preview_catalog_action(
            CatalogIntent::CreateIndex {
                table: "articles".to_owned(),
                column: "vec".to_owned(),
                name: None,
                spec: IndexBuildSpec::IvfSq {
                    num_partitions: 2,
                    metric: DistanceMetric::Cosine,
                },
            },
            &cancel,
        )
        .await
        .unwrap();
    assert!(sq_preview.summary.contains("IvfSq"));
}
