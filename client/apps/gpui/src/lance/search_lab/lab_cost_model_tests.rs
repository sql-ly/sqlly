use std::collections::BTreeMap;

use sqlly_retrieval::lab::{BudgetKind, ExperimentBudgets};
use sqlly_retrieval::{
    CorpusEmbeddingRef, DatasetId, DatasetRef, DatasetSelector, EmbeddingSpaceId, EngineProvenance,
    EvaluationSuite, ExternalUsage, JudgedQuery, Judgment, LatencyMeasurement, Modality, ModelId,
    ModelRef, QueryId, ResolvedDataset, RunId, RunProvenance, SearchHit, SearchInput, SearchIntent,
    SearchOutcome, SearchRun, SuiteId, VectorMetric, VectorNormalization, WarmState,
};

use sqlly_retrieval::{CheckId, DiagnosticEvidence, EvidenceSource};
use sqlly_services::retrieval_lab::lab::CHECK_QUERY_VECTOR_SOURCE;

use super::super::lab_inputs_model::query_vector_source;
use super::super::search_lab_model::{SearchLabDraft, SearchLabTemplate};
use super::*;

fn draft(budgets: ExperimentBudgets) -> SearchLabDraft {
    let dataset = DatasetRef::new(
        DatasetId::from("dataset"),
        "connection".into(),
        "chunks",
        DatasetSelector::Version(3),
    );
    let model = ModelRef::new(
        ModelId::from("model"),
        "remote:embed-1",
        "embed-1",
        "r1",
        Modality::Text,
        2,
        VectorNormalization::None,
        EmbeddingSpaceId::from("space"),
    );
    let config = SearchIntent::raw_vector(
        dataset,
        model.clone(),
        "embedding",
        VectorMetric::Cosine,
        vec![1.0, 0.0],
        2,
    );
    let mut query = JudgedQuery::new(
        QueryId::from("query"),
        DatasetId::from("dataset"),
        SearchInput::Vector(vec![1.0, 0.0]),
        2,
    );
    query.judgments.insert("a".into(), Judgment::human(3));
    query.judgments.insert("b".into(), Judgment::human(0));
    let mut draft = SearchLabDraft::new(SearchLabTemplate {
        name: "Costs".into(),
        resolved_dataset: ResolvedDataset::new(DatasetId::from("dataset"), 3)
            .with_corpus("embedding", CorpusEmbeddingRef::new(model, "corpus")),
        suite: EvaluationSuite::new(SuiteId::from("suite"), "Suite", vec![query]),
        baseline_config: config,
    })
    .unwrap();
    draft.add_candidate().unwrap();
    // The candidates run against the ANN index; runs must match their lane.
    draft.set_execution(1, ExecutionMode::Approximate).unwrap();
    draft.set_execution(2, ExecutionMode::Approximate).unwrap();
    draft.budgets = budgets;
    draft
}

struct Lane {
    hits: &'static [&'static str],
    nanos: u64,
    execution: ExecutionMode,
    usage: Vec<ExternalUsage>,
}

fn result(budgets: ExperimentBudgets, lanes: [Lane; 3]) -> ExperimentResult {
    let spec = draft(budgets).build_spec().unwrap();
    let query = spec.suite().queries[0].id.clone();
    let mut runs = BTreeMap::new();
    for (lane_id, lane) in ["baseline", "candidate-1", "candidate-2"]
        .into_iter()
        .zip(lanes)
    {
        let mut provenance =
            EngineProvenance::new("lance", "test", "native", "test", lane.execution);
        provenance.warm_state = WarmState::Cold;
        provenance.sample_count = Some(1);
        let run = SearchRun::new(
            RunId::from(format!("{lane_id}-run")),
            query.clone(),
            spec.lanes()[lane_id].configs()[&query].clone(),
            spec.resolved_dataset().clone(),
            RunProvenance::Engine(provenance),
            Some(LatencyMeasurement::measured(lane.nanos)),
            SearchOutcome::succeeded(
                lane.hits
                    .iter()
                    .map(|id| SearchHit::new((*id).into(), Some(0.5)))
                    .collect(),
            ),
            // Lanes that call a provider also record how the vector was made.
            if lane.usage.is_empty() {
                Vec::new()
            } else {
                vec![DiagnosticEvidence::verified(
                    RunId::from(format!("{lane_id}-run")),
                    CheckId::from(CHECK_QUERY_VECTOR_SOURCE),
                    EvidenceSource::Measured,
                    serde_json::json!({"input": "text_to_vector", "location": "remote"}),
                )]
            },
        )
        .unwrap()
        .with_external_usage(lane.usage)
        .unwrap();
        runs.insert(lane_id.to_owned(), BTreeMap::from([(query.clone(), run)]));
    }
    ExperimentResult::new(spec, runs).unwrap()
}

