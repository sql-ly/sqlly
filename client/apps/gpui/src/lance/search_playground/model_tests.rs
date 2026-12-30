use sqlly_lance::{IndexList, IndexMetadata};

use super::*;

fn index(name: &str, kind: &str, column: &str, details: serde_json::Value) -> IndexMetadata {
    IndexMetadata {
        id: None,
        name: name.into(),
        index_type: kind.into(),
        type_url: None,
        columns: vec![column.into()],
        field_ids: None,
        dataset_versions: None,
        index_versions: None,
        created_at: None,
        indexed_rows: None,
        unindexed_rows: None,
        size_bytes: None,
        segment_count: None,
        details: Some(details),
    }
}

fn list(indices: Vec<IndexMetadata>) -> IndexList {
    IndexList {
        table: "chunks".into(),
        resolved_version: 3,
        indices,
    }
}

fn vector_request() -> SearchRequest {
    SearchRequest::new("chunks", "embedding", vec![1.0, 0.0])
}

#[test]
fn full_text_columns_come_only_from_single_column_fts_indexes() {
    let mut inverted = index("body_idx", "Inverted", "body", serde_json::json!({}));
    inverted.type_url = Some("/lance.table.InvertedIndexDetails".into());
    let mut two_columns = index("pair", "FTS", "title", serde_json::json!({}));
    two_columns.columns.push("body".into());
    let indexes = list(vec![
        index(
            "vec",
            "IVF_PQ",
            "embedding",
            serde_json::json!({"metric_type": "L2"}),
        ),
        inverted,
        index("title_idx", "FTS", "title", serde_json::json!({})),
        two_columns,
        index("region_idx", "BTree", "region", serde_json::json!({})),
    ]);
    assert_eq!(full_text_columns(Some(&indexes)), ["body", "title"]);
    assert!(full_text_columns(None).is_empty());
}

#[test]
fn exact_search_offers_every_metric() {
    let indexes = list(vec![index(
        "vec",
        "IVF_PQ",
        "embedding",
        serde_json::json!({"metric_type": "COSINE"}),
    )]);
    let choice = compatible_metrics(
        Some(&indexes),
        Some("embedding"),
        SearchMode::Exact,
        PlaygroundMode::Vector,
    );
    assert_eq!(choice.allowed, ALL_METRICS);
    assert!(choice.hidden.is_empty());
    assert_eq!(choice.note, MetricNote::ExactAll);
}

#[test]
fn ann_search_offers_only_the_index_metric_and_explains_the_hidden_ones() {
    let indexes = list(vec![index(
        "embedding_idx",
        "IVF_HNSW_SQ",
        "embedding",
        serde_json::json!({"metric_type": "COSINE"}),
    )]);
    let choice = compatible_metrics(
        Some(&indexes),
        Some("embedding"),
        SearchMode::Approximate,
        PlaygroundMode::Hybrid,
    );
    assert_eq!(choice.allowed, [DistanceMetric::Cosine]);
    assert_eq!(choice.hidden, [DistanceMetric::L2, DistanceMetric::Dot]);
    assert_eq!(
        choice.note,
        MetricNote::IndexMetric {
            index: "embedding_idx".into(),
            metrics: vec![DistanceMetric::Cosine],
        }
    );
    // An incompatible current choice moves to the index metric.
    assert_eq!(
        choice.resolve(DistanceMetric::L2),
        Some(DistanceMetric::Cosine)
    );
    assert_eq!(
        choice.resolve(DistanceMetric::Cosine),
        Some(DistanceMetric::Cosine)
    );
}

