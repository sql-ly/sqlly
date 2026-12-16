//! Regression assertions over an evaluation run: metric thresholds, required
//! and forbidden documents, and their pass or fail evidence.

use super::*;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum AssertionKey {
    RequiredDocument {
        query_id: QueryId,
        record_id: RecordId,
        top_k: usize,
    },
    ForbiddenDocument {
        query_id: QueryId,
        record_id: RecordId,
        top_k: usize,
    },
    MinimumQuality {
        metric: String,
        minimum_bits: u64,
    },
    MaximumRegression {
        metric: String,
        maximum_drop_bits: u64,
    },
    LatencyBudget {
        percentile: u8,
        maximum_nanos_bits: u64,
    },
    NoErrors,
}

impl AssertionKey {
    fn from_assertion(assertion: &RegressionAssertion) -> Self {
        match assertion {
            RegressionAssertion::RequiredDocument {
                query_id,
                record_id,
                top_k,
            } => Self::RequiredDocument {
                query_id: query_id.clone(),
                record_id: record_id.clone(),
                top_k: *top_k,
            },
            RegressionAssertion::ForbiddenDocument {
                query_id,
                record_id,
                top_k,
            } => Self::ForbiddenDocument {
                query_id: query_id.clone(),
                record_id: record_id.clone(),
                top_k: *top_k,
            },
            RegressionAssertion::MinimumQuality { metric, minimum } => Self::MinimumQuality {
                metric: metric.clone(),
                minimum_bits: minimum.to_bits(),
            },
            RegressionAssertion::MaximumRegression {
                metric,
                maximum_drop,
            } => Self::MaximumRegression {
                metric: metric.clone(),
                maximum_drop_bits: maximum_drop.to_bits(),
            },
            RegressionAssertion::LatencyBudget {
                percentile,
                maximum_nanos,
            } => Self::LatencyBudget {
                percentile: match percentile {
                    LatencyPercentile::P50 => 0,
                    LatencyPercentile::P95 => 1,
                },
                maximum_nanos_bits: maximum_nanos.to_bits(),
            },
            RegressionAssertion::NoErrors => Self::NoErrors,
        }
    }
}

pub(super) fn evaluate_assertions(
    suite: &EvaluationSuite,
    queries: &BTreeMap<QueryId, QueryEvaluation>,
    aggregate: &AggregateEvaluation,
    baseline: Option<&AggregateEvaluation>,
) -> Result<Vec<AssertionResult>> {
    let mut assertions = BTreeMap::<AssertionKey, RegressionAssertion>::new();
    for query in &suite.queries {
        for required in &query.required {
            let assertion = RegressionAssertion::RequiredDocument {
                query_id: query.id.clone(),
                record_id: required.record_id.clone(),
                top_k: required.top_k,
            };
            assertions.insert(AssertionKey::from_assertion(&assertion), assertion);
        }
        for forbidden in &query.forbidden {
            let assertion = RegressionAssertion::ForbiddenDocument {
                query_id: query.id.clone(),
                record_id: forbidden.record_id.clone(),
                top_k: forbidden.top_k,
            };
            assertions.insert(AssertionKey::from_assertion(&assertion), assertion);
        }
    }
    for assertion in &suite.assertions {
        assertions.insert(AssertionKey::from_assertion(assertion), assertion.clone());
    }
    assertions
        .into_values()
        .map(|assertion| evaluate_assertion(assertion, queries, aggregate, baseline))
        .collect()
}

fn unavailable_result(assertion: RegressionAssertion, reason: String) -> AssertionResult {
    AssertionResult {
        assertion,
        status: AssertionStatus::NotApplicable,
        observed: MetricValue::not_applicable(reason.clone()),
        detail: Some(reason),
    }
}

