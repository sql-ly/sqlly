use std::collections::{BTreeMap, BTreeSet, HashSet};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::compare::{RankChange, RankDiff, RankDiffReport, paired_rank_diff_validated};
use crate::cost::CostRates;
use crate::error::{Result, RetrievalError};
use crate::evaluation::{
    EvaluationRun, EvaluationSuite, ExecutionStatus, JudgedQuery,
    evaluate_suite_with_costs_validated, evaluate_suite_with_precomputed_baseline_validated,
    validate_run_map,
};
use crate::evaluation_delta::compute_metric_delta;
use crate::evidence::{ExecutionMode, LatencySource, RunProvenance, WarmState};
use crate::fingerprint::sha256_json;
use crate::id::{ExperimentId, QueryId, RecordId, RunId};
use crate::metric::MetricValue;
use crate::model::{
    DatasetSelector, HybridFusionStrategy, RerankerMetadata, ResolvedDataset, SearchConfig,
};
use crate::replay::ReplayBundle;
use crate::run::SearchRun;

#[path = "lab_budget.rs"]
mod budget;
#[path = "lab_qrels.rs"]
mod qrels;
pub use budget::*;
pub use qrels::*;

pub const EXPERIMENT_SPEC_SCHEMA_VERSION: u32 = 1;
pub const EXPERIMENT_PRESET_SCHEMA_VERSION: u32 = 1;
pub const EXPERIMENT_RESULT_SCHEMA_VERSION: u32 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecutionPolicy {
    pub warm_state: WarmState,
    pub sample_count: u32,
}

impl ExecutionPolicy {
    pub const fn new(warm_state: WarmState, sample_count: u32) -> Self {
        Self {
            warm_state,
            sample_count,
        }
    }

    pub const fn cold(sample_count: u32) -> Self {
        Self::new(WarmState::Cold, sample_count)
    }

    pub const fn warm(sample_count: u32) -> Self {
        Self::new(WarmState::Warm, sample_count)
    }

    pub const fn fixture() -> Self {
        Self::new(WarmState::Unknown, 1)
    }

