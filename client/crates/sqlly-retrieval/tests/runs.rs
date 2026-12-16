use std::collections::BTreeMap;

use sqlly_retrieval::{
    AssertionStatus, CheckId, CorpusEmbeddingRef, DatasetId, DatasetRef, DatasetSelector,
    DiagnosticEvidence, EmbeddingSpaceId, EngineProvenance, EvaluationSuite, EvidenceSource,
    EvidenceStatus, EvidenceUnavailable, ExecutionMode, ExecutionStatus, HIT_AT_K, JudgedQuery,
    Judgment, LatencyMeasurement, LatencyPercentile, LatencySource, Modality, ModelId, ModelRef,
    NO_RESULT_RATE, QueryId, RankChange, RecordId, RegressionAssertion, ResolvedDataset,
    RunFailure, RunId, RunProvenance, SearchHit, SearchIntent, SearchOutcome, SearchRun, SuiteId,
    TieSensitivity, VectorMetric, VectorNormalization, measured_latency_percentiles,
    paired_rank_diff, type_7_percentile,
};

fn dataset() -> DatasetRef {
    DatasetRef::new(
        DatasetId::from("dataset"),
        "connection".into(),
        "chunks",
        DatasetSelector::Version(7),
    )
}

fn resolved_dataset() -> ResolvedDataset {
    ResolvedDataset::new(DatasetId::from("dataset"), 7)
}

fn provenance() -> RunProvenance {
    RunProvenance::Engine(EngineProvenance::new(
        "adapter-neutral-test-engine",
        "1.0.0",
        "adapter-neutral-test-adapter",
        "1.0.0",
        ExecutionMode::Exact,
    ))
}

fn run(query: &str, run_id: &str, outcome: SearchOutcome) -> SearchRun {
    SearchRun::new(
        RunId::from(run_id),
        QueryId::from(query),
        SearchIntent::full_text(dataset(), query, 1),
        resolved_dataset(),
        provenance(),
        None,
        outcome,
        Vec::new(),
    )
    .unwrap()
}

fn judged(query: &str, grade: u32) -> JudgedQuery {
    let mut judged = JudgedQuery::new(
        QueryId::from(query),
        DatasetId::from("dataset"),
        sqlly_retrieval::SearchInput::Text(query.into()),
        1,
    );
    judged
        .judgments
        .insert(RecordId::from("A"), Judgment::human(grade));
    judged
}

fn hit(id: &str, score: f64) -> SearchHit {
    SearchHit::new(RecordId::from(id), Some(score))
}

#[test]
fn runs_freeze_config_and_keep_distinct_ids() {
    let mut config = SearchIntent::full_text(dataset(), "frozen query", 5);
    let original = config.clone();
    let first = SearchRun::new(
        RunId::from("run-1"),
        QueryId::from("q"),
        config.clone(),
        resolved_dataset(),
        provenance(),
        None,
        SearchOutcome::succeeded(Vec::new()),
        Vec::new(),
    )
    .unwrap();
    config.top_k = 99;
    let second = SearchRun::new(
        RunId::from("run-2"),
        QueryId::from("q"),
        original.clone(),
        resolved_dataset(),
        provenance(),
        None,
        SearchOutcome::succeeded(Vec::new()),
        Vec::new(),
    )
    .unwrap();

    assert_eq!(first.config(), &original);
    assert_eq!(first.config().top_k, 5);
    assert_eq!(second.config(), first.config());
    assert_ne!(first.run_id(), second.run_id());
    assert_eq!(first.input_fingerprint(), second.input_fingerprint());
}