pub(super) fn evaluate_assertion(
    assertion: RegressionAssertion,
    queries: &BTreeMap<QueryId, QueryEvaluation>,
    aggregate: &AggregateEvaluation,
    baseline: Option<&AggregateEvaluation>,
) -> Result<AssertionResult> {
    match &assertion {
        RegressionAssertion::RequiredDocument {
            query_id,
            record_id,
            top_k,
        } => {
            let top_k = *top_k;
            let Some(query) = queries.get(query_id) else {
                let reason = format!("unknown query `{query_id}`");
                return Ok(unavailable_result(assertion, reason));
            };
            if query.status != ExecutionStatus::Succeeded {
                return Ok(unavailable_result(
                    assertion,
                    "required-document query did not succeed".into(),
                ));
            }
            let present = query
                .observed_hits
                .iter()
                .take(top_k)
                .any(|hit| &hit.record_id == record_id);
            Ok(passed(
                assertion,
                present,
                if present { 1.0 } else { 0.0 },
                format!("required document presence in top {top_k}"),
            ))
        }
        RegressionAssertion::ForbiddenDocument {
            query_id,
            record_id,
            top_k,
        } => {
            let top_k = *top_k;
            let Some(query) = queries.get(query_id) else {
                let reason = format!("unknown query `{query_id}`");
                return Ok(unavailable_result(assertion, reason));
            };
            if query.status != ExecutionStatus::Succeeded {
                return Ok(unavailable_result(
                    assertion,
                    "forbidden-document query did not succeed".into(),
                ));
            }
            let present = query
                .observed_hits
                .iter()
                .take(top_k)
                .any(|hit| &hit.record_id == record_id);
            Ok(passed(
                assertion,
                !present,
                if present { 0.0 } else { 1.0 },
                format!("forbidden document absence in top {top_k}"),
            ))
        }
        RegressionAssertion::MinimumQuality { metric, minimum } => {
            let minimum = *minimum;
            let Some(observed) = aggregate.metrics.get_ref(metric) else {
                let reason = format!("unknown metric `{metric}`");
                return Ok(unavailable_result(assertion, reason));
            };
            let Some(value) = observed.value else {
                let reason = observed
                    .reason
                    .clone()
                    .unwrap_or_else(|| format!("metric `{metric}` is N/A"));
                return Ok(unavailable_result(assertion, reason));
            };
            let detail = format!("required {metric} >= {minimum}");
            let observed = observed.clone();
            Ok(AssertionResult {
                assertion,
                status: if value >= minimum {
                    AssertionStatus::Passed
                } else {
                    AssertionStatus::Failed
                },
                observed,
                detail: Some(detail),
            })
        }
        RegressionAssertion::MaximumRegression {
            metric,
            maximum_drop,
        } => {
            let maximum_drop = *maximum_drop;
            let Some(candidate) = aggregate.metrics.get_ref(metric) else {
                let reason = format!("unknown metric `{metric}`");
                return Ok(unavailable_result(assertion, reason));
            };
            let Some(candidate_value) = candidate.value else {
                let reason = candidate
                    .reason
                    .clone()
                    .unwrap_or_else(|| format!("candidate metric `{metric}` is N/A"));
                return Ok(unavailable_result(assertion, reason));
            };
            let Some(baseline) = baseline else {
                return Ok(unavailable_result(
                    assertion,
                    "no baseline evaluation was supplied".into(),
                ));
            };
            let Some(baseline) = baseline.metrics.get_ref(metric) else {
                let reason = format!("unknown metric `{metric}`");
                return Ok(unavailable_result(assertion, reason));
            };
            let Some(baseline_value) = baseline.value else {
                let reason = baseline
                    .reason
                    .clone()
                    .unwrap_or_else(|| format!("baseline metric `{metric}` is N/A"));
                return Ok(unavailable_result(assertion, reason));
            };
            let drop = baseline_value - candidate_value;
            if !drop.is_finite() {
                return Ok(unavailable_result(
                    assertion,
                    "metric regression delta is not finite".into(),
                ));
            }
            let observed = if candidate.status == MetricStatus::Incomplete
                || baseline.status == MetricStatus::Incomplete
            {
                MetricValue::incomplete(
                    drop,
                    "at least one side has unjudged hits; regression may change once they are judged",
                )
            } else {
                MetricValue::available(drop)
            };
            Ok(AssertionResult {
                assertion,
                status: if drop <= maximum_drop {
                    AssertionStatus::Passed
                } else {
                    AssertionStatus::Failed
                },
                observed,
                detail: Some(format!(
                    "baseline minus candidate must be <= {maximum_drop}"
                )),
            })
        }
        RegressionAssertion::LatencyBudget {
            percentile,
            maximum_nanos,
        } => {
            let maximum_nanos = *maximum_nanos;
            let name = match percentile {
                LatencyPercentile::P50 => LATENCY_P50_NANOS,
                LatencyPercentile::P95 => LATENCY_P95_NANOS,
            };
            let Some(observed) = aggregate.metrics.get_ref(name) else {
                let reason = format!("unknown metric `{name}`");
                return Ok(unavailable_result(assertion, reason));
            };
            let Some(value) = observed.value else {
                let reason = observed
                    .reason
                    .clone()
                    .unwrap_or_else(|| "latency is N/A".into());
                return Ok(unavailable_result(assertion, reason));
            };
            let observed = observed.clone();
            Ok(AssertionResult {
                assertion,
                status: if value <= maximum_nanos {
                    AssertionStatus::Passed
                } else {
                    AssertionStatus::Failed
                },
                observed,
                detail: Some(format!("{name} must be <= {maximum_nanos}")),
            })
        }
        RegressionAssertion::NoErrors => {
            let failures = aggregate.counts.failed
                + aggregate.counts.cancelled
                + aggregate.counts.partial
                + aggregate.counts.not_run;
            Ok(passed(
                assertion,
                failures == 0,
                failures as f64,
                "failed, cancelled, partial, and missing executions".into(),
            ))
        }
    }
}

pub(super) fn passed(
    assertion: RegressionAssertion,
    passed: bool,
    observed: f64,
    detail: String,
) -> AssertionResult {
    AssertionResult {
        assertion,
        status: if passed {
            AssertionStatus::Passed
        } else {
            AssertionStatus::Failed
        },
        observed: MetricValue::available(observed),
        detail: Some(detail),
    }
}

pub(super) fn validate_metric_name(metric: &str) -> Result<()> {
    if metric.trim().is_empty() {
        return Err(RetrievalError::InvalidDomain(
            "assertion metric name must not be empty".into(),
        ));
    }
    Ok(())
}

pub(super) fn validate_finite(value: f64, field: &'static str) -> Result<()> {
    if !value.is_finite() {
        return Err(RetrievalError::InvalidDomain(format!(
            "{field} must be finite"
        )));
    }
    Ok(())
}
