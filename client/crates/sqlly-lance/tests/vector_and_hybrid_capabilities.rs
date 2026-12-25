use std::sync::Arc;

use arrow_array::builder::{
    FixedSizeListBuilder, Float16Builder, Float32Builder, Float64Builder, LargeListBuilder,
    ListBuilder, UInt8Builder,
};
use arrow_array::types::Float16Type;
use arrow_array::{Array, Float64Array, Int32Array, RecordBatch, StringArray};
use arrow_schema::{DataType, Field, Schema};
use axum::{Json, Router, http::HeaderMap, routing::post};
use futures::TryStreamExt;
use lance::Dataset;
use parquet::arrow::ArrowWriter;
use sqlly_lance::search_modes::{
    FusionStrategy, HybridSearchRequest, RRF_SCORE_COLUMN, RerankDocument, RerankScore, Reranker,
    RerankerConfig, RerankerProvider,
};
use sqlly_lance::{
    CancellationToken, DistanceMetric, IndexBuildSpec, LanceAdapter, SearchRequest, SqlRequest,
    SqlTable, VectorColumnKind,
};

fn build_f16_batch() -> RecordBatch {
    let mut builder = FixedSizeListBuilder::new(Float16Builder::new(), 3);
    for vec in [[1.0_f32, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]] {
        for v in vec {
            builder.values().append_value(
                <Float16Type as arrow_array::ArrowPrimitiveType>::Native::from_f32(v),
            );
        }
        builder.append(true);
    }
    let vec_col = Arc::new(builder.finish());
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int32, false),
        Field::new("emb_f16", vec_col.data_type().clone(), false),
    ]));
    RecordBatch::try_new(
        schema,
        vec![Arc::new(Int32Array::from(vec![1, 2, 3])), vec_col],
    )
    .unwrap()
}

fn build_f64_batch() -> RecordBatch {
    let mut builder = FixedSizeListBuilder::new(Float64Builder::new(), 3);
    for vec in [[1.0_f64, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]] {
        for v in vec {
            builder.values().append_value(v);
        }
        builder.append(true);
    }
    let vec_col = Arc::new(builder.finish());
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int32, false),
        Field::new("emb_f64", vec_col.data_type().clone(), false),
    ]));
    RecordBatch::try_new(
        schema,
        vec![Arc::new(Int32Array::from(vec![10, 20, 30])), vec_col],
    )
    .unwrap()
}

fn build_binary_batch() -> RecordBatch {
    // 2-byte (16-bit) binary vectors:
    // id=1: [0b1111_1111, 0b0000_0000]
    // id=2: [0b1111_1110, 0b0000_0000] (Hamming distance 1 from id=1)
    // id=3: [0b0000_0000, 0b1111_1111] (Hamming distance 16 from id=1)
    let mut builder = FixedSizeListBuilder::new(UInt8Builder::new(), 2);
    for bytes in [[0xFF_u8, 0x00], [0xFE, 0x00], [0x00, 0xFF]] {
        for b in bytes {
            builder.values().append_value(b);
        }
        builder.append(true);
    }
    let vec_col = Arc::new(builder.finish());
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int32, false),
        Field::new("bits", vec_col.data_type().clone(), false),
    ]));
    RecordBatch::try_new(
        schema,
        vec![Arc::new(Int32Array::from(vec![1, 2, 3])), vec_col],
    )
    .unwrap()
}