#[test]
fn model_changes_require_explicit_embedding_space_compatibility() {
    let model = |id: &str, provider_model_id: &str, space: &str| {
        ModelRef::new(
            ModelId::from(id),
            "test-provider",
            provider_model_id,
            "revision-1",
            Modality::Text,
            2,
            VectorNormalization::None,
            EmbeddingSpaceId::from(space),
        )
    };
    let corpus_model = model("model-a", "embedding-model-a", "space-a");
    let incompatible = model("model-b", "embedding-model-b", "space-b");
    let resolved = resolved_dataset().with_corpus(
        "embedding",
        CorpusEmbeddingRef::new(corpus_model.clone(), "corpus-v1"),
    );
    let make_run = |query_model: ModelRef, run_id: &str| {
        SearchRun::new(
            RunId::from(run_id),
            QueryId::from("q"),
            SearchIntent::raw_vector(
                dataset(),
                query_model,
                "embedding",
                VectorMetric::Euclidean,
                vec![1.0, 0.0],
                2,
            ),
            resolved.clone(),
            provenance(),
            None,
            SearchOutcome::succeeded(Vec::new()),
            Vec::new(),
        )
    };

    let error = make_run(incompatible, "incompatible").unwrap_err();
    assert!(error.to_string().contains("embedding spaces differ"));
    assert_eq!(corpus_model.dimensions, 2);

    let explicitly_compatible = model("model-b", "embedding-model-b", "space-a");
    assert!(make_run(explicitly_compatible, "explicit-space").is_ok());
}

#[test]
fn missing_capability_failed_check_and_not_run_evidence_stay_distinct() {
    let run_id = RunId::from("evidence-run");
    let missing = DiagnosticEvidence::not_available(
        run_id.clone(),
        CheckId::from("ann-rank"),
        EvidenceSource::Engine,
        EvidenceUnavailable::MissingCapability {
            capability: "ann_rank".into(),
        },
    );
    let failed = DiagnosticEvidence::check_failed(
        run_id.clone(),
        CheckId::from("exact-rank"),
        "engine timeout",
    );
    let not_run = DiagnosticEvidence::not_run(run_id.clone(), CheckId::from("reranker"));
    let run = SearchRun::new(
        run_id,
        QueryId::from("q"),
        SearchIntent::full_text(dataset(), "q", 1),
        resolved_dataset(),
        provenance(),
        None,
        SearchOutcome::succeeded(Vec::new()),
        vec![missing.clone(), failed.clone(), not_run.clone()],
    )
    .unwrap();

    assert_eq!(run.diagnostics().len(), 3);
    assert_eq!(missing.status, EvidenceStatus::NotAvailable);
    assert!(matches!(
        missing.unavailable,
        Some(EvidenceUnavailable::MissingCapability { .. })
    ));
    assert_eq!(failed.status, EvidenceStatus::NotAvailable);
    assert!(matches!(
        failed.unavailable,
        Some(EvidenceUnavailable::CheckFailed { .. })
    ));
    assert_eq!(not_run.status, EvidenceStatus::NotRun);
    assert_eq!(not_run.source, None);
    assert_eq!(not_run.unavailable, None);
}