fn remote_call() -> Vec<ExternalUsage> {
    vec![ExternalUsage::calls("remote:embed-1", "embed-1", 1)]
}

fn lanes() -> [Lane; 3] {
    [
        Lane {
            hits: &["b", "a"],
            nanos: 2_000_000,
            execution: ExecutionMode::Exact,
            usage: Vec::new(),
        },
        Lane {
            hits: &["a", "b"],
            nanos: 9_000_000,
            execution: ExecutionMode::Approximate,
            usage: remote_call(),
        },
        Lane {
            hits: &["a", "b"],
            nanos: 3_000_000,
            execution: ExecutionMode::Approximate,
            usage: remote_call(),
        },
    ]
}

fn usd(per_call: f64) -> CostRates {
    CostRates {
        rates: vec![ProviderCostRate {
            provider: "remote:embed-1".into(),
            model: "embed-1".into(),
            currency: "USD".into(),
            per_call: Some(per_call),
            per_million_input_tokens: None,
        }],
    }
}

#[test]
fn external_cost_is_na_without_a_rate_and_priced_with_one() {
    let result = result(ExperimentBudgets::default(), lanes());
    let unpriced = lane_summary_rows(&result, &CostRates::default()).unwrap();
    let baseline = &unpriced[0];
    assert!(baseline.is_baseline);
    assert_eq!(baseline.external_cost.value, Some(0.0));
    assert_eq!(baseline.execution, LaneExecution::Exact);
    let candidate = &unpriced[1];
    assert_eq!(candidate.external_cost.status, MetricStatus::NotApplicable);
    assert!(
        candidate
            .external_cost
            .reason
            .as_deref()
            .unwrap()
            .contains("no cost rate")
    );
    assert_eq!(candidate.external_calls.value, Some(1.0));
    assert_eq!(candidate.execution, LaneExecution::Approximate);
    assert_eq!(
        aggregate_cost(&unpriced).0.status,
        MetricStatus::NotApplicable
    );

    let priced = lane_summary_rows(&result, &usd(0.02)).unwrap();
    assert_eq!(priced[1].external_cost.value, Some(0.02));
    assert_eq!(priced[1].cost_currency.as_deref(), Some("USD"));
    let (total, currency) = aggregate_cost(&priced);
    assert!((total.value.unwrap() - 0.04).abs() < 1e-12);
    assert_eq!(currency.as_deref(), Some("USD"));
}

#[test]
fn budgets_never_pass_when_their_metric_is_na() {
    let budgets = ExperimentBudgets {
        max_latency_p95_nanos: Some(5_000_000),
        max_external_cost: Some(1.0),
        cost_currency: Some("USD".into()),
        ..ExperimentBudgets::default()
    };
    let result = result(budgets, lanes());
    let rows = lane_summary_rows(&result, &CostRates::default()).unwrap();
    let candidate = &rows[1];
    let latency = candidate
        .budgets
        .iter()
        .find(|check| check.kind == BudgetKind::LatencyP95)
        .unwrap();
    assert_eq!(latency.status, BudgetStatus::Exceeded);
    let cost = candidate
        .budgets
        .iter()
        .find(|check| check.kind == BudgetKind::ExternalCost)
        .unwrap();
    assert_eq!(cost.status, BudgetStatus::NotApplicable);
    assert!(candidate.exceeds_budget());
    // Without rates the cost-aware checks are exactly the result's own.
    let own = result.budget_checks();
    for row in &rows {
        assert_eq!(row.budgets, own[&row.lane_id]);
    }
    let priced = lane_summary_rows(&result, &usd(0.5)).unwrap();
    let cost = priced[2]
        .budgets
        .iter()
        .find(|check| check.kind == BudgetKind::ExternalCost)
        .unwrap();
    assert_eq!(cost.status, BudgetStatus::Within);
}

