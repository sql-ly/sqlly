#![cfg(not(target_arch = "wasm32"))]

//! Embedding Observatory: retrieval-drift signal between versions and
//! columns, and fixed-size vs variable-length dimension validation.

use std::sync::Arc;

use arrow_array::types::Float32Type;
use arrow_array::{
    FixedSizeListArray, Float32Array, ListArray, RecordBatch, RecordBatchIterator,
    RecordBatchReader, StringArray,
};
use arrow_schema::{DataType, Field, Schema};
use sqlly_lance::{CancellationToken, LanceAdapter};
use sqlly_retrieval::{
    DatasetId, JudgedQuery, Judgment, QueryId, RECALL_AT_K, RecordId, SearchInput,
};
use sqlly_services::embedding_lab::{
    ComparisonSpace, EmbeddingProfileRequest, RetrievalDriftRequest, RetrievalDriftSide,
    VectorStorageKind, profile_embeddings, retrieval_drift,
};

const ROWS: usize = 40;
const DIMS: i32 = 4;

fn reader(batch: RecordBatch) -> Box<dyn RecordBatchReader + Send> {
    let schema = batch.schema();
    Box::new(RecordBatchIterator::new(
        vec![Ok(batch)].into_iter(),
        schema,
    ))
}

fn fixed(rows: &[Vec<f32>]) -> FixedSizeListArray {
    let item = Arc::new(Field::new("item", DataType::Float32, false));
    let values: Vec<f32> = rows.iter().flatten().copied().collect();
    FixedSizeListArray::try_new(item, DIMS, Arc::new(Float32Array::from(values)), None).unwrap()
}

fn point(i: usize) -> Vec<f32> {
    let x = i as f32;
    vec![
        (x * 0.7).sin(),
        (x * 1.3).cos(),
        (x * 2.1).sin() * 0.5,
        (i % 5) as f32 * 0.2,
    ]
}

fn drift_schema() -> Arc<Schema> {
    let list =
        || DataType::FixedSizeList(Arc::new(Field::new("item", DataType::Float32, false)), DIMS);
    Arc::new(Schema::new(vec![
        Field::new("doc_id", DataType::Utf8, false),
        Field::new("embedding", list(), false),
        Field::new("embedding_b", list(), false),
    ]))
}

/// `embedding_b` is a scaled copy of `embedding`: a different "model" with
/// the same L2 neighborhoods.
fn drift_batch(vectors: &[Vec<f32>]) -> RecordBatch {
    let scaled: Vec<Vec<f32>> = vectors
        .iter()
        .map(|v| v.iter().map(|x| x * 3.0).collect())
        .collect();
    RecordBatch::try_new(
        drift_schema(),
        vec![
            Arc::new(StringArray::from_iter_values(
                (0..vectors.len()).map(|i| format!("d{i:02}")),
            )),
            Arc::new(fixed(vectors)),
            Arc::new(fixed(&scaled)),
        ],
    )
    .unwrap()
}

/// v1: original; v2: identical rewrite; v3: half the embeddings replaced.
async fn drift_fixture(root: &std::path::Path) -> (u64, u64, u64) {
    let conn = lancedb::connect(root.to_str().unwrap())
        .execute()
        .await
        .unwrap();
    let original: Vec<Vec<f32>> = (0..ROWS).map(point).collect();
    let table = conn
        .create_table("drift", reader(drift_batch(&original)))
        .execute()
        .await
        .unwrap();
    let v1 = table.version().await.unwrap();
    table.delete("doc_id IS NOT NULL").await.unwrap();
    table
        .add(reader(drift_batch(&original)))
        .execute()
        .await
        .unwrap();
    let v2 = table.version().await.unwrap();
    let replaced: Vec<Vec<f32>> = (0..ROWS)
        .map(|i| {
            if i % 2 == 0 {
                point(ROWS * 7 + i * 13)
            } else {
                point(i)
            }
        })
        .collect();
    table.delete("doc_id IS NOT NULL").await.unwrap();
    table
        .add(reader(drift_batch(&replaced)))
        .execute()
        .await
        .unwrap();
    let v3 = table.version().await.unwrap();
    (v1, v2, v3)
}