#[test]
fn ann_without_a_usable_index_metric_hides_nothing_and_says_why() {
    let other_column = list(vec![index(
        "vec",
        "IVF_PQ",
        "other",
        serde_json::json!({"metric_type": "DOT"}),
    )]);
    let none = compatible_metrics(
        Some(&other_column),
        Some("embedding"),
        SearchMode::Approximate,
        PlaygroundMode::Vector,
    );
    assert_eq!(none.allowed, ALL_METRICS);
    assert_eq!(none.note, MetricNote::NoVectorIndex);

    let legacy = list(vec![index(
        "old",
        "IVF_PQ",
        "embedding",
        serde_json::json!({}),
    )]);
    let unreported = compatible_metrics(
        Some(&legacy),
        Some("embedding"),
        SearchMode::Approximate,
        PlaygroundMode::FilteredVector,
    );
    assert_eq!(unreported.allowed, ALL_METRICS);
    assert_eq!(
        unreported.note,
        MetricNote::IndexMetricUnreported {
            index: "old".into()
        }
    );

    let hamming = list(vec![index(
        "bits",
        "IVF_FLAT",
        "embedding",
        serde_json::json!({"metric_type": "HAMMING"}),
    )]);
    assert_eq!(
        vector_index_metric(&hamming.indices[0]),
        IndexMetric::Other("HAMMING".into())
    );

    let unloaded = compatible_metrics(
        None,
        Some("embedding"),
        SearchMode::Approximate,
        PlaygroundMode::Vector,
    );
    assert_eq!(unloaded.note, MetricNote::IndexesUnknown);

    let full_text = compatible_metrics(
        Some(&legacy),
        Some("embedding"),
        SearchMode::Approximate,
        PlaygroundMode::FullText,
    );
    assert!(full_text.allowed.is_empty());
    assert_eq!(full_text.note, MetricNote::NotUsed);
}

#[test]
fn filters_follow_the_mode_and_stage() {
    let mut draft = PlaygroundDraft {
        filter: " region = 'US' ".into(),
        ..Default::default()
    };
    // Plain vector mode never filters, even with text in the box.
    assert_eq!(draft.filter(), Ok(None));
    draft.mode = PlaygroundMode::FilteredVector;
    assert_eq!(draft.filter(), Ok(Some(("region = 'US'".into(), true))));
    draft.stage = FilterStage::PostFilter;
    assert_eq!(draft.filter(), Ok(Some(("region = 'US'".into(), false))));
    draft.filter = "   ".into();
    assert_eq!(draft.filter(), Err(PlaygroundError::FilterRequired));
    draft.mode = PlaygroundMode::FullText;
    assert_eq!(draft.filter(), Ok(None));
    draft.filter = "a = 1\u{0}".into();
    assert_eq!(draft.filter(), Err(PlaygroundError::Filter));
}

#[test]
fn full_text_requests_need_an_indexed_column_and_text() {
    let columns = vec!["body".to_string()];
    let mut draft = PlaygroundDraft {
        mode: PlaygroundMode::FullText,
        text_query: "  refund policy ".into(),
        filter: "lang = 'en'".into(),
        stage: FilterStage::PostFilter,
        ..Default::default()
    };
    assert_eq!(
        draft.full_text_request("chunks", Some(4), 7, &[]),
        Err(PlaygroundError::NoFullTextIndex)
    );
    assert_eq!(
        draft.full_text_request("chunks", Some(4), 7, &columns),
        Err(PlaygroundError::NoTextColumn)
    );
    draft.set_full_text_columns(&columns);
    assert_eq!(draft.text_column.as_deref(), Some("body"));
    let request = draft
        .full_text_request("chunks", Some(4), 7, &columns)
        .unwrap();
    assert_eq!(request.text_column, "body");
    assert_eq!(request.query, "refund policy");
    assert_eq!(request.version, Some(4));
    assert_eq!(request.k, 7);
    assert_eq!(request.filter.as_deref(), Some("lang = 'en'"));
    assert!(!request.prefilter);
    draft.text_query = " ".into();
    assert_eq!(
        draft.full_text_request("chunks", None, 7, &columns),
        Err(PlaygroundError::TextQuery)
    );
    // A column that lost its index is replaced by an indexed one.
    draft.text_column = Some("gone".into());
    draft.set_full_text_columns(&columns);
    assert_eq!(draft.text_column.as_deref(), Some("body"));
}

#[test]
fn hybrid_requests_validate_the_rrf_rank_constant() {
    let columns = vec!["body".to_string()];
    let mut draft = PlaygroundDraft {
        mode: PlaygroundMode::Hybrid,
        text_query: "refund".into(),
        text_column: Some("body".into()),
        ..Default::default()
    };
    let request = draft.hybrid_request(vector_request(), &columns).unwrap();
    assert_eq!(request.rrf.rank_constant, DEFAULT_RRF_RANK_CONSTANT);
    assert_eq!(request.vector.vector_column, "embedding");
    draft.rank_constant = "10".into();
    assert_eq!(
        draft
            .hybrid_request(vector_request(), &columns)
            .unwrap()
            .rrf
            .rank_constant,
        10
    );
    for bad in ["0", "-1", "abc", "10001", ""] {
        draft.rank_constant = bad.into();
        assert_eq!(
            draft.hybrid_request(vector_request(), &columns),
            Err(PlaygroundError::RankConstant),
            "{bad}"
        );
    }
}

