use std::collections::BTreeMap;

use sqlly_retrieval::lab::{
    ExecutionPolicy, ExperimentLane, ExperimentSpec, LabRunRequest, LabRunner, QrelsImportOptions,
    execute_experiment, import_qrels_csv, import_qrels_jsonl, with_human_judgment,
};
use sqlly_retrieval::{
    CorpusEmbeddingRef, DatasetId, DatasetRef, DatasetSelector, EmbeddingSpaceId, EngineProvenance,
    ExecutionMode, FilterSpec, FilterStage, JudgedQuery, JudgmentSource, Modality, ModelId,
    ModelRef, QueryId, RankChange, RecordId, ReplayBundle, ResolvedDataset, RunId, RunProvenance,
    SearchHit, SearchInput, SearchIntent, SearchOutcome, SearchRun, SuiteId, TieSensitivity,
    VectorMetric, VectorNormalization, WarmState,
};

fn model(space: &str) -> ModelRef {
    ModelRef::new(
        ModelId::from("model-a"),
        "test-provider",
        "embedding-model-a",
        "revision-1",
        Modality::Text,
        2,
        VectorNormalization::None,
        EmbeddingSpaceId::from(space),
    )
}

fn dataset() -> DatasetRef {
    DatasetRef::new(
        DatasetId::from("dataset"),
        "connection".into(),
        "chunks",
        DatasetSelector::Head,
    )
}

fn resolved() -> ResolvedDataset {
    ResolvedDataset::new(DatasetId::from("dataset"), 7).with_corpus(
        "embedding",
        CorpusEmbeddingRef::new(model("space-a"), "corpus-v1"),
    )
}

fn template(execution: ExecutionMode) -> SearchIntent {
    let mut config = SearchIntent::raw_vector(
        dataset(),
        model("space-a"),
        "embedding",
        VectorMetric::Euclidean,
        vec![1.0, 0.0],
        3,
    );
    config.execution = execution;
    config.filters.push(FilterSpec {
        expression: "tenant = 7".into(),
        stage: FilterStage::PreFilter,
    });
    config
}

fn bare_queries(ids: &[&str]) -> Vec<JudgedQuery> {
    ids.iter()
        .map(|id| {
            JudgedQuery::new(
                QueryId::from(*id),
                DatasetId::from("dataset"),
                SearchInput::Vector(vec![1.0, 0.0]),
                3,
            )
        })
        .collect()
}

fn judgment_suite() -> sqlly_retrieval::EvaluationSuite {
    sqlly_retrieval::EvaluationSuite::new(
        SuiteId::from("judgments"),
        "judgment imports",
        bare_queries(&["q-alpha", "q-beta"]),
    )
}

fn suite() -> sqlly_retrieval::EvaluationSuite {
    let mut suite = sqlly_retrieval::EvaluationSuite::new(
        SuiteId::from("suite"),
        "paired results",
        bare_queries(&["q-diff", "q-stable", "q-ties"]),
    );
    for query in &mut suite.queries {
        for (record, grade) in [("A", 1), ("B", 1), ("C", 0), ("D", 0)] {
            query.judgments.insert(
                RecordId::from(record),
                sqlly_retrieval::Judgment::human(grade),
            );
        }
    }
    suite
}

fn spec_with_policies(
    suite: sqlly_retrieval::EvaluationSuite,
    baseline_policy: ExecutionPolicy,
    candidate_policy: ExecutionPolicy,
) -> ExperimentSpec {
    ExperimentSpec::new(
        "vector experiment",
        resolved(),
        suite.clone(),
        vec![
            ExperimentLane::for_suite(
                "baseline",
                template(ExecutionMode::Exact),
                &suite,
                baseline_policy,
            ),
            ExperimentLane::for_suite(
                "candidate",
                template(ExecutionMode::Approximate),
                &suite,
                candidate_policy,
            ),
        ],
        "baseline",
    )
    .unwrap()
}

fn spec() -> ExperimentSpec {
    spec_with_policies(
        suite(),
        ExecutionPolicy::fixture(),
        ExecutionPolicy::fixture(),
    )
}