fn side(version: u64, column: &str) -> RetrievalDriftSide {
    RetrievalDriftSide {
        version: Some(version),
        vector_column: column.to_owned(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retrieval_drift_separates_identical_replaced_and_cross_column_comparisons() {
    let temp = tempfile::tempdir().unwrap();
    let (v1, v2, v3) = drift_fixture(temp.path()).await;
    let adapter = LanceAdapter::open_embedded(temp.path()).await.unwrap();
    let cancel = CancellationToken::new();

    let mut request = RetrievalDriftRequest::new(
        "drift",
        "doc_id",
        side(v1, "embedding"),
        side(v2, "embedding"),
    );
    request.k = 5;
    request.anchor_count = 20;
    request.seed = 11;

    // Identical vectors: every neighborhood agrees.
    let same = retrieval_drift(&adapter, &request, &cancel).await.unwrap();
    assert_eq!(same.comparison, ComparisonSpace::SameColumn);
    assert_eq!(same.corpus_size, ROWS);
    assert_eq!(same.anchors.len(), 20);
    assert_eq!(same.effective_k, 5);
    assert_eq!(same.recall_at_k.mean, Some(1.0));
    assert_eq!(same.ndcg_at_k.mean, Some(1.0));
    assert_eq!(same.recall_at_k.interval.sample_size, 20);
    assert!(!same.corpus_sampled);
    assert!(same.caveats.iter().any(|c| c.contains("not proof")));

    // Replaced embeddings: agreement drops, with an interval below 1.
    request.candidate = side(v3, "embedding");
    let replaced = retrieval_drift(&adapter, &request, &cancel).await.unwrap();
    let recall = replaced.recall_at_k.mean.unwrap();
    assert!(recall < 0.8, "recall {recall}");
    assert!(replaced.recall_at_k.interval.upper.unwrap() < 1.0);
    assert!(
        replaced
            .anchors
            .iter()
            .any(|anchor| anchor.recall_at_k < 1.0)
    );

    // Same seed: same anchors and numbers. Another seed picks other anchors.
    let again = retrieval_drift(&adapter, &request, &cancel).await.unwrap();
    assert_eq!(again, replaced);
    request.seed = 12;
    let reseeded = retrieval_drift(&adapter, &request, &cancel).await.unwrap();
    let ids = |report: &sqlly_services::embedding_lab::RetrievalDriftReport| {
        report
            .anchors
            .iter()
            .map(|a| a.id.clone())
            .collect::<Vec<_>>()
    };
    assert_ne!(ids(&reseeded), ids(&replaced));
    request.seed = 11;

    // A different column (scaled copy = another "model" with the same
    // neighborhoods) compares by neighborhood only and agrees fully.
    request.candidate = side(v1, "embedding_b");
    let cross = retrieval_drift(&adapter, &request, &cancel).await.unwrap();
    assert_eq!(cross.comparison, ComparisonSpace::DifferentColumns);
    assert_eq!(cross.recall_at_k.mean, Some(1.0));
    assert!(cross.caveats.iter().any(|c| c.contains("never subtracted")));

    // A small corpus budget samples by seeded ID hash: both sides keep the
    // same IDs, and the sample caveat appears.
    request.candidate = side(v2, "embedding");
    request.corpus_budget = 16;
    let sampled = retrieval_drift(&adapter, &request, &cancel).await.unwrap();
    assert!(sampled.corpus_sampled);
    assert_eq!(sampled.corpus_size, 16);
    assert_eq!(sampled.baseline_only_ids + sampled.candidate_only_ids, 0);
    assert_eq!(sampled.recall_at_k.mean, Some(1.0));
    assert!(
        sampled
            .caveats
            .iter()
            .any(|c| c.contains("seeded sample of 16"))
    );

    // Identical sides are refused rather than reported as perfect.
    request.candidate = side(v1, "embedding");
    assert!(retrieval_drift(&adapter, &request, &cancel).await.is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retrieval_drift_evaluates_a_judged_suite_on_both_sides() {
    let temp = tempfile::tempdir().unwrap();
    let (v1, _v2, v3) = drift_fixture(temp.path()).await;
    let adapter = LanceAdapter::open_embedded(temp.path()).await.unwrap();
    let cancel = CancellationToken::new();

    // Judge d01's true v1 neighbors relevant (it keeps its vector in v3, but
    // half its neighbors move).
    let anchor = point(1);
    let mut by_distance: Vec<(f32, usize)> = (0..ROWS)
        .filter(|i| *i != 1)
        .map(|i| {
            let d = point(i)
                .iter()
                .zip(&anchor)
                .map(|(a, b)| (a - b) * (a - b))
                .sum::<f32>();
            (d, i)
        })
        .collect();
    by_distance.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
    let mut query = JudgedQuery::new(
        QueryId::new("q1"),
        DatasetId::new("drift"),
        SearchInput::SimilarToRow(RecordId::new("d01")),
        5,
    );
    for (_, i) in by_distance.iter().take(5) {
        query
            .judgments
            .insert(RecordId::new(format!("d{i:02}")), Judgment::human(1));
    }
    let text = JudgedQuery::new(
        QueryId::new("q2"),
        DatasetId::new("drift"),
        SearchInput::Text("refund policy".into()),
        5,
    );

    let mut request = RetrievalDriftRequest::new(
        "drift",
        "doc_id",
        side(v1, "embedding"),
        side(v3, "embedding"),
    );
    request.k = 5;
    request.judged_queries = vec![query, text];
    let report = retrieval_drift(&adapter, &request, &cancel).await.unwrap();
    let judged = report.judged.unwrap();
    assert_eq!(judged.evaluated_queries, 1);
    assert_eq!(judged.skipped.len(), 1);
    assert_eq!(judged.skipped[0].query_id, "q2");
    let recall = judged
        .metrics
        .iter()
        .find(|metric| metric.metric == RECALL_AT_K)
        .unwrap();
    assert_eq!(recall.queries, 1);
    assert_eq!(recall.baseline_mean, Some(1.0));
    assert!(recall.candidate_mean.unwrap() < 1.0);
    assert!(recall.mean_delta.unwrap() < 0.0);
    // One query: no interval is claimed.
    assert!(recall.delta_interval.lower.is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn profile_reports_fixed_size_and_variable_length_dimensions_separately() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let (v1, _, _) = drift_fixture(root).await;
    let conn = lancedb::connect(root.to_str().unwrap())
        .execute()
        .await
        .unwrap();
    let schema = Arc::new(Schema::new(vec![
        Field::new("doc_id", DataType::Utf8, false),
        Field::new(
            "raw",
            DataType::List(Arc::new(Field::new_list_field(DataType::Float32, true))),
            true,
        ),
    ]));
    let ragged = ListArray::from_iter_primitive::<Float32Type, _, _>(vec![
        Some(vec![Some(1.0), Some(0.0), Some(0.5)]),
        Some(vec![Some(0.2), Some(0.4), Some(0.6)]),
        Some(vec![]),
        Some(vec![Some(1.0), Some(2.0)]),
        None,
        Some(vec![Some(1.0), Some(2.0), Some(3.0), Some(4.0)]),
    ]);
    let batch = RecordBatch::try_new(
        schema,
        vec![
            Arc::new(StringArray::from(vec!["r1", "r2", "r3", "r4", "r5", "r6"])),
            Arc::new(ragged),
        ],
    )
    .unwrap();
    conn.create_table("ragged", reader(batch))
        .execute()
        .await
        .unwrap();
    let adapter = LanceAdapter::open_embedded(root).await.unwrap();
    let cancel = CancellationToken::new();

    let mut variable = EmbeddingProfileRequest::new("ragged", "raw", "doc_id");
    variable.expected_dimensions = Some(3);
    let report = profile_embeddings(&adapter, &variable, &cancel)
        .await
        .unwrap();
    let layout = &report.vector_layout;
    assert_eq!(layout.storage, VectorStorageKind::VariableList);
    assert!(!layout.expected_from_schema);
    assert!(layout.fixed_size.is_none());
    let check = layout.variable_length.as_ref().unwrap();
    assert_eq!(check.rows_checked, 5);
    assert_eq!(check.dimension_mismatches, 3);
    assert_eq!(check.empty_arrays, 1);
    assert_eq!((check.min_length, check.max_length), (Some(0), Some(4)));
    assert_eq!(check.length_counts.get(&3), Some(&2));
    assert_eq!(report.dimension_mismatches.count, 3);
    assert_eq!(report.missing_vectors.count, 1);

    // Typed fixed-size column: dimension comes from the schema...
    let mut fixed_request = EmbeddingProfileRequest::new("drift", "embedding", "doc_id");
    fixed_request.version = Some(v1);
    let report = profile_embeddings(&adapter, &fixed_request, &cancel)
        .await
        .unwrap();
    let layout = &report.vector_layout;
    assert_eq!(layout.storage, VectorStorageKind::FixedSizeList);
    assert!(layout.expected_from_schema);
    assert!(layout.variable_length.is_none());
    let check = layout.fixed_size.as_ref().unwrap();
    assert_eq!(check.schema_dimensions, Some(DIMS as usize));
    assert_eq!((check.rows_checked, check.dimension_mismatches), (ROWS, 0));

    // ...and an expectation that contradicts the declared type flags every row.
    fixed_request.expected_dimensions = Some(8);
    let report = profile_embeddings(&adapter, &fixed_request, &cancel)
        .await
        .unwrap();
    let check = report.vector_layout.fixed_size.as_ref().unwrap();
    assert_eq!(check.dimension_mismatches, ROWS);
    assert!(!report.vector_layout.expected_from_schema);
}
