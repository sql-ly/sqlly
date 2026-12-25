use sqlly_retrieval::codegen::{
    CodegenOutcome, GeneratedCode, RetrievalCodeLanguage, generate_retrieval_code,
};
use sqlly_retrieval::{
    CorpusEmbeddingRef, DatasetId, DatasetRef, DatasetSelector, EmbeddingSpaceId, ExecutionMode,
    FilterSpec, FilterStage, FusionConfig, Modality, ModelId, ModelRef, RerankerConfig,
    ResolvedDataset, SearchInput, SearchIntent, SearchMode, VectorMetric, VectorNormalization,
};

const LANGUAGES: [RetrievalCodeLanguage; 3] = [
    RetrievalCodeLanguage::Python,
    RetrievalCodeLanguage::Rust,
    RetrievalCodeLanguage::TypeScript,
];

fn model(space: &str) -> ModelRef {
    let mut model = ModelRef::new(
        ModelId::from("model-a"),
        "test-provider",
        "embedding-model-a",
        "revision-1",
        Modality::Text,
        3,
        VectorNormalization::None,
        EmbeddingSpaceId::from(space),
    );
    model.endpoint_ref = Some("https://user:secret-value@example.invalid/embed".into());
    model
}

fn dataset() -> DatasetRef {
    let mut dataset = DatasetRef::new(
        DatasetId::from("dataset"),
        "private-connection-id".into(),
        "chunks",
        DatasetSelector::Version(7),
    );
    dataset.branch = Some("release-7".into());
    dataset
}

fn resolved_at(version: u64) -> ResolvedDataset {
    ResolvedDataset::new(DatasetId::from("dataset"), version).with_corpus(
        "embedding",
        CorpusEmbeddingRef::new(model("space-a"), "corpus-v1"),
    )
}

fn raw(execution: ExecutionMode) -> SearchIntent {
    let mut config = SearchIntent::raw_vector(
        dataset(),
        model("space-a"),
        "embedding",
        VectorMetric::Cosine,
        vec![1.0, -0.0, 0.25],
        3,
    );
    config.execution = execution;
    config.filters.push(FilterSpec {
        expression: "tenant = 7 AND note = 'quoted'".into(),
        stage: FilterStage::PreFilter,
    });
    config
}

fn generate(
    language: RetrievalCodeLanguage,
    config: &SearchIntent,
    resolved: &ResolvedDataset,
) -> GeneratedCode {
    match generate_retrieval_code(language, config, resolved).unwrap() {
        CodegenOutcome::Generated(generated) => generated,
        CodegenOutcome::Unsupported(unsupported) => {
            panic!("unexpected unsupported: {unsupported:?}")
        }
    }
}

#[test]
fn raw_exact_exports_pin_version_filter_and_dependencies_without_secrets() {
    let config = raw(ExecutionMode::Exact);
    let resolved = resolved_at(7);
    for language in LANGUAGES {
        let generated = generate(language, &config, &resolved);
        assert_eq!(generated.language, language);
        assert_eq!(generated.resolved_dataset_version, 7);
        assert_eq!(generated.execution, ExecutionMode::Exact);
        assert_eq!(generated.filter, config.filters.first().cloned());
        assert!(generated.dependency_guidance.contains("0.42.1"));
        assert!(generated.code.contains("0.42.1"));
        assert!(generated.code.contains("Resolved dataset version: 7"));
        assert!(generated.code.contains("Filter semantics: pre_filter"));
        assert!(
            generated
                .code
                .contains("Runtime execution was not performed")
        );
        assert!(!generated.code.contains("secret-value"));
        assert!(!generated.code.contains("private-connection-id"));
        assert!(!generated.code.to_lowercase().contains("runtime verified"));
        match language {
            RetrievalCodeLanguage::Python => {
                assert!(generated.code.contains("version=7, branch=\"release-7\""));
                assert!(generated.code.contains(".distance_type(\"cosine\")"));
                assert!(generated.code.contains("query.bypass_vector_index()"));
                assert!(generated.code.contains("prefilter=True"));
                assert!(generated.code.contains("allow_nan=False"));
            }
            RetrievalCodeLanguage::Rust => {
                assert!(generated.code.contains(".version(7)"));
                assert!(generated.code.contains(".branch(\"release-7\")"));
                assert!(generated.code.contains("DistanceType::Cosine"));
                assert!(generated.code.contains("query.bypass_vector_index()"));
                assert!(generated.code.contains("vec![1.0, -0.0, 0.25]"));
            }
            RetrievalCodeLanguage::TypeScript => {
                assert!(generated.code.contains("version: 7, branch: \"release-7\""));
                assert!(generated.code.contains(".distanceType(\"cosine\")"));
                assert!(generated.code.contains("query.bypassVectorIndex()"));
                assert!(generated.code.contains("new Float32Array([1, -0, 0.25])"));
            }
        }
        write_snippet_for_local_validation(language, &generated);
    }
}