fn snapshot() -> VectorSnapshot {
    VectorSnapshot {
        vector_column: Some("embedding".into()),
        vector_json: "[0.5, 1, -2]".into(),
        top_k: 12,
        metric: DistanceMetric::Dot,
        execution: SearchMode::Approximate,
    }
}

#[test]
fn saved_config_keeps_only_the_fields_the_mode_uses() {
    let draft = PlaygroundDraft {
        mode: PlaygroundMode::FullText,
        text_query: "refund".into(),
        text_column: Some("body".into()),
        filter: "lang = 'en'".into(),
        ..Default::default()
    };
    let config = saved_config(&draft, &snapshot());
    assert_eq!(config.mode, PlaygroundMode::FullText);
    assert_eq!(config.top_k, 12);
    assert_eq!(config.vector_column, None);
    assert_eq!(config.metric, None);
    assert_eq!(config.text_column.as_deref(), Some("body"));
    assert_eq!(config.filter.as_deref(), Some("lang = 'en'"));
    assert_eq!(config.filter_stage, Some(FilterStage::PreFilter));
    assert_eq!(config.rrf_rank_constant, None);
    let inputs = saved_inputs(&draft, &snapshot());
    assert_eq!(inputs.vector, None);
    assert_eq!(inputs.text.as_deref(), Some("refund"));

    let vector = PlaygroundDraft::default();
    let config = saved_config(&vector, &snapshot());
    assert_eq!(config.metric, Some(DistanceMetric::Dot));
    assert_eq!(config.execution, Some(SearchMode::Approximate));
    assert_eq!(config.filter, None);
    assert_eq!(
        saved_inputs(&vector, &snapshot()).vector,
        Some(vec![0.5, 1.0, -2.0])
    );
}

#[test]
fn loading_a_saved_search_restores_forms_and_picks_the_version() {
    let draft = PlaygroundDraft {
        mode: PlaygroundMode::Hybrid,
        text_query: "refund".into(),
        text_column: Some("body".into()),
        filter: "region = 'US'".into(),
        stage: FilterStage::PostFilter,
        rank_constant: "30".into(),
        ..PlaygroundDraft::default()
    };
    let saved = SavedSearch::new(
        "hybrid",
        "conn",
        "chunks",
        Some(9),
        saved_config(&draft, &snapshot()),
        saved_inputs(&draft, &snapshot()),
        true,
    )
    .unwrap();
    let pinned = load_saved(&saved, RerunVersion::Pinned);
    assert_eq!(pinned.draft, draft);
    assert_eq!(pinned.version, Some(9));
    assert_eq!(pinned.vector_json.as_deref(), Some("[0.5,1.0,-2.0]"));
    assert_eq!(pinned.metric, Some(DistanceMetric::Dot));
    assert_eq!(pinned.top_k, 12);
    assert!(!pinned.inputs_missing);
    assert_eq!(load_saved(&saved, RerunVersion::Current).version, None);

    let private = SavedSearch::new(
        "private",
        "conn",
        "chunks",
        Some(9),
        saved_config(&draft, &snapshot()),
        saved_inputs(&draft, &snapshot()),
        false,
    )
    .unwrap();
    let loaded = load_saved(&private, RerunVersion::Pinned);
    assert!(loaded.inputs_missing);
    assert_eq!(loaded.vector_json, None);
    assert!(loaded.draft.text_query.is_empty());
    assert_eq!(loaded.draft.filter, "region = 'US'");
}

#[test]
fn every_mode_and_stage_has_a_distinct_label() {
    let mut keys: Vec<_> = PLAYGROUND_MODES
        .iter()
        .map(|m| mode_label_key(*m))
        .collect();
    keys.extend(FILTER_STAGES.iter().map(|s| stage_label_key(*s)));
    keys.extend(FILTER_STAGES.iter().map(|s| stage_semantics_key(*s)));
    let before = keys.len();
    keys.sort_unstable();
    keys.dedup();
    assert_eq!(keys.len(), before);
}