fn build_multivector_batch(large_list: bool) -> RecordBatch {
    // 3 documents, each with 2 token vectors of dimension 2:
    // doc 1: [[1, 0], [0, 1]]  -> matches query [[1, 0], [0, 1]] perfectly
    // doc 2: [[1, 0], [1, 0]]  -> matches first token well, second orthogonal
    // doc 3: [[-1, 0], [0, -1]] -> opposite of both query tokens
    let docs = [
        vec![[1.0_f32, 0.0], [0.0, 1.0]],
        vec![[1.0, 0.0], [1.0, 0.0]],
        vec![[-1.0, 0.0], [0.0, -1.0]],
    ];
    let col: arrow_array::ArrayRef = if large_list {
        let mut lb = LargeListBuilder::new(FixedSizeListBuilder::new(Float32Builder::new(), 2));
        for doc in &docs {
            for tok in doc {
                lb.values().values().append_value(tok[0]);
                lb.values().values().append_value(tok[1]);
                lb.values().append(true);
            }
            lb.append(true);
        }
        Arc::new(lb.finish())
    } else {
        let mut lb = ListBuilder::new(FixedSizeListBuilder::new(Float32Builder::new(), 2));
        for doc in &docs {
            for tok in doc {
                lb.values().values().append_value(tok[0]);
                lb.values().values().append_value(tok[1]);
                lb.values().append(true);
            }
            lb.append(true);
        }
        Arc::new(lb.finish())
    };
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int32, false),
        Field::new("tokens", col.data_type().clone(), false),
    ]));
    RecordBatch::try_new(schema, vec![Arc::new(Int32Array::from(vec![1, 2, 3])), col]).unwrap()
}

fn collect_ids(batches: &[RecordBatch]) -> Vec<i32> {
    let mut out = Vec::new();
    for batch in batches {
        let ids = batch
            .column_by_name("id")
            .unwrap()
            .as_any()
            .downcast_ref::<Int32Array>()
            .unwrap();
        for i in 0..ids.len() {
            out.push(ids.value(i));
        }
    }
    out
}

#[tokio::test]
async fn item6_float16_and_float64_vector_search_end_to_end() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("db");
    let conn = lancedb::connect(db_path.to_str().unwrap())
        .execute()
        .await
        .unwrap();
    conn.create_table("f16_tbl", vec![build_f16_batch()])
        .execute()
        .await
        .unwrap();
    conn.create_table("f64_tbl", vec![build_f64_batch()])
        .execute()
        .await
        .unwrap();

    let adapter = LanceAdapter::open_embedded(&db_path).await.unwrap();
    let cancel = CancellationToken::new();

    // Float16 schema discovery + search
    let f16_schema = adapter.schema("f16_tbl", None, &cancel).await.unwrap();
    let f16_desc = f16_schema.vector_column_descriptors();
    assert_eq!(f16_desc.len(), 1);
    assert_eq!(f16_desc[0].kind, VectorColumnKind::Float16);
    assert_eq!(f16_desc[0].dimensions, 3);

    let mut req16 = SearchRequest::new("f16_tbl", "emb_f16", vec![0.0, 1.0, 0.0]);
    req16.k = 3;
    let res16 = adapter.search(req16, cancel.clone()).await.unwrap();
    let batches16 = res16.stream.try_collect::<Vec<_>>().await.unwrap();
    assert_eq!(collect_ids(&batches16)[0], 2);

    // Float64 schema discovery + search (via new_f64)
    let f64_schema = adapter.schema("f64_tbl", None, &cancel).await.unwrap();
    let f64_desc = f64_schema.vector_column_descriptors();
    assert_eq!(f64_desc.len(), 1);
    assert_eq!(f64_desc[0].kind, VectorColumnKind::Float64);

    let mut req64 = SearchRequest::new_f64("f64_tbl", "emb_f64", vec![0.0, 0.0, 1.0]);
    req64.k = 3;
    let res64 = adapter.search(req64, cancel.clone()).await.unwrap();
    let batches64 = res64.stream.try_collect::<Vec<_>>().await.unwrap();
    assert_eq!(collect_ids(&batches64)[0], 30);

    // Also verify RawLance dataset with Float16
    let raw_path = dir.path().join("raw_f16.lance");
    let f16_batch = build_f16_batch();
    let reader =
        arrow_array::RecordBatchIterator::new(vec![Ok(f16_batch.clone())], f16_batch.schema());
    Dataset::write(reader, raw_path.to_str().unwrap(), None)
        .await
        .unwrap();
    let raw_adapter = LanceAdapter::open_raw(&raw_path).await.unwrap();
    let mut raw_req = SearchRequest::new("raw_f16", "emb_f16", vec![0.0, 0.0, 1.0]);
    raw_req.k = 2;
    let raw_res = raw_adapter.search(raw_req, cancel).await.unwrap();
    let raw_batches = raw_res.stream.try_collect::<Vec<_>>().await.unwrap();
    assert_eq!(collect_ids(&raw_batches)[0], 3);
}

