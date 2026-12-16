#![cfg(not(target_arch = "wasm32"))]

use std::sync::Arc;

use arrow_array::{
    Array, BinaryArray, FixedSizeListArray, Float32Array, RecordBatch, RecordBatchIterator,
    RecordBatchReader, StringArray,
};
use arrow_schema::{DataType, Field, Schema};
use sqlly_lance::{CancellationToken, DistanceMetric, LanceAdapter};
use sqlly_services::embedding_lab::{EmbeddingProfileRequest, profile_embeddings};
use sqlly_services::index_lab::{ConfigurationOutcome, IndexLabRunControl, run_index_lab};
use sqlly_services::index_lab_queries::{
    BenchmarkSampleRequest, IndexLabQueryRequest, prepare_index_lab,
};
use sqlly_services::media_lab::{
    MediaGalleryRequest, MediaItemStatus, MediaSourceKind, SimilarityRelation,
    build_media_review_queue, export_review_manifest_jsonl, find_similar_media_items,
    inspect_media_gallery,
};

fn tiny_png(width: u32, height: u32, salt: u8) -> Vec<u8> {
    let mut bytes = Vec::from(&b"\x89PNG\r\n\x1a\n"[..]);
    bytes.extend_from_slice(&13_u32.to_be_bytes());
    bytes.extend_from_slice(b"IHDR");
    bytes.extend_from_slice(&width.to_be_bytes());
    bytes.extend_from_slice(&height.to_be_bytes());
    bytes.extend_from_slice(&[8, 2, 0, 0, salt]);
    bytes.extend_from_slice(&[0, 0, 0, 0]);
    bytes.extend_from_slice(b"\0\0\0\0IEND\xae\x42\x60\x82");
    bytes
}

/// Builds a fixed-size Float32 list whose child field is non-nullable, matching
/// the `Field::new("item", Float32, false)` the fixture schemas declare.
/// `from_iter_primitive` always makes a nullable child, which the schema
/// rejects. A `None` row is a null list whose hidden components are zeros.
fn vectors(rows: Vec<Option<Vec<f32>>>, dimensions: i32) -> FixedSizeListArray {
    let item = Arc::new(Field::new("item", DataType::Float32, false));
    let mut values = Vec::with_capacity(rows.len() * dimensions as usize);
    let mut validity = Vec::with_capacity(rows.len());
    for row in &rows {
        match row {
            Some(components) => {
                assert_eq!(components.len(), dimensions as usize);
                values.extend_from_slice(components);
                validity.push(true);
            }
            None => {
                values.extend(std::iter::repeat_n(0.0, dimensions as usize));
                validity.push(false);
            }
        }
    }
    // A Float32Array built from options carries exactly the row validity we
    // need as its null buffer.
    let nulls = Float32Array::from(
        validity
            .iter()
            .map(|valid| valid.then_some(0.0_f32))
            .collect::<Vec<_>>(),
    )
    .nulls()
    .cloned();
    FixedSizeListArray::try_new(
        item,
        dimensions,
        Arc::new(Float32Array::from(values)),
        nulls,
    )
    .unwrap()
}

