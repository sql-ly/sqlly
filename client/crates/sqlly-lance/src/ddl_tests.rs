use std::collections::HashMap;

use super::*;
use crate::model::VectorColumn;

#[test]
fn exports_schema_across_all_supported_formats() {
    let schema = build_arrow_schema(&[
        ColumnSpec::new("doc_id", ColumnTypeSpec::Utf8, false),
        ColumnSpec::new(
            "embedding",
            ColumnTypeSpec::FixedFloat32Vector { dimensions: 4 },
            false,
        ),
    ])
    .unwrap();
    let meta = SchemaMetadata {
        table: "chunks".to_owned(),
        resolved_version: 3,
        arrow_schema: schema,
        vector_candidates: vec![VectorColumn {
            path: "embedding".to_owned(),
            dimensions: 4,
            element_type: DataType::Float32,
            nullable: false,
            metadata: HashMap::new(),
        }],
    };

    let arrow = export_schema_code(&meta, SchemaExportFormat::ArrowText);
    assert!(arrow.contains("doc_id"));
    assert!(arrow.contains("FixedSizeList"));

    let json = export_schema_code(&meta, SchemaExportFormat::JsonSchema);
    assert!(json.contains("\"resolved_version\": 3"));
    assert!(json.contains("\"dimensions\": 4"));

    let py = export_schema_code(&meta, SchemaExportFormat::PythonLanceDb);
    assert!(py.contains("pa.list_(pa.float32(), 4)"));
    assert!(py.contains("db.create_table(\"chunks\""));

    let rust = export_schema_code(&meta, SchemaExportFormat::RustLanceDb);
    assert!(rust.contains("create_empty_table(\"chunks\""));
}

/// Pinned before the hand-rolled SHA-256 was replaced by `sha2`.
#[test]
fn catalog_token_matches_digest_pinned_before_the_sha2_switch() {
    let hash = catalog_operation_hash(
        BackendKind::EmbeddedLanceDb,
        std::path::Path::new("/pinned/db"),
        Some(3),
        &CatalogIntent::DropTable {
            table: "t".to_owned(),
        },
    );
    assert_eq!(
        hash,
        "1c2e0e908de7c0e4f3ac75fec0c10bfba5766d8b2154ed3839fbfebb5c022ad9"
    );
}

#[test]
fn rejects_empty_or_duplicate_column_specs() {
    assert!(build_arrow_schema(&[]).is_err());
    assert!(
        build_table_schema(&[], &BTreeMap::new())
            .unwrap()
            .fields()
            .is_empty()
    );
    assert!(
        build_arrow_schema(&[
            ColumnSpec::new("id", ColumnTypeSpec::Utf8, false),
            ColumnSpec::new("id", ColumnTypeSpec::Int64, true),
        ])
        .is_err()
    );
    assert!(
        build_arrow_schema(&[ColumnSpec::new(
            "vec",
            ColumnTypeSpec::FixedFloat32Vector { dimensions: 0 },
            false,
        )])
        .is_err()
    );
}

