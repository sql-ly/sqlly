use std::collections::BTreeMap;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use sqlly_retrieval::lab::{
    ExecutionPolicy, ExperimentBudgets, ExperimentLane, ExperimentResult, ExperimentSpec,
};
use sqlly_retrieval::{
    DEFAULT_RRF_RANK_CONSTANT, EvaluationSuite, ExecutionMode, ExecutionStatus, ExperimentId,
    FusionConfig, HybridFusionStrategy, Judgment, JudgmentSource, LatencySource, MetricValue,
    QueryId, RankChange, RecordId, RerankerMetadata, ResolvedDataset, RunProvenance, SearchConfig,
    SearchMode, SearchRun, TieSensitivity, VectorMetric, WarmState,
};

use crate::lance::model::{MAX_SEARCH_RESULTS, parse_top_k};

pub const MAX_LAB_LANES: usize = 4;
pub const MAX_LAB_QUERIES: usize = 128;
pub const MAX_FROZEN_EXPERIMENTS: usize = 8;

/// Effective hybrid fusion and reranker settings for one lab lane, read from
/// its hybrid query configs.
#[derive(Debug, Clone, PartialEq)]
pub struct LaneHybridSettings {
    pub fusion_strategy: HybridFusionStrategy,
    pub rank_constant: u32,
    pub linear_weight: f32,
    pub reranker: Option<RerankerMetadata>,
}

/// Parse optional per-lane reranker metadata fields into a validated
/// [`RerankerMetadata`].
#[allow(dead_code)]
pub fn parse_lane_reranker(
    provider: Option<&str>,
    model: &str,
    endpoint: &str,
    top_n: &str,
) -> Result<Option<RerankerMetadata>, LabValidation> {
    let Some(provider) = provider.map(str::trim).filter(|p| !p.is_empty()) else {
        return Ok(None);
    };
    let model = model.trim().to_owned();
    if model.is_empty() {
        return Err(LabValidation::Reranker(
            "Reranker model must not be empty".to_string(),
        ));
    }
    let endpoint = {
        let trimmed = endpoint.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    };
    let top_n = if top_n.trim().is_empty() {
        None
    } else {
        let n = top_n
            .trim()
            .parse::<usize>()
            .ok()
            .filter(|v| *v > 0)
            .ok_or_else(|| {
                LabValidation::Reranker("Reranker top-N must be a positive integer".to_string())
            })?;
        Some(n)
    };
    let metadata = RerankerMetadata {
        provider: provider.to_owned(),
        model,
        endpoint,
        top_n,
    };
    metadata
        .validate()
        .map_err(|error| LabValidation::Reranker(error.to_string()))?;
    Ok(Some(metadata))
}

#[derive(Debug, Clone)]
pub struct SearchLabTemplate {
    pub name: String,
    pub resolved_dataset: ResolvedDataset,
    pub suite: EvaluationSuite,
    pub baseline_config: SearchConfig,
}

#[derive(Debug, Clone)]
pub struct SearchLabDraft {
    pub name: String,
    pub resolved_dataset: ResolvedDataset,
    pub suite: EvaluationSuite,
    pub lanes: Vec<ExperimentLane>,
    /// Applied to every spec this draft freezes; empty means no budgets.
    pub budgets: ExperimentBudgets,
    /// Columns with a single-column FTS index at the resolved version; empty
    /// until loaded, or when the table has none.
    pub full_text_fields: Vec<String>,
    /// Retained versions of the table a lane may search, as loaded by the
    /// host; empty until known.
    pub dataset_versions: Vec<u64>,
    next_candidate: usize,
}

impl SearchLabDraft {
    pub fn new(template: SearchLabTemplate) -> Result<Self, LabValidation> {
        validate_suite(&template.suite)?;
        let baseline = ExperimentLane::for_suite(
            "baseline",
            template.baseline_config,
            &template.suite,
            ExecutionPolicy::cold(1),
        );
        let mut draft = Self {
            name: template.name,
            resolved_dataset: template.resolved_dataset,
            suite: template.suite,
            lanes: vec![baseline],
            budgets: ExperimentBudgets::default(),
            full_text_fields: Vec::new(),
            dataset_versions: Vec::new(),
            next_candidate: 1,
        };
        draft.add_candidate()?;
        Ok(draft)
    }

    pub fn add_candidate(&mut self) -> Result<usize, LabValidation> {
        if self.lanes.len() == MAX_LAB_LANES {
            return Err(LabValidation::LaneBounds { max: MAX_LAB_LANES });
        }
        // Stable ASCII lane IDs (like `"baseline"`): persisted in frozen specs
        // and presets; localized display labels are derived at render time.
        let id = format!("candidate-{}", self.next_candidate);
        self.next_candidate += 1;
        let mut configs = BTreeMap::new();
        for (query_id, config) in self.lanes[0].configs() {
            configs.insert(query_id.clone(), config.clone());
        }
        self.lanes
            .push(ExperimentLane::new(id, configs, self.lanes[0].execution()));
        Ok(self.lanes.len() - 1)
    }

    pub fn remove_candidate(&mut self, index: usize) -> Result<(), LabValidation> {
        if index == 0 || index >= self.lanes.len() || self.lanes.len() <= 2 {
            return Err(LabValidation::LaneRemoval);
        }
        self.lanes.remove(index);
        Ok(())
    }

    pub fn set_top_k(&mut self, index: usize, value: &str) -> Result<(), LabValidation> {
        let top_k = parse_top_k(value).map_err(|_| LabValidation::TopK {
            max: MAX_SEARCH_RESULTS,
        })?;
        let required = self
            .suite
            .queries
            .iter()
            .map(|query| query.evaluation_k)
            .max()
            .unwrap_or(1);
        if top_k < required {
            return Err(LabValidation::EvaluationK { required });
        }
        self.update_lane(index, |config| config.top_k = top_k)
    }

    pub fn set_execution(
        &mut self,
        index: usize,
        execution: ExecutionMode,
    ) -> Result<(), LabValidation> {
        if self
            .lane(index)?
            .configs()
            .values()
            .all(|config| config.mode == SearchMode::FullText)
        {
            return Err(LabValidation::ExecutionUnavailable);
        }
        // Full-text queries have no approximate mode; they stay exact.
        self.update_lane(index, |config| {
            if config.mode != SearchMode::FullText {
                config.execution = execution;
            }
        })
    }

