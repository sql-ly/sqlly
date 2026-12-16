//! Per-query candidate-vs-baseline deltas for a suite evaluation (WOW-03).
//!
//! Aggregates can hide a query that got much worse while others improved, so
//! every judged query gets its own delta per quality metric, and the queries
//! are ranked into "largest improvements" and "largest regressions". A delta
//! exists only when both sides measured the metric; otherwise it stays N/A
//! with the reason, and the query is listed as not comparable.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::evaluation::{ExecutionStatus, NDCG_AT_K, QUALITY_METRICS, QueryEvaluation};
use crate::id::QueryId;
use crate::metric::{MetricStatus, MetricValue};

/// The metric the improvement/regression ranking orders by. nDCG@K uses the
/// graded judgments and rank position, so it moves for any reordering of
/// relevant results.
pub const DELTA_RANKING_METRIC: &str = NDCG_AT_K;

/// Deltas smaller than this are floating-point noise, not a change.
const DELTA_EPSILON: f64 = 1e-12;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueryMetricDelta {
    pub candidate: MetricValue<f64>,
    pub baseline: MetricValue<f64>,
    /// `candidate - baseline`; N/A when either side is N/A, incomplete when
    /// either side was computed from incomplete judgments.
    pub delta: MetricValue<f64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueryDelta {
    pub query_id: QueryId,
    pub candidate_status: ExecutionStatus,
    pub baseline_status: ExecutionStatus,
    pub metrics: BTreeMap<String, QueryMetricDelta>,
}

/// One entry of an improvement or regression ranking.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RankedQueryDelta {
    pub query_id: QueryId,
    pub metric: String,
    pub candidate: f64,
    pub baseline: f64,
    pub delta: f64,
    /// `incomplete` when unjudged hits on either side may change the value.
    pub status: MetricStatus,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueryDeltaReport {
    pub ranking_metric: String,
    pub per_query: BTreeMap<QueryId, QueryDelta>,
    /// Positive deltas, largest first; ties by query ID.
    pub largest_improvements: Vec<RankedQueryDelta>,
    /// Negative deltas, most negative first; ties by query ID.
    pub largest_regressions: Vec<RankedQueryDelta>,
    /// Queries measured on both sides with no change in the ranking metric.
    pub unchanged: Vec<QueryId>,
    /// Queries whose ranking metric is N/A on either side, with the reason.
    pub not_comparable: BTreeMap<QueryId, String>,
}

impl QueryDeltaReport {
    pub fn regression_count(&self) -> usize {
        self.largest_regressions.len()
    }
}

/// Build per-query deltas from the candidate and baseline evaluations of the
/// same suite. Queries present on only one side compare against `not run`.
pub fn query_deltas(
    candidate: &BTreeMap<QueryId, QueryEvaluation>,
    baseline: &BTreeMap<QueryId, QueryEvaluation>,
) -> QueryDeltaReport {
    let mut per_query = BTreeMap::new();
    let mut improvements = Vec::new();
    let mut regressions = Vec::new();
    let mut unchanged = Vec::new();
    let mut not_comparable = BTreeMap::new();
    let ids: std::collections::BTreeSet<_> = candidate.keys().chain(baseline.keys()).collect();
    for query_id in ids {
        let candidate = candidate.get(query_id);
        let baseline = baseline.get(query_id);
        let metrics = QUALITY_METRICS
            .iter()
            .map(|name| {
                let candidate = side_metric(candidate, name, "candidate");
                let baseline = side_metric(baseline, name, "baseline");
                let delta = metric_delta(&candidate, &baseline);
                (
                    (*name).to_owned(),
                    QueryMetricDelta {
                        candidate,
                        baseline,
                        delta,
                    },
                )
            })
            .collect::<BTreeMap<_, _>>();
        let ranking = &metrics[DELTA_RANKING_METRIC];
        match (
            ranking.delta.value,
            ranking.candidate.value,
            ranking.baseline.value,
        ) {
            (Some(delta), Some(candidate_value), Some(baseline_value)) => {
                let entry = RankedQueryDelta {
                    query_id: query_id.clone(),
                    metric: DELTA_RANKING_METRIC.to_owned(),
                    candidate: candidate_value,
                    baseline: baseline_value,
                    delta,
                    status: ranking.delta.status,
                };
                if delta > DELTA_EPSILON {
                    improvements.push(entry);
                } else if delta < -DELTA_EPSILON {
                    regressions.push(entry);
                } else {
                    unchanged.push(query_id.clone());
                }
            }
            _ => {
                not_comparable.insert(
                    query_id.clone(),
                    ranking
                        .delta
                        .reason
                        .clone()
                        .unwrap_or_else(|| "metric is N/A".into()),
                );
            }
        }
        per_query.insert(
            query_id.clone(),
            QueryDelta {
                query_id: query_id.clone(),
                candidate_status: candidate.map_or(ExecutionStatus::NotRun, |q| q.status),
                baseline_status: baseline.map_or(ExecutionStatus::NotRun, |q| q.status),
                metrics,
            },
        );
    }
    improvements.sort_by(|left, right| {
        right
            .delta
            .total_cmp(&left.delta)
            .then_with(|| left.query_id.cmp(&right.query_id))
    });
    regressions.sort_by(|left, right| {
        left.delta
            .total_cmp(&right.delta)
            .then_with(|| left.query_id.cmp(&right.query_id))
    });
    QueryDeltaReport {
        ranking_metric: DELTA_RANKING_METRIC.to_owned(),
        per_query,
        largest_improvements: improvements,
        largest_regressions: regressions,
        unchanged,
        not_comparable,
    }
}

fn side_metric(evaluation: Option<&QueryEvaluation>, name: &str, side: &str) -> MetricValue<f64> {
    match evaluation {
        Some(evaluation) => evaluation.metrics.get(name),
        None => MetricValue::not_applicable(format!("{side} query was not run")),
    }
}

fn metric_delta(candidate: &MetricValue<f64>, baseline: &MetricValue<f64>) -> MetricValue<f64> {
    compute_metric_delta(
        candidate,
        baseline,
        None,
        "at least one side has unjudged hits; the delta may change once they are judged",
    )
}

pub(crate) fn compute_metric_delta(
    candidate: &MetricValue<f64>,
    baseline: &MetricValue<f64>,
    missing_reason: Option<&str>,
    incomplete_reason: &str,
) -> MetricValue<f64> {
    let (Some(candidate_value), Some(baseline_value)) = (candidate.value, baseline.value) else {
        if let Some(reason) = missing_reason {
            return MetricValue::not_applicable(reason);
        }
        let reason = match (&candidate.value, &baseline.value) {
            (None, _) => format!(
                "candidate is N/A: {}",
                candidate.reason.as_deref().unwrap_or("not measured")
            ),
            _ => format!(
                "baseline is N/A: {}",
                baseline.reason.as_deref().unwrap_or("not measured")
            ),
        };
        return MetricValue::not_applicable(reason);
    };
    let delta = candidate_value - baseline_value;
    if !candidate_value.is_finite() || !baseline_value.is_finite() || !delta.is_finite() {
        return MetricValue::not_applicable("metric delta is not finite");
    }
    if candidate.status == MetricStatus::Available && baseline.status == MetricStatus::Available {
        MetricValue::available(delta)
    } else {
        MetricValue::incomplete(delta, incomplete_reason)
    }
}