#[test]
fn unsuccessful_queries_never_enter_quality_or_no_result_denominators() {
    let queries = vec![
        judged("q-empty", 1),
        judged("q-hit", 1),
        judged("q-failed", 1),
        judged("q-cancelled", 1),
        judged("q-partial", 1),
        judged("q-not-run", 1),
        judged("q-no-positive", 0),
    ];
    let mut suite = EvaluationSuite::new(SuiteId::from("suite"), "outcomes", queries);
    suite.assertions.push(RegressionAssertion::NoErrors);
    let mut runs = BTreeMap::new();
    runs.insert(
        QueryId::from("q-empty"),
        run("q-empty", "run-empty", SearchOutcome::succeeded(Vec::new())),
    );
    runs.insert(
        QueryId::from("q-hit"),
        run(
            "q-hit",
            "run-hit",
            SearchOutcome::succeeded(vec![SearchHit::unranked_score(RecordId::from("A"))]),
        ),
    );
    runs.insert(
        QueryId::from("q-failed"),
        run("q-failed", "run-failed", SearchOutcome::failed("boom")),
    );
    runs.insert(
        QueryId::from("q-cancelled"),
        run(
            "q-cancelled",
            "run-cancelled",
            SearchOutcome::cancelled("cancelled"),
        ),
    );
    let partial = run(
        "q-partial",
        "run-partial",
        SearchOutcome::Partial {
            hits: vec![SearchHit::unranked_score(RecordId::from("A"))],
            failure: RunFailure::new("stream interrupted"),
        },
    );
    assert_eq!(partial.outcome().successful_hits(), None);
    assert_eq!(partial.outcome().observed_hits().len(), 1);
    runs.insert(QueryId::from("q-partial"), partial);
    runs.insert(
        QueryId::from("q-no-positive"),
        run(
            "q-no-positive",
            "run-no-positive",
            SearchOutcome::succeeded(Vec::new()),
        ),
    );

    let evaluation = sqlly_retrieval::evaluate_suite(&suite, &runs, &BTreeMap::new()).unwrap();
    assert_eq!(evaluation.aggregate.counts.total, 7);
    assert_eq!(evaluation.aggregate.counts.succeeded, 3);
    assert_eq!(evaluation.aggregate.counts.quality_excluded, 4);
    assert_eq!(evaluation.aggregate.counts.failed, 1);
    assert_eq!(evaluation.aggregate.counts.cancelled, 1);
    assert_eq!(evaluation.aggregate.counts.partial, 1);
    assert_eq!(evaluation.aggregate.counts.not_run, 1);
    assert_eq!(evaluation.aggregate.metrics.get(HIT_AT_K).value, Some(0.5));
    assert_eq!(
        evaluation.aggregate.metrics.get(NO_RESULT_RATE).value,
        Some(2.0 / 3.0)
    );
    let no_positive = &evaluation.per_query[&QueryId::from("q-no-positive")];
    assert_eq!(no_positive.no_result, Some(true));
    assert!(no_positive.metrics.get(HIT_AT_K).is_not_applicable());
    assert_eq!(no_positive.status, ExecutionStatus::Succeeded);
    assert_eq!(evaluation.assertions[0].status, AssertionStatus::Failed);
    assert!(!evaluation.gate_passed());
}

#[test]
fn paired_diff_reports_movement_membership_jaccard_and_tie_sensitivity() {
    let baseline = vec![hit("A", 1.0), hit("B", 2.0), hit("C", 3.0)];
    let candidate = vec![hit("B", 2.0), hit("A", 1.0), hit("D", 4.0)];
    let report = paired_rank_diff(&baseline, &candidate).unwrap();
    let rows: BTreeMap<_, _> = report
        .rows
        .iter()
        .map(|row| (row.record_id.as_str(), row))
        .collect();
    assert_eq!(rows["A"].rank_delta, Some(-1));
    assert_eq!(rows["B"].rank_delta, Some(1));
    assert_eq!(rows["C"].change, RankChange::Removed);
    assert_eq!(rows["D"].change, RankChange::Added);
    assert_eq!(report.jaccard.value, Some(0.5));
    assert!(!report.has_equal_score_ties);

    let tied_baseline = vec![hit("A", 1.0), hit("B", 1.0)];
    let tied_candidate = vec![hit("B", 1.0), hit("A", 1.0)];
    let tied = paired_rank_diff(&tied_baseline, &tied_candidate).unwrap();
    assert!(tied.has_equal_score_ties);
    assert!(
        tied.rows
            .iter()
            .all(|row| row.tie_sensitivity == TieSensitivity::Sensitive)
    );
}

#[test]
fn type_7_percentiles_and_measured_only_latency_are_exact() {
    let samples = [1, 2, 3, 4];
    assert_eq!(type_7_percentile(&samples, 0.50).unwrap().value, Some(2.5));
    let p95 = type_7_percentile(&samples, 0.95).unwrap().value.unwrap();
    assert!((p95 - 3.85).abs() <= 1.0e-12);
    let timings: Vec<_> = samples
        .into_iter()
        .map(LatencyMeasurement::measured)
        .collect();
    let percentiles = measured_latency_percentiles(&timings)
        .unwrap()
        .value
        .unwrap();
    assert_eq!(percentiles.p50_nanos, 2.5);
    assert!((percentiles.p95_nanos - 3.85).abs() <= 1.0e-12);

    let declared = [LatencyMeasurement::fixture_declared(100)];
    assert_eq!(declared[0].source, LatencySource::FixtureDeclared);
    assert!(
        measured_latency_percentiles(&declared)
            .unwrap()
            .is_not_applicable()
    );
}

