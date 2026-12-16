#![cfg(not(target_arch = "wasm32"))]

use sqlly_lance::CancellationToken;
use sqlly_retrieval::{
    CorpusEmbeddingRef, DatasetId, DatasetRef, DatasetSelector, EmbeddingSpaceId, EvaluationSuite,
    ExecutionMode, ExecutionPolicy, ExperimentLane, ExperimentSpec, JudgedQuery, Judgment,
    LabRunRequest, Modality, ModelId, ModelRef, QueryId, RecordId, ResolvedDataset, RunProvenance,
    SearchInput, SearchIntent, SearchOutcome, SuiteId, VectorMetric, VectorNormalization,
    execute_experiment,
};
use sqlly_services::retrieval_lab::lab::NativeLabRunner;

#[path = "../../sqlly-lance/tests/common/mod.rs"]
mod common;

fn model() -> ModelRef {
    ModelRef::new(
        ModelId::from("model"),
        "test",
        "two-dimensional-test-model",
        "revision-1",
        Modality::Text,
        2,
        VectorNormalization::None,
        EmbeddingSpaceId::from("test-space"),
    )
}

async fn experiment(
    adapter: &sqlly_lance::LanceAdapter,
) -> (ExperimentSpec, EvaluationSuite, ResolvedDataset) {
    let schema = adapter
        .schema("items", None, &CancellationToken::new())
        .await
        .unwrap();
    let version = schema.resolved_version;
    let model = model();
    let dataset = DatasetRef::new(
        DatasetId::from("dataset"),
        "connection".into(),
        "items",
        DatasetSelector::Version(version),
    );
    let resolved = ResolvedDataset::new(DatasetId::from("dataset"), version).with_corpus(
        "embedding",
        CorpusEmbeddingRef::new(model.clone(), "fixture-corpus"),
    );
    let mut query = JudgedQuery::new(
        QueryId::from("query-1"),
        DatasetId::from("dataset"),
        SearchInput::Vector(vec![1.0, 0.0]),
        3,
    );
    query
        .judgments
        .insert(RecordId::from("2"), Judgment::human(2));
    let suite = EvaluationSuite::new(SuiteId::from("suite"), "native pair", vec![query]);
    let mut baseline = SearchIntent::raw_vector(
        dataset,
        model,
        "embedding",
        VectorMetric::Euclidean,
        vec![1.0, 0.0],
        3,
    );
    baseline.execution = ExecutionMode::Exact;
    let mut candidate = baseline.clone();
    candidate.execution = ExecutionMode::Approximate;
    let spec = ExperimentSpec::new(
        "native exact and ANN",
        resolved.clone(),
        suite.clone(),
        vec![
            ExperimentLane::for_suite("baseline", baseline, &suite, ExecutionPolicy::warm(2)),
            ExperimentLane::for_suite("candidate", candidate, &suite, ExecutionPolicy::warm(2)),
        ],
        "baseline",
    )
    .unwrap();
    (spec, suite, resolved)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_runner_executes_a_replayable_exact_and_ann_pair() {
    let fixture = common::embedded_fixture().await;
    let before = common::snapshot(&fixture.root);
    let adapter = sqlly_lance::LanceAdapter::open_embedded(&fixture.root)
        .await
        .unwrap();
    let (spec, suite, resolved) = experiment(&adapter).await;
    let mut runner = NativeLabRunner::new(
        &adapter,
        "id",
        CancellationToken::new(),
        tokio::runtime::Handle::current(),
    )
    .unwrap();
    let request = LabRunRequest {
        lane_id: "baseline",
        query: &suite.queries[0],
        config: &spec.lanes()["baseline"].configs()[&suite.queries[0].id],
        resolved_dataset: &resolved,
        execution: ExecutionPolicy::warm(2),
    };
    let run = runner.run_async(request).await.unwrap();
    assert!(matches!(run.outcome(), SearchOutcome::Succeeded { .. }));
    assert_eq!(run.outcome().observed_hits()[0].record_id.as_str(), "2");
    assert!(run.timing().is_some());
    match run.provenance() {
        RunProvenance::Engine(provenance) => {
            assert_eq!(provenance.sample_count, Some(2));
            assert_eq!(provenance.execution, ExecutionMode::Exact);
        }
        _ => panic!("native run needs engine provenance"),
    }

    let result = execute_experiment(&spec, &mut runner).unwrap();
    assert_eq!(result.runs().len(), 2);
    assert_eq!(result.comparisons().len(), 1);
    let comparison = result.comparisons().values().next().unwrap();
    assert_eq!(comparison.per_query.len(), 1);
    let ranking = comparison.per_query[&suite.queries[0].id]
        .ranking
        .as_ref()
        .unwrap();
    assert!(
        ranking.overlap_ids.iter().any(|id| id.as_str() == "2"),
        "both lanes return the judged record"
    );
    assert!(ranking.overlap_ids.len() <= 3);
    match &result.runs()["candidate"][&suite.queries[0].id].provenance() {
        RunProvenance::Engine(provenance) => {
            assert_eq!(provenance.execution, ExecutionMode::Approximate);
        }
        _ => panic!("native run needs engine provenance"),
    }
    result
        .replay_bundle("candidate")
        .unwrap()
        .validate()
        .unwrap();
    assert_eq!(common::snapshot(&fixture.root), before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ann_lane_with_another_metric_than_the_index_says_why_it_failed() {
    // The fixture's IVF index is built for L2; a cosine ANN lane makes the
    // engine brute-force instead, which the lab must explain, not just fail.
    let fixture = common::embedded_fixture().await;
    let adapter = sqlly_lance::LanceAdapter::open_embedded(&fixture.root)
        .await
        .unwrap();
    let (spec, suite, resolved) = experiment(&adapter).await;
    let mut config = spec.lanes()["candidate"].configs()[&suite.queries[0].id].clone();
    config.metric = Some(VectorMetric::Cosine);
    let runner = NativeLabRunner::new(
        &adapter,
        "id",
        CancellationToken::new(),
        tokio::runtime::Handle::current(),
    )
    .unwrap();
    let run = runner
        .run_async(LabRunRequest {
            lane_id: "candidate",
            query: &suite.queries[0],
            config: &config,
            resolved_dataset: &resolved,
            execution: ExecutionPolicy::warm(1),
        })
        .await
        .unwrap();
    match run.outcome() {
        SearchOutcome::Failed { failure, .. } => {
            assert!(
                failure
                    .message
                    .contains("was built for L2; this lane asks for cosine"),
                "{}",
                failure.message
            );
        }
        other => panic!("a mismatched ANN lane must fail with a reason: {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_runner_records_cancellation_without_changing_the_dataset() {
    let fixture = common::embedded_fixture().await;
    let before = common::snapshot(&fixture.root);
    let adapter = sqlly_lance::LanceAdapter::open_embedded(&fixture.root)
        .await
        .unwrap();
    let (_, suite, resolved) = experiment(&adapter).await;
    let cancellation = CancellationToken::new();
    cancellation.cancel();
    let runner = NativeLabRunner::new(
        &adapter,
        "id",
        cancellation,
        tokio::runtime::Handle::current(),
    )
    .unwrap();
    let config = SearchIntent::raw_vector(
        DatasetRef::new(
            DatasetId::from("dataset"),
            "connection".into(),
            "items",
            DatasetSelector::Version(resolved.version),
        ),
        model(),
        "embedding",
        VectorMetric::Euclidean,
        vec![1.0, 0.0],
        3,
    );
    let run = runner
        .run_async(LabRunRequest {
            lane_id: "baseline",
            query: &suite.queries[0],
            config: &config,
            resolved_dataset: &resolved,
            execution: ExecutionPolicy::warm(1),
        })
        .await
        .unwrap();
    assert!(matches!(run.outcome(), SearchOutcome::Cancelled { .. }));
    assert_eq!(common::snapshot(&fixture.root), before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_runner_rejects_unreproduced_index_parameters() {
    let fixture = common::embedded_fixture().await;
    let adapter = sqlly_lance::LanceAdapter::open_embedded(&fixture.root)
        .await
        .unwrap();
    let (spec, suite, resolved) = experiment(&adapter).await;
    let runner = NativeLabRunner::new(
        &adapter,
        "id",
        CancellationToken::new(),
        tokio::runtime::Handle::current(),
    )
    .unwrap();
    let mut config = spec.lanes()["candidate"].configs()[&suite.queries[0].id].clone();
    config
        .index_params
        .insert("not_a_native_option".into(), serde_json::json!(1));
    let error = runner
        .run_async(LabRunRequest {
            lane_id: "candidate",
            query: &suite.queries[0],
            config: &config,
            resolved_dataset: &resolved,
            execution: ExecutionPolicy::warm(1),
        })
        .await;
    assert!(error.is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_runner_requires_a_stable_id_column() {
    let fixture = common::embedded_fixture().await;
    let adapter = sqlly_lance::LanceAdapter::open_embedded(&fixture.root)
        .await
        .unwrap();
    let error = NativeLabRunner::new(
        &adapter,
        " ",
        CancellationToken::new(),
        tokio::runtime::Handle::current(),
    );
    assert!(error.is_err());
}

#[cfg(test)]
mod native_mode_tests {
    use std::collections::BTreeMap;

    use futures::StreamExt;
    use serde_json::{Value, json};
    use sqlly_core::CellValue;
    use sqlly_lance::{
        BatchStream, CancellationToken, DistanceMetric, LanceAdapter, SchemaRef, SearchExecution,
        SearchMode as LanceSearchMode, SearchRequest,
        search_modes::{FullTextSearchRequest, HybridSearchRequest, ReciprocalRankFusion},
    };
    use sqlly_retrieval::{
        CorpusEmbeddingRef, DatasetId, DatasetRef, DatasetSelector, ExecutionMode, ExecutionPolicy,
        FilterSpec, FilterStage, FusionConfig, LabRunRequest, QueryId, RerankerConfig,
        ResolvedDataset, RunProvenance, SearchConfig, SearchInput, SearchIntent, SearchMode,
        SearchOutcome, SearchRun, VectorMetric,
    };
    use sqlly_services::retrieval_lab::lab::NativeLabRunner;

    use super::{common, model};

    const TEXT: &str = "hello";
    const FILTER: &str = "group_id = 1";

    #[derive(Clone, Copy)]
    enum Backend {
        Raw,
        Embedded,
    }

    impl Backend {
        const ALL: [Self; 2] = [Self::Raw, Self::Embedded];

        async fn fixture(self) -> common::Fixture {
            let fixture = match self {
                Self::Raw => common::raw_fixture().await,
                Self::Embedded => common::embedded_fixture().await,
            };
            let connection = lancedb::connect(fixture.root.to_str().unwrap())
                .execute()
                .await
                .unwrap();
            let table = connection.open_table("items").execute().await.unwrap();
            table
                .create_index(&["text"], lancedb::index::Index::FTS(Default::default()))
                .name("text_fts".into())
                .execute()
                .await
                .unwrap();
            fixture
        }

        async fn adapter(self, fixture: &common::Fixture) -> LanceAdapter {
            match self {
                Self::Raw => LanceAdapter::open_raw(&fixture.dataset).await.unwrap(),
                Self::Embedded => LanceAdapter::open_embedded(&fixture.root).await.unwrap(),
            }
        }
    }

    async fn resolved(adapter: &LanceAdapter) -> ResolvedDataset {
        let schema = adapter
            .schema("items", None, &CancellationToken::new())
            .await
            .unwrap();
        ResolvedDataset::new(DatasetId::from("dataset"), schema.resolved_version).with_corpus(
            "embedding",
            CorpusEmbeddingRef::new(model(), "fixture-corpus"),
        )
    }

    fn dataset(version: u64) -> DatasetRef {
        DatasetRef::new(
            DatasetId::from("dataset"),
            "connection".into(),
            "items",
            DatasetSelector::Version(version),
        )
    }

    fn full_text_config(version: u64) -> SearchConfig {
        let mut config = SearchIntent::full_text(dataset(version), TEXT, 3);
        config.fts_fields = vec!["text".into()];
        config.filters = vec![FilterSpec {
            expression: FILTER.into(),
            stage: FilterStage::PreFilter,
        }];
        config
    }

    fn hybrid_config(version: u64) -> SearchConfig {
        let mut config = SearchIntent::raw_vector(
            dataset(version),
            model(),
            "embedding",
            VectorMetric::Euclidean,
            vec![1.0, 0.0],
            3,
        );
        config.mode = SearchMode::Hybrid;
        config.input = SearchInput::Hybrid {
            vector: Some(vec![1.0, 0.0]),
            text: TEXT.into(),
        };
        config.execution = ExecutionMode::Approximate;
        config.index_params = BTreeMap::from([
            ("nprobes".into(), json!(1)),
            ("refine_factor".into(), json!(2)),
        ]);
        config.fts_fields = vec!["text".into()];
        config.fusion = Some(FusionConfig::ReciprocalRankFusion { rank_constant: 60 });
        config.filters = vec![FilterSpec {
            expression: FILTER.into(),
            stage: FilterStage::PreFilter,
        }];
        config
    }

    async fn run_config(
        adapter: &LanceAdapter,
        config: SearchConfig,
        resolved: &ResolvedDataset,
        cancellation: CancellationToken,
        samples: u32,
    ) -> sqlly_retrieval::Result<SearchRun> {
        let runner = NativeLabRunner::new(
            adapter,
            "id",
            cancellation,
            tokio::runtime::Handle::current(),
        )?;
        let query = sqlly_retrieval::JudgedQuery::new(
            QueryId::from("native-mode-query"),
            DatasetId::from("dataset"),
            config.input.clone(),
            config.top_k,
        );
        runner
            .run_async(LabRunRequest {
                lane_id: "native-mode",
                query: &query,
                config: &config,
                resolved_dataset: resolved,
                execution: ExecutionPolicy::warm(samples),
            })
            .await
    }

    #[derive(Debug)]
    struct DirectHit {
        id: String,
        score: Option<f64>,
        row_id: Option<u64>,
        vector_rank: Option<u64>,
        fts_rank: Option<u64>,
        vector_distance: Option<f64>,
        fts_score: Option<f64>,
    }

    async fn direct_rows(schema: SchemaRef, mut stream: BatchStream) -> Vec<DirectHit> {
        let mut hits = Vec::new();
        while let Some(batch) = stream.next().await {
            let batch = batch.unwrap();
            for row in 0..batch.num_rows() {
                let values = sqlly_engines::lance::arrow::row_values(&batch, row);
                hits.push(DirectHit {
                    id: stable_id(value(&schema, &values, "id")),
                    score: optional_number(value(&schema, &values, "_score"))
                        .or_else(|| optional_number(value(&schema, &values, "_relevance_score"))),
                    row_id: optional_integer(value(&schema, &values, "_rowid")),
                    vector_rank: optional_integer(value(&schema, &values, "_vector_rank")),
                    fts_rank: optional_integer(value(&schema, &values, "_fts_rank")),
                    vector_distance: optional_number(value(&schema, &values, "_vector_distance")),
                    fts_score: optional_number(value(&schema, &values, "_fts_score")),
                });
            }
        }
        hits
    }

    fn value<'a>(schema: &SchemaRef, values: &'a [CellValue], name: &str) -> Option<&'a CellValue> {
        schema
            .index_of(name)
            .ok()
            .and_then(|index| values.get(index))
    }

    fn stable_id(value: Option<&CellValue>) -> String {
        match value {
            Some(CellValue::String(value)) => value.clone(),
            Some(CellValue::I64(value)) => value.to_string(),
            other => panic!("unexpected direct stable ID {other:?}"),
        }
    }

    fn optional_number(value: Option<&CellValue>) -> Option<f64> {
        match value {
            None | Some(CellValue::Null) => None,
            Some(CellValue::F64(value)) if value.is_finite() => Some(*value),
            Some(CellValue::I64(value)) => Some(*value as f64),
            other => panic!("unexpected direct numeric value {other:?}"),
        }
    }

    fn optional_integer(value: Option<&CellValue>) -> Option<u64> {
        match value {
            None | Some(CellValue::Null) => None,
            Some(CellValue::I64(value)) if *value >= 0 => Some(*value as u64),
            Some(CellValue::String(value)) => Some(value.parse().unwrap()),
            other => panic!("unexpected direct integer value {other:?}"),
        }
    }

    async fn direct_full_text(adapter: &LanceAdapter, version: u64) -> Vec<DirectHit> {
        let mut request = FullTextSearchRequest::new("items", "text", TEXT);
        request.version = Some(version);
        request.k = 3;
        request.projection = vec!["id".into()];
        request.filter = Some(FILTER.into());
        let result = adapter
            .search_full_text(request, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(result.provenance.execution, SearchExecution::FullText);
        assert!(!result.provenance.score.smaller_is_better);
        direct_rows(result.schema, result.stream).await
    }

    async fn direct_hybrid(adapter: &LanceAdapter, version: u64) -> Vec<DirectHit> {
        let mut vector = SearchRequest::new("items", "embedding", vec![1.0, 0.0]);
        vector.version = Some(version);
        vector.k = 3;
        vector.mode = LanceSearchMode::Approximate;
        vector.metric = DistanceMetric::L2;
        vector.projection = vec!["id".into()];
        vector.filter = Some(FILTER.into());
        vector.nprobes = Some(1);
        vector.refine_factor = Some(2);
        let mut request = HybridSearchRequest::new(vector, "text", TEXT);
        request.rrf = ReciprocalRankFusion { rank_constant: 60 };
        let result = adapter
            .search_hybrid(request, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(result.provenance.execution, SearchExecution::HybridRrf);
        assert!(!result.provenance.score.smaller_is_better);
        direct_rows(result.schema, result.stream).await
    }

    fn assert_hits(run: &SearchRun, direct: &[DirectHit]) {
        let actual = run
            .outcome()
            .successful_hits()
            .unwrap()
            .iter()
            .map(|hit| (hit.record_id.as_str().to_owned(), hit.score))
            .collect::<Vec<_>>();
        let expected = direct
            .iter()
            .map(|hit| (hit.id.clone(), hit.score))
            .collect::<Vec<_>>();
        assert_eq!(actual, expected);
    }

    fn diagnostic<'a>(run: &'a SearchRun, check_id: &str) -> &'a Value {
        run.diagnostics()
            .iter()
            .find(|evidence| evidence.check_id.as_str() == check_id)
            .and_then(|evidence| evidence.actual.as_ref())
            .unwrap_or_else(|| panic!("missing {check_id} diagnostic"))
    }

    fn assert_component_diagnostics(run: &SearchRun, direct: &[DirectHit]) {
        let actual = diagnostic(run, "hybrid.components");
        assert_eq!(actual["rank_constant"], json!(60));
        assert_eq!(actual["measurement"], json!("independently_measured"));
        let rows = actual["hits"].as_array().unwrap();
        assert_eq!(rows.len(), direct.len());
        for (index, (actual, expected)) in rows.iter().zip(direct).enumerate() {
            assert_eq!(actual["record_id"], json!(expected.id));
            assert_eq!(actual["fused_rank"], json!(index + 1));
            assert_eq!(actual["_rowid"], json!(expected.row_id));
            assert_eq!(actual["_relevance_score"], json!(expected.score));
            assert_eq!(actual["_vector_rank"], json!(expected.vector_rank));
            assert_eq!(actual["_fts_rank"], json!(expected.fts_rank));
            assert_eq!(actual["_vector_distance"], json!(expected.vector_distance));
            assert_eq!(actual["_fts_score"], json!(expected.fts_score));
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn native_full_text_and_hybrid_match_direct_raw_and_embedded_results() {
        for backend in Backend::ALL {
            let fixture = backend.fixture().await;
            let before = common::snapshot(&fixture.root);
            let adapter = backend.adapter(&fixture).await;
            let resolved = resolved(&adapter).await;

            let expected = direct_full_text(&adapter, resolved.version).await;
            let run = run_config(
                &adapter,
                full_text_config(resolved.version),
                &resolved,
                CancellationToken::new(),
                2,
            )
            .await
            .unwrap();
            assert_hits(&run, &expected);
            assert_eq!(
                diagnostic(&run, "execution.native")["execution"],
                "full_text"
            );
            assert_eq!(diagnostic(&run, "score.semantics")["kind"], "native_bm25");
            assert_eq!(
                diagnostic(&run, "score.semantics")["smaller_is_better"],
                false
            );
            match run.provenance() {
                RunProvenance::Engine(provenance) => {
                    assert_eq!(provenance.sample_count, Some(2));
                }
                _ => panic!("native full-text run needs engine provenance"),
            }

            let expected = direct_hybrid(&adapter, resolved.version).await;
            let run = run_config(
                &adapter,
                hybrid_config(resolved.version),
                &resolved,
                CancellationToken::new(),
                2,
            )
            .await
            .unwrap();
            assert_hits(&run, &expected);
            assert_component_diagnostics(&run, &expected);
            assert_eq!(
                diagnostic(&run, "execution.native")["execution"],
                "hybrid_rrf"
            );
            assert_eq!(
                diagnostic(&run, "execution.native")["vector_execution"],
                "ann"
            );
            assert_eq!(diagnostic(&run, "score.semantics")["kind"], "derived_rrf");
            assert_eq!(
                diagnostic(&run, "score.semantics")["smaller_is_better"],
                false
            );
            assert_eq!(common::snapshot(&fixture.root), before);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn native_full_text_and_hybrid_record_cancellation_without_writes() {
        for backend in Backend::ALL {
            let fixture = backend.fixture().await;
            let before = common::snapshot(&fixture.root);
            let adapter = backend.adapter(&fixture).await;
            let resolved = resolved(&adapter).await;
            for config in [
                full_text_config(resolved.version),
                hybrid_config(resolved.version),
            ] {
                let cancellation = CancellationToken::new();
                cancellation.cancel();
                let run = run_config(&adapter, config, &resolved, cancellation, 1)
                    .await
                    .unwrap();
                assert!(matches!(run.outcome(), SearchOutcome::Cancelled { .. }));
                assert!(run.outcome().observed_hits().is_empty());
            }
            assert_eq!(common::snapshot(&fixture.root), before);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn native_full_text_without_an_index_fails_without_writes() {
        for backend in Backend::ALL {
            let fixture = match backend {
                Backend::Raw => common::raw_fixture().await,
                Backend::Embedded => common::embedded_fixture().await,
            };
            let before = common::snapshot(&fixture.root);
            let adapter = backend.adapter(&fixture).await;
            let resolved = resolved(&adapter).await;
            let run = run_config(
                &adapter,
                full_text_config(resolved.version),
                &resolved,
                CancellationToken::new(),
                1,
            )
            .await
            .unwrap();
            assert!(matches!(run.outcome(), SearchOutcome::Failed { .. }));
            assert!(run.outcome().observed_hits().is_empty());
            assert_eq!(common::snapshot(&fixture.root), before);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn native_modes_reject_ambiguous_or_unrepresentable_options_before_execution() {
        let fixture = Backend::Embedded.fixture().await;
        let before = common::snapshot(&fixture.root);
        let adapter = Backend::Embedded.adapter(&fixture).await;
        let resolved = resolved(&adapter).await;

        let mut config = full_text_config(resolved.version);
        config.fts_fields.clear();
        let error = run_config(&adapter, config, &resolved, CancellationToken::new(), 1)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("exactly one"));

        let mut config = full_text_config(resolved.version);
        config.fts_fields = vec!["text".into(), "attributes.category".into()];
        let error = run_config(&adapter, config, &resolved, CancellationToken::new(), 1)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("multiple FTS fields"));

        let mut config = hybrid_config(resolved.version);
        config.input = SearchInput::Hybrid {
            vector: None,
            text: TEXT.into(),
        };
        let error = run_config(&adapter, config, &resolved, CancellationToken::new(), 1)
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("text embedding is not performed")
        );

        let mut config = hybrid_config(resolved.version);
        config.fusion = Some(FusionConfig::ReciprocalRankFusion { rank_constant: 0 });
        let error = run_config(&adapter, config, &resolved, CancellationToken::new(), 1)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("rank constant"));

        let mut config = hybrid_config(resolved.version);
        config.reranker = Some(RerankerConfig {
            provider: "external".into(),
            model_id: "reranker".into(),
            revision: "1".into(),
            parameters: BTreeMap::new(),
        });
        let error = run_config(&adapter, config, &resolved, CancellationToken::new(), 1)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("external reranker"));

        let mut config = SearchIntent::new(
            dataset(resolved.version),
            SearchMode::TextToVector,
            SearchInput::Text(TEXT.into()),
            3,
        );
        config.model = Some(model());
        config.vector_field = Some("embedding".into());
        config.metric = Some(VectorMetric::Euclidean);
        let error = run_config(&adapter, config, &resolved, CancellationToken::new(), 1)
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("explicitly configured embedding provider")
        );

        let mut config = hybrid_config(resolved.version);
        config.model.as_mut().unwrap().embedding_space = "other-space".into();
        let error = run_config(&adapter, config, &resolved, CancellationToken::new(), 1)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("embedding spaces differ"));

        let mut config = full_text_config(resolved.version);
        config.execution = ExecutionMode::Approximate;
        let error = run_config(&adapter, config, &resolved, CancellationToken::new(), 1)
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("no approximate vector execution")
        );

        assert_eq!(common::snapshot(&fixture.root), before);
    }
}

mod query_input_tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use sqlly_lance::{CancellationToken, LanceAdapter};
    use sqlly_retrieval::{
        CorpusEmbeddingRef, CostRates, DatasetId, DatasetRef, DatasetSelector, EXTERNAL_COST_TOTAL,
        EmbeddingSpaceId, EvaluationSuite, ExecutionPolicy, JudgedQuery, LabRunRequest, Modality,
        ModelId, ModelRef, ProviderCostRate, QueryId, RecordId, ResolvedDataset, SearchConfig,
        SearchIntent, SearchOutcome, SearchRun, SuiteId, VectorMetric, VectorNormalization,
        evaluate_suite_with_costs,
    };
    use sqlly_services::retrieval_lab::lab::{CHECK_QUERY_VECTOR_SOURCE, NativeLabRunner};
    use sqlly_services::retrieval_lab::query_input::{FixtureEmbeddingProvider, QueryEmbedder};

    use super::{common, model};

    const QUESTION: &str = "which row is near two?";

    fn query_model() -> ModelRef {
        ModelRef::new(
            ModelId::from("fixture-query-model"),
            FixtureEmbeddingProvider::PROVIDER_ID,
            "fixture-two-dimensional",
            "v1",
            Modality::Text,
            2,
            VectorNormalization::None,
            EmbeddingSpaceId::from("test-space"),
        )
    }

    fn provider() -> Arc<FixtureEmbeddingProvider> {
        Arc::new(FixtureEmbeddingProvider::new(
            2,
            BTreeMap::from([(QUESTION.to_owned(), vec![1.0, 0.0])]),
        ))
    }

    async fn setup() -> (common::Fixture, LanceAdapter, ResolvedDataset) {
        let fixture = common::embedded_fixture().await;
        let adapter = LanceAdapter::open_embedded(&fixture.root).await.unwrap();
        let version = adapter
            .schema("items", None, &CancellationToken::new())
            .await
            .unwrap()
            .resolved_version;
        let resolved = ResolvedDataset::new(DatasetId::from("dataset"), version).with_corpus(
            "embedding",
            CorpusEmbeddingRef::new(model(), "fixture-corpus"),
        );
        (fixture, adapter, resolved)
    }

    fn dataset(version: u64) -> DatasetRef {
        DatasetRef::new(
            DatasetId::from("dataset"),
            "connection".into(),
            "items",
            DatasetSelector::Version(version),
        )
    }

    async fn run(
        adapter: &LanceAdapter,
        embedder: Option<QueryEmbedder>,
        config: &SearchConfig,
        resolved: &ResolvedDataset,
    ) -> sqlly_retrieval::Result<SearchRun> {
        let mut runner = NativeLabRunner::new(
            adapter,
            "id",
            CancellationToken::new(),
            tokio::runtime::Handle::current(),
        )?;
        if let Some(embedder) = embedder {
            runner = runner.with_query_embedder(embedder);
        }
        let query = JudgedQuery::new(
            QueryId::from("mode-query"),
            DatasetId::from("dataset"),
            config.input.clone(),
            config.top_k,
        );
        runner
            .run_async(LabRunRequest {
                lane_id: "modes",
                query: &query,
                config,
                resolved_dataset: resolved,
                execution: ExecutionPolicy::warm(2),
            })
            .await
    }

    fn ids(run: &SearchRun) -> Vec<&str> {
        run.outcome()
            .observed_hits()
            .iter()
            .map(|hit| hit.record_id.as_str())
            .collect()
    }

    fn source_evidence(run: &SearchRun) -> &serde_json::Value {
        run.diagnostics()
            .iter()
            .find(|evidence| evidence.check_id.as_str() == CHECK_QUERY_VECTOR_SOURCE)
            .and_then(|evidence| evidence.actual.as_ref())
            .expect("query vector source evidence")
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn text_to_vector_uses_only_the_configured_provider() {
        let (fixture, adapter, resolved) = setup().await;
        let before = common::snapshot(&fixture.root);
        let config = SearchIntent::text_to_vector(
            dataset(resolved.version),
            query_model(),
            "embedding",
            VectorMetric::Euclidean,
            QUESTION,
            3,
        );

        let local = QueryEmbedder::local(provider(), query_model());
        let run = run(&adapter, Some(local), &config, &resolved)
            .await
            .unwrap();
        assert!(matches!(run.outcome(), SearchOutcome::Succeeded { .. }));
        assert_eq!(ids(&run), ["2", "5", "1"]);
        let evidence = source_evidence(&run);
        assert_eq!(evidence["input"], "text_to_vector");
        assert_eq!(evidence["location"], "local");
        assert_eq!(run.external_usage(), Some(&[][..]));

        let error = super::query_input_tests::run(&adapter, None, &config, &resolved)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("explicitly configured"));

        let mut other = query_model();
        other.revision = "v2".into();
        let mismatched = QueryEmbedder::local(provider(), other);
        let error = super::query_input_tests::run(&adapter, Some(mismatched), &config, &resolved)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("never compared"));

        // Unknown text is a failed run, not a fabricated vector.
        let mut unknown = config.clone();
        unknown.input = sqlly_retrieval::SearchInput::Text("something else".into());
        let local = QueryEmbedder::local(provider(), query_model());
        let failed = super::query_input_tests::run(&adapter, Some(local), &unknown, &resolved)
            .await
            .unwrap();
        assert!(matches!(failed.outcome(), SearchOutcome::Failed { .. }));
        assert_eq!(common::snapshot(&fixture.root), before);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn remote_providers_need_network_opt_in_and_their_calls_are_priced() {
        let (_fixture, adapter, resolved) = setup().await;
        let config = SearchIntent::text_to_vector(
            dataset(resolved.version),
            query_model(),
            "embedding",
            VectorMetric::Euclidean,
            QUESTION,
            3,
        );
        let refused = QueryEmbedder::remote(provider(), query_model(), false);
        let run_refused = run(&adapter, Some(refused), &config, &resolved)
            .await
            .unwrap();
        let SearchOutcome::Failed { failure } = run_refused.outcome() else {
            panic!("remote embedding without opt-in must not run");
        };
        assert!(failure.message.contains("not opted in"));

        let allowed = QueryEmbedder::remote(provider(), query_model(), true);
        let priced = run(&adapter, Some(allowed), &config, &resolved)
            .await
            .unwrap();
        assert_eq!(priced.external_usage().unwrap()[0].calls, 1);
        let mut query = JudgedQuery::new(
            QueryId::from("mode-query"),
            DatasetId::from("dataset"),
            config.input.clone(),
            3,
        );
        query
            .judgments
            .insert(RecordId::from("2"), sqlly_retrieval::Judgment::human(1));
        let suite = EvaluationSuite::new(SuiteId::from("modes"), "modes", vec![query]);
        let rates = CostRates {
            rates: vec![ProviderCostRate {
                provider: FixtureEmbeddingProvider::PROVIDER_ID.into(),
                model: "fixture-two-dimensional".into(),
                currency: "USD".into(),
                per_call: Some(0.002),
                per_million_input_tokens: None,
            }],
        };
        let runs = BTreeMap::from([(QueryId::from("mode-query"), priced)]);
        let evaluation =
            evaluate_suite_with_costs(&suite, &runs, &BTreeMap::new(), &rates).unwrap();
        assert_eq!(
            evaluation.aggregate.metrics.get(EXTERNAL_COST_TOTAL).value,
            Some(0.002)
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn similar_to_row_searches_with_the_stored_vector_and_can_exclude_itself() {
        let (fixture, adapter, resolved) = setup().await;
        let before = common::snapshot(&fixture.root);
        let mut config = SearchIntent::similar_to_row(
            dataset(resolved.version),
            model(),
            "embedding",
            VectorMetric::Euclidean,
            RecordId::from("2"),
            3,
        );
        let with_self = run(&adapter, None, &config, &resolved).await.unwrap();
        assert_eq!(ids(&with_self), ["2", "5", "1"]);
        assert_eq!(source_evidence(&with_self)["source_record_id"], "2");

        config.exclude_source_row = true;
        let without_self = run(&adapter, None, &config, &resolved).await.unwrap();
        assert_eq!(ids(&without_self), ["5", "1", "4"]);
        assert_eq!(
            source_evidence(&without_self)["source_row_returned_and_removed"],
            true
        );
        assert_eq!(without_self.external_usage(), Some(&[][..]));

        config.input = sqlly_retrieval::SearchInput::SimilarToRow(RecordId::from("404"));
        let missing = run(&adapter, None, &config, &resolved).await.unwrap();
        let SearchOutcome::Failed { failure } = missing.outcome() else {
            panic!("a missing source row must fail the run");
        };
        assert!(failure.message.contains("no row has stable ID"));
        assert_eq!(common::snapshot(&fixture.root), before);
    }
}
