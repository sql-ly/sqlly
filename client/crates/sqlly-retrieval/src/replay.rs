use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::cost::CostRates;
use crate::error::{Result, RetrievalError};
use crate::evaluation::{
    EvaluationRun, EvaluationSuite, evaluate_suite_with_costs_validated, validate_run_map,
};
use crate::id::QueryId;
use crate::run::SearchRun;

pub const REPLAY_BUNDLE_SCHEMA_VERSION: u32 = 1;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReplayBundle {
    pub schema_version: u32,
    pub suite: EvaluationSuite,
    pub candidate_runs: BTreeMap<QueryId, SearchRun>,
    pub baseline_runs: BTreeMap<QueryId, SearchRun>,
    #[serde(default, skip_serializing_if = "CostRates::is_empty")]
    pub cost_rates: CostRates,
}

impl ReplayBundle {
    pub fn new(
        suite: EvaluationSuite,
        candidate_runs: BTreeMap<QueryId, SearchRun>,
        baseline_runs: BTreeMap<QueryId, SearchRun>,
    ) -> Result<Self> {
        let bundle = Self {
            schema_version: REPLAY_BUNDLE_SCHEMA_VERSION,
            suite,
            candidate_runs,
            baseline_runs,
            cost_rates: CostRates::default(),
        };
        bundle.validate()?;
        Ok(bundle)
    }

    pub fn with_cost_rates(mut self, cost_rates: CostRates) -> Result<Self> {
        cost_rates.validate()?;
        self.cost_rates = cost_rates;
        Ok(self)
    }

    pub fn validate(&self) -> Result<()> {
        if self.schema_version != REPLAY_BUNDLE_SCHEMA_VERSION {
            return Err(RetrievalError::UnsupportedSchema {
                kind: "replay bundle",
                expected: REPLAY_BUNDLE_SCHEMA_VERSION,
                actual: self.schema_version,
            });
        }
        self.suite.validate()?;
        validate_run_map(&self.suite, &self.candidate_runs)?;
        validate_run_map(&self.suite, &self.baseline_runs)?;
        self.cost_rates.validate()?;
        Ok(())
    }

    pub fn replay(&self) -> Result<EvaluationRun> {
        self.validate()?;
        evaluate_suite_with_costs_validated(
            &self.suite,
            &self.candidate_runs,
            &self.baseline_runs,
            &self.cost_rates,
        )
    }

    pub fn verify(&self, expected: &EvaluationRun) -> Result<bool> {
        expected.validate()?;
        let actual = self.replay()?;
        Ok(&actual == expected)
    }

    pub fn to_json_pretty(&self) -> Result<String> {
        self.validate()?;
        let mut json = serde_json::to_string_pretty(self)?;
        json.push('\n');
        Ok(json)
    }