    pub fn set_metric(&mut self, index: usize, metric: VectorMetric) -> Result<(), LabValidation> {
        if self
            .lane(index)?
            .configs()
            .values()
            .all(|config| config.mode == SearchMode::FullText)
        {
            return Err(LabValidation::MetricUnavailable);
        }
        // Full-text queries declare no vector metric.
        self.update_lane(index, |config| {
            if config.mode != SearchMode::FullText {
                config.metric = Some(metric);
            }
        })
    }

    pub fn set_warm_state(
        &mut self,
        index: usize,
        warm_state: WarmState,
    ) -> Result<(), LabValidation> {
        let lane = self.lane(index)?;
        let execution = ExecutionPolicy::new(warm_state, lane.execution().sample_count);
        *lane = lane.with_configs(lane.configs().clone(), execution);
        Ok(())
    }

    /// Search lane `index` at `version` instead of the lab's resolved
    /// version (`None` or the lab's own version: back to the default). The
    /// lane keeps its embedding corpus; schema evidence of the other version
    /// is not claimed.
    pub fn set_lane_version(
        &mut self,
        index: usize,
        version: Option<u64>,
    ) -> Result<(), LabValidation> {
        let own = version.filter(|version| *version != self.resolved_dataset.version);
        if let Some(version) = own
            && !self.dataset_versions.is_empty()
            && !self.dataset_versions.contains(&version)
        {
            return Err(LabValidation::UnknownVersion { version });
        }
        let resolved = own.map(|version| ResolvedDataset {
            version,
            schema_fingerprint: None,
            format_version: None,
            ..self.resolved_dataset.clone()
        });
        let lane = self.lane(index)?;
        *lane = lane.clone().with_resolved_dataset(resolved);
        Ok(())
    }

    /// The dataset version lane `index` searches.
    pub fn lane_version(&self, index: usize) -> Option<u64> {
        let lane = self.lanes.get(index)?;
        Some(
            lane.resolved_dataset()
                .unwrap_or(&self.resolved_dataset)
                .version,
        )
    }

    /// `true` when lane `index` contains at least one Hybrid query config.
    pub fn lane_has_hybrid(&self, index: usize) -> bool {
        self.lanes.get(index).is_some_and(|lane| {
            lane.configs()
                .values()
                .any(|config| config.mode == SearchMode::Hybrid)
        })
    }

    /// Reads the effective hybrid fusion & reranker settings for lane `index`
    /// from its first Hybrid query config.
    pub fn lane_hybrid_settings(&self, index: usize) -> Option<LaneHybridSettings> {
        let lane = self.lanes.get(index)?;
        let config = lane
            .configs()
            .values()
            .find(|config| config.mode == SearchMode::Hybrid)?;
        let rank_constant = match config.fusion {
            Some(FusionConfig::ReciprocalRankFusion { rank_constant }) => rank_constant,
            None => DEFAULT_RRF_RANK_CONSTANT,
        };
        Some(LaneHybridSettings {
            fusion_strategy: config.effective_fusion_strategy(),
            rank_constant,
            linear_weight: config.effective_linear_weight(),
            reranker: config.reranker_metadata.clone(),
        })
    }

    /// Configures RRF hybrid fusion with `rank_constant` on every Hybrid query
    /// in lane `index`.
    pub fn set_lane_fusion_rrf(
        &mut self,
        index: usize,
        rank_constant: &str,
    ) -> Result<(), LabValidation> {
        if !self.lane_has_hybrid(index) {
            return Err(LabValidation::HybridUnavailable);
        }
        let rank_constant = rank_constant
            .trim()
            .parse::<u32>()
            .ok()
            .filter(|value| *value > 0)
            .ok_or(LabValidation::RankConstant)?;
        self.update_lane(index, |config| {
            if config.mode == SearchMode::Hybrid {
                config.fusion = Some(FusionConfig::ReciprocalRankFusion { rank_constant });
                config.fusion_strategy = Some(HybridFusionStrategy::Rrf);
                config.linear_weight = None;
            }
        })
    }

    /// Configures Linear hybrid fusion with `vector_weight` (`0.0..=1.0`) on
    /// every Hybrid query in lane `index`.
    pub fn set_lane_fusion_linear(
        &mut self,
        index: usize,
        vector_weight: &str,
    ) -> Result<(), LabValidation> {
        if !self.lane_has_hybrid(index) {
            return Err(LabValidation::HybridUnavailable);
        }
        let weight = vector_weight
            .trim()
            .parse::<f32>()
            .ok()
            .filter(|value| value.is_finite() && (0.0..=1.0).contains(value))
            .ok_or(LabValidation::LinearWeight)?;
        self.update_lane(index, |config| {
            if config.mode == SearchMode::Hybrid {
                if config.fusion.is_none() {
                    config.fusion = Some(FusionConfig::ReciprocalRankFusion {
                        rank_constant: DEFAULT_RRF_RANK_CONSTANT,
                    });
                }
                config.fusion_strategy = Some(HybridFusionStrategy::Linear);
                config.linear_weight = Some(weight);
            }
        })
    }

    /// Attaches or clears optional [`RerankerMetadata`] on every Hybrid query
    /// in lane `index`.
    pub fn set_lane_reranker(
        &mut self,
        index: usize,
        metadata: Option<RerankerMetadata>,
    ) -> Result<(), LabValidation> {
        if !self.lane_has_hybrid(index) {
            return Err(LabValidation::HybridUnavailable);
        }
        if let Some(ref meta) = metadata {
            meta.validate()
                .map_err(|error| LabValidation::Reranker(error.to_string()))?;
        }
        self.update_lane(index, |config| {
            if config.mode == SearchMode::Hybrid {
                config.reranker_metadata = metadata.clone();
            }
        })
    }

    fn update_lane(
        &mut self,
        index: usize,
        update: impl Fn(&mut SearchConfig),
    ) -> Result<(), LabValidation> {
        let lane = self.lane(index)?;
        let mut configs = lane.configs().clone();
        for config in configs.values_mut() {
            update(config);
        }
        *lane = lane.with_configs(configs, lane.execution());
        Ok(())
    }