fn reader(batch: RecordBatch) -> Box<dyn RecordBatchReader + Send> {
    let schema = batch.schema();
    Box::new(RecordBatchIterator::new(
        vec![Ok(batch)].into_iter(),
        schema,
    ))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn embedding_observatory_profiles_anomalies_pca_and_version_drift() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let conn = lancedb::connect(root.to_str().unwrap())
        .execute()
        .await
        .unwrap();

    let vec_elem = Arc::new(Field::new("item", DataType::Float32, false));
    let schema = Arc::new(Schema::new(vec![
        Field::new("doc_id", DataType::Utf8, false),
        Field::new("category", DataType::Utf8, false),
        Field::new(
            "embedding",
            DataType::FixedSizeList(vec_elem.clone(), 4),
            true,
        ),
    ]));

    let v1_batch = RecordBatch::try_new(
        schema.clone(),
        vec![
            Arc::new(StringArray::from(vec!["d1", "d2", "d3", "d4", "d5", "d6"])),
            Arc::new(StringArray::from(vec![
                "alpha", "alpha", "beta", "beta", "beta", "gamma",
            ])),
            Arc::new(vectors(
                vec![
                    Some(vec![1.0, 0.0, 0.0, 0.0]),
                    Some(vec![1.0, 0.0, 0.0, 0.0]),
                    Some(vec![0.0, 0.0, 0.0, 0.0]),
                    Some(vec![0.5, 0.5, 0.5, 0.5]),
                    Some(vec![f32::NAN, 1.0, 0.0, 0.0]),
                    None,
                ],
                4,
            )),
        ],
    )
    .unwrap();

    let table = conn
        .create_table("chunks", reader(v1_batch))
        .execute()
        .await
        .unwrap();
    let v1 = table.version().await.unwrap();

    table.delete("doc_id = 'd1'").await.unwrap();
    let replacement = RecordBatch::try_new(
        schema,
        vec![
            Arc::new(StringArray::from(vec!["d1"])),
            Arc::new(StringArray::from(vec!["alpha"])),
            Arc::new(vectors(vec![Some(vec![0.0, 2.0, 0.0, 0.0])], 4)),
        ],
    )
    .unwrap();
    table.add(reader(replacement)).execute().await.unwrap();
    let v2 = table.version().await.unwrap();

    let adapter = LanceAdapter::open_embedded(root).await.unwrap();
    let cancel = CancellationToken::new();

    let mut req = EmbeddingProfileRequest::new("chunks", "embedding", "doc_id");
    req.version = Some(v1);
    req.compare_version = Some(v2);
    req.label_column = Some("category".to_owned());
    req.seed = 12345;

    let report = profile_embeddings(&adapter, &req, &cancel).await.unwrap();
    assert_eq!(report.scanned_rows, 6);
    assert_eq!(report.missing_vectors.count, 1);
    assert_eq!(report.non_finite_vectors.count, 1);
    assert_eq!(report.zero_vectors.count, 1);
    assert_eq!(report.constant_vectors.count, 1);
    // Every bucket carries a stable, untranslated id beside its English note.
    let kinds: Vec<&str> = [
        &report.missing_vectors,
        &report.dimension_mismatches,
        &report.non_finite_vectors,
        &report.zero_vectors,
        &report.near_zero_vectors,
        &report.constant_vectors,
        &report.suspicious_norm_outliers,
    ]
    .iter()
    .map(|bucket| bucket.kind.as_str())
    .collect();
    assert_eq!(
        kinds,
        [
            "missing_vectors",
            "dimension_mismatches",
            "non_finite_vectors",
            "zero_vectors",
            "near_zero_vectors",
            "constant_vectors",
            "norm_outliers"
        ]
    );
    assert_eq!(report.duplicate_groups.len(), 1);
    assert_eq!(report.duplicate_groups[0].count, 2);
    assert!(report.pca.is_some());
    assert!(report.cleanup_predicate.as_deref().unwrap().contains("d3"));

    let drift = report.drift.unwrap();
    assert_eq!(drift.changed_vectors, 1);
    assert_eq!(drift.changed_example_ids, vec!["d1".to_owned()]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn media_explorer_and_index_query_sampler_handle_duplicates_and_bounds() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let images_dir = root.join("images");
    std::fs::create_dir_all(&images_dir).unwrap();

    let png_a = tiny_png(16, 16, 0);
    let png_b = tiny_png(16, 16, 1);
    std::fs::write(images_dir.join("p1.png"), &png_a).unwrap();
    std::fs::write(images_dir.join("p2.png"), &png_a).unwrap();
    std::fs::write(images_dir.join("p3.png"), &png_b).unwrap();
    // A PNG cut off after its header: it sniffs fine, but its chunks stop
    // short, so it must be flagged rather than counted as read cleanly.
    let cut_png = tiny_png(16, 16, 2);
    std::fs::write(images_dir.join("bad.png"), &cut_png[..cut_png.len() - 6]).unwrap();

    let conn = lancedb::connect(root.to_str().unwrap())
        .execute()
        .await
        .unwrap();
    let vec_elem = Arc::new(Field::new("item", DataType::Float32, false));
    let schema = Arc::new(Schema::new(vec![
        Field::new("item_id", DataType::Utf8, false),
        Field::new("rel_path", DataType::Utf8, false),
        Field::new("inline_bytes", DataType::Binary, false),
        Field::new("label", DataType::Utf8, false),
        Field::new("expected", DataType::Utf8, false),
        Field::new("vec", DataType::FixedSizeList(vec_elem, 2), false),
    ]));

    let batch = RecordBatch::try_new(
        schema,
        vec![
            Arc::new(StringArray::from(vec!["m1", "m2", "m3", "m4", "m5"])),
            Arc::new(StringArray::from(vec![
                "images/p1.png",
                "images/p2.png",
                "images/p3.png",
                "images/bad.png",
                "https://example.com/remote.png",
            ])),
            Arc::new(BinaryArray::from(vec![
                png_a.as_slice(),
                png_a.as_slice(),
                png_b.as_slice(),
                b"\x89PNG".as_slice(),
                png_b.as_slice(),
            ])),
            Arc::new(StringArray::from(vec!["bag", "bag", "shoe", "hat", "coat"])),
            Arc::new(StringArray::from(vec!["bag", "bag", "boot", "hat", "coat"])),
            Arc::new(vectors(
                vec![
                    Some(vec![1.0, 0.0]),
                    Some(vec![1.0, 0.0]),
                    Some(vec![1.05, 0.0]),
                    Some(vec![0.0, 2.0]),
                    Some(vec![-1.0, 0.0]),
                ],
                2,
            )),
        ],
    )
    .unwrap();
    let table = conn
        .create_table("media", reader(batch))
        .execute()
        .await
        .unwrap();
    let version = table.version().await.unwrap();

    let adapter = LanceAdapter::open_embedded(root).await.unwrap();
    let cancel = CancellationToken::new();

    let mut req = MediaGalleryRequest::new(
        "media",
        "item_id",
        "rel_path",
        MediaSourceKind::ScopedPathColumn,
    );
    req.approved_root = Some(root.to_path_buf());
    req.vector_column = Some("vec".to_owned());
    req.label_column = Some("label".to_owned());
    req.expected_label_column = Some("expected".to_owned());

    let gallery = inspect_media_gallery(&adapter, &req, &cancel)
        .await
        .unwrap();
    assert_eq!(gallery.exact_duplicate_groups.len(), 1);
    assert_eq!(gallery.exact_duplicate_groups[0].item_ids, vec!["m1", "m2"]);
    assert_eq!(gallery.label_mismatch_ids, vec!["m3"]);
    assert!(matches!(
        gallery.items[4].status,
        MediaItemStatus::BlockedRemoteUri { .. }
    ));
    match &gallery.items[3].status {
        MediaItemStatus::CorruptOrUnsupported { reason } => {
            assert!(reason.contains("PNG image is truncated"), "{reason}");
        }
        other => panic!("truncated PNG was not flagged: {other:?}"),
    }
    assert!(gallery.corrupt_or_blocked_ids.contains(&"m4".to_owned()));

    // One folder too deep: the paths already start with images/, so every
    // file is missing rather than corrupt.
    let mut wrong_folder = req.clone();
    wrong_folder.approved_root = Some(images_dir.clone());
    let misplaced = inspect_media_gallery(&adapter, &wrong_folder, &cancel)
        .await
        .unwrap();
    assert_eq!(
        misplaced.items[0].status,
        MediaItemStatus::FileNotFound {
            path: "images/p1.png".to_owned()
        }
    );
    let misplaced_queue = build_media_review_queue(&misplaced, None);
    assert!(
        export_review_manifest_jsonl(&misplaced_queue)
            .unwrap()
            .contains("file not found under the approved folder: images/p1.png")
    );

    let sim = find_similar_media_items(
        &adapter,
        &gallery,
        "m1",
        "vec",
        "item_id",
        DistanceMetric::L2,
        5,
        None,
        Some(0.1),
        &cancel,
    )
    .await
    .unwrap();
    assert!(
        sim.hits
            .iter()
            .any(|h| h.id == "m2" && h.relation == SimilarityRelation::ExactByteDuplicate)
    );
    assert!(
        sim.hits
            .iter()
            .any(|h| h.id == "m3" && h.relation == SimilarityRelation::NearDuplicateCandidate)
    );

    let queue = build_media_review_queue(&gallery, Some(&sim));
    let manifest = export_review_manifest_jsonl(&queue).unwrap();
    assert!(manifest.contains("m2"));
    assert!(manifest.contains("m3"));
    assert!(manifest.contains("m5"));

    let sample_req =
        BenchmarkSampleRequest::new("media", version, "vec", "item_id", 2, 64, 16, 3, 42);
    let mut query_req = IndexLabQueryRequest::new(sample_req).exact_only();
    query_req.k = 3;
    let prepared = prepare_index_lab(&adapter, &query_req, cancel.clone())
        .await
        .unwrap();
    assert_eq!(prepared.sample.query_set.queries.len(), 3);
    let lab_report = run_index_lab(&adapter, &prepared.request, &IndexLabRunControl::default())
        .await
        .unwrap();
    assert_eq!(lab_report.configurations.len(), 1);
    assert_eq!(
        lab_report.configurations[0].outcome,
        ConfigurationOutcome::Completed
    );
    assert_eq!(
        lab_report.configurations[0].recall_at_k.value,
        Some(1.0),
        "the exact reference is its own benchmark"
    );
}

/// Twelve rows with planted problems (v1) and a shifted, rescaled copy (v2).
async fn observatory_fixture(root: &std::path::Path) -> (u64, u64) {
    let conn = lancedb::connect(root.to_str().unwrap())
        .execute()
        .await
        .unwrap();
    let schema = Arc::new(Schema::new(vec![
        Field::new("doc_id", DataType::Int64, false),
        Field::new("source", DataType::Utf8, false),
        Field::new(
            "embedding",
            DataType::FixedSizeList(Arc::new(Field::new("item", DataType::Float32, false)), 3),
            true,
        ),
    ]));
    let rows = |scale: f32| -> Vec<Option<Vec<f32>>> {
        let mut rows: Vec<Option<Vec<f32>>> = (0..8)
            .map(|i| {
                Some(vec![
                    scale * (1.0 + i as f32 * 0.1),
                    scale * 0.5,
                    -0.25 * i as f32,
                ])
            })
            .collect();
        rows.push(Some(vec![0.0, 0.0, 0.0])); // 8: zero
        rows.push(Some(vec![f32::INFINITY, 0.0, 1.0])); // 9: non-finite
        rows.push(None); // 10: missing
        rows.push(Some(vec![scale, scale * 0.5, 0.0])); // 11: duplicate of row 0
        rows
    };
    let make = |scale: f32| {
        RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(arrow_array::Int64Array::from_iter_values(0..12)),
                Arc::new(StringArray::from_iter_values(
                    (0..12).map(|i| if i % 3 == 0 { "crawl" } else { "upload" }),
                )),
                Arc::new(vectors(rows(scale), 3)),
            ],
        )
        .unwrap()
    };
    let table = conn
        .create_table("emb", reader(make(1.0)))
        .execute()
        .await
        .unwrap();
    let v1 = table.version().await.unwrap();
    table.delete("doc_id >= 0").await.unwrap();
    table.add(reader(make(3.0))).execute().await.unwrap();
    let v2 = table.version().await.unwrap();
    (v1, v2)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn observatory_run_is_seeded_deterministic_with_rules_density_and_full_repair_predicate() {
    use sqlly_services::embedding_lab::*;

    let temp = tempfile::tempdir().unwrap();
    let (v1, v2) = observatory_fixture(temp.path()).await;
    let adapter = LanceAdapter::open_embedded(temp.path()).await.unwrap();
    let cancel = CancellationToken::new();

    let mut request = EmbeddingProfileRequest::new("emb", "embedding", "doc_id");
    request.version = Some(v1);
    request.compare_version = Some(v2);
    request.label_column = Some("source".to_owned());
    request.seed = 7;

    let rules = ValidationRuleSet::new(
        "quality",
        "Support KB embeddings",
        vec![
            ValidationRule {
                id: "no-zero".to_owned(),
                description: "No zero vectors".to_owned(),
                check: RuleCheck::MaxAnomalyFraction {
                    class: AnomalyClass::Zero,
                    max_fraction: 0.0,
                },
            },
            ValidationRule {
                id: "dims".to_owned(),
                description: "3-d model".to_owned(),
                check: RuleCheck::ExpectedDimensions { dimensions: 3 },
            },
            ValidationRule {
                id: "norm-shift".to_owned(),
                description: "Mean norm stable".to_owned(),
                check: RuleCheck::MaxAbsMeanNormShift { max_abs_delta: 0.1 },
            },
            ValidationRule {
                id: "provenance".to_owned(),
                description: "Model recorded".to_owned(),
                check: RuleCheck::RequireModelProvenance,
            },
        ],
    );
    // Versioned, serializable rules survive a save/load round trip.
    let rules_path = temp.path().join("rules.json");
    rules.save(&rules_path).unwrap();
    let loaded = ValidationRuleSet::load(&rules_path).unwrap();
    assert_eq!(loaded, rules);
    let revised = loaded.revised(loaded.rules[..2].to_vec());
    assert_eq!(revised.revision, 2);
    assert!(ValidationRuleSet::from_json("{\"schema_version\":99}").is_err());

    let options = ObservatoryOptions {
        rules: Some(rules.clone()),
        ..ObservatoryOptions::default()
    };
    let first = run_embedding_observatory(&adapter, &request, &options, &cancel)
        .await
        .unwrap();
    let second = run_embedding_observatory(&adapter, &request, &options, &cancel)
        .await
        .unwrap();
    assert_eq!(
        serde_json::to_value(&first).unwrap(),
        serde_json::to_value(&second).unwrap(),
        "same seed and version rerun identically"
    );
    assert_eq!(first.rerun_key.resolved_version, v1);

    let profile = &first.profile;
    assert_eq!(profile.scanned_rows, 12);
    assert_eq!(profile.zero_vectors.count, 1);
    assert_eq!(profile.non_finite_vectors.count, 1);
    assert_eq!(profile.missing_vectors.count, 1);
    assert_eq!(profile.duplicate_groups.len(), 1);
    assert!(matches!(
        first.projection,
        ProjectionOutcome::Projected { .. }
    ));
    let components = first.components.as_ref().unwrap();
    assert_eq!(components.dimensions, 3);
    assert!(components.caveat.contains("sample"));
    let density = first.density.as_ref().unwrap();
    assert!(density.zero_distance_points >= 2, "planted duplicate pair");

    let evaluation = first.rule_evaluation.as_ref().unwrap();
    let status = |id: &str| {
        evaluation
            .results
            .iter()
            .find(|r| r.rule_id == id)
            .unwrap()
            .status
    };
    assert_eq!(status("no-zero"), RuleStatus::Fail);
    assert_eq!(status("dims"), RuleStatus::Pass);
    assert_eq!(status("provenance"), RuleStatus::Fail);
    assert_eq!(
        status("norm-shift"),
        RuleStatus::Fail,
        "norms tripled in v2"
    );
    let flags: Vec<_> = evaluation.drift_flags().collect();
    assert_eq!(flags.len(), 1);
    assert!(flags[0].uncertainty.as_ref().unwrap().lower.is_some());
    let drift = first.drift_statistics.as_ref().unwrap();
    assert!(drift.mean_norm_delta.unwrap() > 1.0);

    // UMAP is offered by name but never faked.
    let umap = ObservatoryOptions {
        projection: ProjectionAlgorithm::Umap,
        ..ObservatoryOptions::default()
    };
    let umap_run = run_embedding_observatory(&adapter, &request, &umap, &cancel)
        .await
        .unwrap();
    assert!(matches!(
        umap_run.projection,
        ProjectionOutcome::Unavailable { .. }
    ));

    // The repair predicate lists every verified-invalid row, and the engine
    // agrees on the count.
    let plan = first
        .plan_batch_repair(&RepairPolicy::verified_invalid())
        .unwrap();
    assert_eq!(plan.coverage, RepairCoverage::CompleteTable);
    assert_eq!(plan.listed_ids, 3);
    let predicate = plan.predicate.as_deref().unwrap();
    assert_eq!(predicate, "\"doc_id\" IN (10, 8, 9)");
    let preview = preview_repair_predicate(&adapter, &plan, &cancel)
        .await
        .unwrap();
    assert_eq!(preview.matched_rows, 3);
    assert!(!preview.id_column_not_unique);

    // A bounded policy degrades to a clearly partial review queue.
    let partial = first
        .plan_batch_repair(&RepairPolicy {
            max_predicate_ids: 2,
            ..RepairPolicy::verified_invalid()
        })
        .unwrap();
    assert!(partial.predicate.is_none());
    assert_eq!(
        partial.coverage,
        RepairCoverage::PartialReviewQueue {
            listed: 2,
            total: 3
        }
    );

    // A row budget that stops early is labeled as scanned-rows-only.
    let mut bounded = request.clone();
    bounded.row_budget = 10;
    bounded.compare_version = None;
    let bounded_run = run_embedding_observatory(&adapter, &bounded, &options, &cancel)
        .await
        .unwrap();
    let bounded_plan = bounded_run
        .plan_batch_repair(&RepairPolicy::verified_invalid())
        .unwrap();
    assert_eq!(
        bounded_plan.coverage,
        RepairCoverage::ScannedRowsOnly { scanned_rows: 10 }
    );
    let bounded_eval = bounded_run.rule_evaluation.unwrap();
    let zero_rule = bounded_eval
        .results
        .iter()
        .find(|r| r.rule_id == "no-zero")
        .unwrap();
    assert_eq!(zero_rule.evidence, EvidenceScope::Sampled);
    assert!(zero_rule.uncertainty.is_some());
    let norm_rule = bounded_eval
        .results
        .iter()
        .find(|r| r.rule_id == "norm-shift")
        .unwrap();
    assert_eq!(norm_rule.status, RuleStatus::NotEvaluable);
}