    pub fn from_json(json: &str) -> Result<Self> {
        let bundle: Self = serde_json::from_str(json)?;
        bundle.validate()?;
        Ok(bundle)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cost::{EXTERNAL_CALL_COUNT, EXTERNAL_COST_TOTAL, ExternalUsage, ProviderCostRate};
    use crate::evaluation::{
        EvaluationSuite, JudgedQuery, Judgment, evaluate_suite, evaluate_suite_with_costs,
    };
    use crate::evidence::RunProvenance;
    use crate::id::{DatasetId, RecordId, RunId, SuiteId};
    use crate::lab::{BudgetStatus, ExperimentBudgets, check_budgets};
    use crate::model::{DatasetRef, DatasetSelector, ResolvedDataset, SearchInput, SearchIntent};
    use crate::run::{SearchHit, SearchOutcome};

    fn make_suite() -> EvaluationSuite {
        let queries = ["q-1", "q-2"]
            .into_iter()
            .map(|id| {
                let mut q = JudgedQuery::new(
                    QueryId::from(id),
                    DatasetId::from("ds"),
                    SearchInput::Text(format!("query {id}")),
                    2,
                );
                q.judgments
                    .insert(RecordId::from("doc-a"), Judgment::fixture_declared(1));
                q
            })
            .collect();
        EvaluationSuite::new(SuiteId::from("cost-suite"), "Cost replay suite", queries)
    }

    fn make_run(run_id: &str, query_id: &str, calls: u64, input_tokens: Option<u64>) -> SearchRun {
        let dataset = DatasetRef::new(
            DatasetId::from("ds"),
            "conn".into(),
            "tbl",
            DatasetSelector::Version(1),
        );
        SearchRun::new(
            RunId::from(run_id),
            QueryId::from(query_id),
            SearchIntent::full_text(dataset, format!("query {query_id}"), 2),
            ResolvedDataset::new(DatasetId::from("ds"), 1),
            RunProvenance::FixtureDeclared {
                fixture_id: "cost-fixture".into(),
            },
            None,
            SearchOutcome::succeeded(vec![SearchHit::unranked_score(RecordId::from("doc-a"))]),
            Vec::new(),
        )
        .unwrap()
        .with_external_usage(vec![ExternalUsage {
            input_tokens,
            ..ExternalUsage::calls("remote", "embed-1", calls)
        }])
        .unwrap()
    }

    fn sample_rates() -> CostRates {
        CostRates {
            rates: vec![ProviderCostRate {
                provider: "remote".into(),
                model: "embed-1".into(),
                currency: "USD".into(),
                per_call: Some(0.20),
                per_million_input_tokens: Some(10.0),
            }],
        }
    }

    fn sample_runs() -> (BTreeMap<QueryId, SearchRun>, BTreeMap<QueryId, SearchRun>) {
        let mut candidate = BTreeMap::new();
        candidate.insert(
            QueryId::from("q-1"),
            make_run("cand-1", "q-1", 2, Some(10_000)),
        );
        candidate.insert(
            QueryId::from("q-2"),
            make_run("cand-2", "q-2", 1, Some(5_000)),
        );

        let mut baseline = BTreeMap::new();
        baseline.insert(
            QueryId::from("q-1"),
            make_run("base-1", "q-1", 1, Some(5_000)),
        );
        baseline.insert(
            QueryId::from("q-2"),
            make_run("base-2", "q-2", 1, Some(5_000)),
        );
        (candidate, baseline)
    }

    #[test]
    fn replay_preserves_configured_cost_rates_and_budget_checks() {
        let suite = make_suite();
        let (candidate, baseline) = sample_runs();
        let rates = sample_rates();

        let expected = evaluate_suite_with_costs(&suite, &candidate, &baseline, &rates).unwrap();
        let bundle = ReplayBundle::new(suite.clone(), candidate.clone(), baseline.clone())
            .unwrap()
            .with_cost_rates(rates.clone())
            .unwrap();

        let replayed = bundle.replay().unwrap();
        assert_eq!(replayed, expected);
        assert!(bundle.verify(&expected).unwrap());

        // Candidate: 3 calls * 0.20 + 15_000 * 10.0 / 1_000_000 = 0.60 + 0.15 = 0.75 USD
        // Per query (2 queries): 0.375 USD
        let cand_total = replayed
            .aggregate
            .metrics
            .get(EXTERNAL_COST_TOTAL)
            .value
            .unwrap();
        assert!((cand_total - 0.75).abs() < 1e-12);
        assert_eq!(
            replayed.aggregate.metrics.get(EXTERNAL_CALL_COUNT).value,
            Some(3.0)
        );
        assert_eq!(
            replayed.aggregate.external_cost_currency.as_deref(),
            Some("USD")
        );

        // Baseline: 2 calls * 0.20 + 10_000 * 10.0 / 1_000_000 = 0.40 + 0.10 = 0.50 USD
        let base_agg = replayed.baseline_aggregate.as_ref().unwrap();
        let base_total = base_agg.metrics.get(EXTERNAL_COST_TOTAL).value.unwrap();
        assert!((base_total - 0.50).abs() < 1e-12);
        assert_eq!(base_agg.external_cost_currency.as_deref(), Some("USD"));

        // Distinct EvaluationRunId from unpriced run
        let unpriced = evaluate_suite(&suite, &candidate, &baseline).unwrap();
        assert_ne!(replayed.id, unpriced.id);

        // Round-trip through JSON (including CRLF line endings)
        let json = bundle.to_json_pretty().unwrap();
        assert!(json.contains("\"cost_rates\""));
        let restored = ReplayBundle::from_json(&json.replace("\n", "\r\n")).unwrap();
        assert_eq!(restored, bundle);
        assert!(restored.verify(&expected).unwrap());

        // Budget comparison on replayed evaluation
        let tight_budget = ExperimentBudgets {
            max_external_cost: Some(0.60),
            cost_currency: Some("USD".into()),
            ..ExperimentBudgets::default()
        };
        let tight_checks = check_budgets(&tight_budget, &restored.replay().unwrap());
        assert_eq!(tight_checks.len(), 1);
        assert_eq!(tight_checks[0].status, BudgetStatus::Exceeded);

        let generous_budget = ExperimentBudgets {
            max_external_cost: Some(1.00),
            cost_currency: Some("USD".into()),
            ..ExperimentBudgets::default()
        };
        let generous_checks = check_budgets(&generous_budget, &restored.replay().unwrap());
        assert_eq!(generous_checks.len(), 1);
        assert_eq!(generous_checks[0].status, BudgetStatus::Within);
    }

    #[test]
    fn legacy_bundle_without_cost_rates_deserializes_with_default_rates() {
        let suite = make_suite();
        let (candidate, baseline) = sample_runs();
        let bundle = ReplayBundle::new(suite, candidate, baseline).unwrap();

        let json = bundle.to_json_pretty().unwrap();
        assert!(
            !json.contains("\"cost_rates\""),
            "empty cost_rates should be omitted from serialized JSON"
        );

        let restored = ReplayBundle::from_json(&json).unwrap();
        assert!(restored.cost_rates.is_empty());
        let replayed = restored.replay().unwrap();
        assert!(
            replayed
                .aggregate
                .metrics
                .get(EXTERNAL_COST_TOTAL)
                .is_not_applicable()
        );
    }

    #[test]
    fn invalid_cost_rates_are_rejected_on_builder_validate_and_from_json() {
        let suite = make_suite();
        let (candidate, baseline) = sample_runs();
        let bundle = ReplayBundle::new(suite, candidate, baseline).unwrap();

        let negative = CostRates {
            rates: vec![ProviderCostRate {
                provider: "remote".into(),
                model: "embed-1".into(),
                currency: "USD".into(),
                per_call: Some(-0.01),
                per_million_input_tokens: None,
            }],
        };
        assert!(bundle.clone().with_cost_rates(negative.clone()).is_err());

        let mut mutated = bundle.clone();
        mutated.cost_rates = negative;
        assert!(mutated.validate().is_err());
        assert!(mutated.replay().is_err());

        // Inject invalid cost_rates into JSON and confirm from_json rejects it
        let valid_json = bundle
            .with_cost_rates(sample_rates())
            .unwrap()
            .to_json_pretty()
            .unwrap();
        let invalid_json = valid_json.replacen("0.2", "-0.2", 1);
        assert!(ReplayBundle::from_json(&invalid_json).is_err());
    }
}
