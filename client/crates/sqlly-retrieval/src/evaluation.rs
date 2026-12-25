use std::collections::{BTreeMap, HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::cost::{CostRates, EXTERNAL_CALL_COUNT, EXTERNAL_COST_TOTAL, measured_external_cost};
use crate::error::{Result, RetrievalError};
use crate::evaluation_delta::{QueryDeltaReport, query_deltas};
use crate::evidence::LatencyMeasurement;
use crate::fingerprint::sha256_json;
use crate::id::{DatasetId, EvaluationRunId, QueryId, RecordId, RunId, SuiteId};
use crate::latency::{LatencyPercentile, measured_latency_percentiles};
use crate::metric::{MetricStatus, MetricValue};
use crate::model::SearchInput;
use crate::run::{RunFailure, SearchHit, SearchOutcome, SearchRun, validate_hits};
#[path = "evaluation_assertions.rs"]
mod assertions;
use assertions::*;
#[path = "evaluation_metrics.rs"]
mod metrics;
pub use metrics::*;

pub const JUDGED_QUERY_SCHEMA_VERSION: u32 = 1;
pub const EVALUATION_SUITE_SCHEMA_VERSION: u32 = 1;
pub const EVALUATION_RUN_SCHEMA_VERSION: u32 = 1;

pub const HIT_AT_K: &str = "hit_at_k";
pub const PRECISION_AT_K: &str = "precision_at_k";
pub const RECALL_AT_K: &str = "recall_at_k";
pub const MRR_AT_K: &str = "mrr_at_k";
pub const NDCG_AT_K: &str = "ndcg_at_k";
pub const NO_RESULT_RATE: &str = "no_result_rate";
pub const JUDGMENT_COVERAGE: &str = "judgment_coverage";
pub const LATENCY_P50_NANOS: &str = "latency_p50_nanos";
pub const LATENCY_P95_NANOS: &str = "latency_p95_nanos";
pub const QUALITY_METRICS: [&str; 5] = [HIT_AT_K, PRECISION_AT_K, RECALL_AT_K, MRR_AT_K, NDCG_AT_K];

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MetricSet {
    pub values: BTreeMap<String, MetricValue<f64>>,
}

impl MetricSet {
    pub fn get(&self, name: &str) -> MetricValue<f64> {
        self.values
            .get(name)
            .cloned()
            .unwrap_or_else(|| MetricValue::not_applicable(format!("unknown metric `{name}`")))
    }

    pub fn get_ref(&self, name: &str) -> Option<&MetricValue<f64>> {
        self.values.get(name)
    }

    pub fn insert(&mut self, name: impl Into<String>, value: MetricValue<f64>) {
        self.values.insert(name.into(), value);
    }

    fn validate(&self, context: &str) -> Result<()> {
        for (name, metric) in &self.values {
            if let Some(value) = metric.value
                && !value.is_finite()
            {
                return Err(RetrievalError::InvalidDomain(format!(
                    "{context} metric `{name}` has a non-finite value"
                )));
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JudgmentSource {
    Human,
    Imported,
    Llm {
        provider: String,
        model_id: String,
        revision: String,
        reviewed: bool,
    },
    FixtureDeclared,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Judgment {
    pub grade: u32,
    pub source: JudgmentSource,
    pub explanation: Option<String>,
}

impl Judgment {
    pub fn human(grade: u32) -> Self {
        Self {
            grade,
            source: JudgmentSource::Human,
            explanation: None,
        }
    }

    pub fn fixture_declared(grade: u32) -> Self {
        Self {
            grade,
            source: JudgmentSource::FixtureDeclared,
            explanation: None,
        }
    }

    fn validate(&self) -> Result<()> {
        if let JudgmentSource::Llm {
            provider,
            model_id,
            revision,
            ..
        } = &self.source
        {
            for (field, value) in [
                ("LLM judgment provider", provider),
                ("LLM judgment model ID", model_id),
                ("LLM judgment revision", revision),
            ] {
                if value.trim().is_empty() {
                    return Err(RetrievalError::InvalidDomain(format!(
                        "{field} must not be empty"
                    )));
                }
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequiredDocument {
    pub record_id: RecordId,
    pub top_k: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForbiddenDocument {
    pub record_id: RecordId,
    pub top_k: usize,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JudgedQuery {
    pub schema_version: u32,
    pub id: QueryId,
    pub dataset: DatasetId,
    pub input: SearchInput,
    pub evaluation_k: usize,
    pub judgments: BTreeMap<RecordId, Judgment>,
    pub required: Vec<RequiredDocument>,
    pub forbidden: Vec<ForbiddenDocument>,
    pub labels: BTreeMap<String, String>,
}

impl JudgedQuery {
    pub fn new(id: QueryId, dataset: DatasetId, input: SearchInput, evaluation_k: usize) -> Self {
        Self {
            schema_version: JUDGED_QUERY_SCHEMA_VERSION,
            id,
            dataset,
            input,
            evaluation_k,
            judgments: BTreeMap::new(),
            required: Vec::new(),
            forbidden: Vec::new(),
            labels: BTreeMap::new(),
        }
    }

    pub fn validate(&self) -> Result<()> {
        if self.schema_version != JUDGED_QUERY_SCHEMA_VERSION {
            return Err(RetrievalError::UnsupportedSchema {
                kind: "judged query",
                expected: JUDGED_QUERY_SCHEMA_VERSION,
                actual: self.schema_version,
            });
        }
        self.id.validate("judged query ID")?;
        self.dataset.validate("judged query dataset ID")?;
        self.input.validate()?;
        if self.evaluation_k == 0 {
            return Err(RetrievalError::ZeroK);
        }
        for (record_id, judgment) in &self.judgments {
            record_id.validate("judgment record ID")?;
            judgment.validate()?;
        }
        let mut required = HashSet::with_capacity(self.required.len());
        for requirement in &self.required {
            requirement.record_id.validate("required record ID")?;
            if requirement.top_k == 0 {
                return Err(RetrievalError::ZeroK);
            }
            if !required.insert(&requirement.record_id) {
                return Err(RetrievalError::InvalidDomain(format!(
                    "duplicate required document `{}`",
                    requirement.record_id
                )));
            }
        }
        let mut forbidden = HashSet::with_capacity(self.forbidden.len());
        for exclusion in &self.forbidden {
            exclusion.record_id.validate("forbidden record ID")?;
            if exclusion.top_k == 0 {
                return Err(RetrievalError::ZeroK);
            }
            if !forbidden.insert(&exclusion.record_id) {
                return Err(RetrievalError::InvalidDomain(format!(
                    "duplicate forbidden document `{}`",
                    exclusion.record_id
                )));
            }
            if required.contains(&exclusion.record_id) {
                return Err(RetrievalError::InvalidDomain(format!(
                    "document `{}` is both required and forbidden",
                    exclusion.record_id
                )));
            }
        }
        Ok(())
    }

    fn positive_count(&self) -> usize {
        self.judgments
            .values()
            .filter(|judgment| judgment.grade > 0)
            .count()
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RegressionAssertion {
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
        minimum: f64,
    },
    MaximumRegression {
        metric: String,
        maximum_drop: f64,
    },
    LatencyBudget {
        percentile: LatencyPercentile,
        maximum_nanos: f64,
    },
    NoErrors,
}

impl RegressionAssertion {
    fn validate(&self, query_ids: &HashSet<&QueryId>) -> Result<()> {
        match self {
            Self::RequiredDocument {
                query_id,
                record_id,
                top_k,
            }
            | Self::ForbiddenDocument {
                query_id,
                record_id,
                top_k,
            } => {
                query_id.validate("assertion query ID")?;
                record_id.validate("assertion record ID")?;
                if *top_k == 0 {
                    return Err(RetrievalError::ZeroK);
                }
                if !query_ids.contains(query_id) {
                    return Err(RetrievalError::InvalidDomain(format!(
                        "assertion references unknown query `{query_id}`"
                    )));
                }
            }
            Self::MinimumQuality { metric, minimum } => {
                validate_metric_name(metric)?;
                validate_finite(*minimum, "minimum quality")?;
            }
            Self::MaximumRegression {
                metric,
                maximum_drop,
            } => {
                validate_metric_name(metric)?;
                validate_finite(*maximum_drop, "maximum regression")?;
                if *maximum_drop < 0.0 {
                    return Err(RetrievalError::InvalidDomain(
                        "maximum regression must not be negative".into(),
                    ));
                }
            }
            Self::LatencyBudget { maximum_nanos, .. } => {
                validate_finite(*maximum_nanos, "latency budget")?;
                if *maximum_nanos < 0.0 {
                    return Err(RetrievalError::InvalidDomain(
                        "latency budget must not be negative".into(),
                    ));
                }
            }
            Self::NoErrors => {}
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvaluationSuite {
    pub schema_version: u32,
    pub id: SuiteId,
    pub name: String,
    pub queries: Vec<JudgedQuery>,
    pub assertions: Vec<RegressionAssertion>,
}

impl EvaluationSuite {
    pub fn new(id: SuiteId, name: impl Into<String>, mut queries: Vec<JudgedQuery>) -> Self {
        queries.sort_by(|left, right| left.id.cmp(&right.id));
        Self {
            schema_version: EVALUATION_SUITE_SCHEMA_VERSION,
            id,
            name: name.into(),
            queries,
            assertions: Vec::new(),
        }
    }

    pub fn validate(&self) -> Result<()> {
        if self.schema_version != EVALUATION_SUITE_SCHEMA_VERSION {
            return Err(RetrievalError::UnsupportedSchema {
                kind: "evaluation suite",
                expected: EVALUATION_SUITE_SCHEMA_VERSION,
                actual: self.schema_version,
            });
        }
        self.id.validate("evaluation suite ID")?;
        if self.name.trim().is_empty() {
            return Err(RetrievalError::InvalidDomain(
                "evaluation suite name must not be empty".into(),
            ));
        }
        if self.queries.is_empty() {
            return Err(RetrievalError::InvalidDomain(
                "evaluation suite requires at least one query".into(),
            ));
        }
        let mut query_ids = HashSet::with_capacity(self.queries.len());
        for query in &self.queries {
            query.validate()?;
            if !query_ids.insert(&query.id) {
                return Err(RetrievalError::InvalidDomain(format!(
                    "duplicate judged query `{}`",
                    query.id
                )));
            }
        }
        for assertion in &self.assertions {
            assertion.validate(&query_ids)?;
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JudgmentCoverage {
    pub judged_hit_count: usize,
    pub unjudged_hit_count: usize,
    pub unjudged_hit_ids: Vec<RecordId>,
    pub positive_judgment_count: usize,
}

impl JudgmentCoverage {
    pub fn is_complete(&self) -> bool {
        self.unjudged_hit_count == 0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionStatus {
    Succeeded,
    Failed,
    Cancelled,
    Partial,
    NotRun,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueryEvaluation {
    pub query_id: QueryId,
    pub run_id: Option<RunId>,
    pub status: ExecutionStatus,
    pub evaluation_k: usize,
    pub observed_hits: Vec<SearchHit>,
    pub metrics: MetricSet,
    pub coverage: JudgmentCoverage,
    pub no_result: Option<bool>,
    pub latency: Option<LatencyMeasurement>,
    pub failure: Option<RunFailure>,
}

impl QueryEvaluation {
    fn not_run(query: &JudgedQuery) -> Self {
        Self {
            query_id: query.id.clone(),
            run_id: None,
            status: ExecutionStatus::NotRun,
            evaluation_k: query.evaluation_k,
            observed_hits: Vec::new(),
            metrics: unavailable_quality("query was not run"),
            coverage: JudgmentCoverage {
                positive_judgment_count: query.positive_count(),
                ..JudgmentCoverage::default()
            },
            no_result: None,
            latency: None,
            failure: None,
        }
    }
}

pub fn evaluate_judged_query(
    query: &JudgedQuery,
    run: Option<&SearchRun>,
) -> Result<QueryEvaluation> {
    query.validate()?;
    if let Some(run) = run {
        validate_run_query(query, run)?;
    }
    evaluate_judged_query_validated(query, run)
}

fn evaluate_judged_query_validated(
    query: &JudgedQuery,
    run: Option<&SearchRun>,
) -> Result<QueryEvaluation> {
    let Some(run) = run else {
        return Ok(QueryEvaluation::not_run(query));
    };
    let status = run.outcome().status();
    let failure = match run.outcome() {
        SearchOutcome::Failed { failure }
        | SearchOutcome::Cancelled { failure }
        | SearchOutcome::Partial { failure, .. } => Some(failure.clone()),
        SearchOutcome::Succeeded { .. } => None,
    };
    let observed_hits = run.outcome().observed_hits().to_vec();
    if status != ExecutionStatus::Succeeded {
        return Ok(QueryEvaluation {
            query_id: query.id.clone(),
            run_id: Some(run.run_id().clone()),
            status,
            evaluation_k: query.evaluation_k,
            observed_hits,
            metrics: unavailable_quality("query did not complete successfully"),
            coverage: coverage_for_unsuccessful(query, run.outcome().observed_hits()),
            no_result: None,
            latency: run.timing(),
            failure,
        });
    }
    let evaluation = evaluate_hits_validated(&query.judgments, &observed_hits, query.evaluation_k)?;
    Ok(QueryEvaluation {
        query_id: query.id.clone(),
        run_id: Some(run.run_id().clone()),
        status,
        evaluation_k: query.evaluation_k,
        no_result: Some(observed_hits.is_empty()),
        observed_hits,
        metrics: evaluation.metrics,
        coverage: evaluation.coverage,
        latency: run.timing(),
        failure: None,
    })
}

fn coverage_for_unsuccessful(query: &JudgedQuery, hits: &[SearchHit]) -> JudgmentCoverage {
    let hits = &hits[..hits.len().min(query.evaluation_k)];
    let unjudged: Vec<_> = hits
        .iter()
        .filter(|hit| !query.judgments.contains_key(&hit.record_id))
        .map(|hit| hit.record_id.clone())
        .collect();
    JudgmentCoverage {
        judged_hit_count: hits.len() - unjudged.len(),
        unjudged_hit_count: unjudged.len(),
        unjudged_hit_ids: unjudged,
        positive_judgment_count: query.positive_count(),
    }
}

fn unavailable_quality(reason: &str) -> MetricSet {
    let mut metrics = MetricSet::default();
    for name in QUALITY_METRICS {
        metrics.insert(name, MetricValue::not_applicable(reason));
    }
    metrics
}

fn validate_run_query(query: &JudgedQuery, run: &SearchRun) -> Result<()> {
    run.validate()?;
    if run.query_id() != &query.id {
        return Err(RetrievalError::InvalidDomain(format!(
            "run `{}` belongs to query `{}`, not `{}`",
            run.run_id(),
            run.query_id(),
            query.id
        )));
    }
    if run.config().dataset.id != query.dataset {
        return Err(RetrievalError::InvalidDomain(format!(
            "run `{}` targets a different dataset",
            run.run_id()
        )));
    }
    if run.config().input != query.input {
        return Err(RetrievalError::InvalidDomain(format!(
            "run `{}` input differs from the judged query",
            run.run_id()
        )));
    }
    if run.config().top_k < query.evaluation_k {
        return Err(RetrievalError::InvalidDomain(format!(
            "run `{}` top K {} is below evaluation K {}",
            run.run_id(),
            run.config().top_k,
            query.evaluation_k
        )));
    }
    Ok(())
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueryCounts {
    pub total: usize,
    pub succeeded: usize,
    pub failed: usize,
    pub cancelled: usize,
    pub partial: usize,
    pub not_run: usize,
    pub no_result: usize,
    pub quality_excluded: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AggregateEvaluation {
    pub metrics: MetricSet,
    pub counts: QueryCounts,
    pub judged_hit_count: usize,
    pub unjudged_hit_count: usize,
    pub measured_latency_sample_count: usize,
    /// Currency of `external_cost_total` when it is available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_cost_currency: Option<String>,
}

fn aggregate_evaluations(
    evaluations: &BTreeMap<QueryId, QueryEvaluation>,
) -> Result<AggregateEvaluation> {
    let mut aggregate = AggregateEvaluation::default();
    aggregate.counts.total = evaluations.len();
    let mut timings = Vec::new();
    for evaluation in evaluations.values() {
        match evaluation.status {
            ExecutionStatus::Succeeded => {
                aggregate.counts.succeeded += 1;
                if evaluation.no_result == Some(true) {
                    aggregate.counts.no_result += 1;
                }
                if let Some(timing) = evaluation.latency {
                    timings.push(timing);
                }
            }
            ExecutionStatus::Failed => aggregate.counts.failed += 1,
            ExecutionStatus::Cancelled => aggregate.counts.cancelled += 1,
            ExecutionStatus::Partial => aggregate.counts.partial += 1,
            ExecutionStatus::NotRun => aggregate.counts.not_run += 1,
        }
        aggregate.judged_hit_count += evaluation.coverage.judged_hit_count;
        aggregate.unjudged_hit_count += evaluation.coverage.unjudged_hit_count;
    }
    aggregate.counts.quality_excluded = aggregate.counts.total - aggregate.counts.succeeded;

    for name in QUALITY_METRICS {
        let mut sum = 0.0_f64;
        let mut count = 0_usize;
        let mut incomplete = false;
        for evaluation in evaluations.values() {
            if let Some(metric) = evaluation.metrics.get_ref(name)
                && let Some(value) = metric.value
            {
                sum += value;
                count += 1;
                incomplete |= metric.status == MetricStatus::Incomplete;
            }
        }
        let metric = if count == 0 {
            MetricValue::not_applicable(
                "no successful queries with positive judgments have this metric",
            )
        } else {
            let value = sum / count as f64;
            if !value.is_finite() {
                return Err(RetrievalError::InvalidDomain(format!(
                    "aggregate metric `{name}` is non-finite"
                )));
            }
            if incomplete {
                MetricValue::incomplete(
                    value,
                    "aggregate includes queries with unjudged hits; values use explicit judgments only",
                )
            } else {
                MetricValue::available(value)
            }
        };
        aggregate.metrics.insert(name, metric);
    }

    aggregate.metrics.insert(
        NO_RESULT_RATE,
        if aggregate.counts.succeeded == 0 {
            MetricValue::not_applicable("no queries completed successfully")
        } else {
            MetricValue::available(
                aggregate.counts.no_result as f64 / aggregate.counts.succeeded as f64,
            )
        },
    );
    let coverage_count = aggregate.judged_hit_count + aggregate.unjudged_hit_count;
    aggregate.metrics.insert(
        JUDGMENT_COVERAGE,
        if coverage_count == 0 {
            MetricValue::not_applicable("no returned hits require judgment coverage")
        } else if aggregate.unjudged_hit_count == 0 {
            MetricValue::available(aggregate.judged_hit_count as f64 / coverage_count as f64)
        } else {
            MetricValue::incomplete(
                aggregate.judged_hit_count as f64 / coverage_count as f64,
                "unjudged hits remain; absence of a judgment is not negative relevance",
            )
        },
    );

    let latency = measured_latency_percentiles(&timings)?;
    aggregate.measured_latency_sample_count = timings
        .iter()
        .filter(|timing| timing.source == crate::evidence::LatencySource::Measured)
        .count();
    match latency {
        MetricValue {
            status: MetricStatus::Available,
            value: Some(value),
            ..
        } => {
            aggregate
                .metrics
                .insert(LATENCY_P50_NANOS, MetricValue::available(value.p50_nanos));
            aggregate
                .metrics
                .insert(LATENCY_P95_NANOS, MetricValue::available(value.p95_nanos));
        }
        metric => {
            let reason = metric.reason.unwrap_or_else(|| "latency is N/A".into());
            aggregate.metrics.insert(
                LATENCY_P50_NANOS,
                MetricValue::not_applicable(reason.clone()),
            );
            aggregate
                .metrics
                .insert(LATENCY_P95_NANOS, MetricValue::not_applicable(reason));
        }
    }
    Ok(aggregate)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssertionStatus {
    Passed,
    Failed,
    NotApplicable,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssertionResult {
    pub assertion: RegressionAssertion,
    pub status: AssertionStatus,
    pub observed: MetricValue<f64>,
    pub detail: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvaluationRun {
    pub schema_version: u32,
    pub id: EvaluationRunId,
    pub suite_id: SuiteId,
    pub candidate_run_ids: BTreeMap<QueryId, RunId>,
    pub baseline_run_ids: BTreeMap<QueryId, RunId>,
    pub per_query: BTreeMap<QueryId, QueryEvaluation>,
    pub aggregate: AggregateEvaluation,
    pub baseline_aggregate: Option<AggregateEvaluation>,
    pub assertions: Vec<AssertionResult>,
    /// Per-query candidate-vs-baseline deltas; present only when a baseline
    /// was supplied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query_deltas: Option<QueryDeltaReport>,
}

impl EvaluationRun {
    pub fn validate(&self) -> Result<()> {
        if self.schema_version != EVALUATION_RUN_SCHEMA_VERSION {
            return Err(RetrievalError::UnsupportedSchema {
                kind: "evaluation run",
                expected: EVALUATION_RUN_SCHEMA_VERSION,
                actual: self.schema_version,
            });
        }
        self.id.validate("evaluation run ID")?;
        self.suite_id.validate("evaluation run suite ID")?;
        if self.per_query.is_empty() {
            return Err(RetrievalError::InvalidDomain(
                "evaluation run requires at least one query".into(),
            ));
        }
        for (query_id, evaluation) in &self.per_query {
            query_id.validate("evaluation query ID")?;
            if query_id != &evaluation.query_id {
                return Err(RetrievalError::InvalidDomain(
                    "evaluation query map key differs from its query evaluation".into(),
                ));
            }
            if evaluation.evaluation_k == 0 {
                return Err(RetrievalError::ZeroK);
            }
            validate_hits(&evaluation.observed_hits, evaluation.observed_hits.len())?;
            evaluation.metrics.validate("per-query")?;
        }
        self.aggregate.metrics.validate("aggregate")?;
        if let Some(baseline) = &self.baseline_aggregate {
            baseline.metrics.validate("baseline aggregate")?;
        }
        for assertion in &self.assertions {
            if let Some(value) = assertion.observed.value
                && !value.is_finite()
            {
                return Err(RetrievalError::InvalidDomain(
                    "assertion observed metric has a non-finite value".into(),
                ));
            }
        }
        Ok(())
    }

    pub fn gate_passed(&self) -> bool {
        self.per_query
            .values()
            .all(|query| query.status == ExecutionStatus::Succeeded)
            && self
                .assertions
                .iter()
                .all(|assertion| assertion.status == AssertionStatus::Passed)
    }
}

pub fn evaluate_suite(
    suite: &EvaluationSuite,
    candidate_runs: &BTreeMap<QueryId, SearchRun>,
    baseline_runs: &BTreeMap<QueryId, SearchRun>,
) -> Result<EvaluationRun> {
    evaluate_suite_with_costs(suite, candidate_runs, baseline_runs, &CostRates::default())
}

/// [`evaluate_suite`] plus measured external cost priced with `rates`. The
/// cost metrics are N/A whenever a run's usage or a needed rate is unknown.
pub fn evaluate_suite_with_costs(
    suite: &EvaluationSuite,
    candidate_runs: &BTreeMap<QueryId, SearchRun>,
    baseline_runs: &BTreeMap<QueryId, SearchRun>,
    rates: &CostRates,
) -> Result<EvaluationRun> {
    suite.validate()?;
    validate_run_map(suite, candidate_runs)?;
    validate_run_map(suite, baseline_runs)?;
    evaluate_suite_with_costs_validated(suite, candidate_runs, baseline_runs, rates)
}

pub(crate) fn evaluate_suite_with_costs_validated(
    suite: &EvaluationSuite,
    candidate_runs: &BTreeMap<QueryId, SearchRun>,
    baseline_runs: &BTreeMap<QueryId, SearchRun>,
    rates: &CostRates,
) -> Result<EvaluationRun> {
    let mut per_query = BTreeMap::new();
    for query in &suite.queries {
        let evaluation = evaluate_judged_query_validated(query, candidate_runs.get(&query.id))?;
        per_query.insert(query.id.clone(), evaluation);
    }
    let mut aggregate = aggregate_evaluations(&per_query)?;
    insert_cost_metrics(&mut aggregate, candidate_runs, rates)?;
    let (baseline_aggregate, query_deltas) = if baseline_runs.is_empty() {
        (None, None)
    } else {
        let mut baseline_queries = BTreeMap::new();
        for query in &suite.queries {
            let evaluation = evaluate_judged_query_validated(query, baseline_runs.get(&query.id))?;
            baseline_queries.insert(query.id.clone(), evaluation);
        }
        let mut baseline = aggregate_evaluations(&baseline_queries)?;
        insert_cost_metrics(&mut baseline, baseline_runs, rates)?;
        let deltas = query_deltas(&per_query, &baseline_queries);
        (Some(baseline), Some(deltas))
    };
    let assertions =
        evaluate_assertions(suite, &per_query, &aggregate, baseline_aggregate.as_ref())?;
    let id = evaluation_run_id(suite, candidate_runs, baseline_runs, rates)?;
    Ok(EvaluationRun {
        schema_version: EVALUATION_RUN_SCHEMA_VERSION,
        id,
        suite_id: suite.id.clone(),
        candidate_run_ids: run_ids(candidate_runs),
        baseline_run_ids: run_ids(baseline_runs),
        per_query,
        aggregate,
        baseline_aggregate,
        assertions,
        query_deltas,
    })
}

pub(crate) fn evaluate_suite_with_precomputed_baseline_validated(
    suite: &EvaluationSuite,
    candidate_runs: &BTreeMap<QueryId, SearchRun>,
    baseline_runs: &BTreeMap<QueryId, SearchRun>,
    baseline_per_query: &BTreeMap<QueryId, QueryEvaluation>,
    baseline_aggregate: &AggregateEvaluation,
    rates: &CostRates,
) -> Result<EvaluationRun> {
    let mut per_query = BTreeMap::new();
    for query in &suite.queries {
        let evaluation = evaluate_judged_query_validated(query, candidate_runs.get(&query.id))?;
        per_query.insert(query.id.clone(), evaluation);
    }
    let mut aggregate = aggregate_evaluations(&per_query)?;
    insert_cost_metrics(&mut aggregate, candidate_runs, rates)?;
    let (baseline_aggregate, query_deltas) = if baseline_runs.is_empty() {
        (None, None)
    } else {
        let deltas = query_deltas(&per_query, baseline_per_query);
        (Some(baseline_aggregate.clone()), Some(deltas))
    };
    let assertions =
        evaluate_assertions(suite, &per_query, &aggregate, baseline_aggregate.as_ref())?;
    let id = evaluation_run_id(suite, candidate_runs, baseline_runs, rates)?;
    Ok(EvaluationRun {
        schema_version: EVALUATION_RUN_SCHEMA_VERSION,
        id,
        suite_id: suite.id.clone(),
        candidate_run_ids: run_ids(candidate_runs),
        baseline_run_ids: run_ids(baseline_runs),
        per_query,
        aggregate,
        baseline_aggregate,
        assertions,
        query_deltas,
    })
}

fn evaluation_run_id(
    suite: &EvaluationSuite,
    candidate_runs: &BTreeMap<QueryId, SearchRun>,
    baseline_runs: &BTreeMap<QueryId, SearchRun>,
    rates: &CostRates,
) -> Result<EvaluationRunId> {
    let hash = if rates.is_empty() {
        sha256_json(&(suite, candidate_runs, baseline_runs))?
    } else {
        sha256_json(&(suite, candidate_runs, baseline_runs, rates))?
    };
    Ok(EvaluationRunId::new(hash))
}

fn insert_cost_metrics(
    aggregate: &mut AggregateEvaluation,
    runs: &BTreeMap<QueryId, SearchRun>,
    rates: &CostRates,
) -> Result<()> {
    let summary = measured_external_cost(runs.values().map(SearchRun::external_usage), rates)?;
    aggregate.metrics.insert(EXTERNAL_COST_TOTAL, summary.total);
    aggregate.metrics.insert(EXTERNAL_CALL_COUNT, summary.calls);
    aggregate.external_cost_currency = summary.currency;
    Ok(())
}

fn run_ids(runs: &BTreeMap<QueryId, SearchRun>) -> BTreeMap<QueryId, RunId> {
    runs.iter()
        .map(|(query_id, run)| (query_id.clone(), run.run_id().clone()))
        .collect()
}

pub(crate) fn validate_run_map(
    suite: &EvaluationSuite,
    runs: &BTreeMap<QueryId, SearchRun>,
) -> Result<()> {
    let queries: HashMap<_, _> = suite
        .queries
        .iter()
        .map(|query| (&query.id, query))
        .collect();
    let mut run_ids = HashSet::with_capacity(runs.len());
    for (query_id, run) in runs {
        let query = queries.get(query_id).ok_or_else(|| {
            RetrievalError::InvalidDomain(format!("run map contains unknown query `{query_id}`"))
        })?;
        validate_run_query(query, run)?;
        if !run_ids.insert(run.run_id()) {
            return Err(RetrievalError::InvalidDomain(format!(
                "run ID `{}` is reused for multiple queries",
                run.run_id()
            )));
        }
    }
    Ok(())
}