fn scored(values: &[(&str, f64)]) -> Vec<SearchHit> {
    values
        .iter()
        .map(|(id, score)| SearchHit::new(RecordId::from(*id), Some(*score)))
        .collect()
}

struct FixtureRunner;

impl LabRunner for FixtureRunner {
    fn run(&mut self, request: LabRunRequest<'_>) -> sqlly_retrieval::Result<SearchRun> {
        let hits = match (request.lane_id, request.query.id.as_str()) {
            ("baseline", "q-diff") => scored(&[("A", 0.1), ("B", 0.2), ("C", 0.3)]),
            ("candidate", "q-diff") => scored(&[("B", 0.2), ("A", 0.1), ("D", 0.4)]),
            ("baseline", "q-stable") | ("candidate", "q-stable") => {
                scored(&[("A", 1.0), ("B", 1.0)])
            }
            ("baseline", "q-ties") => scored(&[("A", 1.0), ("B", 1.0)]),
            ("candidate", "q-ties") => scored(&[("B", 1.0), ("A", 1.0)]),
            _ => Vec::new(),
        };
        SearchRun::new(
            RunId::from(format!("{}-{}", request.lane_id, request.query.id)),
            request.query.id.clone(),
            request.config.clone(),
            request.resolved_dataset.clone(),
            RunProvenance::FixtureDeclared {
                fixture_id: "known-paired-results".into(),
            },
            None,
            SearchOutcome::succeeded(hits),
            Vec::new(),
        )
    }
}

#[test]
fn paired_results_are_deterministic_grouped_and_replay_compatible() {
    let experiment = spec();
    let mut runner = FixtureRunner;
    let result = execute_experiment(&experiment, &mut runner).unwrap();
    let comparison = &result.comparisons()["candidate"];
    let diff = comparison.per_query[&QueryId::from("q-diff")]
        .ranking
        .as_ref()
        .unwrap();
    assert_eq!(diff.overlap_ids, [RecordId::from("A"), RecordId::from("B")]);
    assert_eq!(diff.baseline_exclusive_ids, [RecordId::from("C")]);
    assert_eq!(diff.candidate_exclusive_ids, [RecordId::from("D")]);
    assert_eq!(diff.rank_diff.jaccard.value, Some(0.5));
    assert_eq!(diff.grouped.added.len(), 1);
    assert_eq!(diff.grouped.removed.len(), 1);
    assert_eq!(diff.grouped.moved.len(), 2);
    let rows: BTreeMap<_, _> = diff
        .rank_diff
        .rows
        .iter()
        .map(|row| (row.record_id.as_str(), row))
        .collect();
    assert_eq!(rows["A"].rank_delta, Some(-1));
    assert_eq!(rows["B"].rank_delta, Some(1));
    assert_eq!(rows["C"].change, RankChange::Removed);
    assert_eq!(rows["D"].change, RankChange::Added);

    let stable = comparison.per_query[&QueryId::from("q-stable")]
        .ranking
        .as_ref()
        .unwrap();
    assert_eq!(stable.grouped.unchanged.len(), 2);
    assert!(stable.grouped.moved.is_empty());
    assert!(
        stable
            .rank_diff
            .rows
            .iter()
            .all(|row| row.rank_delta == Some(0))
    );
    let ties = comparison.per_query[&QueryId::from("q-ties")]
        .ranking
        .as_ref()
        .unwrap();
    assert!(ties.rank_diff.has_equal_score_ties);
    assert!(
        ties.rank_diff
            .rows
            .iter()
            .all(|row| row.tie_sensitivity == TieSensitivity::Sensitive)
    );

    let bundle = result.replay_bundle("candidate").unwrap();
    assert!(bundle.verify(&result.evaluations()["candidate"]).unwrap());
    let json = bundle.to_json_pretty().unwrap();
    let restored = ReplayBundle::from_json(&json.replace("\n", "\r\n")).unwrap();
    assert_eq!(restored, bundle);

    let preset = experiment.preset("reusable exact versus ANN").unwrap();
    let preset_json = preset.to_json_pretty().unwrap();
    let preset =
        sqlly_retrieval::ExperimentPreset::from_json(&preset_json.replace("\n", "\r\n")).unwrap();
    let mut second_runner = FixtureRunner;
    let second = execute_experiment(preset.spec(), &mut second_runner).unwrap();
    assert_eq!(second, result);
    assert_eq!(second.fingerprint(), result.fingerprint());
}