#[test]
fn winner_is_best_quality_within_budget_and_promotes_against_the_baseline() {
    let budgets = ExperimentBudgets {
        max_latency_p95_nanos: Some(5_000_000),
        ..ExperimentBudgets::default()
    };
    let result = result(budgets, lanes());
    let rows = lane_summary_rows(&result, &CostRates::default()).unwrap();
    // candidate-1 ties candidate-2 on quality but exceeds the latency budget.
    assert_eq!(recommended_winner(&rows).unwrap().lane_id, "candidate-2");
    let at = chrono::DateTime::parse_from_rfc3339("2026-12-04T12:00:00Z")
        .unwrap()
        .with_timezone(&chrono::Utc);
    let spec = winner_spec(&result, "candidate-2", ExperimentId::from("exp-win"), at).unwrap();
    assert_eq!(
        spec.lanes().keys().map(String::as_str).collect::<Vec<_>>(),
        ["baseline", "candidate-2"]
    );
    assert_eq!(spec.budgets(), result.spec().budgets());
    assert_eq!(spec.id(), ExperimentId::from("exp-win"));
    assert!(spec.preset("Winner").is_ok());
    assert_eq!(
        winner_spec(&result, "missing", ExperimentId::from("x"), at),
        Err(LabValidation::UnknownLane)
    );
}

#[test]
fn tradeoff_points_use_recorded_measurements_only() {
    let result = result(ExperimentBudgets::default(), lanes());
    let (points, excluded) = tradeoff_points(std::slice::from_ref(&result));
    assert!(excluded.is_empty());
    assert_eq!(points.len(), 3);
    let fast = points
        .iter()
        .find(|point| point.label == "1 · candidate-2")
        .unwrap();
    assert_eq!(fast.latency_ms, 3.0);
    assert!(fast.quality > points[0].quality);
    assert!(tradeoff_points::<ExperimentResult>(&[]).0.is_empty());
}

#[test]
fn cost_rates_parse_and_replace_by_provider_and_model() {
    let mut rates = CostRates::default();
    let draft = CostRateDraft {
        provider: "remote:embed-1".into(),
        model: "embed-1".into(),
        currency: "USD".into(),
        per_call: "0.01".into(),
        per_million_tokens: String::new(),
    };
    upsert_rate(&mut rates, draft.parse().unwrap()).unwrap();
    upsert_rate(
        &mut rates,
        CostRateDraft {
            per_call: "0.02".into(),
            ..draft.clone()
        }
        .parse()
        .unwrap(),
    )
    .unwrap();
    assert_eq!(rates.rates.len(), 1);
    assert_eq!(rates.rates[0].per_call, Some(0.02));
    for bad in [
        CostRateDraft {
            per_call: "-1".into(),
            ..draft.clone()
        },
        CostRateDraft {
            per_call: String::new(),
            ..draft.clone()
        },
        CostRateDraft {
            currency: " ".into(),
            ..draft
        },
    ] {
        assert!(matches!(bad.parse(), Err(LabValidation::CostRate(_))));
    }
}

#[test]
fn query_vector_source_evidence_is_read_per_lane_and_query() {
    let result = result(ExperimentBudgets::default(), lanes());
    assert!(query_vector_source(&result, "baseline", "query").is_none());
    let evidence = query_vector_source(&result, "candidate-1", "query").unwrap();
    assert_eq!(evidence["location"], "remote");
    assert!(query_vector_source(&result, "candidate-1", "missing").is_none());
    assert!(query_vector_source(&result, "missing", "query").is_none());
}
