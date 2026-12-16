//! Lane trade-offs (WOW-02/03): measured latency, judged quality, measured
//! external cost priced with user-configured rates, budget checks, the
//! latency-vs-quality points of recorded runs, and the winner suggestion.
//! Unknown values stay N/A; a budget whose metric is N/A is never a pass.

use std::collections::BTreeMap;

use sqlly_retrieval::lab::{
    BudgetCheck, BudgetStatus, ExperimentLane, ExperimentResult, ExperimentSpec, check_budgets,
};
use sqlly_retrieval::{
    CostRates, EXTERNAL_CALL_COUNT, EXTERNAL_COST_TOTAL, ExecutionMode, ExperimentId,
    LATENCY_P50_NANOS, LATENCY_P95_NANOS, MetricStatus, MetricValue, NDCG_AT_K, ProviderCostRate,
    evaluate_suite_with_costs,
};

use super::search_lab_model::{LabValidation, run_execution};

/// The quality axis of the trade-off view.
pub const TRADEOFF_QUALITY_METRIC: &str = NDCG_AT_K;

/// A cost rate as typed. Empty prices mean "not priced this way".
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CostRateDraft {
    pub provider: String,
    pub model: String,
    pub currency: String,
    pub per_call: String,
    pub per_million_tokens: String,
}

impl CostRateDraft {
    pub fn parse(&self) -> Result<ProviderCostRate, LabValidation> {
        let price = |text: &str| -> Result<Option<f64>, LabValidation> {
            let text = text.trim();
            if text.is_empty() {
                return Ok(None);
            }
            text.parse::<f64>()
                .ok()
                .filter(|value| value.is_finite() && *value >= 0.0)
                .map(Some)
                .ok_or_else(|| {
                    LabValidation::CostRate(crate::localization::deferred(
                        "lance.search_lab.cost_rate_not_a_price",
                        &[("value", text)],
                    ))
                })
        };
        let rate = ProviderCostRate {
            provider: self.provider.trim().to_owned(),
            model: self.model.trim().to_owned(),
            currency: self.currency.trim().to_owned(),
            per_call: price(&self.per_call)?,
            per_million_input_tokens: price(&self.per_million_tokens)?,
        };
        rate.validate().map_err(|error| {
            LabValidation::CostRate(sqlly_core::DisplayMessage::raw(error.to_string()))
        })?;
        Ok(rate)
    }
}

/// Add or replace the rate for the same provider/model.
pub fn upsert_rate(rates: &mut CostRates, rate: ProviderCostRate) -> Result<(), LabValidation> {
    let mut next = rates.clone();
    next.rates
        .retain(|existing| existing.provider != rate.provider || existing.model != rate.model);
    next.rates.push(rate);
    next.validate().map_err(|error| {
        LabValidation::CostRate(sqlly_core::DisplayMessage::raw(error.to_string()))
    })?;
    *rates = next;
    Ok(())
}

/// Execution as observed across a lane's runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaneExecution {
    Exact,
    Approximate,
    Mixed,
    Unknown,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LaneSummaryRow {
    pub lane_id: String,
    pub is_baseline: bool,
    pub execution: LaneExecution,
    pub latency_p50_nanos: MetricValue<f64>,
    pub latency_p95_nanos: MetricValue<f64>,
    pub quality: MetricValue<f64>,
    pub external_calls: MetricValue<f64>,
    pub external_cost: MetricValue<f64>,
    pub cost_currency: Option<String>,
    pub budgets: Vec<BudgetCheck>,
}

impl LaneSummaryRow {
    pub fn exceeds_budget(&self) -> bool {
        self.budgets
            .iter()
            .any(|check| check.status == BudgetStatus::Exceeded)
    }
}

/// One row per lane, evaluated again with `rates` so measured external usage
/// is priced; budgets are checked against these cost-aware aggregates. With
/// no rates this matches [`ExperimentResult::budget_checks`].
pub fn lane_summary_rows(
    result: &ExperimentResult,
    rates: &CostRates,
) -> Result<Vec<LaneSummaryRow>, LabValidation> {
    let spec = result.spec();
    let empty = BTreeMap::new();
    let mut rows = Vec::new();
    for (lane_id, runs) in result.runs() {
        let evaluation = evaluate_suite_with_costs(spec.suite(), runs, &empty, rates)
            .map_err(|error| LabValidation::Spec(error.to_string()))?;
        let metrics = &evaluation.aggregate.metrics;
        let mut modes = runs.values().map(run_execution);
        let execution = match modes.next().flatten() {
            None => LaneExecution::Unknown,
            Some(first) => {
                if runs
                    .values()
                    .map(run_execution)
                    .all(|mode| mode == Some(first))
                {
                    match first {
                        ExecutionMode::Exact => LaneExecution::Exact,
                        ExecutionMode::Approximate => LaneExecution::Approximate,
                    }
                } else {
                    LaneExecution::Mixed
                }
            }
        };
        rows.push(LaneSummaryRow {
            lane_id: lane_id.clone(),
            is_baseline: lane_id == spec.baseline_lane_id(),
            execution,
            latency_p50_nanos: metrics.get(LATENCY_P50_NANOS),
            latency_p95_nanos: metrics.get(LATENCY_P95_NANOS),
            quality: metrics.get(TRADEOFF_QUALITY_METRIC),
            external_calls: metrics.get(EXTERNAL_CALL_COUNT),
            external_cost: metrics.get(EXTERNAL_COST_TOTAL),
            cost_currency: evaluation.aggregate.external_cost_currency.clone(),
            budgets: check_budgets(spec.budgets(), &evaluation),
        });
    }
    Ok(rows)
}