#[test]
fn configs_are_frozen_at_the_dataset_version_and_preset_boundary() {
    let suite = suite();
    let mut baseline_template = template(ExecutionMode::Exact);
    let experiment = ExperimentSpec::new(
        "frozen",
        resolved(),
        suite.clone(),
        vec![
            ExperimentLane::for_suite(
                "baseline",
                baseline_template.clone(),
                &suite,
                ExecutionPolicy::fixture(),
            ),
            ExperimentLane::for_suite(
                "candidate",
                template(ExecutionMode::Approximate),
                &suite,
                ExecutionPolicy::fixture(),
            ),
        ],
        "baseline",
    )
    .unwrap();
    let fingerprint = experiment.fingerprint().to_owned();
    baseline_template.top_k = 99;
    baseline_template.filters[0].expression = "tenant = 99".into();

    let config = &experiment.lanes()["baseline"].configs()[&QueryId::from("q-diff")];
    assert_eq!(config.top_k, 3);
    assert_eq!(config.dataset.selector, DatasetSelector::Version(7));
    assert_eq!(config.filters[0].expression, "tenant = 7");
    assert_eq!(experiment.resolved_dataset().version, 7);
    assert_eq!(experiment.fingerprint(), fingerprint);

    let mut encoded = serde_json::to_value(&experiment).unwrap();
    encoded["lanes"]["baseline"]["configs"]["q-diff"]["top_k"] = 99.into();
    let tampered: ExperimentSpec = serde_json::from_value(encoded).unwrap();
    assert!(
        tampered
            .validate()
            .unwrap_err()
            .to_string()
            .contains("fingerprint")
    );
}

#[test]
fn experiment_rejects_changed_filter_scope_and_incompatible_models() {
    let suite = suite();
    let mut changed_filter = template(ExecutionMode::Approximate);
    changed_filter.filters[0].expression = "tenant = 8".into();
    let error = ExperimentSpec::new(
        "filter mismatch",
        resolved(),
        suite.clone(),
        vec![
            ExperimentLane::for_suite(
                "baseline",
                template(ExecutionMode::Exact),
                &suite,
                ExecutionPolicy::fixture(),
            ),
            ExperimentLane::for_suite(
                "candidate",
                changed_filter,
                &suite,
                ExecutionPolicy::fixture(),
            ),
        ],
        "baseline",
    )
    .unwrap_err();
    assert!(error.to_string().contains("filter scope"));

    let mut incompatible = template(ExecutionMode::Approximate);
    incompatible.model = Some(model("space-b"));
    let error = ExperimentSpec::new(
        "model mismatch",
        resolved(),
        suite.clone(),
        vec![
            ExperimentLane::for_suite(
                "baseline",
                template(ExecutionMode::Exact),
                &suite,
                ExecutionPolicy::fixture(),
            ),
            ExperimentLane::for_suite(
                "candidate",
                incompatible,
                &suite,
                ExecutionPolicy::fixture(),
            ),
        ],
        "baseline",
    )
    .unwrap_err();
    assert!(error.to_string().contains("embedding spaces differ"));
}

struct EngineRunner {
    honor_policy: bool,
}