#[test]
fn schema_export_escapes_timezones_and_maps_extended_arrow_types() {
    let schema = Arc::new(Schema::new(vec![
        Field::new(
            "ts",
            DataType::Timestamp(TimeUnit::Nanosecond, Some("UTC\"\\n".into())),
            true,
        ),
        Field::new(
            "ts_naive",
            DataType::Timestamp(TimeUnit::Second, None),
            false,
        ),
        Field::new("day", DataType::Date32, true),
        Field::new("dec", DataType::Decimal128(18, 4), false),
        Field::new("small", DataType::Int16, true),
        Field::new("blob", DataType::LargeBinary, true),
    ]));
    let meta = SchemaMetadata {
        table: "events".to_owned(),
        resolved_version: 1,
        arrow_schema: schema,
        vector_candidates: Vec::new(),
    };
    let py = export_schema_code(&meta, SchemaExportFormat::PythonLanceDb);
    assert!(py.contains(r#"pa.timestamp("ns", tz="UTC\"\\n")"#), "{py}");
    assert!(py.contains(r#"pa.timestamp("s")"#), "{py}");
    assert!(py.contains("pa.date32()"), "{py}");
    assert!(py.contains("pa.decimal128(18, 4)"), "{py}");
    assert!(!py.contains("exported as string"), "{py}");

    let rust = export_schema_code(&meta, SchemaExportFormat::RustLanceDb);
    assert!(rust.contains("DataType::Date32"), "{rust}");
    assert!(rust.contains("DataType::Decimal128(18, 4)"), "{rust}");
    assert!(rust.contains("DataType::Int16"), "{rust}");
    assert!(rust.contains("DataType::LargeBinary"), "{rust}");
    assert!(rust.contains("TimeUnit::Nanosecond"), "{rust}");
}

mod vector_depth_tests {
    use std::sync::Arc;

    use arrow::buffer::{NullBuffer, OffsetBuffer};
    use arrow_array::types::Float16Type;
    use arrow_array::{
        Array, ArrayRef, ArrowPrimitiveType, FixedSizeListArray, Float16Array, Float32Array,
        Float64Array, Int64Array, LargeListArray, ListArray, RecordBatch, RecordBatchIterator,
        RecordBatchReader, UInt8Array,
    };
    use arrow_schema::{DataType, Field, Schema};
    use futures::TryStreamExt;
    use tokio_util::sync::CancellationToken;

    use crate::ddl::{
        ApprovedCatalogAction, CatalogIntent, ColumnSpec, ColumnTypeSpec, IndexBuildSpec,
        SchemaExportFormat, VectorElementType, build_arrow_schema, export_schema_code,
    };
    use crate::model::{
        DistanceMetric, SearchMode, SearchRequest, VectorColumnKind, extract_binary_vectors,
        extract_float_vectors, extract_multi_vectors,
    };
    use crate::{LanceAdapter, LanceError};

    fn f16_val(v: f32) -> <Float16Type as ArrowPrimitiveType>::Native {
        <Float16Type as ArrowPrimitiveType>::Native::from_f32(v)
    }

    #[test]
    fn binary_and_multi_vector_schema_discovery_and_extraction() {
        let schema = build_arrow_schema(&[
            ColumnSpec::new("id", ColumnTypeSpec::Int64, false),
            ColumnSpec::new(
                "v16",
                ColumnTypeSpec::FixedVector {
                    dimensions: 3,
                    element: VectorElementType::Float16,
                },
                true,
            ),
            ColumnSpec::new(
                "v64",
                ColumnTypeSpec::FixedVector {
                    dimensions: 2,
                    element: VectorElementType::Float64,
                },
                true,
            ),
            ColumnSpec::new("bits", ColumnTypeSpec::fixed_binary_vector(4), false),
        ])
        .unwrap();

        let v16_arr = FixedSizeListArray::try_new(
            Arc::new(Field::new("item", DataType::Float16, true)),
            3,
            Arc::new(Float16Array::from(vec![
                f16_val(1.0),
                f16_val(2.0),
                f16_val(3.0),
                f16_val(0.0),
                f16_val(0.0),
                f16_val(0.0),
            ])),
            Some(NullBuffer::from(vec![true, false])),
        )
        .unwrap();
        let v64_arr = FixedSizeListArray::try_new(
            Arc::new(Field::new("item", DataType::Float64, true)),
            2,
            Arc::new(Float64Array::from(vec![1.25, -2.5, 3.5, 4.5])),
            None,
        )
        .unwrap();
        let bits_arr = FixedSizeListArray::try_new(
            Arc::new(Field::new("item", DataType::UInt8, true)),
            4,
            Arc::new(UInt8Array::from(vec![
                0xFF, 0x00, 0xAA, 0x55, 0x01, 0x02, 0x03, 0x04,
            ])),
            None,
        )
        .unwrap();
        let batch = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(Int64Array::from(vec![1, 2])),
                Arc::new(v16_arr),
                Arc::new(v64_arr),
                Arc::new(bits_arr),
            ],
        )
        .unwrap();

        let extracted_f16 = extract_float_vectors(&batch, "v16").unwrap();
        assert_eq!(extracted_f16.len(), 2);
        assert_eq!(extracted_f16[0].as_deref(), Some(&[1.0, 2.0, 3.0][..]));
        assert_eq!(extracted_f16[1], None);

        let extracted_f64 = extract_float_vectors(&batch, "v64").unwrap();
        assert_eq!(extracted_f64[0].as_deref(), Some(&[1.25, -2.5][..]));
        assert_eq!(extracted_f64[1].as_deref(), Some(&[3.5, 4.5][..]));

        let extracted_bits = extract_binary_vectors(&batch, "bits").unwrap();
        assert_eq!(
            extracted_bits[0].as_deref(),
            Some(&[0xFF, 0x00, 0xAA, 0x55][..])
        );
        assert_eq!(
            extracted_bits[1].as_deref(),
            Some(&[0x01, 0x02, 0x03, 0x04][..])
        );
    }

    #[tokio::test]
    async fn float16_and_float64_end_to_end_overview_and_search() {
        let dir = tempfile::tempdir().unwrap();
        let db = lancedb::connect(dir.path().to_str().unwrap())
            .execute()
            .await
            .unwrap();

        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new(
                "v16",
                DataType::FixedSizeList(Arc::new(Field::new("item", DataType::Float16, true)), 3),
                false,
            ),
            Field::new(
                "v64",
                DataType::FixedSizeList(Arc::new(Field::new("item", DataType::Float64, true)), 3),
                false,
            ),
        ]));
        let ids = Int64Array::from(vec![10, 20, 30]);
        let v16 = FixedSizeListArray::try_new(
            Arc::new(Field::new("item", DataType::Float16, true)),
            3,
            Arc::new(Float16Array::from(vec![
                f16_val(1.0),
                f16_val(0.0),
                f16_val(0.0),
                f16_val(0.0),
                f16_val(1.0),
                f16_val(0.0),
                f16_val(0.0),
                f16_val(0.0),
                f16_val(1.0),
            ])),
            None,
        )
        .unwrap();
        let v64 = FixedSizeListArray::try_new(
            Arc::new(Field::new("item", DataType::Float64, true)),
            3,
            Arc::new(Float64Array::from(vec![
                1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0,
            ])),
            None,
        )
        .unwrap();
        let batch = RecordBatch::try_new(
            schema.clone(),
            vec![Arc::new(ids), Arc::new(v16), Arc::new(v64)],
        )
        .unwrap();
        let reader = RecordBatchIterator::new(vec![Ok(batch)], schema);
        db.create_table(
            "floats",
            Box::new(reader) as Box<dyn RecordBatchReader + Send>,
        )
        .execute()
        .await
        .unwrap();

        let cancel = CancellationToken::new();
        let embedded = LanceAdapter::open(dir.path()).await.unwrap();
        let raw_path = dir.path().join("floats.lance");
        let raw = LanceAdapter::open(&raw_path).await.unwrap();

        let overview = embedded
            .describe_table("floats", None, &cancel)
            .await
            .unwrap();
        let descriptors = overview.vector_columns();
        assert_eq!(descriptors.len(), 2);
        assert_eq!(descriptors[0].path, "v16");
        assert_eq!(descriptors[0].kind, VectorColumnKind::Float16);
        assert_eq!(descriptors[1].path, "v64");
        assert_eq!(descriptors[1].kind, VectorColumnKind::Float64);

        // Search Float16 & Float64 on both Embedded LanceDB and Raw Lance.
        for (adapter, table) in [(&embedded, "floats"), (&raw, "floats")] {
            let mut req16 = SearchRequest::new(table, "v16", vec![0.0, 1.0, 0.0]);
            req16.k = 2;
            req16.metric = DistanceMetric::L2;
            let res16 = adapter.search(req16, cancel.clone()).await.unwrap();
            let batches16 = res16.stream.try_collect::<Vec<_>>().await.unwrap();
            let top_id = batches16[0]
                .column_by_name("id")
                .unwrap()
                .as_any()
                .downcast_ref::<Int64Array>()
                .unwrap()
                .value(0);
            assert_eq!(top_id, 20);

            let mut req64 = SearchRequest::new_f64(table, "v64", vec![0.0, 0.0, 1.0]);
            req64.k = 2;
            req64.metric = DistanceMetric::Cosine;
            let res64 = adapter.search(req64, cancel.clone()).await.unwrap();
            let batches64 = res64.stream.try_collect::<Vec<_>>().await.unwrap();
            let top_id = batches64[0]
                .column_by_name("id")
                .unwrap()
                .as_any()
                .downcast_ref::<Int64Array>()
                .unwrap()
                .value(0);
            assert_eq!(top_id, 30);

            // Hamming on Float16 must be rejected.
            let mut bad = SearchRequest::new(table, "v16", vec![1.0, 0.0, 0.0]);
            bad.metric = DistanceMetric::Hamming;
            assert!(matches!(
                adapter.search(bad, cancel.clone()).await,
                Err(LanceError::UnsupportedOperation { .. })
            ));
        }
    }

    #[tokio::test]
    async fn binary_vectors_hamming_search_and_ivf_flat_index_end_to_end() {
        let dir = tempfile::tempdir().unwrap();
        let db = lancedb::connect(dir.path().to_str().unwrap())
            .execute()
            .await
            .unwrap();

        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new(
                "code",
                DataType::FixedSizeList(Arc::new(Field::new("item", DataType::UInt8, true)), 4),
                false,
            ),
        ]));
        // 32 rows so IVF_FLAT with 2 partitions has plenty of rows to train.
        let mut flat_bytes = Vec::with_capacity(32 * 4);
        // Row 0: exact match [0x00, 0x00, 0x00, 0x00] (dist 0)
        flat_bytes.extend_from_slice(&[0x00, 0x00, 0x00, 0x00]);
        // Row 1: 1 bit off [0x01, 0x00, 0x00, 0x00] (dist 1)
        flat_bytes.extend_from_slice(&[0x01, 0x00, 0x00, 0x00]);
        // Row 2: 3 bits off [0x07, 0x00, 0x00, 0x00] (dist 3)
        flat_bytes.extend_from_slice(&[0x07, 0x00, 0x00, 0x00]);
        for i in 3..32u8 {
            flat_bytes.extend_from_slice(&[0xFF, 0xFF, i, !i]);
        }
        let ids = Int64Array::from_iter_values(0..32i64);
        let codes = FixedSizeListArray::try_new(
            Arc::new(Field::new("item", DataType::UInt8, true)),
            4,
            Arc::new(UInt8Array::from(flat_bytes)),
            None,
        )
        .unwrap();
        let batch =
            RecordBatch::try_new(schema.clone(), vec![Arc::new(ids), Arc::new(codes)]).unwrap();
        let reader = RecordBatchIterator::new(vec![Ok(batch)], schema);
        db.create_table(
            "binary_items",
            Box::new(reader) as Box<dyn RecordBatchReader + Send>,
        )
        .execute()
        .await
        .unwrap();

        let cancel = CancellationToken::new();
        let embedded = LanceAdapter::open_writable(dir.path(), true).await.unwrap();
        let raw_path = dir.path().join("binary_items.lance");
        let raw = LanceAdapter::open(&raw_path).await.unwrap();

        // Schema inspection reports binary kind + bit_dimensions = 32.
        let meta = embedded
            .schema("binary_items", None, &cancel)
            .await
            .unwrap();
        assert_eq!(meta.vector_candidates.len(), 1);
        assert!(meta.vector_candidates[0].is_binary());
        assert_eq!(meta.vector_candidates[0].dimensions, 4);
        assert_eq!(meta.vector_candidates[0].bit_dimensions(), Some(32));
        let desc = meta.vector_column_descriptors();
        assert_eq!(desc[0].kind, VectorColumnKind::Binary);
        assert_eq!(desc[0].bit_dimensions, Some(32));
        let json = export_schema_code(&meta, SchemaExportFormat::JsonSchema);
        assert!(json.contains("\"kind\": \"binary\""), "{json}");
        assert!(json.contains("\"bit_dimensions\": 32"), "{json}");

        // Exact Hamming search on both Embedded LanceDB and Raw Lance.
        for adapter in [&embedded, &raw] {
            let mut req = SearchRequest::new_binary("binary_items", "code", vec![0, 0, 0, 0]);
            req.k = 3;
            let res = adapter.search(req, cancel.clone()).await.unwrap();
            let batches = res.stream.try_collect::<Vec<_>>().await.unwrap();
            let ids = batches[0]
                .column_by_name("id")
                .unwrap()
                .as_any()
                .downcast_ref::<Int64Array>()
                .unwrap();
            let dists = batches[0]
                .column_by_name("_distance")
                .unwrap()
                .as_any()
                .downcast_ref::<Float32Array>()
                .unwrap();
            assert_eq!(ids.value(0), 0);
            assert_eq!(dists.value(0), 0.0);
            assert_eq!(ids.value(1), 1);
            assert_eq!(dists.value(1), 1.0);
            assert_eq!(ids.value(2), 2);
            assert_eq!(dists.value(2), 3.0);

            // Non-Hamming metric on UInt8 must fail validation.
            let mut wrong_metric = SearchRequest::new("binary_items", "code", vec![0.0; 4]);
            wrong_metric.metric = DistanceMetric::L2;
            assert!(matches!(
                adapter.search(wrong_metric, cancel.clone()).await,
                Err(LanceError::UnsupportedOperation { .. })
            ));
        }

        // Reject L2 index on binary column.
        let bad_idx = embedded
            .preview_catalog_action(
                CatalogIntent::CreateIndex {
                    table: "binary_items".to_owned(),
                    column: "code".to_owned(),
                    name: None,
                    spec: IndexBuildSpec::IvfFlat {
                        num_partitions: 2,
                        metric: DistanceMetric::L2,
                    },
                },
                &cancel,
            )
            .await;
        assert!(matches!(bad_idx, Err(LanceError::InvalidInput { .. })));

        // Build real IVF_FLAT Hamming index and run approximate search.
        let preview = embedded
            .preview_catalog_action(
                CatalogIntent::CreateIndex {
                    table: "binary_items".to_owned(),
                    column: "code".to_owned(),
                    name: Some("code_hamming_idx".to_owned()),
                    spec: IndexBuildSpec::IvfFlat {
                        num_partitions: 2,
                        metric: DistanceMetric::Hamming,
                    },
                },
                &cancel,
            )
            .await
            .unwrap();
        embedded
            .commit_catalog_action(
                ApprovedCatalogAction {
                    preview_id: preview.preview_id,
                    operation_hash: preview.operation_hash,
                },
                &cancel,
            )
            .await
            .unwrap();

        let mut ann = SearchRequest::new_binary("binary_items", "code", vec![0, 0, 0, 0]);
        ann.mode = SearchMode::Approximate;
        ann.nprobes = Some(2);
        ann.k = 3;
        let ann_res = embedded.search(ann, cancel.clone()).await.unwrap();
        let ann_batches = ann_res.stream.try_collect::<Vec<_>>().await.unwrap();
        let top_id = ann_batches[0]
            .column_by_name("id")
            .unwrap()
            .as_any()
            .downcast_ref::<Int64Array>()
            .unwrap()
            .value(0);
        assert_eq!(top_id, 0);
    }

    #[tokio::test]
    async fn multi_vector_colbert_maxsim_list_and_large_list_end_to_end() {
        let dir = tempfile::tempdir().unwrap();
        let db = lancedb::connect(dir.path().to_str().unwrap())
            .execute()
            .await
            .unwrap();

        // Build List<FixedSizeList<Float32, 2>> and LargeList<FixedSizeList<Float32, 2>>
        // Doc 0: [[1, 0], [0, 1]] (matches both query tokens perfectly)
        // Doc 1: [[1, 0], [1, 0]] (matches first query token only)
        // Doc 2: [[-1, 0], [0, -1]] (opposite of both query tokens)
        let fsl_item = Arc::new(Field::new("item", DataType::Float32, true));
        let fsl_type = DataType::FixedSizeList(fsl_item.clone(), 2);
        let flat_vals: Vec<f32> = vec![
            1.0, 0.0, 0.0, 1.0, // doc 0
            1.0, 0.0, 1.0, 0.0, // doc 1
            -1.0, 0.0, 0.0, -1.0, // doc 2
        ];
        let fsl = Arc::new(
            FixedSizeListArray::try_new(
                fsl_item.clone(),
                2,
                Arc::new(Float32Array::from(flat_vals.clone())),
                None,
            )
            .unwrap(),
        );
        let list_arr = ListArray::try_new(
            Arc::new(Field::new("item", fsl_type.clone(), true)),
            OffsetBuffer::from_lengths([2, 2, 2]),
            fsl.clone() as ArrayRef,
            None,
        )
        .unwrap();
        let large_list_arr = LargeListArray::try_new(
            Arc::new(Field::new("item", fsl_type.clone(), true)),
            OffsetBuffer::from_lengths([2, 2, 2]),
            fsl as ArrayRef,
            None,
        )
        .unwrap();

        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("colbert", list_arr.data_type().clone(), false),
            Field::new("colbert_large", large_list_arr.data_type().clone(), false),
        ]));
        let batch = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(Int64Array::from(vec![0, 1, 2])),
                Arc::new(list_arr),
                Arc::new(large_list_arr),
            ],
        )
        .unwrap();

        // Extraction helper works on both List and LargeList.
        let extracted_list = extract_multi_vectors(&batch, "colbert").unwrap();
        let extracted_large = extract_multi_vectors(&batch, "colbert_large").unwrap();
        assert_eq!(extracted_list, extracted_large);
        assert_eq!(extracted_list[0].as_ref().unwrap().len(), 2);

        let reader = RecordBatchIterator::new(vec![Ok(batch)], schema);
        db.create_table(
            "colbert_docs",
            Box::new(reader) as Box<dyn RecordBatchReader + Send>,
        )
        .execute()
        .await
        .unwrap();

        let cancel = CancellationToken::new();
        let embedded = LanceAdapter::open(dir.path()).await.unwrap();
        let raw_path = dir.path().join("colbert_docs.lance");
        let raw = LanceAdapter::open(&raw_path).await.unwrap();

        // Schema discovery finds both List and LargeList multi-vector columns.
        let meta = embedded
            .schema("colbert_docs", None, &cancel)
            .await
            .unwrap();
        let mv = meta.multi_vector_candidates();
        assert_eq!(mv.len(), 2);
        assert_eq!(mv[0].path, "colbert");
        assert!(!mv[0].is_large_list);
        assert_eq!(mv[0].dimensions, 2);
        assert_eq!(mv[1].path, "colbert_large");
        assert!(mv[1].is_large_list);
        assert_eq!(mv[1].dimensions, 2);

        let query_tokens = vec![vec![1.0_f32, 0.0], vec![0.0_f32, 1.0]];
        let query_f64: Vec<Vec<f64>> = query_tokens
            .iter()
            .map(|v| v.iter().map(|&x| f64::from(x)).collect())
            .collect();
        let expected_d0 = sqlly_retrieval::maxsim_distance(
            &query_f64,
            extracted_list[0].as_ref().unwrap(),
            sqlly_retrieval::VectorMetric::Cosine,
        )
        .unwrap() as f32;
        let expected_d1 = sqlly_retrieval::maxsim_distance(
            &query_f64,
            extracted_list[1].as_ref().unwrap(),
            sqlly_retrieval::VectorMetric::Cosine,
        )
        .unwrap() as f32;

        // Search native List<FixedSizeList<Float32>> on both Embedded LanceDB and Raw Lance,
        // and LargeList<FixedSizeList<Float32>> exact MaxSim scan on both.
        for adapter in [&embedded, &raw] {
            for col in ["colbert", "colbert_large"] {
                let mut req =
                    SearchRequest::new_multi_vector("colbert_docs", col, query_tokens.clone());
                req.metric = DistanceMetric::Cosine;
                req.k = 3;
                let res = adapter.search(req, cancel.clone()).await.unwrap();
                let batches = res.stream.try_collect::<Vec<_>>().await.unwrap();
                let ids = batches[0]
                    .column_by_name("id")
                    .unwrap()
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .unwrap();
                let dists = batches[0]
                    .column_by_name("_distance")
                    .unwrap()
                    .as_any()
                    .downcast_ref::<Float32Array>()
                    .unwrap();
                assert_eq!(ids.value(0), 0, "col={col}");
                assert_eq!(ids.value(1), 1, "col={col}");
                assert_eq!(ids.value(2), 2, "col={col}");
                assert!((dists.value(0) - expected_d0).abs() < 1e-4, "col={col}");
                assert!((dists.value(1) - expected_d1).abs() < 1e-4, "col={col}");
            }
        }
    }
}