#[test]
fn the_summary_names_a_version_only_when_the_breadcrumb_does_not() {
    assert_eq!(summary_version(23, Some(23)), None);
    assert_eq!(summary_version(21, Some(23)), Some(21));
    assert_eq!(summary_version(7, None), Some(7));
}

fn hit_columns() -> Vec<sqlly_core::ResultColumn> {
    ["_rank", "chunk_id", "_distance"]
        .iter()
        .map(|name| sqlly_core::ResultColumn {
            name: (*name).into(),
            data_type: "Utf8".into(),
            nullable: true,
        })
        .collect()
}

#[test]
fn the_search_verdict_names_the_best_match_and_its_distance() {
    use sqlly_core::CellValue;
    let rows = vec![vec![
        CellValue::I64(1),
        CellValue::String("chunk-00043".into()),
        CellValue::F64(0.12),
    ]];
    let best = best_match(&hit_columns(), &rows, "chunk_id").unwrap();
    assert_eq!(best.id, "chunk-00043");
    assert_eq!(best.score_column, "_distance");
    let text = search_verdict_text(10, 19, 23, Some(23), Some(&best));
    assert!(text.contains("chunk-00043"), "{text}");
    assert!(text.contains("0.1200"), "{text}");
    assert!(
        !text.contains("23"),
        "the breadcrumb already shows the version: {text}"
    );
}

#[test]
fn the_search_verdict_handles_no_rows_and_a_missing_id_column() {
    assert_eq!(best_match(&hit_columns(), &[], "chunk_id"), None);
    let rows = vec![vec![
        sqlly_core::CellValue::I64(1),
        sqlly_core::CellValue::String("x".into()),
        sqlly_core::CellValue::F64(0.5),
    ]];
    assert_eq!(best_match(&hit_columns(), &rows, "doc_id"), None);
    let empty = search_verdict_text(0, 4, 23, Some(23), None);
    assert!(empty.contains('4'), "{empty}");
    let older = search_verdict_text(3, 4, 21, Some(23), None);
    assert!(
        older.contains("21"),
        "a pinned older version is named: {older}"
    );
}

#[test]
fn options_summary_names_only_what_differs_from_a_fresh_search() {
    let columns = vec!["text".to_string(), "title".to_string()];
    let fresh = PlaygroundDraft::default();
    let none =
        OptionOverrides::for_mode(PlaygroundMode::Vector, None, false, None, &fresh, &columns);
    assert_eq!(none, OptionOverrides::default());
    assert!(none.summary().is_empty());

    let draft = PlaygroundDraft {
        mode: PlaygroundMode::Hybrid,
        text_column: Some("title".into()),
        filter: "region = 'US'".into(),
        stage: FilterStage::PostFilter,
        rank_constant: "20".into(),
        ..PlaygroundDraft::default()
    };
    let hybrid = OptionOverrides::for_mode(
        PlaygroundMode::Hybrid,
        Some("embedding".into()),
        true,
        Some(DistanceMetric::Cosine),
        &draft,
        &columns,
    );
    let summary = hybrid.summary();
    assert_eq!(summary.len(), 7, "{summary:?}");
    assert!(summary.contains(&crate::localization::text(
        "lance.search.options.summary_filter_set"
    )));
    assert!(summary.iter().any(|part| part.contains("embedding")));
    assert!(summary.iter().any(|part| part.contains("Cosine")));
    assert!(summary.iter().any(|part| part.contains("20")));
}

#[test]
fn options_summary_ignores_settings_the_mode_does_not_use() {
    let columns = vec!["text".to_string()];
    let draft = PlaygroundDraft {
        filter: "id > 3".into(),
        rank_constant: "20".into(),
        text_column: Some("text".into()),
        ..PlaygroundDraft::default()
    };
    // Full text: no vector settings, no RRF k; the only indexed text field
    // is the default one.
    let full_text = OptionOverrides::for_mode(
        PlaygroundMode::FullText,
        Some("embedding".into()),
        true,
        Some(DistanceMetric::Dot),
        &draft,
        &columns,
    );
    assert_eq!(
        full_text,
        OptionOverrides {
            filter_set: true,
            ..OptionOverrides::default()
        }
    );
    // A filtered-vector search shows its required filter up front, so the
    // collapsed line does not repeat it.
    let filtered = OptionOverrides::for_mode(
        PlaygroundMode::FilteredVector,
        None,
        false,
        None,
        &draft,
        &columns,
    );
    assert!(!filtered.filter_set);
    // A plain vector search has no filter at all.
    let vector =
        OptionOverrides::for_mode(PlaygroundMode::Vector, None, false, None, &draft, &columns);
    assert!(!vector.filter_set && vector.rank_constant.is_none());
}