impl LabRunner for EngineRunner {
    fn run(&mut self, request: LabRunRequest<'_>) -> sqlly_retrieval::Result<SearchRun> {
        let mut provenance = EngineProvenance::new(
            "test-engine",
            "1.0.0",
            "test-adapter",
            "1.0.0",
            request.config.execution,
        );
        if self.honor_policy {
            provenance.warm_state = request.execution.warm_state;
            provenance.sample_count = Some(request.execution.sample_count);
        }
        SearchRun::new(
            RunId::from(format!("{}-{}", request.lane_id, request.query.id)),
            request.query.id.clone(),
            request.config.clone(),
            request.resolved_dataset.clone(),
            RunProvenance::Engine(provenance),
            None,
            SearchOutcome::succeeded(Vec::new()),
            Vec::new(),
        )
    }
}

#[test]
fn runner_provenance_must_match_frozen_warm_cold_and_sampling_policy() {
    let experiment = spec_with_policies(
        judgment_suite(),
        ExecutionPolicy::cold(2),
        ExecutionPolicy::warm(5),
    );
    let mut runner = EngineRunner { honor_policy: true };
    let result = execute_experiment(&experiment, &mut runner).unwrap();
    for (lane_id, expected) in [
        ("baseline", (WarmState::Cold, 2)),
        ("candidate", (WarmState::Warm, 5)),
    ] {
        for run in result.runs()[lane_id].values() {
            let RunProvenance::Engine(provenance) = run.provenance() else {
                panic!("expected engine provenance");
            };
            assert_eq!(provenance.warm_state, expected.0);
            assert_eq!(provenance.sample_count, Some(expected.1));
            assert!(run.timing().is_none());
        }
    }

    let mut mismatched = EngineRunner {
        honor_policy: false,
    };
    let error = execute_experiment(&experiment, &mut mismatched).unwrap_err();
    assert!(error.to_string().contains("execution policy"));
}

#[test]
fn human_imported_and_model_labeled_judgments_remain_distinct() {
    let input = "{\"query_id\":\"q-alpha\",\"record_id\":\"doc-1\",\"grade\":2}\r\n{\"query_id\":\"q-alpha\",\"record_id\":\"dóc-2\",\"grade\":0}\r\n";
    let imported = import_qrels_jsonl(input, &QrelsImportOptions::imported()).unwrap();
    let lf_equivalent = import_qrels_jsonl(
        &input.replace("\r\n", "\n"),
        &QrelsImportOptions::imported(),
    )
    .unwrap();
    assert_eq!(imported, lf_equivalent);
    assert_eq!(imported.record_count(), 2);
    let suite = judgment_suite();
    let imported_suite = imported.apply_to_suite(&suite).unwrap();
    assert!(suite.queries.iter().all(|query| query.judgments.is_empty()));
    let alpha = &imported_suite.queries[0];
    assert!(alpha.judgments.contains_key(&RecordId::from("dóc-2")));
    assert!(
        alpha
            .judgments
            .values()
            .all(|judgment| judgment.source == JudgmentSource::Imported)
    );

    let human_suite = with_human_judgment(
        &imported_suite,
        &QueryId::from("q-alpha"),
        RecordId::from("human-doc"),
        1,
    )
    .unwrap();
    assert!(
        !imported_suite.queries[0]
            .judgments
            .contains_key(&RecordId::from("human-doc"))
    );
    assert_eq!(
        human_suite.queries[0].judgments[&RecordId::from("human-doc")].source,
        JudgmentSource::Human
    );

    let csv = "query_id,record_id,grade\r\nq-beta,\"doc,\"\"quoted\"\"\",3\r\nq-beta,dóc-λ,1\r\n";
    let model_import = import_qrels_csv(
        csv,
        &QrelsImportOptions::model_labeled("model-provider", "judge-model", "rev-3", false),
    )
    .unwrap();
    let final_suite = model_import.apply_to_suite(&human_suite).unwrap();
    let beta = &final_suite.queries[1];
    assert!(
        beta.judgments
            .contains_key(&RecordId::from("doc,\"quoted\""))
    );
    assert!(beta.judgments.contains_key(&RecordId::from("dóc-λ")));
    for judgment in beta.judgments.values() {
        assert_eq!(
            judgment.source,
            JudgmentSource::Llm {
                provider: "model-provider".into(),
                model_id: "judge-model".into(),
                revision: "rev-3".into(),
                reviewed: false,
            }
        );
    }
}