#[tokio::test]
async fn item7_binary_vectors_and_hamming_distance() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("bin_db");
    let conn = lancedb::connect(db_path.to_str().unwrap())
        .execute()
        .await
        .unwrap();
    conn.create_table("bin_tbl", vec![build_binary_batch()])
        .execute()
        .await
        .unwrap();

    let adapter = LanceAdapter::open_embedded(&db_path).await.unwrap();
    let cancel = CancellationToken::new();

    let schema = adapter.schema("bin_tbl", None, &cancel).await.unwrap();
    assert_eq!(schema.vector_candidates.len(), 1);
    assert!(schema.vector_candidates[0].is_binary());
    assert_eq!(schema.vector_candidates[0].bit_dimensions(), Some(16));
    let descs = schema.vector_column_descriptors();
    assert_eq!(descs[0].kind, VectorColumnKind::Binary);
    assert_eq!(descs[0].bit_dimensions, Some(16));

    // Reject non-Hamming metric on UInt8 binary vector
    let mut bad = SearchRequest::new_binary("bin_tbl", "bits", vec![0xFF, 0x00]);
    bad.metric = DistanceMetric::L2;
    assert!(adapter.search(bad, cancel.clone()).await.is_err());

    // Valid Hamming search
    let mut req = SearchRequest::new_binary("bin_tbl", "bits", vec![0xFF, 0x00]);
    req.k = 3;
    let res = adapter.search(req, cancel).await.unwrap();
    let batches = res.stream.try_collect::<Vec<_>>().await.unwrap();
    assert_eq!(collect_ids(&batches), vec![1, 2, 3]);
}

#[tokio::test]
async fn item8_multivector_discovery_and_maxsim_search() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("mv_db");
    let conn = lancedb::connect(db_path.to_str().unwrap())
        .execute()
        .await
        .unwrap();
    conn.create_table("mv_list", vec![build_multivector_batch(false)])
        .execute()
        .await
        .unwrap();
    conn.create_table("mv_large", vec![build_multivector_batch(true)])
        .execute()
        .await
        .unwrap();

    let adapter = LanceAdapter::open_embedded(&db_path).await.unwrap();
    let cancel = CancellationToken::new();

    for (table, expected_large) in [("mv_list", false), ("mv_large", true)] {
        let schema = adapter.schema(table, None, &cancel).await.unwrap();
        let mv = schema.multi_vector_candidates();
        assert_eq!(mv.len(), 1);
        assert_eq!(mv[0].path, "tokens");
        assert_eq!(mv[0].dimensions, 2);
        assert_eq!(mv[0].is_large_list, expected_large);

        let descs = schema.vector_column_descriptors();
        assert_eq!(descs[0].kind, VectorColumnKind::MultiVector);

        let mut req =
            SearchRequest::new_multi_vector(table, "tokens", vec![vec![1.0, 0.0], vec![0.0, 1.0]]);
        req.k = 3;
        req.metric = DistanceMetric::Cosine;
        let res = adapter.search(req, cancel.clone()).await.unwrap();
        let batches = res.stream.try_collect::<Vec<_>>().await.unwrap();
        let ids = collect_ids(&batches);
        assert_eq!(ids[0], 1, "doc 1 matches both query tokens best on {table}");
        assert_eq!(ids[2], 3, "doc 3 is opposite both query tokens on {table}");
    }
}

struct ReversingReranker;