#[test]
fn hybrid_requests_wire_linear_fusion_and_validate_vector_weight() {
    let columns = vec!["body".to_string()];
    let mut draft = PlaygroundDraft {
        mode: PlaygroundMode::Hybrid,
        text_query: "refund".into(),
        text_column: Some("body".into()),
        fusion_strategy: PlaygroundFusionStrategy::Linear,
        vector_weight: "0.7".into(),
        ..Default::default()
    };
    assert_eq!(draft.weight_split_percentages(), Some((70, 30)));
    let request = draft.hybrid_request(vector_request(), &columns).unwrap();
    assert_eq!(
        request.effective_fusion(),
        FusionStrategy::Linear { vector_weight: 0.7 }
    );
    for bad in ["-0.1", "1.1", "NaN", "inf", "abc", ""] {
        draft.vector_weight = bad.into();
        assert_eq!(
            draft.hybrid_request(vector_request(), &columns),
            Err(PlaygroundError::LinearWeight),
            "{bad}"
        );
    }
}

#[test]
fn rerank_config_validates_provider_endpoint_model_and_api_key() {
    let mut draft = PlaygroundDraft::default();
    assert_eq!(draft.rerank_config(), Ok(None));

    draft.reranker_provider = PlaygroundRerankerProvider::BgeLocal;
    let bge = draft.rerank_config().unwrap().unwrap();
    assert_eq!(bge.provider, sqlly_ai::rerank::RerankerProvider::BgeLocal);
    assert_eq!(bge.endpoint, sqlly_ai::rerank::DEFAULT_BGE_LOCAL_RERANK_URL);
    assert_eq!(bge.model, sqlly_ai::rerank::DEFAULT_BGE_LOCAL_RERANK_MODEL);
    assert_eq!(bge.api_key, None);

    draft.reranker_endpoint = "ftp://localhost:8080/rerank".into();
    assert_eq!(
        draft.rerank_config(),
        Err(PlaygroundError::RerankerEndpoint)
    );

    draft.reranker_endpoint = "http://127.0.0.1:9000/rerank".into();
    draft.reranker_provider = PlaygroundRerankerProvider::Cohere;
    draft.reranker_api_key = "test-secret-cohere-key".into();
    let cohere = draft.rerank_config().unwrap().unwrap();
    assert_eq!(cohere.provider, sqlly_ai::rerank::RerankerProvider::Cohere);
    assert_eq!(cohere.api_key.as_deref(), Some("test-secret-cohere-key"));
}

#[test]
fn saved_search_never_persists_reranker_api_key() {
    let secret = "super-secret-reranker-token-xyz";
    let draft = PlaygroundDraft {
        mode: PlaygroundMode::Hybrid,
        text_query: "refund".into(),
        text_column: Some("body".into()),
        fusion_strategy: PlaygroundFusionStrategy::Linear,
        vector_weight: "0.75".into(),
        reranker_provider: PlaygroundRerankerProvider::Cohere,
        reranker_model: "rerank-v3.5".into(),
        reranker_api_key: secret.into(),
        ..Default::default()
    };
    let saved = SavedSearch::new(
        "hybrid-secret-check",
        "conn",
        "chunks",
        Some(9),
        saved_config(&draft, &snapshot()),
        saved_inputs(&draft, &snapshot()),
        true,
    )
    .unwrap();
    let json = serde_json::to_string(&saved).unwrap();
    assert!(
        !json.contains(secret),
        "saved search JSON must never contain plaintext reranker API key"
    );
}