#[test]
fn qrels_import_is_bounded_strict_and_atomic() {
    let invalid_json = [
        "{\"query_id\":\"q-alpha\",\"record_id\":\"doc\",\"grade\":1,\"extra\":true}\n",
        "{\"query_id\":\"q-alpha\",\"record_id\":\"doc\",\"grade\":-1}\n",
        "{\"query_id\":\" q-alpha\",\"record_id\":\"doc\",\"grade\":1}\n",
        "{\"query_id\":\"q-alpha\",\"record_id\":\"doc\",\"grade\":1}\n\n{\"query_id\":\"q-beta\",\"record_id\":\"doc\",\"grade\":1}\n",
        "{\"query_id\":\"q-alpha\",\"record_id\":\"doc\",\"grade\":1}\n{\"query_id\":\"q-alpha\",\"record_id\":\"doc\",\"grade\":2}\n",
    ];
    for input in invalid_json {
        assert!(
            import_qrels_jsonl(input, &QrelsImportOptions::imported()).is_err(),
            "accepted invalid JSONL: {input:?}"
        );
    }
    let invalid_csv = [
        "query_id,record_id,grade\nq-alpha,doc,nope\n",
        "query_id,record_id,grade\nq-alpha,doc,1\nq-alpha,doc,2\n",
        "query_id,record_id,grade\nq-alpha,\"doc,1\n",
        "query_id,record_id,grade\rq-alpha,doc,1\r",
        "query_id,record_id,grade\nq-alpha,doc,1,extra\n",
    ];
    for input in invalid_csv {
        assert!(
            import_qrels_csv(input, &QrelsImportOptions::imported()).is_err(),
            "accepted invalid CSV: {input:?}"
        );
    }

    let two_rows = "{\"query_id\":\"q-alpha\",\"record_id\":\"a\",\"grade\":1}\n{\"query_id\":\"q-alpha\",\"record_id\":\"b\",\"grade\":1}\n";
    let mut limits = QrelsImportOptions::imported();
    limits.limits.max_records = 1;
    assert!(import_qrels_jsonl(two_rows, &limits).is_err());
    let mut limits = QrelsImportOptions::imported();
    limits.limits.max_bytes = 8;
    assert!(import_qrels_jsonl(two_rows, &limits).is_err());
    let mut limits = QrelsImportOptions::imported();
    limits.limits.max_id_bytes = 2;
    assert!(import_qrels_jsonl(two_rows, &limits).is_err());
    let mut limits = QrelsImportOptions::imported();
    limits.limits.max_record_bytes = 8;
    assert!(import_qrels_jsonl(two_rows, &limits).is_err());
    let mut invalid_source = QrelsImportOptions::imported();
    invalid_source.source = JudgmentSource::Human;
    assert!(import_qrels_jsonl(two_rows, &invalid_source).is_err());
    let mut invalid_model = QrelsImportOptions::model_labeled("", "model", "rev", false);
    invalid_model.limits.max_records = 10;
    assert!(import_qrels_jsonl(two_rows, &invalid_model).is_err());

    let unknown = import_qrels_jsonl(
        "{\"query_id\":\"q-unknown\",\"record_id\":\"doc\",\"grade\":1}\n",
        &QrelsImportOptions::imported(),
    )
    .unwrap();
    let suite = judgment_suite();
    assert!(unknown.apply_to_suite(&suite).is_err());
    assert!(suite.queries.iter().all(|query| query.judgments.is_empty()));

    let existing =
        with_human_judgment(&suite, &QueryId::from("q-alpha"), RecordId::from("doc"), 1).unwrap();
    let collision = import_qrels_jsonl(
        "{\"query_id\":\"q-alpha\",\"record_id\":\"doc\",\"grade\":3}\n",
        &QrelsImportOptions::imported(),
    )
    .unwrap();
    assert!(collision.apply_to_suite(&existing).is_err());
    let mut encoded = serde_json::to_value(&collision).unwrap();
    encoded["record_count"] = 2.into();
    let tampered: sqlly_retrieval::QrelsImport = serde_json::from_value(encoded).unwrap();
    assert!(tampered.apply_to_suite(&existing).is_err());
    assert_eq!(
        existing.queries[0].judgments[&RecordId::from("doc")].source,
        JudgmentSource::Human
    );
    assert_eq!(
        existing.queries[0].judgments[&RecordId::from("doc")].grade,
        1
    );
}