#[test]
fn approximate_postfilter_exports_do_not_claim_ann_execution() {
    let mut config = raw(ExecutionMode::Approximate);
    config.metric = Some(VectorMetric::DotProduct);
    config.filters[0].stage = FilterStage::PostFilter;
    let resolved = resolved_at(7);
    for language in LANGUAGES {
        let generated = generate(language, &config, &resolved);
        assert!(generated.code.contains("Filter semantics: post_filter"));
        assert!(
            generated
                .code
                .contains("uses a flat search when no index exists")
        );
        match language {
            RetrievalCodeLanguage::Python => {
                assert!(generated.code.contains(".distance_type(\"dot\")"));
                assert!(generated.code.contains("prefilter=False"));
                assert!(!generated.code.contains("bypass_vector_index"));
            }
            RetrievalCodeLanguage::Rust => {
                assert!(generated.code.contains("DistanceType::Dot"));
                assert!(generated.code.contains("query.postfilter()"));
                assert!(!generated.code.contains("bypass_vector_index"));
            }
            RetrievalCodeLanguage::TypeScript => {
                assert!(generated.code.contains(".distanceType(\"dot\")"));
                assert!(generated.code.contains("query.postfilter()"));
                assert!(!generated.code.contains("bypassVectorIndex"));
            }
        }
    }
}

#[test]
fn dynamic_strings_are_escaped_for_each_target_language() {
    let mut config = raw(ExecutionMode::Exact);
    config.dataset.table = "chunks\"\\\n雪".into();
    config.dataset.branch = Some("branch\"\\\n\u{2028}".into());
    config.vector_field = Some("embedding".into());
    config.filters[0].expression = "note = 'line\n\u{2028}\\\"'".into();
    let resolved = resolved_at(7);
    for language in LANGUAGES {
        let generated = generate(language, &config, &resolved);
        assert!(!generated.code.contains('\u{2028}'));
        assert!(!generated.code.contains('\u{2029}'));
        assert!(!generated.code.contains("chunks\"\\\n雪"));
        match language {
            RetrievalCodeLanguage::Rust => {
                assert!(generated.code.contains("chunks\\\"\\\\\\n\\u{96ea}"));
                assert!(generated.code.contains("\\u{2028}"));
            }
            RetrievalCodeLanguage::Python | RetrievalCodeLanguage::TypeScript => {
                assert!(generated.code.contains("chunks\\\"\\\\\\n雪"));
                assert!(generated.code.contains("\\u2028"));
            }
        }
    }
}

fn vector_mode(mode: SearchMode, input: SearchInput) -> SearchIntent {
    let mut config = SearchIntent::new(dataset(), mode, input, 3);
    config.model = Some(model("space-a"));
    config.vector_field = Some("embedding".into());
    config.metric = Some(VectorMetric::Euclidean);
    config
}

fn hybrid_config() -> SearchIntent {
    let mut hybrid = vector_mode(
        SearchMode::Hybrid,
        SearchInput::Hybrid {
            text: "query".into(),
            vector: Some(vec![1.0, 0.0, 0.0]),
        },
    );
    hybrid.fusion = Some(FusionConfig::ReciprocalRankFusion { rank_constant: 60 });
    hybrid.fts_fields.push("body".into());
    hybrid
}