#[test]
fn apply_rerank_to_rows_reorders_and_attaches_rerank_score() {
    use crate::lance::search_playground::backend::{
        apply_rerank_to_rows, extract_rerank_documents,
    };
    use sqlly_ai::rerank::RerankHit;
    use sqlly_core::{CellValue, ResultColumn};

    let mut columns = vec![
        ResultColumn {
            name: "id".into(),
            data_type: "Utf8".into(),
            nullable: false,
        },
        ResultColumn {
            name: "body".into(),
            data_type: "Utf8".into(),
            nullable: false,
        },
        ResultColumn {
            name: "_relevance_score".into(),
            data_type: "Float64".into(),
            nullable: false,
        },
    ];
    let rows = vec![
        vec![
            CellValue::String("doc-0".into()),
            CellValue::String("first document".into()),
            CellValue::F64(0.5),
        ],
        vec![
            CellValue::String("doc-1".into()),
            CellValue::String("second document".into()),
            CellValue::F64(0.4),
        ],
    ];
    let docs = extract_rerank_documents(&columns, &rows, "body", Some("id"));
    assert_eq!(docs.len(), 2);
    assert_eq!(docs[0].id, "doc-0");
    assert_eq!(docs[1].text, "second document");

    let hits = vec![
        RerankHit {
            index: 1,
            score: 0.98,
        },
        RerankHit {
            index: 0,
            score: 0.25,
        },
    ];
    let reordered = apply_rerank_to_rows(&mut columns, rows, &hits);
    assert_eq!(reordered.len(), 2);
    assert_eq!(reordered[0][0], CellValue::String("doc-1".into()));
    assert_eq!(reordered[0][3], CellValue::F64(0.98));
    let best = best_match(&columns, &reordered, "id").unwrap();
    assert_eq!(best.id, "doc-1");
    assert_eq!(best.score_column, "_rerank_score");
    assert!((best.score - 0.98).abs() < 1e-6);
}

#[test]
fn option_overrides_reflect_linear_weight_and_reranker_in_hybrid_mode() {
    let columns = vec!["body".to_string()];
    let draft = PlaygroundDraft {
        mode: PlaygroundMode::Hybrid,
        text_column: Some("body".into()),
        fusion_strategy: PlaygroundFusionStrategy::Linear,
        vector_weight: "0.75".into(),
        reranker_provider: PlaygroundRerankerProvider::Jina,
        ..Default::default()
    };
    let hybrid =
        OptionOverrides::for_mode(PlaygroundMode::Hybrid, None, false, None, &draft, &columns);
    assert_eq!(hybrid.rank_constant, None);
    assert_eq!(hybrid.linear_weight.as_deref(), Some("0.75"));
    assert_eq!(hybrid.reranker, Some(PlaygroundRerankerProvider::Jina));

    let vector =
        OptionOverrides::for_mode(PlaygroundMode::Vector, None, false, None, &draft, &columns);
    assert_eq!(vector.linear_weight, None);
    assert_eq!(vector.reranker, None);
}

#[test]
fn a_binary_column_offers_only_hamming_in_every_vector_mode() {
    let indexes = list(vec![index(
        "bits_idx",
        "IVF_FLAT",
        "bits",
        serde_json::json!({"metric_type": "HAMMING"}),
    )]);
    for execution in [SearchMode::Exact, SearchMode::Approximate] {
        let choice = column_metrics(
            true,
            Some(&indexes),
            Some("bits"),
            execution,
            PlaygroundMode::Vector,
        );
        assert_eq!(choice.allowed, [DistanceMetric::Hamming]);
        assert_eq!(choice.note, MetricNote::BinaryColumn);
        // The form's Hamming default stays; a float metric moves to it.
        for current in [DistanceMetric::Hamming, DistanceMetric::L2] {
            assert_eq!(choice.resolve(current), Some(DistanceMetric::Hamming));
        }
    }
    let float = column_metrics(
        false,
        None,
        Some("embedding"),
        SearchMode::Exact,
        PlaygroundMode::Vector,
    );
    assert!(!float.allowed.contains(&DistanceMetric::Hamming));
    let text = column_metrics(
        true,
        None,
        None,
        SearchMode::Exact,
        PlaygroundMode::FullText,
    );
    assert_eq!(text.note, MetricNote::NotUsed);
}