    fn lane(&mut self, index: usize) -> Result<&mut ExperimentLane, LabValidation> {
        self.lanes.get_mut(index).ok_or(LabValidation::UnknownLane)
    }

    pub fn set_human_judgment(
        &mut self,
        query_id: &str,
        record_id: &str,
        grade: u32,
    ) -> Result<(), LabValidation> {
        if grade > 3 {
            return Err(LabValidation::Grade);
        }
        let record_id = record_id.trim();
        if record_id.is_empty() || record_id.chars().any(char::is_control) {
            return Err(LabValidation::RecordId);
        }
        // Edit a copy so a refused judgment leaves the suite unchanged.
        let mut suite = self.suite.clone();
        let query = suite
            .queries
            .iter_mut()
            .find(|query| query.id.as_str() == query_id)
            .ok_or(LabValidation::UnknownQuery)?;
        let record_id = RecordId::from(record_id.to_owned());
        if query
            .judgments
            .get(&record_id)
            .is_some_and(|judgment| !matches!(&judgment.source, JudgmentSource::Human))
        {
            return Err(LabValidation::ProtectedJudgment);
        }
        query.judgments.insert(record_id, Judgment::human(grade));
        suite
            .validate()
            .map_err(|error| LabValidation::Spec(error.to_string()))?;
        self.suite = suite;
        Ok(())
    }

    pub fn build_spec(&self) -> Result<ExperimentSpec, LabValidation> {
        validate_suite(&self.suite)?;
        if !(2..=MAX_LAB_LANES).contains(&self.lanes.len()) {
            return Err(LabValidation::LaneBounds { max: MAX_LAB_LANES });
        }
        ExperimentSpec::new(
            self.name.clone(),
            self.resolved_dataset.clone(),
            self.suite.clone(),
            self.lanes.clone(),
            "baseline",
        )
        .and_then(|spec| spec.with_budgets(self.budgets.clone()))
        .map_err(|error| LabValidation::Spec(error.to_string()))
    }

    /// The spec a run executes: the frozen scope plus its identity (spec 8.4).
    /// The ID and timestamp do not change the scope fingerprint.
    pub fn freeze(
        &self,
        id: ExperimentId,
        created_at: DateTime<Utc>,
    ) -> Result<ExperimentSpec, LabValidation> {
        self.build_spec()?
            .with_metadata(id, created_at)
            .map_err(|error| LabValidation::Spec(error.to_string()))
    }
}