#[test]
fn experiment_identity_and_budgets_do_not_change_the_frozen_fingerprint() {
    use sqlly_retrieval::lab::{BudgetKind, BudgetStatus, ExperimentBudgets};

    let plain = spec();
    let derived = plain.id();
    assert!(derived.as_str().starts_with("exp-"));
    assert!(!derived.as_str().starts_with("exp-sha256:"));
    assert_eq!(derived.as_str().len(), "exp-".len() + 16);
    assert_eq!(plain.created_at(), None);
    let created = chrono::DateTime::parse_from_rfc3339("2026-12-04T10:00:00Z")
        .unwrap()
        .with_timezone(&chrono::Utc);
    let budgets = ExperimentBudgets {
        max_queries: Some(3),
        max_latency_p95_nanos: Some(1_000),
        max_external_cost: Some(0.5),
        cost_currency: Some("USD".into()),
    };
    let tagged = plain
        .clone()
        .with_metadata("exp-hybrid-vs-vector".into(), created)
        .unwrap()
        .with_budgets(budgets.clone())
        .unwrap();
    assert_eq!(tagged.fingerprint(), plain.fingerprint());
    assert_eq!(tagged.id().as_str(), "exp-hybrid-vs-vector");
    assert_eq!(tagged.created_at(), Some(created));

    // Old specs without the new fields still load, and new ones round-trip.
    let preset = tagged.preset("tagged").unwrap();
    let restored =
        sqlly_retrieval::ExperimentPreset::from_json(&preset.to_json_pretty().unwrap()).unwrap();
    assert_eq!(restored.spec().budgets(), &budgets);
    let legacy = plain.preset("legacy").unwrap().to_json_pretty().unwrap();
    assert!(!legacy.contains("budgets"));
    assert!(sqlly_retrieval::ExperimentPreset::from_json(&legacy).is_ok());

    // Fixture runs record no latency or usage, so both budgets are N/A, not passed.
    let result = execute_experiment(&tagged, &mut FixtureRunner).unwrap();
    for checks in result.budget_checks().values() {
        assert_eq!(checks.len(), 2);
        assert!(
            checks
                .iter()
                .all(|check| check.status == BudgetStatus::NotApplicable)
        );
        assert!(
            checks
                .iter()
                .any(|check| check.kind == BudgetKind::ExternalCost)
        );
    }

    let too_small = ExperimentBudgets {
        max_queries: Some(2),
        ..ExperimentBudgets::default()
    };
    assert!(plain.clone().with_budgets(too_small).is_err());
    let no_currency = ExperimentBudgets {
        max_external_cost: Some(1.0),
        ..ExperimentBudgets::default()
    };
    assert!(plain.with_budgets(no_currency).is_err());
}