    fn validate(self) -> Result<()> {
        if self.sample_count == 0 {
            return Err(RetrievalError::InvalidDomain(
                "experiment sample count must be greater than zero".into(),
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExperimentLane {
    id: String,
    configs: BTreeMap<QueryId, SearchConfig>,
    execution: ExecutionPolicy,
    /// The dataset version this lane searches when it is not the
    /// experiment's (comparing a good release with a bad one in one run).
    /// Same dataset ID; absent means the experiment's resolved dataset, so
    /// older specs and their fingerprints are unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    resolved_dataset: Option<ResolvedDataset>,
}

impl ExperimentLane {
    pub fn new(
        id: impl Into<String>,
        configs: BTreeMap<QueryId, SearchConfig>,
        execution: ExecutionPolicy,
    ) -> Self {
        Self {
            id: id.into(),
            configs,
            execution,
            resolved_dataset: None,
        }
    }

    /// Pin this lane to its own resolved dataset version (`None`: the
    /// experiment's).
    pub fn with_resolved_dataset(mut self, resolved_dataset: Option<ResolvedDataset>) -> Self {
        self.resolved_dataset = resolved_dataset;
        self
    }

    /// The lane's own resolved dataset, when it overrides the experiment's.
    pub fn resolved_dataset(&self) -> Option<&ResolvedDataset> {
        self.resolved_dataset.as_ref()
    }

    /// The same lane with new per-query configs and execution policy; its
    /// ID and dataset version are kept.
    pub fn with_configs(
        &self,
        configs: BTreeMap<QueryId, SearchConfig>,
        execution: ExecutionPolicy,
    ) -> Self {
        Self {
            id: self.id.clone(),
            configs,
            execution,
            resolved_dataset: self.resolved_dataset.clone(),
        }
    }

    pub fn for_suite(
        id: impl Into<String>,
        template: SearchConfig,
        suite: &EvaluationSuite,
        execution: ExecutionPolicy,
    ) -> Self {
        let configs = suite
            .queries
            .iter()
            .map(|query| {
                let mut config = template.clone();
                config.input = query.input.clone();
                (query.id.clone(), config)
            })
            .collect();
        Self::new(id, configs, execution)
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn configs(&self) -> &BTreeMap<QueryId, SearchConfig> {
        &self.configs
    }

    pub fn execution(&self) -> ExecutionPolicy {
        self.execution
    }

    /// Hybrid fusion strategy declared on this lane's first query config, if any.
    pub fn fusion_strategy(&self) -> Option<HybridFusionStrategy> {
        self.configs
            .values()
            .next()
            .and_then(|config| config.fusion_strategy)
    }

    /// Linear hybrid vector weight declared on this lane's first query config, if any.
    pub fn linear_weight(&self) -> Option<f32> {
        self.configs
            .values()
            .next()
            .and_then(|config| config.linear_weight)
    }

    /// Optional reranker metadata declared on this lane's first query config, if any.
    pub fn reranker_metadata(&self) -> Option<&RerankerMetadata> {
        self.configs
            .values()
            .next()
            .and_then(|config| config.reranker_metadata.as_ref())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExperimentSpec {
    schema_version: u32,
    name: String,
    resolved_dataset: ResolvedDataset,
    suite: EvaluationSuite,
    lanes: BTreeMap<String, ExperimentLane>,
    baseline_lane_id: String,
    fingerprint: String,
    /// Explicit experiment ID; older specs derive one from the fingerprint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    id: Option<ExperimentId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    created_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "ExperimentBudgets::is_empty")]
    budgets: ExperimentBudgets,
    #[serde(default, skip_serializing_if = "CostRates::is_empty")]
    cost_rates: CostRates,
}

impl ExperimentSpec {
    pub fn new(
        name: impl Into<String>,
        resolved_dataset: ResolvedDataset,
        suite: EvaluationSuite,
        lanes: Vec<ExperimentLane>,
        baseline_lane_id: impl Into<String>,
    ) -> Result<Self> {
        let baseline_lane_id = baseline_lane_id.into();
        let mut lane_map = BTreeMap::new();
        for mut lane in lanes {
            let version = lane
                .resolved_dataset
                .as_ref()
                .unwrap_or(&resolved_dataset)
                .version;
            for config in lane.configs.values_mut() {
                config.dataset.selector = DatasetSelector::Version(version);
            }
            if lane_map.insert(lane.id.clone(), lane).is_some() {
                return Err(RetrievalError::InvalidDomain(
                    "experiment lane IDs must be unique".into(),
                ));
            }
        }
        let mut spec = Self {
            schema_version: EXPERIMENT_SPEC_SCHEMA_VERSION,
            name: name.into(),
            resolved_dataset,
            suite,
            lanes: lane_map,
            baseline_lane_id,
            fingerprint: String::new(),
            id: None,
            created_at: None,
            budgets: ExperimentBudgets::default(),
            cost_rates: CostRates::default(),
        };
        spec.validate_contents()?;
        spec.fingerprint = experiment_fingerprint(
            &spec.resolved_dataset,
            &spec.suite,
            &spec.lanes,
            &spec.baseline_lane_id,
        )?;
        Ok(spec)
    }

    /// Attach the identity metadata (spec 8.4). Neither field changes the
    /// frozen-scope fingerprint.
    pub fn with_metadata(mut self, id: ExperimentId, created_at: DateTime<Utc>) -> Result<Self> {
        self.id = Some(id);
        self.created_at = Some(created_at);
        self.validate()?;
        Ok(self)
    }

    pub fn with_budgets(mut self, budgets: ExperimentBudgets) -> Result<Self> {
        self.budgets = budgets;
        self.validate()?;
        Ok(self)
    }

    pub fn with_cost_rates(mut self, cost_rates: CostRates) -> Result<Self> {
        self.cost_rates = cost_rates;
        self.validate()?;
        Ok(self)
    }

    /// The explicit ID, or `exp-` plus the first 16 fingerprint hash
    /// characters for specs saved before IDs existed.
    pub fn id(&self) -> ExperimentId {
        self.id.clone().unwrap_or_else(|| {
            let hash = self
                .fingerprint
                .strip_prefix("sha256:")
                .unwrap_or(&self.fingerprint);
            let prefix: String = hash.chars().take(16).collect();
            ExperimentId::from(format!("exp-{prefix}"))
        })
    }

    pub fn created_at(&self) -> Option<DateTime<Utc>> {
        self.created_at
    }

    pub fn budgets(&self) -> &ExperimentBudgets {
        &self.budgets
    }

    pub fn cost_rates(&self) -> &CostRates {
        &self.cost_rates
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn resolved_dataset(&self) -> &ResolvedDataset {
        &self.resolved_dataset
    }

    /// The resolved dataset `lane_id` searches: its own version when it has
    /// one, else the experiment's. Unknown lanes get the experiment's.
    pub fn lane_resolved_dataset(&self, lane_id: &str) -> &ResolvedDataset {
        self.lanes
            .get(lane_id)
            .and_then(ExperimentLane::resolved_dataset)
            .unwrap_or(&self.resolved_dataset)
    }

    pub fn suite(&self) -> &EvaluationSuite {
        &self.suite
    }

    pub fn lanes(&self) -> &BTreeMap<String, ExperimentLane> {
        &self.lanes
    }

    pub fn baseline_lane_id(&self) -> &str {
        &self.baseline_lane_id
    }

    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }

    pub fn validate(&self) -> Result<()> {
        self.validate_contents()?;
        let expected = experiment_fingerprint(
            &self.resolved_dataset,
            &self.suite,
            &self.lanes,
            &self.baseline_lane_id,
        )?;
        if self.fingerprint != expected {
            return Err(RetrievalError::InvalidDomain(
                "experiment fingerprint does not match its frozen scope".into(),
            ));
        }
        Ok(())
    }

    fn validate_contents(&self) -> Result<()> {
        if self.schema_version != EXPERIMENT_SPEC_SCHEMA_VERSION {
            return Err(RetrievalError::UnsupportedSchema {
                kind: "experiment spec",
                expected: EXPERIMENT_SPEC_SCHEMA_VERSION,
                actual: self.schema_version,
            });
        }
        if self.name.trim().is_empty() {
            return Err(RetrievalError::InvalidDomain(
                "experiment name must not be empty".into(),
            ));
        }
        if let Some(id) = &self.id {
            id.validate("experiment ID")?;
        }
        self.budgets.validate(self.suite.queries.len())?;
        self.cost_rates.validate()?;
        self.resolved_dataset.validate()?;
        self.suite.validate()?;
        self.execution_scope()?;
        Ok(())
    }

    fn execution_scope(&self) -> Result<()> {
        if self.lanes.len() < 2 {
            return Err(RetrievalError::InvalidDomain(
                "an experiment requires one baseline and at least one candidate lane".into(),
            ));
        }
        let baseline = self.lanes.get(&self.baseline_lane_id).ok_or_else(|| {
            RetrievalError::InvalidDomain(format!(
                "baseline lane `{}` is not present",
                self.baseline_lane_id
            ))
        })?;
        for (key, lane) in &self.lanes {
            validate_lane_id(key)?;
            if key != &lane.id {
                return Err(RetrievalError::InvalidDomain(
                    "experiment lane map key differs from its lane ID".into(),
                ));
            }
            lane.execution.validate()?;
            let lane_dataset = lane
                .resolved_dataset
                .as_ref()
                .unwrap_or(&self.resolved_dataset);
            if let Some(own) = &lane.resolved_dataset {
                own.validate()?;
                if own.id != self.resolved_dataset.id {
                    return Err(RetrievalError::InvalidDomain(format!(
                        "lane `{key}` pins a version of a different dataset"
                    )));
                }
            }
            if lane.configs.len() != self.suite.queries.len() {
                return Err(RetrievalError::InvalidDomain(format!(
                    "lane `{key}` does not contain exactly the experiment query set"
                )));
            }
            for query in &self.suite.queries {
                if query.dataset != self.resolved_dataset.id {
                    return Err(RetrievalError::InvalidDomain(format!(
                        "query `{}` targets a different dataset",
                        query.id
                    )));
                }
                let config = lane.configs.get(&query.id).ok_or_else(|| {
                    RetrievalError::InvalidDomain(format!(
                        "lane `{key}` is missing query `{}`",
                        query.id
                    ))
                })?;
                config.validate_resolved(lane_dataset)?;
                if config.dataset.selector != DatasetSelector::Version(lane_dataset.version) {
                    return Err(RetrievalError::InvalidDomain(format!(
                        "lane `{key}` does not search its resolved version for query `{}`",
                        query.id
                    )));
                }
                if config.input != query.input {
                    return Err(RetrievalError::InvalidDomain(format!(
                        "lane `{key}` input differs for query `{}`",
                        query.id
                    )));
                }
                if config.top_k < query.evaluation_k {
                    return Err(RetrievalError::InvalidDomain(format!(
                        "lane `{key}` top K is below evaluation K for query `{}`",
                        query.id
                    )));
                }
                let baseline_config = baseline.configs.get(&query.id).ok_or_else(|| {
                    RetrievalError::InvalidDomain(format!(
                        "baseline lane is missing query `{}`",
                        query.id
                    ))
                })?;
                // Lanes may search different versions of the same dataset;
                // anything else about the dataset is fixed.
                if !config
                    .dataset
                    .same_scope_ignoring_selector(&baseline_config.dataset)
                {
                    return Err(RetrievalError::InvalidDomain(format!(
                        "lane `{key}` changes dataset scope for query `{}`",
                        query.id
                    )));
                }
                if config.filters != baseline_config.filters {
                    return Err(RetrievalError::InvalidDomain(format!(
                        "lane `{key}` changes filter scope for query `{}`",
                        query.id
                    )));
                }
            }
        }
        Ok(())
    }

    pub fn preset(&self, name: impl Into<String>) -> Result<ExperimentPreset> {
        ExperimentPreset::new(name, self.clone())
    }
}

fn experiment_fingerprint(
    resolved_dataset: &ResolvedDataset,
    suite: &EvaluationSuite,
    lanes: &BTreeMap<String, ExperimentLane>,
    baseline_lane_id: &str,
) -> Result<String> {
    sha256_json(&(resolved_dataset, suite, lanes, baseline_lane_id))
}

fn validate_lane_id(id: &str) -> Result<()> {
    if id.trim().is_empty() || id.trim() != id || id.chars().any(char::is_control) {
        return Err(RetrievalError::InvalidDomain(
            "experiment lane IDs must be nonempty, trimmed, and free of control characters".into(),
        ));
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExperimentPreset {
    schema_version: u32,
    name: String,
    spec: ExperimentSpec,
    fingerprint: String,
}

impl ExperimentPreset {
    pub fn new(name: impl Into<String>, spec: ExperimentSpec) -> Result<Self> {
        spec.validate()?;
        let name = name.into();
        if name.trim().is_empty() {
            return Err(RetrievalError::InvalidDomain(
                "experiment preset name must not be empty".into(),
            ));
        }
        let fingerprint = sha256_json(&(&name, &spec))?;
        Ok(Self {
            schema_version: EXPERIMENT_PRESET_SCHEMA_VERSION,
            name,
            spec,
            fingerprint,
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn spec(&self) -> &ExperimentSpec {
        &self.spec
    }

    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }

    pub fn validate(&self) -> Result<()> {
        if self.schema_version != EXPERIMENT_PRESET_SCHEMA_VERSION {
            return Err(RetrievalError::UnsupportedSchema {
                kind: "experiment preset",
                expected: EXPERIMENT_PRESET_SCHEMA_VERSION,
                actual: self.schema_version,
            });
        }
        if self.name.trim().is_empty() {
            return Err(RetrievalError::InvalidDomain(
                "experiment preset name must not be empty".into(),
            ));
        }
        self.spec.validate()?;
        if self.fingerprint != sha256_json(&(&self.name, &self.spec))? {
            return Err(RetrievalError::InvalidDomain(
                "experiment preset fingerprint does not match its contents".into(),
            ));
        }
        Ok(())
    }

    pub fn to_json_pretty(&self) -> Result<String> {
        self.validate()?;
        let mut json = serde_json::to_string_pretty(self)?;
        json.push('\n');
        Ok(json)
    }

    pub fn from_json(json: &str) -> Result<Self> {
        let preset: Self = serde_json::from_str(json)?;
        preset.validate()?;
        Ok(preset)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct LabRunRequest<'a> {
    pub lane_id: &'a str,
    pub query: &'a JudgedQuery,
    pub config: &'a SearchConfig,
    pub resolved_dataset: &'a ResolvedDataset,
    pub execution: ExecutionPolicy,
}

pub trait LabRunner {
    fn run(&mut self, request: LabRunRequest<'_>) -> Result<SearchRun>;
}

pub fn execute_experiment(
    spec: &ExperimentSpec,
    runner: &mut dyn LabRunner,
) -> Result<ExperimentResult> {
    spec.validate()?;
    let mut runs = BTreeMap::new();
    for (lane_id, lane) in &spec.lanes {
        let mut lane_runs = BTreeMap::new();
        for query in &spec.suite.queries {
            let config = lane.configs.get(&query.id).ok_or_else(|| {
                RetrievalError::InvalidDomain(format!(
                    "lane `{lane_id}` is missing query `{}`",
                    query.id
                ))
            })?;
            let run = runner.run(LabRunRequest {
                lane_id,
                query,
                config,
                resolved_dataset: spec.lane_resolved_dataset(lane_id),
                execution: lane.execution,
            })?;
            lane_runs.insert(query.id.clone(), run);
        }
        runs.insert(lane_id.clone(), lane_runs);
    }
    ExperimentResult::from_validated_spec(spec.clone(), runs)
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GroupedRankDiff {
    pub added: Vec<RankDiff>,
    pub removed: Vec<RankDiff>,
    pub moved: Vec<RankDiff>,
    pub unchanged: Vec<RankDiff>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct QueryRankComparison {
    pub overlap_ids: Vec<RecordId>,
    pub baseline_exclusive_ids: Vec<RecordId>,
    pub candidate_exclusive_ids: Vec<RecordId>,
    pub rank_diff: RankDiffReport,
    pub grouped: GroupedRankDiff,
}

impl QueryRankComparison {
    fn new(baseline: &[crate::SearchHit], candidate: &[crate::SearchHit]) -> Result<Self> {
        let rank_diff = paired_rank_diff_validated(baseline, candidate)?;
        let mut overlap_ids = Vec::new();
        let mut baseline_exclusive_ids = Vec::new();
        let mut candidate_exclusive_ids = Vec::new();
        let mut grouped = GroupedRankDiff::default();
        for row in &rank_diff.rows {
            match row.change {
                RankChange::Added => {
                    candidate_exclusive_ids.push(row.record_id.clone());
                    grouped.added.push(row.clone());
                }
                RankChange::Removed => {
                    baseline_exclusive_ids.push(row.record_id.clone());
                    grouped.removed.push(row.clone());
                }
                RankChange::Moved => {
                    overlap_ids.push(row.record_id.clone());
                    grouped.moved.push(row.clone());
                }
                RankChange::Unchanged => {
                    overlap_ids.push(row.record_id.clone());
                    grouped.unchanged.push(row.clone());
                }
            }
        }
        Ok(Self {
            overlap_ids,
            baseline_exclusive_ids,
            candidate_exclusive_ids,
            rank_diff,
            grouped,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct QueryPairComparison {
    pub query_id: QueryId,
    pub baseline_run_id: RunId,
    pub candidate_run_id: RunId,
    pub baseline_status: ExecutionStatus,
    pub candidate_status: ExecutionStatus,
    pub ranking: Option<QueryRankComparison>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MetricDelta {
    pub baseline: MetricValue<f64>,
    pub candidate: MetricValue<f64>,
    pub candidate_minus_baseline: MetricValue<f64>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LaneComparison {
    pub baseline_lane_id: String,
    pub candidate_lane_id: String,
    pub per_query: BTreeMap<QueryId, QueryPairComparison>,
    pub metric_deltas: BTreeMap<String, MetricDelta>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ExperimentResult {
    schema_version: u32,
    spec: ExperimentSpec,
    runs: BTreeMap<String, BTreeMap<QueryId, SearchRun>>,
    evaluations: BTreeMap<String, EvaluationRun>,
    comparisons: BTreeMap<String, LaneComparison>,
    fingerprint: String,
}

impl ExperimentResult {
    pub fn new(
        spec: ExperimentSpec,
        runs: BTreeMap<String, BTreeMap<QueryId, SearchRun>>,
    ) -> Result<Self> {
        spec.validate()?;
        Self::from_validated_spec(spec, runs)
    }

    fn from_validated_spec(
        spec: ExperimentSpec,
        runs: BTreeMap<String, BTreeMap<QueryId, SearchRun>>,
    ) -> Result<Self> {
        validate_experiment_runs(&spec, &runs)?;
        let baseline_runs = &runs[&spec.baseline_lane_id];
        let rates = &spec.cost_rates;
        let baseline_evaluation = evaluate_suite_with_costs_validated(
            &spec.suite,
            baseline_runs,
            &BTreeMap::new(),
            rates,
        )?;
        let mut evaluations = BTreeMap::new();
        let mut comparisons = BTreeMap::new();
        for lane_id in spec.lanes.keys() {
            if lane_id == &spec.baseline_lane_id {
                continue;
            }
            let evaluation = evaluate_suite_with_precomputed_baseline_validated(
                &spec.suite,
                &runs[lane_id],
                baseline_runs,
                &baseline_evaluation.per_query,
                &baseline_evaluation.aggregate,
                rates,
            )?;
            let comparison = compare_lanes(
                &spec.baseline_lane_id,
                lane_id,
                baseline_runs,
                &runs[lane_id],
                baseline_evaluation
                    .aggregate
                    .metrics
                    .values
                    .keys()
                    .chain(evaluation.aggregate.metrics.values.keys())
                    .cloned()
                    .collect(),
                &baseline_evaluation,
                &evaluation,
            )?;
            evaluations.insert(lane_id.clone(), evaluation);
            comparisons.insert(lane_id.clone(), comparison);
        }
        evaluations.insert(spec.baseline_lane_id.clone(), baseline_evaluation);
        let fingerprint = sha256_json(&(&spec, &runs))?;
        Ok(Self {
            schema_version: EXPERIMENT_RESULT_SCHEMA_VERSION,
            spec,
            runs,
            evaluations,
            comparisons,
            fingerprint,
        })
    }

    pub fn schema_version(&self) -> u32 {
        self.schema_version
    }

    pub fn spec(&self) -> &ExperimentSpec {
        &self.spec
    }

    pub fn runs(&self) -> &BTreeMap<String, BTreeMap<QueryId, SearchRun>> {
        &self.runs
    }

    pub fn evaluations(&self) -> &BTreeMap<String, EvaluationRun> {
        &self.evaluations
    }

    pub fn comparisons(&self) -> &BTreeMap<String, LaneComparison> {
        &self.comparisons
    }

    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }

    /// Each lane's measured aggregates checked against the spec's budgets.
    pub fn budget_checks(&self) -> BTreeMap<String, Vec<BudgetCheck>> {
        self.evaluations
            .iter()
            .map(|(lane_id, evaluation)| {
                (
                    lane_id.clone(),
                    check_budgets(&self.spec.budgets, evaluation),
                )
            })
            .collect()
    }

    pub fn replay_bundle(&self, candidate_lane_id: &str) -> Result<ReplayBundle> {
        if candidate_lane_id == self.spec.baseline_lane_id {
            return Err(RetrievalError::InvalidDomain(
                "a replay bundle requires a candidate lane distinct from the baseline".into(),
            ));
        }
        let candidate = self.runs.get(candidate_lane_id).ok_or_else(|| {
            RetrievalError::InvalidDomain(format!("unknown candidate lane `{candidate_lane_id}`"))
        })?;
        ReplayBundle::new(
            self.spec.suite.clone(),
            candidate.clone(),
            self.runs[&self.spec.baseline_lane_id].clone(),
        )?
        .with_cost_rates(self.spec.cost_rates.clone())
    }
}

#[allow(clippy::too_many_arguments)]
fn compare_lanes(
    baseline_lane_id: &str,
    candidate_lane_id: &str,
    baseline_runs: &BTreeMap<QueryId, SearchRun>,
    candidate_runs: &BTreeMap<QueryId, SearchRun>,
    metric_names: BTreeSet<String>,
    baseline_evaluation: &EvaluationRun,
    candidate_evaluation: &EvaluationRun,
) -> Result<LaneComparison> {
    let mut per_query = BTreeMap::new();
    for (query_id, baseline) in baseline_runs {
        let candidate = candidate_runs.get(query_id).ok_or_else(|| {
            RetrievalError::InvalidDomain(format!("candidate is missing query `{query_id}`"))
        })?;
        let ranking = match (
            baseline.outcome().successful_hits(),
            candidate.outcome().successful_hits(),
        ) {
            (Some(baseline_hits), Some(candidate_hits)) => {
                Some(QueryRankComparison::new(baseline_hits, candidate_hits)?)
            }
            _ => None,
        };
        per_query.insert(
            query_id.clone(),
            QueryPairComparison {
                query_id: query_id.clone(),
                baseline_run_id: baseline.run_id().clone(),
                candidate_run_id: candidate.run_id().clone(),
                baseline_status: baseline.outcome().status(),
                candidate_status: candidate.outcome().status(),
                ranking,
            },
        );
    }
    let metric_deltas = metric_names
        .into_iter()
        .map(|name| {
            let baseline = baseline_evaluation.aggregate.metrics.get(&name);
            let candidate = candidate_evaluation.aggregate.metrics.get(&name);
            let delta = compute_metric_delta(
                &candidate,
                &baseline,
                Some("metric delta requires baseline and candidate metric values"),
                "metric delta includes incomplete judgment coverage or execution evidence",
            );
            (
                name,
                MetricDelta {
                    baseline,
                    candidate,
                    candidate_minus_baseline: delta,
                },
            )
        })
        .collect();
    Ok(LaneComparison {
        baseline_lane_id: baseline_lane_id.into(),
        candidate_lane_id: candidate_lane_id.into(),
        per_query,
        metric_deltas,
    })
}

fn validate_experiment_runs(
    spec: &ExperimentSpec,
    runs: &BTreeMap<String, BTreeMap<QueryId, SearchRun>>,
) -> Result<()> {
    if runs.len() != spec.lanes.len()
        || runs.keys().any(|lane_id| !spec.lanes.contains_key(lane_id))
    {
        return Err(RetrievalError::InvalidDomain(
            "experiment runs must contain exactly the frozen lane set".into(),
        ));
    }
    let mut run_ids = HashSet::with_capacity(spec.lanes.len() * spec.suite.queries.len());
    for (lane_id, lane) in &spec.lanes {
        let lane_runs = &runs[lane_id];
        if lane_runs.len() != spec.suite.queries.len() {
            return Err(RetrievalError::InvalidDomain(format!(
                "lane `{lane_id}` runs do not contain exactly the experiment query set"
            )));
        }
        validate_run_map(&spec.suite, lane_runs)?;
        for query in &spec.suite.queries {
            let run = lane_runs.get(&query.id).ok_or_else(|| {
                RetrievalError::InvalidDomain(format!(
                    "lane `{lane_id}` is missing a run for query `{}`",
                    query.id
                ))
            })?;
            let expected = &lane.configs[&query.id];
            if run.config() != expected {
                return Err(RetrievalError::InvalidDomain(format!(
                    "run `{}` does not use the frozen config for lane `{lane_id}`",
                    run.run_id()
                )));
            }
            if run.resolved_dataset() != spec.lane_resolved_dataset(lane_id) {
                return Err(RetrievalError::InvalidDomain(format!(
                    "run `{}` does not use the frozen resolved dataset version",
                    run.run_id()
                )));
            }
            if !run_ids.insert(run.run_id()) {
                return Err(RetrievalError::InvalidDomain(format!(
                    "run ID `{}` is reused across experiment lanes or queries",
                    run.run_id()
                )));
            }
            validate_run_execution(run, lane.execution)?;
        }
    }
    Ok(())
}

fn validate_run_execution(run: &SearchRun, policy: ExecutionPolicy) -> Result<()> {
    match run.provenance() {
        RunProvenance::Engine(provenance) | RunProvenance::Counterfactual(provenance) => {
            let expected_execution = if run.config().execution == ExecutionMode::Exact {
                ExecutionMode::Exact
            } else {
                ExecutionMode::Approximate
            };
            if provenance.execution != expected_execution
                || provenance.warm_state != policy.warm_state
                || provenance.sample_count != Some(policy.sample_count)
            {
                return Err(RetrievalError::InvalidDomain(format!(
                    "run `{}` provenance does not match its frozen execution policy",
                    run.run_id()
                )));
            }
        }
        RunProvenance::FixtureDeclared { .. } => {
            if run
                .timing()
                .is_some_and(|timing| timing.source == LatencySource::Measured)
            {
                return Err(RetrievalError::InvalidDomain(format!(
                    "fixture-declared run `{}` cannot claim measured latency",
                    run.run_id()
                )));
            }
        }
    }
    Ok(())
}