fn validate_suite(suite: &EvaluationSuite) -> Result<(), LabValidation> {
    if suite.queries.is_empty() || suite.queries.len() > MAX_LAB_QUERIES {
        return Err(LabValidation::QueryBounds {
            max: MAX_LAB_QUERIES,
        });
    }
    suite
        .validate()
        .map_err(|error| LabValidation::Spec(error.to_string()))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LabValidation {
    QueryBounds {
        max: usize,
    },
    LaneBounds {
        max: usize,
    },
    LaneRemoval,
    UnknownLane,
    UnknownQuery,
    TopK {
        max: usize,
    },
    EvaluationK {
        required: usize,
    },
    ExecutionUnavailable,
    MetricUnavailable,
    RecordId,
    Grade,
    ProtectedJudgment,
    ResultRequired,
    Spec(String),
    QueryText {
        max: usize,
    },
    DuplicateQuery,
    QueryRemoval,
    ModeUnavailable,
    Embedder(super::EmbedderIssue),
    LatencyBudget,
    CostBudget,
    CostRate(sqlly_core::DisplayMessage),
    /// No column of this table has a full-text index.
    FullTextUnavailable,
    /// Full-text and hybrid queries need one FTS-indexed column chosen.
    FtsField,
    HybridVector {
        dimensions: usize,
    },
    RankConstant,
    LinearWeight,
    Reranker(String),
    HybridUnavailable,
    /// An imported query ID is empty, padded, too long or has control
    /// characters.
    QueryId {
        max: usize,
    },
    /// An imported query reuses an ID already in the suite.
    DuplicateQueryId,
    /// A raw query vector is not a JSON array of this many numbers.
    QueryVector {
        dimensions: usize,
    },
    /// A lane asked for a version the table does not retain.
    UnknownVersion {
        version: u64,
    },
    /// An imported filter is too long or has control characters.
    QueryFilter {
        max: usize,
    },
}

#[derive(Debug, Default)]
pub struct ExperimentHistory {
    results: Vec<Arc<ExperimentResult>>,
    selected: Option<usize>,
}

impl ExperimentHistory {
    pub fn push(&mut self, result: ExperimentResult) {
        if self.results.len() == MAX_FROZEN_EXPERIMENTS {
            self.results.remove(0);
        }
        self.results.push(Arc::new(result));
        self.selected = Some(self.results.len() - 1);
    }

    pub fn select(&mut self, index: usize) -> bool {
        if index >= self.results.len() {
            return false;
        }
        self.selected = Some(index);
        true
    }

    pub fn selected(&self) -> Option<&ExperimentResult> {
        self.results.get(self.selected?).map(Arc::as_ref)
    }

    pub fn selected_arc(&self) -> Option<Arc<ExperimentResult>> {
        self.results.get(self.selected?).cloned()
    }

    pub fn selected_index(&self) -> Option<usize> {
        self.selected
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.results.len()
    }

    pub fn results(&self) -> &[Arc<ExperimentResult>] {
        &self.results
    }

    /// "Run n · HH:MM:SS · queries: q, lanes: l" per frozen run, in local
    /// time: what a person can tell runs apart by. The spec's stable ID
    /// (`exp-<uuid>`) stays in exports and replay files, not the picker.
    pub fn labels(&self) -> Vec<String> {
        self.results
            .iter()
            .enumerate()
            .map(|(index, result)| {
                let spec = result.spec();
                let index = (index + 1).to_string();
                let queries = crate::localization::count(spec.suite().queries.len());
                let lanes = crate::localization::count(spec.lanes().len());
                match spec.created_at() {
                    Some(at) => crate::localization::format(
                        "lance.search_lab.history_label",
                        &[
                            ("index", index.as_str()),
                            ("time", &local_clock(at)),
                            ("queries", &queries),
                            ("lanes", &lanes),
                        ],
                    ),
                    None => crate::localization::format(
                        "lance.search_lab.history_label_untimed",
                        &[
                            ("index", index.as_str()),
                            ("queries", &queries),
                            ("lanes", &lanes),
                        ],
                    ),
                }
            })
            .collect()
    }
}

/// `HH:MM:SS` of `at` in this machine's time zone.
fn local_clock(at: DateTime<Utc>) -> String {
    at.with_timezone(&chrono::Local)
        .format("%H:%M:%S")
        .to_string()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HitMembership {
    Overlap,
    BaselineExclusive,
    CandidateExclusive,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RankMovementRow {
    pub record_id: String,
    pub baseline_rank: Option<usize>,
    pub candidate_rank: Option<usize>,
    pub rank_delta: Option<i64>,
    pub change: RankChange,
    pub membership: HitMembership,
    pub relevance: Option<u32>,
    pub tie_sensitivity: TieSensitivity,
}

pub fn rank_movement_rows(
    result: &ExperimentResult,
    candidate_lane_id: &str,
    query_id: &str,
) -> Result<Vec<RankMovementRow>, LabValidation> {
    let comparison = result
        .comparisons()
        .get(candidate_lane_id)
        .ok_or(LabValidation::UnknownLane)?;
    let query_id = QueryId::from(query_id.to_owned());
    let pair = comparison
        .per_query
        .get(&query_id)
        .ok_or(LabValidation::UnknownQuery)?;
    let Some(ranking) = &pair.ranking else {
        return Ok(Vec::new());
    };
    let query = result
        .spec()
        .suite()
        .queries
        .iter()
        .find(|query| query.id == query_id)
        .ok_or(LabValidation::UnknownQuery)?;
    let mut rows: Vec<RankMovementRow> = ranking
        .rank_diff
        .rows
        .iter()
        .map(|row| {
            let membership = match (row.baseline_rank, row.candidate_rank) {
                (Some(_), Some(_)) => HitMembership::Overlap,
                (Some(_), None) => HitMembership::BaselineExclusive,
                (None, Some(_)) => HitMembership::CandidateExclusive,
                (None, None) => unreachable!("a rank-diff row occurs in at least one lane"),
            };
            RankMovementRow {
                record_id: row.record_id.as_str().to_owned(),
                baseline_rank: row.baseline_rank,
                candidate_rank: row.candidate_rank,
                rank_delta: row.rank_delta,
                change: row.change,
                membership,
                relevance: query
                    .judgments
                    .get(&row.record_id)
                    .map(|judgment| judgment.grade),
                tie_sensitivity: row.tie_sensitivity,
            }
        })
        .collect();
    // In baseline order, as the baseline returned them; hits only the
    // candidate found follow in candidate order.
    rows.sort_by_key(|row| {
        (
            row.baseline_rank.is_none(),
            row.baseline_rank,
            row.candidate_rank,
        )
    });
    Ok(rows)
}

#[derive(Debug, Clone)]
pub struct LabQueryRow {
    pub query_id: String,
    pub baseline_status: ExecutionStatus,
    pub candidate_status: ExecutionStatus,
    pub overlap: Option<usize>,
    pub baseline_exclusive: Option<usize>,
    pub candidate_exclusive: Option<usize>,
    pub baseline_latency_ms: Option<f64>,
    pub candidate_latency_ms: Option<f64>,
    /// Exact or ANN as the engine reported it for the run; `None` when the
    /// run has no engine provenance (fixtures, legacy runs).
    pub baseline_execution: Option<ExecutionMode>,
    pub candidate_execution: Option<ExecutionMode>,
}

/// Exact vs approximate, as recorded in the run's engine provenance.
pub fn run_execution(run: &SearchRun) -> Option<ExecutionMode> {
    match run.provenance() {
        RunProvenance::Engine(provenance) | RunProvenance::Counterfactual(provenance) => {
            Some(provenance.execution)
        }
        RunProvenance::FixtureDeclared { .. } => None,
    }
}

pub fn query_rows(
    result: &ExperimentResult,
    candidate_lane_id: &str,
) -> Result<Vec<LabQueryRow>, LabValidation> {
    let comparison = result
        .comparisons()
        .get(candidate_lane_id)
        .ok_or(LabValidation::UnknownLane)?;
    let baseline_evaluation = &result.evaluations()[&comparison.baseline_lane_id];
    let candidate_evaluation = &result.evaluations()[candidate_lane_id];
    let baseline_runs = &result.runs()[&comparison.baseline_lane_id];
    let candidate_runs = &result.runs()[candidate_lane_id];
    Ok(comparison
        .per_query
        .values()
        .map(|pair| {
            let query_id = pair.query_id.as_str();
            LabQueryRow {
                query_id: query_id.to_owned(),
                baseline_status: pair.baseline_status,
                candidate_status: pair.candidate_status,
                overlap: pair
                    .ranking
                    .as_ref()
                    .map(|ranking| ranking.overlap_ids.len()),
                baseline_exclusive: pair
                    .ranking
                    .as_ref()
                    .map(|ranking| ranking.baseline_exclusive_ids.len()),
                candidate_exclusive: pair
                    .ranking
                    .as_ref()
                    .map(|ranking| ranking.candidate_exclusive_ids.len()),
                baseline_latency_ms: measured_ms(
                    baseline_evaluation.per_query[&pair.query_id].latency,
                ),
                candidate_latency_ms: measured_ms(
                    candidate_evaluation.per_query[&pair.query_id].latency,
                ),
                baseline_execution: baseline_runs.get(&pair.query_id).and_then(run_execution),
                candidate_execution: candidate_runs.get(&pair.query_id).and_then(run_execution),
            }
        })
        .collect())
}

fn measured_ms(latency: Option<sqlly_retrieval::LatencyMeasurement>) -> Option<f64> {
    latency
        .filter(|latency| latency.source == LatencySource::Measured)
        .map(|latency| latency.nanos as f64 / 1_000_000.0)
}

/// What a finished Run experiment did, for the status line after it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunSummary {
    /// Lane × query runs in the experiment.
    pub runs: usize,
    /// Runs that failed, were cancelled, partial or never ran.
    pub unsuccessful: usize,
}

pub fn run_summary(result: &ExperimentResult) -> RunSummary {
    let statuses = result
        .evaluations()
        .values()
        .flat_map(|evaluation| evaluation.per_query.values())
        .map(|query| query.status);
    let mut summary = RunSummary {
        runs: 0,
        unsuccessful: 0,
    };
    for status in statuses {
        summary.runs += 1;
        if status != ExecutionStatus::Succeeded {
            summary.unsuccessful += 1;
        }
    }
    summary
}

/// A lane that asks for approximate search with a metric no vector index on
/// its column was built for: the engine would brute-force every query, so
/// the ANN execution can never be verified.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LaneMetricMismatch {
    pub index_metric: VectorMetric,
    pub lane_metric: VectorMetric,
}

/// `index_metrics` lists `(vector column, metric)` for every vector index
/// on the table. Columns without a vector index are not a mismatch (they
/// search flat on purpose), and one matching index among several is enough.
pub fn lane_metric_mismatch(
    lane: &ExperimentLane,
    index_metrics: &[(String, VectorMetric)],
) -> Option<LaneMetricMismatch> {
    lane.configs().values().find_map(|config| {
        if config.mode == SearchMode::FullText || config.execution != ExecutionMode::Approximate {
            return None;
        }
        let lane_metric = config.metric?;
        let column = config.vector_field.as_deref()?;
        let built_for: Vec<VectorMetric> = index_metrics
            .iter()
            .filter(|(indexed, _)| indexed == column)
            .map(|(_, metric)| *metric)
            .collect();
        let index_metric = *built_for.first()?;
        (!built_for.contains(&lane_metric)).then_some(LaneMetricMismatch {
            index_metric,
            lane_metric,
        })
    })
}

/// Per lane with unsuccessful runs: how many of its runs failed and the
/// first failure's reason, so a lane that fails every query says why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaneFailures {
    pub lane_id: String,
    pub failed: usize,
    pub runs: usize,
    pub reason: Option<String>,
}