#[test]
fn a_saved_hybrid_search_keeps_its_fusion_and_reranker_but_no_key() {
    let draft = PlaygroundDraft {
        mode: PlaygroundMode::Hybrid,
        text_query: "coffee".into(),
        text_column: Some("body".into()),
        fusion_strategy: PlaygroundFusionStrategy::Linear,
        vector_weight: "0.7".into(),
        reranker_provider: PlaygroundRerankerProvider::BgeLocal,
        reranker_model: "my-model".into(),
        reranker_endpoint: "http://127.0.0.1:9000/rerank".into(),
        reranker_top_n: "3".into(),
        reranker_api_key: "secret".into(),
        ..PlaygroundDraft::default()
    };
    let saved = SavedSearch::new(
        "tuned",
        "c",
        "chunks",
        Some(3),
        saved_config(&draft, &snapshot()),
        saved_inputs(&draft, &snapshot()),
        true,
    )
    .unwrap();
    let json = serde_json::to_string(&saved).unwrap();
    assert!(!json.contains("secret"));
    let loaded = load_saved(&serde_json::from_str(&json).unwrap(), RerunVersion::Pinned).draft;
    assert_eq!(
        loaded,
        PlaygroundDraft {
            reranker_api_key: String::new(),
            ..draft
        }
    );
}

#[test]
fn every_reranker_provider_survives_being_stored() {
    for provider in PLAYGROUND_RERANKER_PROVIDERS {
        let restored = provider
            .stored_name()
            .and_then(PlaygroundRerankerProvider::from_stored_name);
        assert_eq!(
            restored.unwrap_or(PlaygroundRerankerProvider::None),
            provider
        );
    }
}

#[test]
fn reranker_top_n_is_optional_and_must_be_positive() {
    let mut draft = PlaygroundDraft {
        reranker_provider: PlaygroundRerankerProvider::Cohere,
        ..PlaygroundDraft::default()
    };
    // Copied code never needs the key, so a missing one is no error.
    let metadata = draft.reranker_metadata().unwrap().unwrap();
    assert_eq!(
        (metadata.provider.as_str(), metadata.top_n),
        ("cohere", None)
    );
    draft.reranker_top_n = " 5 ".into();
    assert_eq!(draft.reranker_top_n(), Ok(Some(5)));
    for bad in ["0", "-1", "2.5", "five"] {
        draft.reranker_top_n = bad.into();
        assert_eq!(
            draft.reranker_metadata(),
            Err(PlaygroundError::RerankerTopN)
        );
    }
}

#[test]
fn switching_reranker_never_keeps_anything_of_the_old_provider() {
    for to in PLAYGROUND_RERANKER_PROVIDERS {
        let mut draft = PlaygroundDraft {
            reranker_provider: PlaygroundRerankerProvider::Cohere,
            reranker_endpoint: "https://cohere-proxy.example/rerank".into(),
            reranker_model: "mine".into(),
            reranker_api_key: "typed-key".into(),
            ..PlaygroundDraft::default()
        };
        draft.switch_reranker(to);
        assert_eq!(draft.reranker_provider, to);
        assert_eq!(draft.reranker_api_key, "");
        assert_eq!(draft.reranker_endpoint, to.default_endpoint());
        assert_eq!(draft.reranker_model, to.default_model());
    }
}

#[test]
fn hybrid_settings_that_cannot_be_kept_block_saving() {
    let valid = PlaygroundDraft {
        mode: PlaygroundMode::Hybrid,
        reranker_provider: PlaygroundRerankerProvider::BgeLocal,
        ..PlaygroundDraft::default()
    };
    assert_eq!(valid.check_saveable(), Ok(()));
    let with = |change: fn(&mut PlaygroundDraft)| {
        let mut draft = valid.clone();
        change(&mut draft);
        draft.check_saveable()
    };
    assert_eq!(
        with(|draft| {
            draft.fusion_strategy = PlaygroundFusionStrategy::Linear;
            draft.vector_weight = "1.5".into();
        }),
        Err(PlaygroundError::LinearWeight)
    );
    assert_eq!(
        with(|draft| draft.reranker_top_n = "0".into()),
        Err(PlaygroundError::RerankerTopN)
    );
    for secret in [
        "https://me:pw@host/rerank",
        "https://host/rerank?api_key=abc",
    ] {
        let mut draft = valid.clone();
        draft.reranker_endpoint = secret.into();
        assert_eq!(
            draft.check_saveable(),
            Err(PlaygroundError::RerankerEndpointSecret)
        );
        // The search itself still runs.
        assert!(draft.rerank_config().is_ok());
    }
    assert_eq!(
        with(|draft| draft.reranker_endpoint = "https://host/rerank?api-version=2".into()),
        Ok(())
    );
    assert_eq!(
        with(|draft| {
            draft.mode = PlaygroundMode::Vector;
            draft.reranker_top_n = "0".into();
        }),
        Ok(())
    );
}