#[async_trait::async_trait]
impl Reranker for ReversingReranker {
    async fn rerank(
        &self,
        _query: &str,
        documents: &[RerankDocument],
        top_n: Option<usize>,
        _cancellation: &CancellationToken,
    ) -> sqlly_lance::Result<Vec<RerankScore>> {
        // Assign highest score to whichever document mentions "zebra"
        let mut scores: Vec<RerankScore> = documents
            .iter()
            .map(|doc| RerankScore {
                index: doc.index,
                relevance_score: if doc.text.contains("zebra") {
                    0.99
                } else {
                    0.10
                },
            })
            .collect();
        scores.sort_by(|a, b| b.relevance_score.total_cmp(&a.relevance_score));
        if let Some(n) = top_n {
            scores.truncate(n);
        }
        Ok(scores)
    }
}

#[tokio::test]
async fn item10_hybrid_linear_weighting_and_rerankers() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("hybrid_db");

    // Create table with 3 rows:
    // id=1: vector matches query [1, 0, 0] closely, weak FTS match ("alpha")
    // id=2: vector far [0, 1, 0], strong FTS match ("zebra zebra zebra alpha")
    // id=3: middle vector [0.5, 0.5, 0], medium FTS match ("alpha zebra")
    let mut vb = FixedSizeListBuilder::new(Float32Builder::new(), 3);
    for v in [[1.0_f32, 0.0, 0.0], [0.0, 1.0, 0.0], [0.5, 0.5, 0.0]] {
        for x in v {
            vb.values().append_value(x);
        }
        vb.append(true);
    }
    let vec_col = Arc::new(vb.finish());
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int32, false),
        Field::new("body", DataType::Utf8, false),
        Field::new("vec", vec_col.data_type().clone(), false),
    ]));
    let batch = RecordBatch::try_new(
        schema,
        vec![
            Arc::new(Int32Array::from(vec![1, 2, 3])),
            Arc::new(StringArray::from(vec![
                "alpha only once",
                "zebra zebra zebra alpha",
                "alpha zebra",
            ])),
            vec_col,
        ],
    )
    .unwrap();

    let conn = lancedb::connect(db_path.to_str().unwrap())
        .execute()
        .await
        .unwrap();
    conn.create_table("docs", vec![batch])
        .execute()
        .await
        .unwrap();

    let adapter = LanceAdapter::open_writable_embedded(&db_path, true)
        .await
        .unwrap();
    let cancel = CancellationToken::new();
    adapter
        .create_raw_index("docs", "body", None, &IndexBuildSpec::FullText, &cancel)
        .await
        .unwrap();

    // 1. Linear fusion heavily favoring vector (0.95) -> id=1 wins
    let mut vec_req = SearchRequest::new("docs", "vec", vec![1.0, 0.0, 0.0]);
    vec_req.k = 3;
    let linear_vec = HybridSearchRequest::new(vec_req.clone(), "body", "zebra alpha").with_fusion(
        FusionStrategy::Linear {
            vector_weight: 0.95,
        },
    );
    let res_vec = adapter
        .search_hybrid(linear_vec, cancel.clone())
        .await
        .unwrap();
    assert_eq!(
        res_vec.provenance.fusion.strategy,
        FusionStrategy::Linear {
            vector_weight: 0.95
        }
    );
    let batches_vec = res_vec.stream.try_collect::<Vec<_>>().await.unwrap();
    assert_eq!(collect_ids(&batches_vec)[0], 1);

    // 2. Linear fusion heavily favoring FTS (vector_weight = 0.05) -> id=2 wins
    let linear_fts = HybridSearchRequest::new(vec_req.clone(), "body", "zebra alpha").with_fusion(
        FusionStrategy::Linear {
            vector_weight: 0.05,
        },
    );
    let res_fts = adapter
        .search_hybrid(linear_fts, cancel.clone())
        .await
        .unwrap();
    let batches_fts = res_fts.stream.try_collect::<Vec<_>>().await.unwrap();
    assert_eq!(collect_ids(&batches_fts)[0], 2);

    // 3. Fractional RRF k
    let rrf_req = HybridSearchRequest::new(vec_req.clone(), "body", "zebra alpha")
        .with_fusion(FusionStrategy::Rrf { k: 12.5 });
    let res_rrf = adapter
        .search_hybrid(rrf_req, cancel.clone())
        .await
        .unwrap();
    assert_eq!(
        res_rrf.provenance.fusion.strategy,
        FusionStrategy::Rrf { k: 12.5 }
    );
    let batches_rrf = res_rrf.stream.try_collect::<Vec<_>>().await.unwrap();
    assert_eq!(collect_ids(&batches_rrf).len(), 3);

    // 4. Pluggable Reranker trait
    let rerank_req = HybridSearchRequest::new(vec_req.clone(), "body", "zebra alpha").with_fusion(
        FusionStrategy::Linear {
            vector_weight: 0.95,
        },
    );
    let res_reranked = adapter
        .search_hybrid_with_reranker(
            rerank_req,
            Some(&ReversingReranker),
            Some(2),
            cancel.clone(),
        )
        .await
        .unwrap();
    assert!(res_reranked.provenance.fusion.reranked);
    let batches_rr = res_reranked.stream.try_collect::<Vec<_>>().await.unwrap();
    let rr_ids = collect_ids(&batches_rr);
    assert_eq!(rr_ids.len(), 2);
    assert!(rr_ids[0] == 2 || rr_ids[0] == 3);
    let scores = batches_rr[0]
        .column_by_name(RRF_SCORE_COLUMN)
        .unwrap()
        .as_any()
        .downcast_ref::<Float64Array>()
        .unwrap();
    assert!((scores.value(0) - 0.99).abs() < 1e-6);

    // 5. HTTP Reranker against a local mock axum server
    let app = Router::new().route(
        "/rerank",
        post(
            |headers: HeaderMap, Json(payload): Json<serde_json::Value>| async move {
                assert_eq!(
                    headers.get("authorization").and_then(|v| v.to_str().ok()),
                    Some("Bearer test-key")
                );
                assert_eq!(payload["model"], "rerank-v3");
                let docs = payload["documents"].as_array().unwrap();
                let mut results = Vec::new();
                for (i, d) in docs.iter().enumerate() {
                    let text = d.as_str().unwrap_or("");
                    let score = if text.contains("zebra zebra") {
                        0.97
                    } else {
                        0.2
                    };
                    results.push(serde_json::json!({ "index": i, "relevance_score": score }));
                }
                Json(serde_json::json!({ "results": results }))
            },
        ),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let http_req = HybridSearchRequest::new(vec_req, "body", "zebra alpha")
        .with_fusion(FusionStrategy::Linear {
            vector_weight: 0.95,
        })
        .with_reranker(RerankerConfig::Http {
            provider: RerankerProvider::Cohere,
            endpoint: format!("http://{addr}/rerank"),
            model: "rerank-v3".to_owned(),
            api_key: Some("test-key".to_owned()),
            top_n: Some(2),
        });
    let res_http = adapter.search_hybrid(http_req, cancel).await.unwrap();
    assert!(res_http.provenance.fusion.reranked);
    let batches_http = res_http.stream.try_collect::<Vec<_>>().await.unwrap();
    assert_eq!(collect_ids(&batches_http)[0], 2);
    server.abort();
}