/// Hybrid export composes the same verified component calls the raw-vector and
/// full-text exports use (and that SQLLY's native hybrid search runs), then
/// fuses them with explicit RRF arithmetic. It must never call an SDK's own
/// hybrid/reranker path, whose ranking semantics differ from SQLLY's.
#[test]
fn hybrid_exports_independent_components_with_explicit_rrf() {
    let config = hybrid_config();
    for language in LANGUAGES {
        let generated = generate(language, &config, &resolved_at(7));
        let code = &generated.code;
        assert!(
            code.contains("Search mode: hybrid_rrf_independently_measured"),
            "{language:?}"
        );
        assert!(code.contains("Resolved dataset version: 7"), "{language:?}");
        assert!(!code.contains("secret-value"), "{language:?}");
        for fabricated in ["query_type=\"hybrid\"", "RRFReranker", ".rerank("] {
            assert!(!code.contains(fabricated), "{language:?} used {fabricated}");
        }
        match language {
            RetrievalCodeLanguage::Python => {
                assert!(code.contains("vector_column_name=\"embedding\""));
                assert!(code.contains("query_type=\"fts\", fts_columns=\"body\""));
                assert!(code.contains("rrf_rank_constant = 60"));
                assert!(code.contains("allow_nan=False"));
            }
            RetrievalCodeLanguage::Rust => {
                assert!(code.contains(".nearest_to(query_vector)?"));
                assert!(code.contains("FullTextSearchQuery::new(\"query\".into())"));
                assert!(code.contains("let rrf_rank_constant = 60_u32;"));
            }
            RetrievalCodeLanguage::TypeScript => {
                assert!(code.contains(".vectorSearch(queryVector)"));
                assert!(code.contains("const rrfRankConstant = 60;"));
                assert!(code.contains("Number.isFinite"));
            }
        }
        write_snippet_for_local_validation(language, &generated);
    }

    let mut fts = SearchIntent::full_text(dataset(), "query", 3);
    fts.fts_fields.push("body".into());
    let ts_fts = generate(RetrievalCodeLanguage::TypeScript, &fts, &resolved_at(7));
    assert!(ts_fts.code.contains("Number.isFinite"));
    let py_fts = generate(RetrievalCodeLanguage::Python, &fts, &resolved_at(7));
    assert!(py_fts.code.contains("allow_nan=False"));
}

#[test]
fn unsupported_features_never_produce_fabricated_calls() {
    let full_text = SearchIntent::full_text(dataset(), "query", 3);
    let text_to_vector = vector_mode(SearchMode::TextToVector, SearchInput::Text("query".into()));
    let similar = vector_mode(
        SearchMode::SimilarToRow,
        SearchInput::SimilarToRow("row-1".into()),
    );
    // Hybrid export is supported only with a raw query vector and exactly one
    // FTS field; these two shapes would need inference or a guessed column.
    let mut hybrid_without_vector = hybrid_config();
    hybrid_without_vector.input = SearchInput::Hybrid {
        text: "query".into(),
        vector: None,
    };
    let mut hybrid_two_fields = hybrid_config();
    hybrid_two_fields.fts_fields.push("title".into());
    let mut reranked = raw(ExecutionMode::Exact);
    reranked.reranker = Some(RerankerConfig {
        provider: "reranker-provider".into(),
        model_id: "reranker-model".into(),
        revision: "rev-1".into(),
        parameters: Default::default(),
    });
    let mut indexed = raw(ExecutionMode::Approximate);
    indexed
        .index_params
        .insert("unknown_custom_knob".into(), 10.into());
    let mut multiple_filters = raw(ExecutionMode::Exact);
    multiple_filters.filters.push(FilterSpec {
        expression: "active = true".into(),
        stage: FilterStage::PreFilter,
    });
    let mut namespaced = raw(ExecutionMode::Exact);
    namespaced.dataset.namespace = Some("namespace".into());
    let cases = [
        ("full-text", full_text),
        ("inference", text_to_vector),
        ("inference", similar),
        ("model inference", hybrid_without_vector),
        ("exactly one explicit FTS field", hybrid_two_fields),
        ("reranker", reranked),
        ("index parameters", indexed),
        ("one filter", multiple_filters),
        ("namespace", namespaced),
    ];
    for (reason, config) in cases {
        for language in LANGUAGES {
            let outcome = generate_retrieval_code(language, &config, &resolved_at(7)).unwrap();
            let CodegenOutcome::Unsupported(unsupported) = outcome else {
                panic!("{reason} unexpectedly generated code for {language:?}");
            };
            assert!(unsupported.reason.contains(reason));
            assert_eq!(unsupported.language, language);
        }
    }
}