#[test]
fn measured_usage_is_priced_into_the_evaluation_and_budget() {
    use sqlly_retrieval::lab::{BudgetStatus, ExperimentBudgets};
    use sqlly_retrieval::{
        CostRates, EXTERNAL_COST_TOTAL, ExternalUsage, ProviderCostRate, evaluate_suite_with_costs,
    };

    let experiment = spec();
    let lane = &experiment.lanes()["candidate"];
    let mut runs = BTreeMap::new();
    for query in &experiment.suite().queries {
        let run = SearchRun::new(
            RunId::from(format!("priced-{}", query.id)),
            query.id.clone(),
            lane.configs()[&query.id].clone(),
            experiment.resolved_dataset().clone(),
            RunProvenance::FixtureDeclared {
                fixture_id: "priced".into(),
            },
            None,
            SearchOutcome::succeeded(Vec::new()),
            Vec::new(),
        )
        .unwrap()
        .with_external_usage(vec![ExternalUsage::calls("remote", "embed-1", 1)])
        .unwrap();
        runs.insert(query.id.clone(), run);
    }
    let rates = CostRates {
        rates: vec![ProviderCostRate {
            provider: "remote".into(),
            model: "embed-1".into(),
            currency: "USD".into(),
            per_call: Some(0.25),
            per_million_input_tokens: None,
        }],
    };
    let evaluation =
        evaluate_suite_with_costs(experiment.suite(), &runs, &BTreeMap::new(), &rates).unwrap();
    assert_eq!(
        evaluation.aggregate.metrics.get(EXTERNAL_COST_TOTAL).value,
        Some(0.75)
    );
    assert_eq!(
        evaluation.aggregate.external_cost_currency.as_deref(),
        Some("USD")
    );
    let unpriced =
        sqlly_retrieval::evaluate_suite(experiment.suite(), &runs, &BTreeMap::new()).unwrap();
    assert!(
        unpriced
            .aggregate
            .metrics
            .get(EXTERNAL_COST_TOTAL)
            .is_not_applicable()
    );

    let budgets = ExperimentBudgets {
        max_external_cost: Some(0.5),
        cost_currency: Some("USD".into()),
        ..ExperimentBudgets::default()
    };
    let checks = sqlly_retrieval::lab::check_budgets(&budgets, &evaluation);
    assert_eq!(checks[0].status, BudgetStatus::Exceeded);

    let nan_budgets = ExperimentBudgets {
        max_external_cost: Some(f64::NAN),
        cost_currency: Some("USD".into()),
        ..ExperimentBudgets::default()
    };
    let mut nan_eval = evaluation.clone();
    nan_eval.aggregate.metrics.insert(
        EXTERNAL_COST_TOTAL,
        sqlly_retrieval::MetricValue::available(f64::NAN),
    );
    let nan_checks = sqlly_retrieval::lab::check_budgets(&nan_budgets, &nan_eval);
    assert_eq!(nan_checks[0].status, BudgetStatus::NotApplicable);
}

#[test]
fn experiment_result_and_replay_bundle_preserve_configured_cost_rates() {
    use sqlly_retrieval::lab::{BudgetStatus, ExperimentBudgets};
    use sqlly_retrieval::{
        CostRates, EXTERNAL_COST_TOTAL, ExperimentResult, ExternalUsage, ProviderCostRate,
    };

    let rates = CostRates {
        rates: vec![ProviderCostRate {
            provider: "remote".into(),
            model: "embed-1".into(),
            currency: "USD".into(),
            per_call: Some(0.25),
            per_million_input_tokens: None,
        }],
    };
    let budgets = ExperimentBudgets {
        max_external_cost: Some(1.0),
        cost_currency: Some("USD".into()),
        ..ExperimentBudgets::default()
    };
    let experiment = spec()
        .with_cost_rates(rates.clone())
        .unwrap()
        .with_budgets(budgets)
        .unwrap();

    let mut runs_by_lane = BTreeMap::new();
    for (lane_id, calls_per_query) in [("baseline", 1_u64), ("candidate", 2_u64)] {
        let lane = &experiment.lanes()[lane_id];
        let mut lane_runs = BTreeMap::new();
        for query in &experiment.suite().queries {
            let run = SearchRun::new(
                RunId::from(format!("{lane_id}-priced-{}", query.id)),
                query.id.clone(),
                lane.configs()[&query.id].clone(),
                experiment.resolved_dataset().clone(),
                RunProvenance::FixtureDeclared {
                    fixture_id: "priced".into(),
                },
                None,
                SearchOutcome::succeeded(Vec::new()),
                Vec::new(),
            )
            .unwrap()
            .with_external_usage(vec![ExternalUsage::calls(
                "remote",
                "embed-1",
                calls_per_query,
            )])
            .unwrap();
            lane_runs.insert(query.id.clone(), run);
        }
        runs_by_lane.insert(lane_id.to_string(), lane_runs);
    }

    let result = ExperimentResult::new(experiment.clone(), runs_by_lane).unwrap();

    // 3 queries: baseline = 3 * 0.25 = 0.75 USD (within 1.0), candidate = 6 * 0.25 = 1.50 USD (exceeded)
    assert_eq!(
        result.evaluations()["baseline"]
            .aggregate
            .metrics
            .get(EXTERNAL_COST_TOTAL)
            .value,
        Some(0.75)
    );
    assert_eq!(
        result.evaluations()["candidate"]
            .aggregate
            .metrics
            .get(EXTERNAL_COST_TOTAL)
            .value,
        Some(1.50)
    );
    assert_eq!(
        result.comparisons()["candidate"].metric_deltas[EXTERNAL_COST_TOTAL]
            .candidate_minus_baseline
            .value,
        Some(0.75)
    );

    let budget_checks = result.budget_checks();
    assert_eq!(budget_checks["baseline"][0].status, BudgetStatus::Within);
    assert_eq!(budget_checks["candidate"][0].status, BudgetStatus::Exceeded);

    // Replay bundle created from the experiment result preserves rates across JSON round-trip
    let bundle = result.replay_bundle("candidate").unwrap();
    assert_eq!(bundle.cost_rates, rates);
    let json = bundle.to_json_pretty().unwrap();
    let restored = ReplayBundle::from_json(&json.replace("\n", "\r\n")).unwrap();
    assert!(restored.verify(&result.evaluations()["candidate"]).unwrap());

    let replayed = restored.replay().unwrap();
    let replayed_checks = sqlly_retrieval::lab::check_budgets(experiment.budgets(), &replayed);
    assert_eq!(replayed_checks, budget_checks["candidate"]);
}

