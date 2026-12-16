//! Experiment budgets (spec 8.4 `Experiment.budgets`): limits a lane must stay
//! within, checked against measured aggregates. A budget whose metric is N/A
//! is reported as not applicable, never as passed.

use serde::{Deserialize, Serialize};

use crate::cost::EXTERNAL_COST_TOTAL;
use crate::error::{Result, RetrievalError};
use crate::evaluation::{EvaluationRun, LATENCY_P95_NANOS};
use crate::metric::MetricValue;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExperimentBudgets {
    /// Largest number of judged queries the experiment may run.
    pub max_queries: Option<usize>,
    pub max_latency_p95_nanos: Option<u64>,
    /// Maximum measured external cost per lane, in `cost_currency`.
    pub max_external_cost: Option<f64>,
    pub cost_currency: Option<String>,
}

impl ExperimentBudgets {
    pub fn is_empty(&self) -> bool {
        self == &Self::default()
    }

    pub fn validate(&self, query_count: usize) -> Result<()> {
        if let Some(max_queries) = self.max_queries {
            if max_queries == 0 {
                return Err(RetrievalError::InvalidDomain(
                    "query budget must be greater than zero".into(),
                ));
            }
            if query_count > max_queries {
                return Err(RetrievalError::InvalidDomain(format!(
                    "the suite has {query_count} queries but the experiment budget allows {max_queries}"
                )));
            }
        }
        if self.max_latency_p95_nanos == Some(0) {
            return Err(RetrievalError::InvalidDomain(
                "latency budget must be greater than zero".into(),
            ));
        }
        match (self.max_external_cost, self.cost_currency.as_deref()) {
            (Some(cost), Some(currency)) => {
                if !cost.is_finite() || cost < 0.0 || currency.trim().is_empty() {
                    return Err(RetrievalError::InvalidDomain(
                        "cost budget must be finite, non-negative, and name a currency".into(),
                    ));
                }
            }
            (None, None) => {}
            _ => {
                return Err(RetrievalError::InvalidDomain(
                    "a cost budget needs both an amount and a currency".into(),
                ));
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BudgetKind {
    LatencyP95,
    ExternalCost,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BudgetStatus {
    Within,
    Exceeded,
    NotApplicable,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BudgetCheck {
    pub kind: BudgetKind,
    pub limit: f64,
    pub observed: MetricValue<f64>,
    pub status: BudgetStatus,
    pub detail: Option<String>,
}

/// Check one lane's evaluation against the budgets.
pub fn check_budgets(budgets: &ExperimentBudgets, evaluation: &EvaluationRun) -> Vec<BudgetCheck> {
    let mut checks = Vec::new();
    if let Some(limit) = budgets.max_latency_p95_nanos {
        checks.push(check(
            BudgetKind::LatencyP95,
            limit as f64,
            evaluation.aggregate.metrics.get(LATENCY_P95_NANOS),
            None,
        ));
    }
    if let (Some(limit), Some(currency)) = (budgets.max_external_cost, &budgets.cost_currency) {
        let observed = evaluation.aggregate.metrics.get(EXTERNAL_COST_TOTAL);
        let mismatch = match &evaluation.aggregate.external_cost_currency {
            Some(observed_currency) if observed_currency != currency => Some(format!(
                "measured cost is in {observed_currency}, the budget is in {currency}; costs are not converted"
            )),
            _ => None,
        };
        checks.push(check(BudgetKind::ExternalCost, limit, observed, mismatch));
    }
    checks
}

fn check(
    kind: BudgetKind,
    limit: f64,
    observed: MetricValue<f64>,
    blocker: Option<String>,
) -> BudgetCheck {
    let (status, detail) = match (blocker, observed.value) {
        (Some(reason), _) => (BudgetStatus::NotApplicable, Some(reason)),
        (None, None) => (
            BudgetStatus::NotApplicable,
            Some(
                observed
                    .reason
                    .clone()
                    .unwrap_or_else(|| "the budgeted metric is N/A".into()),
            ),
        ),
        (None, Some(value)) if !value.is_finite() || !limit.is_finite() => (
            BudgetStatus::NotApplicable,
            Some("budget limit or observed metric is not finite".into()),
        ),
        (None, Some(value)) if value <= limit => (BudgetStatus::Within, None),
        (None, Some(value)) => (
            BudgetStatus::Exceeded,
            Some(format!("observed {value} exceeds the budget {limit}")),
        ),
    };
    BudgetCheck {
        kind,
        limit,
        observed,
        status,
        detail,
    }
}