#[test]
fn latency_budget_assertions_use_measured_run_samples() {
    let mut suite = EvaluationSuite::new(
        SuiteId::from("latency-suite"),
        "latency budget",
        vec![judged("q-hit", 1)],
    );
    suite.assertions.push(RegressionAssertion::LatencyBudget {
        percentile: LatencyPercentile::P95,
        maximum_nanos: 3.0,
    });
    let measured_run = SearchRun::new(
        RunId::from("measured-run"),
        QueryId::from("q-hit"),
        SearchIntent::full_text(dataset(), "q-hit", 1),
        resolved_dataset(),
        provenance(),
        Some(LatencyMeasurement::measured(4)),
        SearchOutcome::succeeded(vec![SearchHit::unranked_score(RecordId::from("A"))]),
        Vec::new(),
    )
    .unwrap();
    let runs = BTreeMap::from([(QueryId::from("q-hit"), measured_run)]);
    let evaluation = sqlly_retrieval::evaluate_suite(&suite, &runs, &BTreeMap::new()).unwrap();
    assert_eq!(evaluation.aggregate.measured_latency_sample_count, 1);
    assert_eq!(evaluation.assertions.len(), 1);
    assert_eq!(evaluation.assertions[0].status, AssertionStatus::Failed);
    assert_eq!(evaluation.assertions[0].observed.value, Some(4.0));
    assert!(!evaluation.gate_passed());
}

#[test]
fn quality_and_regression_assertions_preserve_incomplete_status() {
    let mut suite = EvaluationSuite::new(
        SuiteId::from("incomplete-assertions"),
        "incomplete assertions",
        vec![judged("q-hit", 1)],
    );
    suite.assertions.push(RegressionAssertion::MinimumQuality {
        metric: HIT_AT_K.into(),
        minimum: 0.0,
    });
    suite
        .assertions
        .push(RegressionAssertion::MaximumRegression {
            metric: HIT_AT_K.into(),
            maximum_drop: 1.0,
        });
    let candidate = BTreeMap::from([(
        QueryId::from("q-hit"),
        run(
            "q-hit",
            "candidate-unjudged",
            SearchOutcome::succeeded(vec![SearchHit::unranked_score(RecordId::from("UNJUDGED"))]),
        ),
    )]);
    let baseline = BTreeMap::from([(
        QueryId::from("q-hit"),
        run(
            "q-hit",
            "baseline-judged",
            SearchOutcome::succeeded(vec![SearchHit::unranked_score(RecordId::from("A"))]),
        ),
    )]);
    let evaluation = sqlly_retrieval::evaluate_suite(&suite, &candidate, &baseline).unwrap();
    assert_eq!(evaluation.assertions.len(), 2);
    for assertion in &evaluation.assertions {
        assert_eq!(
            assertion.observed.status,
            sqlly_retrieval::MetricStatus::Incomplete,
            "{assertion:?}"
        );
    }

    // EvaluationRun::validate rejects non-finite aggregate metric values.
    let mut bad = evaluation.clone();
    bad.aggregate
        .metrics
        .insert(HIT_AT_K, sqlly_retrieval::MetricValue::available(f64::NAN));
    assert!(bad.validate().is_err());
}

#[test]
fn search_intent_validates_reranker_and_rrf_rank_constant() {
    let mut config = SearchIntent::full_text(dataset(), "hello", 5);
    config.reranker = Some(sqlly_retrieval::RerankerConfig {
        provider: "   ".into(),
        model_id: "m".into(),
        revision: "1".into(),
        parameters: BTreeMap::new(),
    });
    assert!(config.validate().is_err());

    let mut bad_rrf = SearchIntent::full_text(dataset(), "hello", 5);
    bad_rrf.fusion = Some(sqlly_retrieval::FusionConfig::ReciprocalRankFusion { rank_constant: 0 });
    assert!(bad_rrf.validate().is_err());
}