#[test]
fn lanes_can_search_different_versions_of_the_same_dataset() {
    let suite = suite();
    let release = || {
        ExperimentLane::for_suite(
            "candidate",
            template(ExecutionMode::Exact),
            &suite,
            ExecutionPolicy::fixture(),
        )
    };
    let old = ResolvedDataset::new(DatasetId::from("dataset"), 5).with_corpus(
        "embedding",
        CorpusEmbeddingRef::new(model("space-a"), "corpus-v1"),
    );
    let build = |candidate: ExperimentLane| {
        ExperimentSpec::new(
            "release comparison",
            resolved(),
            suite.clone(),
            vec![
                ExperimentLane::for_suite(
                    "baseline",
                    template(ExecutionMode::Exact),
                    &suite,
                    ExecutionPolicy::fixture(),
                ),
                candidate,
            ],
            "baseline",
        )
    };
    let plain = build(release()).unwrap();
    let spec = build(release().with_resolved_dataset(Some(old.clone()))).unwrap();
    assert_ne!(spec.fingerprint(), plain.fingerprint());
    assert_eq!(spec.lane_resolved_dataset("candidate").version, 5);
    assert_eq!(spec.lane_resolved_dataset("baseline").version, 7);
    let candidate_config = &spec.lanes()["candidate"].configs()[&QueryId::from("q-diff")];
    assert_eq!(
        candidate_config.dataset.selector,
        DatasetSelector::Version(5)
    );

    let result = execute_experiment(&spec, &mut FixtureRunner).unwrap();
    let run = &result.runs()["candidate"][&QueryId::from("q-diff")];
    assert_eq!(run.resolved_dataset().version, 5);
    assert_eq!(
        result.runs()["baseline"][&QueryId::from("q-diff")]
            .resolved_dataset()
            .version,
        7
    );
    // Saved specs and results round-trip with the lane's version.
    let preset = spec.preset("release check").unwrap();
    let restored =
        sqlly_retrieval::ExperimentPreset::from_json(&preset.to_json_pretty().unwrap()).unwrap();
    assert_eq!(restored.spec(), &spec);
    // A lane cannot pin a version of another dataset.
    let other = ResolvedDataset::new(DatasetId::from("other"), 5);
    assert!(build(release().with_resolved_dataset(Some(other))).is_err());
}