#[test]
fn invalid_models_and_unrepresentable_values_are_rejected() {
    let mut incompatible = raw(ExecutionMode::Exact);
    incompatible.model = Some(model("space-b"));
    for language in LANGUAGES {
        let error = generate_retrieval_code(language, &incompatible, &resolved_at(7)).unwrap_err();
        assert!(error.to_string().contains("embedding spaces differ"));
    }

    let mut out_of_range = raw(ExecutionMode::Exact);
    out_of_range.input = SearchInput::Vector(vec![f64::MAX, 0.0, 0.0]);
    let error =
        generate_retrieval_code(RetrievalCodeLanguage::Rust, &out_of_range, &resolved_at(7))
            .unwrap_err();
    assert!(error.to_string().contains("finite float32 range"));

    let config = raw(ExecutionMode::Exact);
    let outcome = generate_retrieval_code(
        RetrievalCodeLanguage::TypeScript,
        &config,
        &resolved_at(9_007_199_254_740_992),
    )
    .unwrap();
    let CodegenOutcome::Unsupported(unsupported) = outcome else {
        panic!("unsafe TypeScript version unexpectedly generated code");
    };
    assert!(unsupported.reason.contains("safe integer"));
}

#[test]
fn supported_ann_and_distance_range_params_are_exported_across_languages() {
    let mut cfg = raw(ExecutionMode::Approximate);
    cfg.index_params.insert("nprobes".into(), 32.into());
    cfg.index_params.insert("refine_factor".into(), 4.into());
    cfg.index_params.insert("ef".into(), 128.into());
    cfg.index_params.insert("fast_search".into(), true.into());
    cfg.index_params
        .insert("distance_lower_bound".into(), serde_json::json!(0.1));
    cfg.index_params
        .insert("distance_upper_bound".into(), serde_json::json!(0.8));

    let CodegenOutcome::Generated(py) =
        generate_retrieval_code(RetrievalCodeLanguage::Python, &cfg, &resolved_at(7)).unwrap()
    else {
        panic!("expected Python codegen");
    };
    assert!(py.code.contains(".nprobes(32)"));
    assert!(py.code.contains(".refine_factor(4)"));
    assert!(py.code.contains(".ef(128)"));
    assert!(py.code.contains(".fast_search()"));
    assert!(
        py.code
            .contains(".distance_range(lower_bound=0.1, upper_bound=0.8)")
    );

    let CodegenOutcome::Generated(rs) =
        generate_retrieval_code(RetrievalCodeLanguage::Rust, &cfg, &resolved_at(7)).unwrap()
    else {
        panic!("expected Rust codegen");
    };
    assert!(rs.code.contains(".nprobes(32);"));
    assert!(rs.code.contains(".refine_factor(4);"));
    assert!(rs.code.contains(".ef(128);"));
    assert!(rs.code.contains(".fast_search();"));
    assert!(
        rs.code
            .contains(".distance_range(Some(0.1_f32), Some(0.8_f32));")
    );

    let CodegenOutcome::Generated(ts) =
        generate_retrieval_code(RetrievalCodeLanguage::TypeScript, &cfg, &resolved_at(7)).unwrap()
    else {
        panic!("expected TypeScript codegen");
    };
    assert!(ts.code.contains(".nprobes(32);"));
    assert!(ts.code.contains(".refineFactor(4);"));
    assert!(ts.code.contains(".ef(128);"));
    assert!(ts.code.contains(".fastSearch();"));
    assert!(ts.code.contains(".distanceRange(0.1, 0.8);"));
}

#[cfg(not(target_arch = "wasm32"))]
fn write_snippet_for_local_validation(language: RetrievalCodeLanguage, generated: &GeneratedCode) {
    let Some(root) = std::env::var_os("SQLLY_RETRIEVAL_SNIPPET_DIR") else {
        return;
    };
    let root = std::path::PathBuf::from(root);
    std::fs::create_dir_all(&root).unwrap();
    let file_name = match language {
        RetrievalCodeLanguage::Python => "search.py",
        RetrievalCodeLanguage::Rust => "main.rs",
        RetrievalCodeLanguage::TypeScript => "search.ts",
    };
    std::fs::write(root.join(file_name), generated.code.replace("\r\n", "\n")).unwrap();
}

#[cfg(target_arch = "wasm32")]
fn write_snippet_for_local_validation(
    _language: RetrievalCodeLanguage,
    _generated: &GeneratedCode,
) {
}