fn clip_model(
    space: &str,
    modality: sqlly_retrieval::Modality,
    dims: usize,
) -> sqlly_retrieval::ModelRef {
    sqlly_retrieval::ModelRef::new(
        sqlly_retrieval::ModelId::new(format!("{space}-model")),
        "sqlly-fixture",
        "clip-fixture",
        "1",
        modality,
        dims,
        sqlly_retrieval::VectorNormalization::None,
        sqlly_retrieval::EmbeddingSpaceId::new(space),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn multimodal_search_needs_a_declared_compatible_model_and_remote_media_stays_scoped() {
    use sqlly_retrieval::{CorpusEmbeddingRef, Modality};
    use sqlly_services::media_lab::*;

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let png = tiny_png(8, 8, 3);
    let wav = b"RIFF\x24\0\0\0WAVEfmt \x10\0\0\0".to_vec();
    let conn = lancedb::connect(root.to_str().unwrap())
        .execute()
        .await
        .unwrap();
    let schema = Arc::new(Schema::new(vec![
        Field::new("item_id", DataType::Utf8, false),
        Field::new("uri", DataType::Utf8, false),
        Field::new("bytes", DataType::Binary, false),
        Field::new("start_s", DataType::Float64, true),
        Field::new("end_s", DataType::Float64, true),
        Field::new(
            "vec",
            DataType::FixedSizeList(Arc::new(Field::new("item", DataType::Float32, false)), 2),
            false,
        ),
    ]));
    let batch = RecordBatch::try_new(
        schema,
        vec![
            Arc::new(StringArray::from(vec!["red-bag", "blue-shoe", "clip"])),
            Arc::new(StringArray::from(vec![
                "https://127.0.0.1/a.png",
                "https://user:pw@cdn.example.com/b.png",
                "http://cdn.example.com/c.png",
            ])),
            Arc::new(BinaryArray::from(vec![
                png.as_slice(),
                png.as_slice(),
                wav.as_slice(),
            ])),
            Arc::new(arrow_array::Float64Array::from(vec![None, None, Some(1.5)])),
            Arc::new(arrow_array::Float64Array::from(vec![None, None, Some(4.0)])),
            Arc::new(vectors(
                vec![
                    Some(vec![1.0, 0.0]),
                    Some(vec![0.0, 1.0]),
                    Some(vec![0.7, 0.7]),
                ],
                2,
            )),
        ],
    )
    .unwrap();
    conn.create_table("gallery", reader(batch))
        .execute()
        .await
        .unwrap();
    let adapter = LanceAdapter::open_embedded(root).await.unwrap();
    let cancel = CancellationToken::new();

    let corpus = CorpusEmbeddingRef::new(clip_model("clip-space", Modality::Image, 2), "fp-1");
    let encoder =
        DeterministicFixtureEncoder::new(clip_model("clip-space", Modality::Multimodal, 2))
            .with_text("a red bag", vec![0.9, 0.1]);
    let mut search = MultimodalSearchRequest {
        table: "gallery".to_owned(),
        version: None,
        vector_column: "vec".to_owned(),
        id_column: "item_id".to_owned(),
        corpus: corpus.clone(),
        query: MultimodalQuery::Text("a red bag".to_owned()),
        k: 2,
        metric: DistanceMetric::L2,
        filter: None,
        network_inference_opt_in: false,
    };
    let report = search_media_with_model(&adapter, &encoder, &search, &cancel)
        .await
        .unwrap();
    assert_eq!(report.hits[0].id, "red-bag");
    assert_eq!(report.query_modality, InputModality::Text);
    assert!(report.caveats.iter().any(|c| c.contains("fixture")));

    // Image queries go through the same declared space.
    search.query = MultimodalQuery::Image(png.clone());
    let image_encoder =
        DeterministicFixtureEncoder::new(clip_model("clip-space", Modality::Multimodal, 2))
            .with_image(&png, vec![0.0, 1.0]);
    let by_image = search_media_with_model(&adapter, &image_encoder, &search, &cancel)
        .await
        .unwrap();
    assert_eq!(by_image.hits[0].id, "blue-shoe");

    // Same dimensions, different declared space: refused.
    let other_space =
        DeterministicFixtureEncoder::new(clip_model("other", Modality::Multimodal, 2));
    assert!(
        search_media_with_model(&adapter, &other_space, &search, &cancel)
            .await
            .is_err()
    );
    // A text-only model cannot search an image corpus.
    search.query = MultimodalQuery::Text("a red bag".to_owned());
    let text_only = DeterministicFixtureEncoder::new(clip_model("clip-space", Modality::Text, 2));
    assert!(
        search_media_with_model(&adapter, &text_only, &search, &cancel)
            .await
            .is_err()
    );
    // Out-of-process encoders need explicit network opt-in.
    let mut declaration = encoder.declaration().clone();
    declaration.locality = ModelLocality::RemoteService;
    assert!(
        check_multimodal_compatibility(&declaration, &corpus, InputModality::Text, 2, false)
            .is_err()
    );
    assert!(
        check_multimodal_compatibility(&declaration, &corpus, InputModality::Text, 2, true).is_ok()
    );

    // Remote URIs: blocked by default, and still blocked for loopback,
    // credentials or plain http once fetching is enabled.
    let mut gallery_request = MediaGalleryRequest::new(
        "gallery",
        "item_id",
        "uri",
        MediaSourceKind::ScopedPathColumn,
    );
    let blocked = inspect_media_gallery(&adapter, &gallery_request, &cancel)
        .await
        .unwrap();
    assert!(
        blocked
            .items
            .iter()
            .all(|item| matches!(item.status, MediaItemStatus::BlockedRemoteUri { .. }))
    );
    gallery_request.remote_policy = RemoteMediaPolicy {
        allow_fetch: true,
        allowed_hosts: vec!["cdn.example.com".to_owned()],
        ..RemoteMediaPolicy::default()
    };
    let enabled = inspect_media_gallery(&adapter, &gallery_request, &cancel)
        .await
        .unwrap();
    let reasons: Vec<String> = enabled
        .items
        .iter()
        .map(|item| match &item.status {
            MediaItemStatus::BlockedRemoteUri { reason } => reason.clone(),
            other => panic!("unexpected {other:?}"),
        })
        .collect();
    assert!(reasons[0].contains("loopback"));
    assert!(reasons[1].contains("credentials"));
    assert!(reasons[2].contains("https"));

    // Audio bytes are hashed but not decoded, and are not called corrupt.
    let inline = MediaGalleryRequest::new(
        "gallery",
        "item_id",
        "bytes",
        MediaSourceKind::InlineBinaryColumn,
    );
    let inline_report = inspect_media_gallery(&adapter, &inline, &cancel)
        .await
        .unwrap();
    assert_eq!(inline_report.exact_duplicate_groups.len(), 1);
    let clip = &inline_report.items[2];
    assert!(clip.sha256.is_some());
    assert!(
        matches!(&clip.status, MediaItemStatus::CorruptOrUnsupported { reason } if reason.contains("audio/wav"))
    );
    assert!(
        !inline_report
            .corrupt_or_blocked_ids
            .contains(&"clip".to_owned())
    );
    assert!(
        build_media_review_queue(&inline_report, None)
            .iter()
            .all(|entry| entry.id != "clip")
    );

    // Timecodes only from real columns; missing values stay unavailable.
    let temporal = temporal_media_metadata(
        &adapter,
        &TemporalMediaRequest {
            table: "gallery".to_owned(),
            version: None,
            id_column: "item_id".to_owned(),
            segment_start_column: Some("start_s".to_owned()),
            segment_end_column: Some("end_s".to_owned()),
            duration_column: None,
            limit: 10,
            offset: 0,
        },
        &cancel,
    )
    .await
    .unwrap();
    assert!(matches!(
        temporal[0].segment_start,
        TemporalValue::Unavailable { .. }
    ));
    assert!(matches!(
        temporal[0].duration,
        TemporalValue::Unavailable { .. }
    ));
    assert_eq!(temporal[2].segment_start.seconds(), Some(1.5));
    assert!(
        matches!(temporal[2].duration, TemporalValue::Derived { seconds, .. } if seconds == 2.5)
    );
}
