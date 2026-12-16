use std::fmt::Write as _;

use sqlly_retrieval::{
    AssertionStatus, EXTERNAL_CALL_COUNT, EXTERNAL_COST_TOTAL, EvaluationRun, ExecutionStatus,
    LATENCY_P50_NANOS, LATENCY_P95_NANOS, LatencyPercentile, RegressionAssertion,
};

use crate::report::text::xml_escape;

/// How many ranked improvements and regressions JUnit lists; JSON has all.
const MAX_JUNIT_DELTAS: usize = 10;

#[derive(Default)]
struct Counts {
    tests: usize,
    failures: usize,
    errors: usize,
    skipped: usize,
}

enum CaseOutcome<'a> {
    Passed,
    Failed(&'a str),
    Errored(&'a str),
    Skipped(&'a str),
}

pub fn evaluation_junit(evaluation: &EvaluationRun) -> String {
    let mut counts = Counts::default();
    let case_count = evaluation.per_query.len() + evaluation.assertions.len();
    let mut cases = String::with_capacity(case_count.saturating_mul(160));
    let suite = evaluation.suite_id.as_str();

    for query in evaluation.per_query.values() {
        let name = format!("query.{}", query.query_id);
        let outcome = match query.status {
            ExecutionStatus::Succeeded if query.coverage.unjudged_hit_count > 0 => {
                CaseOutcome::Skipped("judgment coverage is incomplete")
            }
            ExecutionStatus::Succeeded => CaseOutcome::Passed,
            ExecutionStatus::Failed | ExecutionStatus::Cancelled | ExecutionStatus::Partial => {
                CaseOutcome::Errored(
                    query
                        .failure
                        .as_ref()
                        .map(|failure| failure.message.as_str())
                        .unwrap_or("query execution did not complete"),
                )
            }
            ExecutionStatus::NotRun => CaseOutcome::Skipped("query was not run"),
        };
        write_case(&mut cases, &mut counts, suite, &name, outcome);
    }

    for (index, assertion) in evaluation.assertions.iter().enumerate() {
        let name = assertion_name(&assertion.assertion, index);
        let detail = assertion
            .detail
            .as_deref()
            .unwrap_or(match assertion.status {
                AssertionStatus::Passed => "assertion passed",
                AssertionStatus::Failed => "assertion failed",
                AssertionStatus::NotApplicable => "assertion is inconclusive",
            });
        let outcome = match assertion.status {
            AssertionStatus::Passed => CaseOutcome::Passed,
            AssertionStatus::Failed => CaseOutcome::Failed(detail),
            AssertionStatus::NotApplicable => CaseOutcome::Skipped(detail),
        };
        write_case(&mut cases, &mut counts, suite, &name, outcome);
    }

    let mut xml = String::with_capacity(cases.len() + 1024);
    xml.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    writeln!(
        xml,
        "<testsuite name=\"{}\" tests=\"{}\" failures=\"{}\" errors=\"{}\" skipped=\"{}\">",
        xml_escape(suite),
        counts.tests,
        counts.failures,
        counts.errors,
        counts.skipped
    )
    .expect("writing to a string cannot fail");
    write_properties(&mut xml, evaluation);
    xml.push_str(&cases);
    xml.push_str("</testsuite>\n");
    xml
}

/// Suite-level measurements as JUnit properties. An unavailable metric is
/// written as `N/A` with its reason, never as zero.
fn write_properties(xml: &mut String, evaluation: &EvaluationRun) {
    xml.push_str("  <properties>\n");
    for name in [
        LATENCY_P50_NANOS,
        LATENCY_P95_NANOS,
        EXTERNAL_COST_TOTAL,
        EXTERNAL_CALL_COUNT,
    ] {
        let metric = evaluation.aggregate.metrics.get(name);
        let value = match metric.value {
            Some(value) => value.to_string(),
            None => "N/A".to_string(),
        };
        writeln!(
            xml,
            "    <property name=\"sqlly.{}\" value=\"{}\"/>",
            xml_escape(name),
            xml_escape(&value)
        )
        .expect("writing to a string cannot fail");
        if let (None, Some(reason)) = (metric.value, metric.reason.as_deref()) {
            writeln!(
                xml,
                "    <property name=\"sqlly.{}.reason\" value=\"{}\"/>",
                xml_escape(name),
                xml_escape(reason)
            )
            .expect("writing to a string cannot fail");
        }
    }
    if let Some(currency) = &evaluation.aggregate.external_cost_currency {
        writeln!(
            xml,
            "    <property name=\"sqlly.external_cost_currency\" value=\"{}\"/>",
            xml_escape(currency)
        )
        .expect("writing to a string cannot fail");
    }
    write_delta_properties(xml, evaluation);
    xml.push_str("  </properties>\n");
}

/// The largest per-query improvements and regressions against the baseline,
/// as ranked properties (`sqlly.largest_regression.1` is the worst query).
/// Deltas are informational here; only configured assertions fail the suite.
fn write_delta_properties(xml: &mut String, evaluation: &EvaluationRun) {
    let Some(deltas) = &evaluation.query_deltas else {
        return;
    };
    writeln!(
        xml,
        "    <property name=\"sqlly.delta_ranking_metric\" value=\"{}\"/>",
        xml_escape(&deltas.ranking_metric)
    )
    .expect("writing to a string cannot fail");
    for (label, entries) in [
        ("largest_improvement", &deltas.largest_improvements),
        ("largest_regression", &deltas.largest_regressions),
    ] {
        for (rank, entry) in entries.iter().take(MAX_JUNIT_DELTAS).enumerate() {
            let incomplete = if entry.status == sqlly_retrieval::MetricStatus::Incomplete {
                " (incomplete judgments)"
            } else {
                ""
            };
            let value = if entry.delta.is_finite()
                && entry.baseline.is_finite()
                && entry.candidate.is_finite()
            {
                format!(
                    "{} {:+} (baseline {}, candidate {}){incomplete}",
                    entry.query_id, entry.delta, entry.baseline, entry.candidate
                )
            } else {
                format!(
                    "{} N/A (baseline N/A, candidate N/A){incomplete}",
                    entry.query_id
                )
            };
            writeln!(
                xml,
                "    <property name=\"sqlly.{label}.{}\" value=\"{}\"/>",
                rank + 1,
                xml_escape(&value)
            )
            .expect("writing to a string cannot fail");
        }
    }
    writeln!(
        xml,
        "    <property name=\"sqlly.delta_not_comparable_count\" value=\"{}\"/>",
        deltas.not_comparable.len()
    )
    .expect("writing to a string cannot fail");
}

fn write_case(
    xml: &mut String,
    counts: &mut Counts,
    suite: &str,
    name: &str,
    outcome: CaseOutcome<'_>,
) {
    counts.tests += 1;
    write!(
        xml,
        "  <testcase classname=\"{}\" name=\"{}\"",
        xml_escape(suite),
        xml_escape(name)
    )
    .expect("writing to a string cannot fail");
    match outcome {
        CaseOutcome::Passed => xml.push_str("/>\n"),
        CaseOutcome::Failed(message) => {
            counts.failures += 1;
            write_child(xml, "failure", message);
        }
        CaseOutcome::Errored(message) => {
            counts.errors += 1;
            write_child(xml, "error", message);
        }
        CaseOutcome::Skipped(message) => {
            counts.skipped += 1;
            write_child(xml, "skipped", message);
        }
    }
}

fn write_child(xml: &mut String, element: &str, message: &str) {
    let message = xml_escape(message);
    writeln!(
        xml,
        "><{element} message=\"{message}\">{message}</{element}></testcase>"
    )
    .expect("writing to a string cannot fail");
}

fn assertion_name(assertion: &RegressionAssertion, index: usize) -> String {
    let suffix = match assertion {
        RegressionAssertion::RequiredDocument { query_id, .. } => {
            format!("required_document.{query_id}")
        }
        RegressionAssertion::ForbiddenDocument { query_id, .. } => {
            format!("forbidden_document.{query_id}")
        }
        RegressionAssertion::MinimumQuality { metric, .. } => format!("minimum_quality.{metric}"),
        RegressionAssertion::MaximumRegression { metric, .. } => {
            format!("maximum_regression.{metric}")
        }
        RegressionAssertion::LatencyBudget { percentile, .. } => {
            let label = match percentile {
                LatencyPercentile::P50 => "p50",
                LatencyPercentile::P95 => "p95",
            };
            format!("latency_budget.{label}")
        }
        RegressionAssertion::NoErrors => "no_errors".to_string(),
    };
    format!("assertion.{index}.{suffix}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_retrieval::{
        AggregateEvaluation, AssertionResult, JudgmentCoverage, MetricSet, MetricValue,
        QueryEvaluation, RunFailure,
    };
    use std::collections::BTreeMap;

    fn query(id: &str, status: ExecutionStatus, unjudged: usize) -> QueryEvaluation {
        QueryEvaluation {
            query_id: id.into(),
            run_id: None,
            status,
            evaluation_k: 10,
            observed_hits: Vec::new(),
            metrics: MetricSet::default(),
            coverage: JudgmentCoverage {
                unjudged_hit_count: unjudged,
                ..JudgmentCoverage::default()
            },
            no_result: None,
            latency: None,
            failure: (status != ExecutionStatus::Succeeded)
                .then(|| RunFailure::new("engine <failure> & details")),
        }
    }

    fn assertion(status: AssertionStatus, detail: Option<&str>) -> AssertionResult {
        AssertionResult {
            assertion: RegressionAssertion::NoErrors,
            status,
            observed: MetricValue::available(0.0),
            detail: detail.map(str::to_string),
        }
    }

    fn evaluation() -> EvaluationRun {
        let per_query = BTreeMap::from([
            (
                "complete".into(),
                query("complete", ExecutionStatus::Succeeded, 0),
            ),
            (
                "incomplete".into(),
                query("incomplete", ExecutionStatus::Succeeded, 1),
            ),
            ("failed".into(), query("failed", ExecutionStatus::Failed, 0)),
            (
                "not-run".into(),
                query("not-run", ExecutionStatus::NotRun, 0),
            ),
        ]);
        EvaluationRun {
            schema_version: 1,
            id: "evaluation-1".into(),
            suite_id: "suite <&\"'".into(),
            candidate_run_ids: BTreeMap::new(),
            baseline_run_ids: BTreeMap::new(),
            per_query,
            aggregate: AggregateEvaluation::default(),
            baseline_aggregate: None,
            assertions: vec![
                assertion(AssertionStatus::Passed, None),
                assertion(AssertionStatus::Failed, Some("quality dropped \u{1}<bad>")),
                assertion(AssertionStatus::NotApplicable, Some("not judged")),
            ],
            query_deltas: None,
        }
    }

    #[test]
    fn junit_distinguishes_assertions_execution_and_inconclusive_cases() {
        let xml = evaluation_junit(&evaluation());
        assert!(xml.contains("tests=\"7\" failures=\"1\" errors=\"1\" skipped=\"3\""));
        assert!(xml.contains("<failure message=\"quality dropped &lt;bad&gt;\""));
        assert!(xml.contains("<error message=\"engine &lt;failure&gt; &amp; details\""));
        assert!(xml.contains("name=\"suite &lt;&amp;&quot;&apos;\""));
        assert!(!xml.contains('\u{1}'));
        assert!(!xml.contains(" time="));
        assert!(xml.ends_with("</testsuite>\n"));
    }

    #[test]
    fn junit_reports_measured_cost_and_na_metrics_as_properties() {
        let mut run = evaluation();
        assert!(
            evaluation_junit(&run)
                .contains("<property name=\"sqlly.external_cost_total\" value=\"N/A\"/>")
        );
        run.aggregate
            .metrics
            .insert(EXTERNAL_COST_TOTAL, MetricValue::available(0.75));
        run.aggregate.external_cost_currency = Some("USD".into());
        let xml = evaluation_junit(&run);
        assert!(xml.contains("<property name=\"sqlly.external_cost_total\" value=\"0.75\"/>"));
        assert!(xml.contains("<property name=\"sqlly.external_cost_currency\" value=\"USD\"/>"));
    }

    #[test]
    fn junit_lists_ranked_regressions_and_improvements_as_properties() {
        let mut run = evaluation();
        assert!(!evaluation_junit(&run).contains("largest_regression"));
        let entry = |id: &str, baseline: f64, candidate: f64| sqlly_retrieval::RankedQueryDelta {
            query_id: id.into(),
            metric: "ndcg_at_k".into(),
            candidate,
            baseline,
            delta: candidate - baseline,
            status: sqlly_retrieval::MetricStatus::Available,
        };
        run.query_deltas = Some(sqlly_retrieval::QueryDeltaReport {
            ranking_metric: "ndcg_at_k".into(),
            per_query: BTreeMap::new(),
            largest_improvements: vec![entry("up", 0.5, 1.0)],
            largest_regressions: vec![entry("worst", 1.0, 0.0), entry("bad", 1.0, 0.5)],
            unchanged: Vec::new(),
            not_comparable: BTreeMap::from([("nolabels".into(), "N/A".into())]),
        });
        let xml = evaluation_junit(&run);
        assert!(xml.contains(
            "<property name=\"sqlly.largest_regression.1\" value=\"worst -1 (baseline 1, candidate 0)\"/>"
        ));
        assert!(xml.contains(
            "<property name=\"sqlly.largest_regression.2\" value=\"bad -0.5 (baseline 1, candidate 0.5)\"/>"
        ));
        assert!(xml.contains(
            "<property name=\"sqlly.largest_improvement.1\" value=\"up +0.5 (baseline 0.5, candidate 1)\"/>"
        ));
        assert!(xml.contains("sqlly.delta_not_comparable_count\" value=\"1\""));
        // Deltas never become failing test cases on their own.
        assert!(xml.contains("failures=\"1\""));
    }

    #[test]
    fn junit_output_is_deterministic() {
        assert_eq!(
            evaluation_junit(&evaluation()),
            evaluation_junit(&evaluation())
        );
    }

    #[test]
    fn junit_formats_latency_percentile_snake_case_and_guards_non_finite_deltas() {
        let mut run = evaluation();
        run.assertions.push(AssertionResult {
            assertion: RegressionAssertion::LatencyBudget {
                percentile: LatencyPercentile::P95,
                maximum_nanos: 1_000_000.0,
            },
            status: AssertionStatus::Passed,
            observed: MetricValue::available(500_000.0),
            detail: None,
        });
        run.query_deltas = Some(sqlly_retrieval::QueryDeltaReport {
            ranking_metric: "ndcg_at_k".into(),
            per_query: BTreeMap::new(),
            largest_improvements: vec![sqlly_retrieval::RankedQueryDelta {
                query_id: "q_nan".into(),
                metric: "ndcg_at_k".into(),
                candidate: f64::NAN,
                baseline: 0.5,
                delta: f64::NAN,
                status: sqlly_retrieval::MetricStatus::Available,
            }],
            largest_regressions: Vec::new(),
            unchanged: Vec::new(),
            not_comparable: BTreeMap::new(),
        });
        let xml = evaluation_junit(&run);
        assert!(xml.contains("latency_budget.p95"));
        assert!(!xml.contains("latency_budget.P95"));
        assert!(xml.contains("q_nan N/A (baseline N/A, candidate N/A)"));
    }
}