/// The experiment's total measured external cost: N/A unless every lane's
/// cost is known, and never summed across currencies.
pub fn aggregate_cost(rows: &[LaneSummaryRow]) -> (MetricValue<f64>, Option<String>) {
    let mut total = 0.0;
    let mut currency: Option<&str> = None;
    for row in rows {
        let Some(value) = row.external_cost.value else {
            let reason = row.external_cost.reason.clone().unwrap_or_else(|| {
                crate::localization::text("lance.search_lab.aggregate_cost_lane_na")
            });
            return (
                MetricValue::not_applicable(format!("{}: {reason}", row.lane_id)),
                None,
            );
        };
        match (currency, row.cost_currency.as_deref()) {
            (Some(existing), Some(next)) if existing != next => {
                return (
                    MetricValue::not_applicable(crate::localization::text(
                        "lance.search_lab.aggregate_cost_mixed_currencies",
                    )),
                    None,
                );
            }
            (None, Some(next)) => currency = Some(next),
            _ => {}
        }
        total += value;
    }
    (MetricValue::available(total), currency.map(str::to_owned))
}

/// Highest measured quality among lanes that exceed no budget; ties go to
/// the lower measured p50 latency, then to the lane ID. Lanes without a
/// quality value are never suggested.
pub fn recommended_winner(rows: &[LaneSummaryRow]) -> Option<&LaneSummaryRow> {
    rows.iter()
        .filter(|row| row.quality.value.is_some() && !row.exceeds_budget())
        .min_by(|a, b| {
            let quality = b
                .quality
                .value
                .unwrap()
                .total_cmp(&a.quality.value.unwrap());
            let latency = match (a.latency_p50_nanos.value, b.latency_p50_nanos.value) {
                (Some(a), Some(b)) => a.total_cmp(&b),
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (None, None) => std::cmp::Ordering::Equal,
            };
            quality
                .then(latency)
                .then_with(|| a.lane_id.cmp(&b.lane_id))
        })
}

/// A two-lane spec that freezes the winner against the original baseline,
/// so the promoted preset replays exactly that comparison. Promoting the
/// baseline itself keeps the original lanes.
pub fn winner_spec(
    result: &ExperimentResult,
    winner_lane_id: &str,
    id: ExperimentId,
    created_at: chrono::DateTime<chrono::Utc>,
) -> Result<ExperimentSpec, LabValidation> {
    let spec = result.spec();
    if !spec.lanes().contains_key(winner_lane_id) {
        return Err(LabValidation::UnknownLane);
    }
    let lanes: Vec<ExperimentLane> = if winner_lane_id == spec.baseline_lane_id() {
        spec.lanes().values().cloned().collect()
    } else {
        spec.lanes()
            .values()
            .filter(|lane| lane.id() == spec.baseline_lane_id() || lane.id() == winner_lane_id)
            .cloned()
            .collect()
    };
    ExperimentSpec::new(
        format!("{} · {winner_lane_id}", spec.name()),
        spec.resolved_dataset().clone(),
        spec.suite().clone(),
        lanes,
        spec.baseline_lane_id(),
    )
    .and_then(|winner| winner.with_budgets(spec.budgets().clone()))
    .and_then(|winner| winner.with_metadata(id, created_at))
    .map_err(|error| LabValidation::Spec(error.to_string()))
}

#[derive(Debug, Clone, PartialEq)]
pub struct TradeoffPoint {
    /// `run n · lane`, matching the frozen-result labels.
    pub label: String,
    pub latency_ms: f64,
    pub quality: f64,
    /// Quality includes unjudged hits (explicit judgments only).
    pub incomplete: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TradeoffExclusion {
    pub label: String,
    pub reason: sqlly_core::DisplayMessage,
}

/// Latency against quality for every lane of every recorded run. Only
/// measured latency and computed quality are plotted; anything else is listed
/// as excluded with the reason, never imputed.
pub fn tradeoff_points<R: std::borrow::Borrow<ExperimentResult>>(
    results: &[R],
) -> (Vec<TradeoffPoint>, Vec<TradeoffExclusion>) {
    let mut points = Vec::new();
    let mut excluded = Vec::new();
    for (index, result) in results.iter().enumerate() {
        for (lane_id, evaluation) in result.borrow().evaluations() {
            let label = format!("{} · {lane_id}", index + 1);
            let metrics = &evaluation.aggregate.metrics;
            let latency = metrics.get(LATENCY_P50_NANOS);
            let quality = metrics.get(TRADEOFF_QUALITY_METRIC);
            match (latency.value, quality.value) {
                (Some(nanos), Some(value))
                    if evaluation.aggregate.measured_latency_sample_count > 0 =>
                {
                    points.push(TradeoffPoint {
                        label,
                        latency_ms: nanos / 1_000_000.0,
                        quality: value,
                        incomplete: quality.status == MetricStatus::Incomplete,
                    });
                }
                (None, _) | (Some(_), Some(_)) => excluded.push(TradeoffExclusion {
                    label,
                    reason: latency
                        .reason
                        .map(sqlly_core::DisplayMessage::raw)
                        .unwrap_or_else(|| {
                            crate::localization::deferred_text(
                                "lance.search_lab.chart_excluded_latency_unmeasured",
                            )
                        }),
                }),
                (Some(_), None) => excluded.push(TradeoffExclusion {
                    label,
                    reason: quality
                        .reason
                        .map(sqlly_core::DisplayMessage::raw)
                        .unwrap_or_else(|| {
                            crate::localization::deferred_text(
                                "lance.search_lab.chart_excluded_quality_na",
                            )
                        }),
                }),
            }
        }
    }
    (points, excluded)
}

#[cfg(test)]
#[path = "lab_cost_model_tests.rs"]
mod tests;