pub fn lane_failures(result: &ExperimentResult) -> Vec<LaneFailures> {
    result
        .evaluations()
        .iter()
        .filter_map(|(lane_id, evaluation)| {
            let runs = evaluation.per_query.len();
            let failed: Vec<_> = evaluation
                .per_query
                .values()
                .filter(|query| query.status != ExecutionStatus::Succeeded)
                .collect();
            if failed.is_empty() {
                return None;
            }
            Some(LaneFailures {
                lane_id: lane_id.clone(),
                failed: failed.len(),
                runs,
                reason: failed
                    .iter()
                    .find_map(|query| query.failure.as_ref())
                    .map(|failure| failure.message.clone()),
            })
        })
        .collect()
}

#[derive(Debug, Clone)]
pub struct LabMetricRow {
    pub name: String,
    pub baseline: MetricValue<f64>,
    pub candidate: MetricValue<f64>,
    pub delta: MetricValue<f64>,
}

pub fn metric_rows(
    result: &ExperimentResult,
    candidate_lane_id: &str,
) -> Result<Vec<LabMetricRow>, LabValidation> {
    let comparison = result
        .comparisons()
        .get(candidate_lane_id)
        .ok_or(LabValidation::UnknownLane)?;
    Ok(comparison
        .metric_deltas
        .iter()
        .map(|(name, values)| LabMetricRow {
            name: name.clone(),
            baseline: values.baseline.clone(),
            candidate: values.candidate.clone(),
            delta: values.candidate_minus_baseline.clone(),
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use sqlly_retrieval::lab::ExperimentResult;
    use sqlly_retrieval::{
        CorpusEmbeddingRef, DatasetId, DatasetRef, DatasetSelector, EmbeddingSpaceId,
        EngineProvenance, EvaluationSuite, JudgedQuery, LatencyMeasurement, Modality, ModelId,
        ModelRef, QueryId, RunId, RunProvenance, SearchHit, SearchInput, SearchIntent,
        SearchOutcome, SearchRun, SuiteId, VectorNormalization,
    };

    use super::*;

    fn template() -> SearchLabTemplate {
        let dataset = DatasetRef::new(
            DatasetId::from("dataset"),
            "connection".into(),
            "chunks",
            DatasetSelector::Version(7),
        );
        let model = ModelRef::new(
            ModelId::from("model"),
            "test",
            "model",
            "revision",
            Modality::Text,
            2,
            VectorNormalization::None,
            EmbeddingSpaceId::from("space"),
        );
        let config = SearchIntent::raw_vector(
            dataset,
            model.clone(),
            "embedding",
            VectorMetric::Euclidean,
            vec![0.0, 1.0],
            3,
        );
        let resolved = ResolvedDataset::new(DatasetId::from("dataset"), 7)
            .with_corpus("embedding", CorpusEmbeddingRef::new(model, "corpus"));
        let mut query = JudgedQuery::new(
            QueryId::from("query"),
            DatasetId::from("dataset"),
            SearchInput::Vector(vec![0.0, 1.0]),
            3,
        );
        query.judgments.insert("a".into(), Judgment::human(3));
        query.judgments.insert("c".into(), Judgment::human(0));
        let suite = EvaluationSuite::new(SuiteId::from("suite"), "Suite", vec![query]);
        SearchLabTemplate {
            name: "Experiment".into(),
            resolved_dataset: resolved,
            suite,
            baseline_config: config,
        }
    }

    fn run(spec: &ExperimentSpec, lane_id: &str, hits: Vec<SearchHit>, nanos: u64) -> SearchRun {
        let query = &spec.suite().queries[0];
        let mut provenance =
            EngineProvenance::new("lance", "test", "native", "test", ExecutionMode::Exact);
        provenance.warm_state = WarmState::Cold;
        provenance.sample_count = Some(1);
        SearchRun::new(
            RunId::from(format!("{lane_id}-run")),
            query.id.clone(),
            spec.lanes()[lane_id].configs()[&query.id].clone(),
            spec.resolved_dataset().clone(),
            RunProvenance::Engine(provenance),
            Some(LatencyMeasurement::measured(nanos)),
            SearchOutcome::succeeded(hits),
            Vec::new(),
        )
        .unwrap()
    }

    fn result() -> ExperimentResult {
        let draft = SearchLabDraft::new(template()).unwrap();
        let spec = draft.build_spec().unwrap();
        let query_id = spec.suite().queries[0].id.clone();
        let baseline = run(
            &spec,
            "baseline",
            vec![
                SearchHit::new("a".into(), Some(0.1)),
                SearchHit::new("b".into(), Some(0.2)),
                SearchHit::new("c".into(), Some(0.3)),
            ],
            2_000_000,
        );
        let candidate = run(
            &spec,
            "candidate-1",
            vec![
                SearchHit::new("b".into(), Some(0.1)),
                SearchHit::new("a".into(), Some(0.2)),
                SearchHit::new("d".into(), Some(0.3)),
            ],
            4_000_000,
        );
        let runs = BTreeMap::from([
            (
                "baseline".into(),
                BTreeMap::from([(query_id.clone(), baseline)]),
            ),
            (
                "candidate-1".into(),
                BTreeMap::from([(query_id, candidate)]),
            ),
        ]);
        ExperimentResult::new(spec, runs).unwrap()
    }

    #[test]
    fn an_ann_lane_on_a_cosine_index_asking_for_l2_is_a_mismatch() {
        let mut draft = SearchLabDraft::new(template()).unwrap();
        let cosine_index = [("embedding".to_owned(), VectorMetric::Cosine)];
        // Exact search compares every row; any metric is fine.
        assert_eq!(lane_metric_mismatch(&draft.lanes[1], &cosine_index), None);
        draft.set_execution(1, ExecutionMode::Approximate).unwrap();
        assert_eq!(
            lane_metric_mismatch(&draft.lanes[1], &cosine_index),
            Some(LaneMetricMismatch {
                index_metric: VectorMetric::Cosine,
                lane_metric: VectorMetric::Euclidean,
            })
        );
        // Switching the lane to the index's metric clears it.
        draft.set_metric(1, VectorMetric::Cosine).unwrap();
        assert_eq!(lane_metric_mismatch(&draft.lanes[1], &cosine_index), None);
        // No vector index on the column, or one matching index among
        // several: nothing to warn about.
        draft.set_metric(1, VectorMetric::Euclidean).unwrap();
        assert_eq!(lane_metric_mismatch(&draft.lanes[1], &[]), None);
        let both = [
            ("embedding".to_owned(), VectorMetric::Cosine),
            ("embedding".to_owned(), VectorMetric::Euclidean),
        ];
        assert_eq!(lane_metric_mismatch(&draft.lanes[1], &both), None);
    }

    #[test]
    fn lane_failures_name_the_lane_count_and_first_reason() {
        let draft = SearchLabDraft::new(template()).unwrap();
        let spec = draft.build_spec().unwrap();
        let query = &spec.suite().queries[0];
        let ok = run(
            &spec,
            "baseline",
            vec![SearchHit::new("a".into(), Some(0.1))],
            1,
        );
        let mut provenance =
            EngineProvenance::new("lance", "test", "native", "test", ExecutionMode::Exact);
        provenance.warm_state = WarmState::Cold;
        provenance.sample_count = Some(1);
        let failed = SearchRun::new(
            RunId::from("candidate-run"),
            query.id.clone(),
            spec.lanes()["candidate-1"].configs()[&query.id].clone(),
            spec.resolved_dataset().clone(),
            RunProvenance::Engine(provenance),
            None,
            SearchOutcome::failed("the vector index on `embedding` was built for cosine"),
            Vec::new(),
        )
        .unwrap();
        let runs = BTreeMap::from([
            ("baseline".into(), BTreeMap::from([(query.id.clone(), ok)])),
            (
                "candidate-1".into(),
                BTreeMap::from([(query.id.clone(), failed)]),
            ),
        ]);
        let result = ExperimentResult::new(spec.clone(), runs).unwrap();
        assert_eq!(
            lane_failures(&result),
            vec![LaneFailures {
                lane_id: "candidate-1".into(),
                failed: 1,
                runs: 1,
                reason: Some("the vector index on `embedding` was built for cosine".into()),
            }]
        );
    }

    #[test]
    fn run_summary_counts_every_lane_query_run() {
        let summary = run_summary(&result());
        assert_eq!(
            summary,
            RunSummary {
                runs: 2,
                unsuccessful: 0
            }
        );
    }

    #[test]
    fn a_lane_can_search_another_retained_version() {
        let mut draft = SearchLabDraft::new(template()).unwrap();
        draft.dataset_versions = vec![5, 6, 7];
        assert_eq!(
            draft.set_lane_version(1, Some(4)),
            Err(LabValidation::UnknownVersion { version: 4 })
        );
        draft.set_lane_version(1, Some(5)).unwrap();
        // Later lane edits keep the version.
        draft.set_metric(1, VectorMetric::Cosine).unwrap();
        draft.set_warm_state(1, WarmState::Warm).unwrap();
        assert_eq!(draft.lane_version(0), Some(7));
        assert_eq!(draft.lane_version(1), Some(5));
        let spec = draft.build_spec().unwrap();
        assert_eq!(spec.lane_resolved_dataset("candidate-1").version, 5);
        assert_eq!(spec.lane_resolved_dataset("baseline").version, 7);
        assert_eq!(
            spec.lanes()["candidate-1"].configs()[&QueryId::from("query")]
                .dataset
                .selector,
            sqlly_retrieval::DatasetSelector::Version(5)
        );
        // Choosing the lab's own version is the default again.
        draft.set_lane_version(1, Some(7)).unwrap();
        assert!(draft.lanes[1].resolved_dataset().is_none());
    }

    #[test]
    fn verdict_counts_queries_whose_own_ndcg_fell() {
        // The candidate moved the grade-3 hit `a` from rank 1 to rank 2.
        assert_eq!(
            super::super::lab_verdict::regressed_queries(&result(), "candidate-1"),
            Some(1)
        );
        assert_eq!(
            super::super::lab_verdict::regressed_queries(&result(), "missing"),
            None
        );
    }

    #[test]
    fn lane_edits_change_drafts_not_frozen_specs() {
        let mut draft = SearchLabDraft::new(template()).unwrap();
        let frozen = draft.build_spec().unwrap();
        draft.set_top_k(1, "3").unwrap();
        draft.set_execution(1, ExecutionMode::Approximate).unwrap();
        draft.set_metric(1, VectorMetric::Cosine).unwrap();
        assert_eq!(
            frozen.lanes()["candidate-1"].configs()[&QueryId::from("query")].execution,
            ExecutionMode::Exact
        );
        assert_eq!(
            draft.lanes[1].configs()[&QueryId::from("query")].execution,
            ExecutionMode::Approximate
        );
        assert_eq!(
            draft.lanes[1].configs()[&QueryId::from("query")].metric,
            Some(VectorMetric::Cosine)
        );
        assert_eq!(
            frozen.lanes()["candidate-1"].configs()[&QueryId::from("query")].metric,
            Some(VectorMetric::Euclidean)
        );
    }

    #[test]
    fn comparison_reports_rank_movement_overlap_exclusives_and_judgments() {
        let result = result();
        let rows = rank_movement_rows(&result, "candidate-1", "query").unwrap();
        let baseline_order: Vec<_> = rows.iter().map(|row| row.baseline_rank).collect();
        assert_eq!(
            baseline_order.last(),
            Some(&None),
            "candidate-only hits come last"
        );
        assert!(
            baseline_order
                .iter()
                .flatten()
                .collect::<Vec<_>>()
                .is_sorted(),
            "rows follow the baseline ranking: {baseline_order:?}"
        );
        let a = rows.iter().find(|row| row.record_id == "a").unwrap();
        let b = rows.iter().find(|row| row.record_id == "b").unwrap();
        let c = rows.iter().find(|row| row.record_id == "c").unwrap();
        let d = rows.iter().find(|row| row.record_id == "d").unwrap();
        assert_eq!(
            (a.baseline_rank, a.candidate_rank, a.rank_delta),
            (Some(1), Some(2), Some(-1))
        );
        assert_eq!(
            (b.baseline_rank, b.candidate_rank, b.rank_delta),
            (Some(2), Some(1), Some(1))
        );
        assert_eq!(a.change, RankChange::Moved);
        assert_eq!(a.membership, HitMembership::Overlap);
        assert_eq!(a.relevance, Some(3));
        assert_eq!(c.change, RankChange::Removed);
        assert_eq!(c.membership, HitMembership::BaselineExclusive);
        assert_eq!(d.change, RankChange::Added);
        assert_eq!(d.membership, HitMembership::CandidateExclusive);
        let queries = query_rows(&result, "candidate-1").unwrap();
        assert_eq!(queries[0].overlap, Some(2));
        assert_eq!(queries[0].baseline_exclusive, Some(1));
        assert_eq!(queries[0].candidate_exclusive, Some(1));
        assert_eq!(queries[0].baseline_latency_ms, Some(2.0));
        assert_eq!(queries[0].candidate_latency_ms, Some(4.0));
        assert_eq!(queries[0].baseline_execution, Some(ExecutionMode::Exact));
        assert_eq!(queries[0].candidate_execution, Some(ExecutionMode::Exact));
    }

    #[test]
    fn saved_judgments_list_as_grid_rows_and_refusals_change_nothing() {
        let mut draft = SearchLabDraft::new(template()).unwrap();
        // Grade 0 ("not relevant") is a real judgment and gets its own row.
        draft
            .set_human_judgment("query", "  chunk-00042 ", 0)
            .unwrap();
        let rows: Vec<_> = (0..)
            .map_while(|row| super::super::grids::judgment_row(&draft, row))
            .collect();
        assert!(rows.contains(&("query", "chunk-00042")), "{rows:?}");
        assert_eq!(
            draft.suite.queries[0].judgments[&RecordId::from("chunk-00042")].grade,
            0
        );
        let before = draft.suite.clone();
        assert_eq!(
            draft.set_human_judgment("missing", "x", 1),
            Err(LabValidation::UnknownQuery)
        );
        assert_eq!(
            draft.set_human_judgment("query", "x", 4),
            Err(LabValidation::Grade)
        );
        assert_eq!(
            draft.set_human_judgment("query", " ", 1),
            Err(LabValidation::RecordId)
        );
        assert_eq!(draft.suite, before);
    }

    #[test]
    fn judgments_create_a_new_suite_without_mutating_frozen_results() {
        let result = result();
        let mut draft = SearchLabDraft::new(template()).unwrap();
        draft.set_human_judgment("query", "b", 2).unwrap();
        let new_spec = draft.build_spec().unwrap();
        assert_eq!(
            new_spec.suite().queries[0].judgments[&RecordId::from("b")].grade,
            2
        );
        assert!(
            !result.spec().suite().queries[0]
                .judgments
                .contains_key(&RecordId::from("b"))
        );
        assert_eq!(
            rank_movement_rows(&result, "candidate-1", "query")
                .unwrap()
                .iter()
                .find(|row| row.record_id == "b")
                .unwrap()
                .relevance,
            None
        );
    }

    #[test]
    fn frozen_specs_carry_identity_and_budgets_without_changing_scope() {
        let mut draft = SearchLabDraft::new(template()).unwrap();
        let unbudgeted = draft.build_spec().unwrap();
        draft.budgets = ExperimentBudgets {
            max_latency_p95_nanos: Some(5_000_000),
            ..ExperimentBudgets::default()
        };
        let at = DateTime::parse_from_rfc3339("2026-12-04T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let frozen = draft.freeze(ExperimentId::from("exp-1"), at).unwrap();
        assert_eq!(frozen.id(), ExperimentId::from("exp-1"));
        assert_eq!(frozen.created_at(), Some(at));
        assert_eq!(frozen.budgets().max_latency_p95_nanos, Some(5_000_000));
        assert_eq!(frozen.fingerprint(), unbudgeted.fingerprint());
        let mut history = ExperimentHistory::default();
        history.push(ExperimentResult::new(frozen, result().runs().clone()).unwrap());
        let labels = history.labels();
        assert_eq!(labels.len(), 1);
        assert!(labels[0].contains(&local_clock(at)), "{labels:?}");
        assert!(!labels[0].contains("exp-1"), "no raw ID: {labels:?}");
    }

    #[test]
    fn history_is_bounded_and_selection_is_stable() {
        let mut history = ExperimentHistory::default();
        for _ in 0..MAX_FROZEN_EXPERIMENTS + 2 {
            history.push(result());
        }
        assert_eq!(history.len(), MAX_FROZEN_EXPERIMENTS);
        assert!(history.select(0));
        assert_eq!(history.selected_index(), Some(0));
        assert!(!history.select(MAX_FROZEN_EXPERIMENTS));
        assert!(history.selected().is_some());
    }

    #[test]
    fn top_k_cannot_drop_below_evaluation_k_or_break_bounds() {
        let mut draft = SearchLabDraft::new(template()).unwrap();
        assert_eq!(
            draft.set_top_k(1, "2"),
            Err(LabValidation::EvaluationK { required: 3 })
        );
        assert_eq!(
            draft.set_top_k(1, "1001"),
            Err(LabValidation::TopK {
                max: MAX_SEARCH_RESULTS
            })
        );
        assert_eq!(draft.add_candidate().unwrap(), 2);
        assert_eq!(draft.add_candidate().unwrap(), 3);
        assert_eq!(
            draft.add_candidate(),
            Err(LabValidation::LaneBounds { max: MAX_LAB_LANES })
        );
    }

    #[test]
    fn candidate_lane_ids_are_stable_ascii_identifiers() {
        let mut draft = SearchLabDraft::new(template()).unwrap();
        assert_eq!(draft.lanes[0].id(), "baseline");
        assert_eq!(draft.lanes[1].id(), "candidate-1");
        let second = draft.add_candidate().unwrap();
        assert_eq!(draft.lanes[second].id(), "candidate-2");
        draft.remove_candidate(1).unwrap();
        let third = draft.add_candidate().unwrap();
        assert_eq!(draft.lanes[third].id(), "candidate-3");
        for lane in &draft.lanes {
            assert!(lane.id().is_ascii(), "expected ASCII ID: {}", lane.id());
        }
        let spec = draft.build_spec().unwrap();
        assert!(spec.lanes().contains_key("baseline"));
        assert!(spec.lanes().contains_key("candidate-2"));
        assert!(spec.lanes().contains_key("candidate-3"));
    }

    #[test]
    fn run_generations_reject_stale_results_and_confirm_cancellation() {
        use crate::lance::view_model::{LanceErrorKind, OperationPhase, OperationState};

        let mut operation = OperationState::default();
        let (stale, stale_token) = operation.begin().unwrap();
        let (current, current_token) = operation.begin().unwrap();
        assert!(stale_token.is_cancelled());
        assert!(!operation.succeed(stale));
        assert!(operation.cancel());
        assert!(current_token.is_cancelled());
        assert!(operation.fail(current, LanceErrorKind::Cancelled));
        assert_eq!(operation.phase(), OperationPhase::Cancelled);
        assert!(!operation.succeed(current));
    }

    #[test]
    fn hybrid_lanes_can_compare_rrf_linear_and_reranker_and_generate_code() {
        use sqlly_retrieval::codegen::{
            CodegenOutcome, RetrievalCodeLanguage, generate_retrieval_code,
        };

        let mut draft = SearchLabDraft::new(template()).unwrap();
        draft.full_text_fields = vec!["body".to_string()];
        assert!(!draft.lane_has_hybrid(0));
        assert_eq!(
            draft.set_lane_fusion_linear(0, "0.7"),
            Err(LabValidation::HybridUnavailable)
        );

        let query_draft = super::super::lab_inputs_model::QueryDraft {
            mode: super::super::lab_inputs_model::LabQueryMode::Hybrid,
            text: "refund policy".into(),
            fts_field: Some("body".into()),
            vector_json: "[0.0, 1.0]".into(),
            ..Default::default()
        };
        let hybrid_id = draft.add_query(&query_draft).unwrap();
        let rerank_lane = draft.add_candidate().unwrap();

        // Lane 0 (baseline): RRF k = 30
        draft.set_lane_fusion_rrf(0, "30").unwrap();
        // Lane 1 (candidate-1): Linear vector_weight = 0.75
        draft.set_lane_fusion_linear(1, "0.75").unwrap();
        // Lane 2 (candidate-2): Linear 0.6 + Cohere reranker metadata
        draft.set_lane_fusion_linear(rerank_lane, "0.6").unwrap();
        let meta = parse_lane_reranker(
            Some("cohere"),
            "rerank-v3.5",
            "https://api.cohere.com/v2/rerank",
            "5",
        )
        .unwrap();
        draft.set_lane_reranker(rerank_lane, meta.clone()).unwrap();

        let s0 = draft.lane_hybrid_settings(0).unwrap();
        assert_eq!(s0.fusion_strategy, HybridFusionStrategy::Rrf);
        assert_eq!(s0.rank_constant, 30);
        assert_eq!(s0.reranker, None);

        let s1 = draft.lane_hybrid_settings(1).unwrap();
        assert_eq!(s1.fusion_strategy, HybridFusionStrategy::Linear);
        assert!((s1.linear_weight - 0.75).abs() < 1e-6);
        assert_eq!(s1.reranker, None);

        let s2 = draft.lane_hybrid_settings(rerank_lane).unwrap();
        assert_eq!(s2.fusion_strategy, HybridFusionStrategy::Linear);
        assert!((s2.linear_weight - 0.6).abs() < 1e-6);
        assert_eq!(s2.reranker, meta);

        // Invalid values are rejected cleanly
        assert_eq!(
            draft.set_lane_fusion_rrf(0, "0"),
            Err(LabValidation::RankConstant)
        );
        assert_eq!(
            draft.set_lane_fusion_linear(1, "1.5"),
            Err(LabValidation::LinearWeight)
        );
        assert!(matches!(
            parse_lane_reranker(Some("cohere"), "", "", ""),
            Err(LabValidation::Reranker(_))
        ));
        assert!(matches!(
            parse_lane_reranker(Some("cohere"), "rerank-v3.5", "", "0"),
            Err(LabValidation::Reranker(_))
        ));

        // Generated Python & TypeScript code reflects Linear weighting & Reranker metadata
        let spec = draft.build_spec().unwrap();
        let cfg = &spec.lanes()["candidate-2"].configs()[&hybrid_id];
        for lang in [
            RetrievalCodeLanguage::Python,
            RetrievalCodeLanguage::TypeScript,
        ] {
            let outcome = generate_retrieval_code(lang, cfg, spec.resolved_dataset()).unwrap();
            let CodegenOutcome::Generated(generated) = outcome else {
                panic!("expected generated code for {lang:?}");
            };
            assert!(
                generated.code.contains("0.6"),
                "{lang:?} code should include linear weight:\n{}",
                generated.code
            );
            assert!(
                generated.code.contains("rerank-v3.5"),
                "{lang:?} code should include reranker model:\n{}",
                generated.code
            );
        }
    }
}