#[tokio::test]
async fn item17_vector_udfs_and_cross_engine_sql_joins() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("sql_db");

    let conn = lancedb::connect(db_path.to_str().unwrap())
        .execute()
        .await
        .unwrap();
    conn.create_table("f16_tbl", vec![build_f16_batch()])
        .execute()
        .await
        .unwrap();
    conn.create_table("bin_tbl", vec![build_binary_batch()])
        .execute()
        .await
        .unwrap();

    let adapter = LanceAdapter::open_embedded(&db_path).await.unwrap();
    let cancel = CancellationToken::new();

    // 1. Test cosine_distance, l2_distance, dot_product on Float16 column + SQL array literal
    let req = SqlRequest::new(
        "SELECT id, \
                cosine_distance(emb_f16, [1.0, 0.0, 0.0]) AS cos_d, \
                l2_distance(emb_f16, [1.0, 0.0, 0.0]) AS l2_d, \
                dot_product(emb_f16, [2.0, 3.0, 4.0]) AS dot_p \
         FROM f16_tbl ORDER BY cos_d ASC",
        vec![SqlTable::new("f16_tbl")],
    );
    let res = adapter.execute_sql(req, cancel.clone()).await.unwrap();
    let batches = res.stream.try_collect::<Vec<_>>().await.unwrap();
    assert_eq!(collect_ids(&batches)[0], 1);
    let cos_col = batches[0]
        .column_by_name("cos_d")
        .unwrap()
        .as_any()
        .downcast_ref::<Float64Array>()
        .unwrap();
    assert!(cos_col.value(0).abs() < 1e-6);

    // 2. Test hamming_distance on UInt8 binary vector column
    let hreq = SqlRequest::new(
        "SELECT id, hamming_distance(bits, [255, 0]) AS hd FROM bin_tbl ORDER BY hd ASC",
        vec![SqlTable::new("bin_tbl")],
    );
    let hres = adapter.execute_sql(hreq, cancel.clone()).await.unwrap();
    let hbatches = hres.stream.try_collect::<Vec<_>>().await.unwrap();
    assert_eq!(collect_ids(&hbatches), vec![1, 2, 3]);
    let hd_col = hbatches[0]
        .column_by_name("hd")
        .unwrap()
        .as_any()
        .downcast_ref::<Float64Array>()
        .unwrap();
    assert_eq!(hd_col.value(0), 0.0);
    assert_eq!(hd_col.value(1), 1.0);
    assert_eq!(hd_col.value(2), 16.0);

    // 3. Cross-engine JOIN: Lance table + external RecordBatch table + Parquet file
    let pg_schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int32, false),
        Field::new("owner", DataType::Utf8, false),
    ]));
    let pg_batch = RecordBatch::try_new(
        pg_schema,
        vec![
            Arc::new(Int32Array::from(vec![1, 2])),
            Arc::new(StringArray::from(vec!["alice", "bob"])),
        ],
    )
    .unwrap();

    let pq_schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int32, false),
        Field::new("tier", DataType::Utf8, false),
    ]));
    let pq_batch = RecordBatch::try_new(
        pq_schema.clone(),
        vec![
            Arc::new(Int32Array::from(vec![1, 2, 3])),
            Arc::new(StringArray::from(vec!["gold", "silver", "bronze"])),
        ],
    )
    .unwrap();
    let pq_path = dir.path().join("tiers.parquet");
    {
        let file = std::fs::File::create(&pq_path).unwrap();
        let mut writer = ArrowWriter::try_new(file, pq_schema, None).unwrap();
        writer.write(&pq_batch).unwrap();
        writer.close().unwrap();
    }

    let join_sql = "SELECT f.id, p.owner, t.tier, l2_distance(f.emb_f16, [0.0, 1.0, 0.0]) AS dist \
                    FROM f16_tbl f \
                    JOIN pg_owners p ON f.id = p.id \
                    JOIN pq_tiers t ON f.id = t.id \
                    ORDER BY dist ASC";
    let join_res = adapter
        .query_sql_with_external_tables(
            join_sql,
            10,
            vec![("pg_owners".to_owned(), vec![pg_batch])],
            vec![("pq_tiers".to_owned(), pq_path)],
            &cancel,
        )
        .await
        .unwrap();
    let join_batches = join_res.stream.try_collect::<Vec<_>>().await.unwrap();
    assert_eq!(collect_ids(&join_batches), vec![2, 1]);
    let owners = join_batches[0]
        .column_by_name("owner")
        .unwrap()
        .as_any()
        .downcast_ref::<StringArray>()
        .unwrap();
    let tiers = join_batches[0]
        .column_by_name("tier")
        .unwrap()
        .as_any()
        .downcast_ref::<StringArray>()
        .unwrap();
    assert_eq!(owners.value(0), "bob");
    assert_eq!(tiers.value(0), "silver");
}
