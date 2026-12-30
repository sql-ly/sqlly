//! Pure state and derived rows for the Index Autopsy panel: the sweep form,
//! its validation, and the report-to-row shaping the grids and the Pareto
//! chart render from. Nothing here touches GPUI.

use sqlly_lance::DistanceMetric;
use sqlly_lance::ddl::{CatalogPreview, IndexBuildSpec};
use sqlly_retrieval::{LatencyMeasurement, MetricStatus};
use sqlly_services::index_lab::{
    AnnSweepParameters, AttemptStatus, ConfigurationOutcome, ConfigurationReport, FrontierPolicy,
    IndexLabConfiguration, IndexLabMode, IndexLabReport, LatencyPolicy, MAX_CONFIGURATIONS,
    MAX_QUERY_SET_SIZE, MAX_REPETITIONS, QueryBenchmark, QueryBenchmarkStatus, QueryCounts,
    SearchAttempt, StatSource,
};
use sqlly_services::index_lab_queries::{
    BenchmarkSampleIssueKind, BenchmarkSampleRequest, IndexLabQueryRequest, MAX_SAMPLE_CANDIDATES,
    MAX_SAMPLE_ROWS, MAX_SAMPLED_VECTOR_COMPONENTS, PreparedIndexLab,
};

use crate::lance::lab_backend::{IndexCandidate, LabSchema};
use crate::lance::view_model::SearchVectorColumn;

pub const NPROBES_SWEEP: [u32; 5] = [1, 2, 4, 8, 16];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnnLaneParameter {
    Nprobes,
    RefineFactor,
    Ef,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnnLaneDraft {
    /// Stable row identity; also the configuration ID until the lane is named.
    pub id: String,
    /// The user's own name for the lane; blank keeps the built-in one.
    pub name: String,
    pub nprobes: String,
    pub refine_factor: String,
    pub ef: String,
}

impl AnnLaneDraft {
    pub fn current() -> Self {
        Self {
            id: "ann_current".into(),
            name: String::new(),
            nprobes: String::new(),
            refine_factor: String::new(),
            ef: String::new(),
        }
    }

    pub fn nprobes_lane(nprobes: u32) -> Self {
        Self {
            id: format!("ann_nprobes_{nprobes}"),
            name: String::new(),
            nprobes: nprobes.to_string(),
            refine_factor: String::new(),
            ef: String::new(),
        }
    }

    /// The ID this lane runs and reports under: its name when it has one.
    pub fn configuration_id(&self) -> &str {
        match self.name.trim() {
            "" => self.id.trim(),
            name => name,
        }
    }

    fn parameters(&self) -> Result<AnnSweepParameters, AnnLaneParameter> {
        let parse = |param: AnnLaneParameter, raw: &str| match raw.trim() {
            "" => Ok(None),
            value => value
                .parse::<u32>()
                .ok()
                .filter(|parsed| *parsed > 0)
                .map(Some)
                .ok_or(param),
        };
        Ok(AnnSweepParameters {
            nprobes: parse(AnnLaneParameter::Nprobes, &self.nprobes)?,
            refine_factor: parse(AnnLaneParameter::RefineFactor, &self.refine_factor)?,
            ef: parse(AnnLaneParameter::Ef, &self.ef)?,
            fast_search: false,
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct IndexLabForm {
    pub vector_column: Option<String>,
    pub id_column: Option<String>,
    pub metric: DistanceMetric,
    pub top_k: String,
    pub filter: String,
    pub prefilter: bool,
    pub query_budget: String,
    pub candidate_budget: String,
    pub row_budget: String,
    pub seed: String,
    pub repetitions: String,
    pub lanes: Vec<AnnLaneDraft>,
    pub exact_scan_consent: bool,
}

impl Default for IndexLabForm {
    fn default() -> Self {
        Self {
            vector_column: None,
            id_column: None,
            metric: DistanceMetric::L2,
            top_k: "10".into(),
            filter: String::new(),
            prefilter: true,
            query_budget: "25".into(),
            candidate_budget: "128".into(),
            row_budget: "5000".into(),
            seed: "42".into(),
            repetitions: "3".into(),
            lanes: vec![AnnLaneDraft::current()],
            exact_scan_consent: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IndexLabValidation {
    VectorColumnRequired,
    IdColumnRequired,
    SameColumn,
    TopK,
    QueryBudget,
    CandidateBudget,
    RowBudget,
    BudgetOrder,
    SamplingTooLarge,
    Seed,
    Repetitions,
    LaneIdEmpty,
    LaneIdDuplicate(String),
    /// A name that would be shown as something other than what was typed.
    LaneNameReserved(String),
    LaneLimit,
    LaneParameter {
        lane: String,
        parameter: AnnLaneParameter,
    },
    ConsentRequired,
    NotPrepared,
    HistoricalCheckout,
}

impl IndexLabForm {
    pub fn set_schema(&mut self, schema: &LabSchema, preferred_id: Option<&str>) {
        if self.vector_column.as_ref().is_some_and(|selected| {
            schema
                .vector_columns
                .iter()
                .any(|column| &column.path == selected)
        }) {
            return;
        }
        self.vector_column = schema
            .vector_columns
            .first()
            .map(|column| column.path.clone());
        let id = preferred_id
            .filter(|id| schema.id_columns.contains(&id.to_string()))
            .or_else(|| schema.id_columns.first().map(String::as_str));
        self.id_column = id.map(ToOwned::to_owned);
    }

    pub fn selected_dimensions(&self, schema: &LabSchema) -> Option<usize> {
        let selected = self.vector_column.as_ref()?;
        schema
            .vector_columns
            .iter()
            .find(|column: &&SearchVectorColumn| &column.path == selected)
            .map(|column| column.dimensions)
    }

    pub fn add_nprobes_sweep(&mut self) -> usize {
        let mut added = 0;
        for nprobes in NPROBES_SWEEP {
            if self.lanes.len() >= MAX_CONFIGURATIONS - 1 {
                break;
            }
            let lane = AnnLaneDraft::nprobes_lane(nprobes);
            if self.lanes.iter().any(|existing| existing.id == lane.id) {
                continue;
            }
            self.lanes.push(lane);
            added += 1;
        }
        added
    }

    pub fn add_lane(&mut self) -> bool {
        if self.lanes.len() >= MAX_CONFIGURATIONS - 1 {
            return false;
        }
        let mut index = self.lanes.len() + 1;
        let id = loop {
            let candidate = format!("ann_lane_{index}");
            if !self.lanes.iter().any(|lane| lane.id == candidate) {
                break candidate;
            }
            index += 1;
        };
        self.lanes.push(AnnLaneDraft {
            id,
            name: String::new(),
            nprobes: String::new(),
            refine_factor: String::new(),
            ef: String::new(),
        });
        true
    }

    pub fn remove_lane(&mut self, id: &str) {
        self.lanes.retain(|lane| lane.id != id);
    }

    /// Cost shown before the user consents: exact reference scans, ANN
    /// searches, and the bounded rows the sampler may read.
    pub fn estimated_work(&self) -> Result<EstimatedWork, IndexLabValidation> {
        let queries = parse_bounded(&self.query_budget, 1, MAX_QUERY_SET_SIZE)
            .ok_or(IndexLabValidation::QueryBudget)?;
        let candidates = parse_bounded(&self.candidate_budget, 1, MAX_SAMPLE_CANDIDATES)
            .ok_or(IndexLabValidation::CandidateBudget)?;
        let rows = parse_bounded(&self.row_budget, 1, MAX_SAMPLE_ROWS)
            .ok_or(IndexLabValidation::RowBudget)?;
        if queries > candidates || candidates > rows {
            return Err(IndexLabValidation::BudgetOrder);
        }
        let repetitions = parse_bounded(&self.repetitions, 1, MAX_REPETITIONS)
            .ok_or(IndexLabValidation::Repetitions)?;
        Ok(EstimatedWork {
            sampled_queries: queries,
            exact_scans: queries * repetitions,
            ann_searches: queries * repetitions * self.lanes.len(),
            rows_read_at_most: rows,
        })
    }

    pub fn request(
        &self,
        table: &str,
        version: Option<u64>,
        schema: &LabSchema,
    ) -> Result<IndexLabQueryRequest, IndexLabValidation> {
        if version.is_some() {
            return Err(IndexLabValidation::HistoricalCheckout);
        }
        let Some(vector_column) = self.vector_column.clone() else {
            return Err(IndexLabValidation::VectorColumnRequired);
        };
        let Some(id_column) = self.id_column.clone() else {
            return Err(IndexLabValidation::IdColumnRequired);
        };
        if vector_column == id_column {
            return Err(IndexLabValidation::SameColumn);
        }
        let Some(dimensions) = self.selected_dimensions(schema) else {
            return Err(IndexLabValidation::VectorColumnRequired);
        };
        let work = self.estimated_work()?;
        let candidates = parse_bounded(&self.candidate_budget, 1, MAX_SAMPLE_CANDIDATES)
            .ok_or(IndexLabValidation::CandidateBudget)?;
        if candidates.saturating_mul(dimensions) > MAX_SAMPLED_VECTOR_COMPONENTS {
            return Err(IndexLabValidation::SamplingTooLarge);
        }
        let top_k =
            crate::lance::model::parse_top_k(&self.top_k).map_err(|_| IndexLabValidation::TopK)?;
        let seed = parse_u64(&self.seed).ok_or(IndexLabValidation::Seed)?;
        let repetitions = parse_bounded(&self.repetitions, 1, MAX_REPETITIONS)
            .ok_or(IndexLabValidation::Repetitions)?;
        let exact = IndexLabConfiguration::exact();
        let mut labels = vec![super::text::configuration_label(&exact.id).to_lowercase()];
        let mut configurations = vec![exact];
        for lane in &self.lanes {
            let id = lane.configuration_id();
            if id.is_empty() {
                return Err(IndexLabValidation::LaneIdEmpty);
            }
            let label = super::text::configuration_label(id);
            if !lane.name.trim().is_empty() && (label != id || id.contains('/')) {
                return Err(IndexLabValidation::LaneNameReserved(id.to_owned()));
            }
            // Lanes are told apart by what the results show, not by ID.
            let label = label.to_lowercase();
            if labels.contains(&label) {
                return Err(IndexLabValidation::LaneIdDuplicate(id.to_owned()));
            }
            labels.push(label);
            let ann = lane
                .parameters()
                .map_err(|parameter| IndexLabValidation::LaneParameter {
                    lane: id.to_owned(),
                    parameter,
                })?;
            configurations
                .push(IndexLabConfiguration::approximate(id.to_owned()).with_ann_parameters(ann));
        }
        if configurations.len() > MAX_CONFIGURATIONS {
            return Err(IndexLabValidation::LaneLimit);
        }
        let sample = BenchmarkSampleRequest::new(
            table,
            schema.resolved_version,
            vector_column,
            id_column,
            dimensions,
            parse_bounded(&self.row_budget, 1, MAX_SAMPLE_ROWS)
                .ok_or(IndexLabValidation::RowBudget)?,
            candidates,
            parse_bounded(&self.query_budget, 1, MAX_QUERY_SET_SIZE)
                .ok_or(IndexLabValidation::QueryBudget)?,
            seed,
        );
        let filter = self.filter.trim();
        let mut request = IndexLabQueryRequest {
            sample,
            filter: (!filter.is_empty()).then(|| filter.to_owned()),
            prefilter: self.prefilter,
            k: top_k,
            metric: self.metric,
            exact_scan_budget: sqlly_services::index_lab::ExactScanBudget {
                max_scans: work.exact_scans,
            },
            configurations,
            repetitions,
            latency_policy: LatencyPolicy::default(),
            frontier_policy: FrontierPolicy::default(),
        };
        request.latency_policy.min_p95_samples = request.latency_policy.min_p95_samples.max(2);
        Ok(request)
    }

    /// The exact reference scans need explicit consent; without it the run
    /// button explains what it would do and stays disabled.
    pub fn run_gate(&self, prepared: bool) -> Result<(), IndexLabValidation> {
        if !prepared {
            return Err(IndexLabValidation::NotPrepared);
        }
        if !self.exact_scan_consent {
            return Err(IndexLabValidation::ConsentRequired);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EstimatedWork {
    pub sampled_queries: usize,
    pub exact_scans: usize,
    pub ann_searches: usize,
    pub rows_read_at_most: usize,
}

fn parse_bounded(raw: &str, minimum: usize, maximum: usize) -> Option<usize> {
    crate::lance::view_support::parse_bounded_usize(raw, minimum, maximum).or_else(|| {
        crate::localization::parse_count(raw)
            .and_then(|value| usize::try_from(value).ok())
            .filter(|value| (minimum..=maximum).contains(value))
    })
}

fn parse_u64(raw: &str) -> Option<u64> {
    crate::lance::view_support::parse_bounded_u64(raw, 0, u64::MAX)
}

#[derive(Debug, Clone, PartialEq)]
pub struct ConfigurationRow {
    pub id: String,
    pub mode: IndexLabMode,
    pub tuning: String,
    pub outcome: ConfigurationOutcome,
    pub recall: Option<f64>,
    pub recall_status: MetricStatus,
    pub p50_ms: Option<f64>,
    pub p95_ms: Option<f64>,
    pub measured_samples: usize,
    pub counts: QueryCounts,
    pub pareto: Option<bool>,
    pub dominated_by: Vec<String>,
    pub exclusion: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct QueryRow {
    pub query_id: String,
    pub status: QueryBenchmarkStatus,
    pub detail: Option<String>,
    pub recall: Option<f64>,
    pub recall_status: MetricStatus,
    pub missed_ids: Vec<String>,
    pub caveats: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AttemptRow {
    pub repetition: usize,
    pub status: AttemptStatus,
    pub latency_ms: Option<f64>,
    pub execution: Option<&'static str>,
    pub engine_source: StatSource,
    pub raw_plan: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ChartPoint {
    pub id: String,
    pub recall: f64,
    pub latency_ms: f64,
    pub pareto: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SampleIssueRow {
    pub row_offset: usize,
    pub stable_id: String,
    pub kind: BenchmarkSampleIssueKind,
}

pub fn tuning_text(configuration: &IndexLabConfiguration) -> String {
    let mut parts = Vec::new();
    if let Some(nprobes) = configuration.ann.nprobes {
        parts.push(format!("nprobes={nprobes}"));
    }
    if let Some(refine) = configuration.ann.refine_factor {
        parts.push(format!("refine={refine}"));
    }
    if let Some(ef) = configuration.ann.ef {
        parts.push(format!("ef={ef}"));
    }
    if configuration.ann.fast_search {
        parts.push("fast_search".to_owned());
    }
    parts.join(" ")
}

pub fn nanos_to_ms(nanos: f64) -> f64 {
    nanos / 1_000_000.0
}

pub fn configuration_rows(report: &IndexLabReport) -> Vec<ConfigurationRow> {
    report
        .configurations
        .iter()
        .map(|configuration| {
            let frontier = report
                .frontier
                .iter()
                .find(|entry| entry.configuration_id == configuration.configuration.id);
            ConfigurationRow {
                id: configuration.configuration.id.clone(),
                mode: configuration.configuration.mode,
                tuning: tuning_text(&configuration.configuration),
                outcome: configuration.outcome,
                recall: configuration.recall_at_k.value,
                recall_status: configuration.recall_at_k.status,
                p50_ms: configuration.latency.p50_nanos.value.map(nanos_to_ms),
                p95_ms: configuration.latency.p95_nanos.value.map(nanos_to_ms),
                measured_samples: configuration.latency.measured_sample_count,
                counts: configuration.counts.clone(),
                pareto: frontier.map(|entry| entry.included && entry.pareto_optimal),
                dominated_by: frontier
                    .map(|entry| entry.dominated_by.clone())
                    .unwrap_or_default(),
                exclusion: frontier.and_then(|entry| entry.exclusion_reason.clone()),
            }
        })
        .collect()
}

/// One row per sampled query, the problem queries (see
/// `query_needs_attention`) first and otherwise in sampled order, so the
/// rows worth reading are a prefix of the list.
pub fn query_rows(configuration: &ConfigurationReport) -> Vec<QueryRow> {
    let mut rows: Vec<QueryRow> = configuration
        .queries
        .iter()
        .map(|query| QueryRow {
            query_id: query.query_id.clone(),
            status: query.status,
            detail: query.detail.clone(),
            recall: query.recall_at_k.value,
            recall_status: query.recall_at_k.status,
            missed_ids: query.missed_ids.clone(),
            caveats: query.caveats.clone(),
        })
        .collect();
    rows.sort_by_key(|row| !query_needs_attention(row));
    rows
}

/// A query worth a look: it did not succeed, or it missed records the
/// exact search found.
pub fn query_needs_attention(row: &QueryRow) -> bool {
    row.status != QueryBenchmarkStatus::Succeeded
        || !row.missed_ids.is_empty()
        || row.recall.is_some_and(|recall| recall < 1.0)
}

/// How many leading rows of `query_rows` need attention.
pub fn problem_query_count(rows: &[QueryRow]) -> usize {
    rows.iter()
        .take_while(|row| query_needs_attention(row))
        .count()
}

pub fn attempt_rows(query: &QueryBenchmark) -> Vec<AttemptRow> {
    query
        .attempts
        .iter()
        .map(|attempt: &SearchAttempt| AttemptRow {
            repetition: attempt.repetition,
            status: attempt.status,
            latency_ms: attempt
                .latency
                .as_ref()
                .map(|latency: &LatencyMeasurement| nanos_to_ms(latency.nanos as f64)),
            execution: attempt.observed_execution.map(|execution| match execution {
                sqlly_lance::SearchExecution::Exact => "exact",
                sqlly_lance::SearchExecution::Ann => "ann",
                sqlly_lance::SearchExecution::FullText => "full_text",
                sqlly_lance::SearchExecution::HybridRrf => "hybrid_rrf",
                sqlly_lance::SearchExecution::Unknown => "unknown",
            }),
            engine_source: attempt.engine_source,
            raw_plan: attempt.raw_engine_plan.clone(),
            error: attempt.error.clone(),
        })
        .collect()
}

pub fn chart_points(report: &IndexLabReport) -> Vec<ChartPoint> {
    report
        .frontier
        .iter()
        .filter(|entry| entry.included)
        .filter_map(|entry| {
            let configuration = report.configuration(&entry.configuration_id)?;
            let recall = configuration.recall_at_k.value?;
            let latency = configuration.latency.p50_nanos.value?;
            Some(ChartPoint {
                id: entry.configuration_id.clone(),
                recall,
                latency_ms: nanos_to_ms(latency),
                pareto: entry.pareto_optimal,
            })
        })
        .collect()
}

/// The one-line answer to "is the ANN index worth it here?": the best ANN
/// configuration (highest recall, then fastest p50) against exact search.
#[derive(Debug, Clone, PartialEq)]
pub struct AnnVerdict {
    pub configuration: String,
    /// ANN p50 minus exact p50; negative when ANN is faster.
    pub p50_delta_ms: f64,
    /// Exact recall@K minus ANN recall@K, never below zero.
    pub recall_loss: f64,
    pub k: usize,
}

/// Which verdict line an [`AnnVerdict`] reads as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerdictCase {
    SlowerLossless,
    SlowerLossy,
    FasterLossless,
    FasterLossy,
}

impl AnnVerdict {
    /// Recall differences below this read as "no recall loss".
    const RECALL_EPSILON: f64 = 0.0005;

    pub fn case(&self) -> VerdictCase {
        let slower = self.p50_delta_ms > 0.0;
        let lossless = self.recall_loss < Self::RECALL_EPSILON;
        match (slower, lossless) {
            (true, true) => VerdictCase::SlowerLossless,
            (true, false) => VerdictCase::SlowerLossy,
            (false, true) => VerdictCase::FasterLossless,
            (false, false) => VerdictCase::FasterLossy,
        }
    }

    pub fn delta_text(&self) -> String {
        crate::lance::view_support::ms_text(self.p50_delta_ms.abs())
    }

    pub fn loss_text(&self) -> String {
        crate::localization::decimal(self.recall_loss, super::grids::RECALL_DECIMALS)
    }
}

/// Good when ANN is faster at full recall; a warning when it loses
/// recall; neutral facts when it only costs time.
pub fn verdict_tone(case: VerdictCase) -> crate::lance::view_support::VerdictTone {
    use crate::lance::view_support::VerdictTone;
    match case {
        VerdictCase::FasterLossless => VerdictTone::Good,
        VerdictCase::SlowerLossless => VerdictTone::Neutral,
        VerdictCase::SlowerLossy | VerdictCase::FasterLossy => VerdictTone::Warning,
    }
}

pub fn ann_verdict(report: &IndexLabReport) -> Option<AnnVerdict> {
    let measured = |configuration: &&ConfigurationReport| {
        configuration.outcome == ConfigurationOutcome::Completed
            && configuration.recall_at_k.value.is_some_and(f64::is_finite)
            && configuration
                .latency
                .p50_nanos
                .value
                .is_some_and(f64::is_finite)
    };
    let values = |configuration: &ConfigurationReport| {
        (
            configuration.recall_at_k.value.unwrap_or_default(),
            nanos_to_ms(configuration.latency.p50_nanos.value.unwrap_or_default()),
        )
    };
    let exact = report
        .configurations
        .iter()
        .filter(measured)
        .find(|configuration| configuration.configuration.mode == IndexLabMode::Exact)?;
    let ann = report
        .configurations
        .iter()
        .filter(measured)
        .filter(|configuration| configuration.configuration.mode == IndexLabMode::Approximate)
        .max_by(|left, right| {
            let (left_recall, left_ms) = values(left);
            let (right_recall, right_ms) = values(right);
            left_recall
                .total_cmp(&right_recall)
                .then(right_ms.total_cmp(&left_ms))
        })?;
    let (exact_recall, exact_ms) = values(exact);
    let (ann_recall, ann_ms) = values(ann);
    Some(AnnVerdict {
        configuration: ann.configuration.id.clone(),
        p50_delta_ms: ann_ms - exact_ms,
        recall_loss: (exact_recall - ann_recall).max(0.0),
        k: report.target.k,
    })
}

/// Latency axis of the Pareto chart: base-10 log scale fitted to the plotted
/// points, so a 0.3 ms scan and a 40 ms scan both stay legible.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ChartScale {
    pub min_log: f64,
    pub max_log: f64,
}

impl ChartScale {
    pub const EMPTY: Self = Self {
        min_log: 0.0,
        max_log: 1.0,
    };

    pub fn fit(points: &[ChartPoint]) -> Self {
        let logs = points
            .iter()
            .map(|point| point.latency_ms)
            .filter(|latency| latency.is_finite() && *latency > 0.0)
            .map(f64::log10);
        let min = logs.clone().fold(f64::INFINITY, f64::min);
        let max = logs.fold(f64::NEG_INFINITY, f64::max);
        if !min.is_finite() || !max.is_finite() {
            return Self::EMPTY;
        }
        // A log axis stretched over a few percent makes 6.5 ms against
        // 7.8 ms look like opposite ends of the scale: span at least a
        // factor of two, centred on the data.
        if max - min >= Self::MIN_SPAN_LOG {
            return Self {
                min_log: min,
                max_log: max,
            };
        }
        let middle = (min + max) / 2.0;
        let half = Self::MIN_SPAN_LOG / 2.0;
        Self {
            min_log: middle - half,
            max_log: middle + half,
        }
    }

    /// `log10(2)`: the narrowest latency range the axis shows.
    pub const MIN_SPAN_LOG: f64 = std::f64::consts::LOG10_2;

    /// Horizontal position in `0..1`, or `None` for a latency that cannot be
    /// placed on a log axis.
    pub fn x(&self, latency_ms: f64) -> Option<f64> {
        if !latency_ms.is_finite() || latency_ms <= 0.0 {
            return None;
        }
        Some(((latency_ms.log10() - self.min_log) / (self.max_log - self.min_log)).clamp(0.0, 1.0))
    }

    pub fn latency_at(&self, x: f64) -> f64 {
        10f64.powf(self.min_log + x.clamp(0.0, 1.0) * (self.max_log - self.min_log))
    }
}

/// Recall axis of the Pareto chart, fitted to the plotted recalls (in
/// 0.05 steps) so configurations at 0.98 and 1.00 do not share one pixel
/// row, but never narrower than [`RecallScale::MIN_SPAN`] and never outside
/// 0..1. The chart labels the axis as zoomed whenever it is not 0..1.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RecallScale {
    pub low: f64,
    pub high: f64,
}

impl RecallScale {
    pub const FULL: Self = Self {
        low: 0.0,
        high: 1.0,
    };
    pub const MIN_SPAN: f64 = 0.1;

    pub fn fit(points: &[ChartPoint]) -> Self {
        let recalls = points
            .iter()
            .map(|point| point.recall)
            .filter(|recall| recall.is_finite())
            .map(|recall| recall.clamp(0.0, 1.0));
        let min = recalls.clone().fold(f64::INFINITY, f64::min);
        let max = recalls.fold(f64::NEG_INFINITY, f64::max);
        if !min.is_finite() || !max.is_finite() {
            return Self::FULL;
        }
        let mut low = (min * 20.0).floor() / 20.0;
        let mut high = (max * 20.0).ceil() / 20.0;
        if high - low < Self::MIN_SPAN {
            high = (low + Self::MIN_SPAN).min(1.0).max(high);
            low = (high - Self::MIN_SPAN).max(0.0);
        }
        Self {
            low: low.max(0.0),
            high: high.min(1.0),
        }
    }

    pub fn is_full(&self) -> bool {
        self.low <= 0.0 && self.high >= 1.0
    }

    /// The one recall every plotted configuration reached (equal to three
    /// decimals), or `None` when they differ, a recall is missing, or
    /// there is nothing to plot. A recall axis then carries no
    /// information: the chart draws latency alone and says why.
    pub fn uniform(points: &[ChartPoint]) -> Option<f64> {
        let first = points.first()?.recall;
        if !first.is_finite() {
            return None;
        }
        points
            .iter()
            .all(|point| point.recall.is_finite() && (point.recall - first).abs() < 0.0005)
            .then_some(first.clamp(0.0, 1.0))
    }

    /// Vertical position in `0..1` (0 = bottom).
    pub fn y(&self, recall: f64) -> f64 {
        let recall = if recall.is_finite() { recall } else { 0.0 };
        ((recall - self.low) / (self.high - self.low)).clamp(0.0, 1.0)
    }

    pub fn recall_at(&self, t: f64) -> f64 {
        self.low + t.clamp(0.0, 1.0) * (self.high - self.low)
    }
}

pub fn sample_issues(sample: &PreparedIndexLab) -> Vec<SampleIssueRow> {
    sample
        .sample
        .issues
        .iter()
        .map(|issue| SampleIssueRow {
            row_offset: issue.row_offset,
            stable_id: issue.stable_id.clone(),
            kind: issue.kind,
        })
        .collect()
}

pub fn selected_query<'a>(
    report: &'a IndexLabReport,
    configuration_id: &str,
    query_id: &str,
) -> Option<&'a QueryBenchmark> {
    report
        .configuration(configuration_id)?
        .queries
        .iter()
        .find(|query| query.query_id == query_id)
}

/// Vector index family built on the disposable copy during a rehearsal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[allow(clippy::enum_variant_names)]
pub enum RehearsalIndexFamily {
    #[default]
    IvfFlat,
    IvfPq,
    IvfSq,
    IvfHnswSq,
    IvfHnswPq,
}

impl RehearsalIndexFamily {
    pub const ALL: [Self; 5] = [
        Self::IvfFlat,
        Self::IvfPq,
        Self::IvfSq,
        Self::IvfHnswSq,
        Self::IvfHnswPq,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::IvfFlat => "IVF_FLAT",
            Self::IvfPq => "IVF_PQ",
            Self::IvfSq => "IVF_SQ",
            Self::IvfHnswSq => "IVF_HNSW_SQ",
            Self::IvfHnswPq => "IVF_HNSW_PQ",
        }
    }

    pub fn index(self) -> usize {
        Self::ALL.iter().position(|f| *f == self).unwrap_or(0)
    }

    pub fn from_index(index: usize) -> Option<Self> {
        Self::ALL.get(index).copied()
    }

    pub fn uses_sub_vectors(self) -> bool {
        matches!(self, Self::IvfPq | Self::IvfHnswPq)
    }

    pub fn uses_hnsw(self) -> bool {
        matches!(self, Self::IvfHnswSq | Self::IvfHnswPq)
    }
}

/// Candidate index built on the disposable copy during a rehearsal.
#[derive(Debug, Clone, PartialEq)]
pub struct RehearsalForm {
    pub family: RehearsalIndexFamily,
    pub num_partitions: String,
    pub sub_vectors: String,
    pub hnsw_m: String,
    pub ef_construction: String,
    pub metric: DistanceMetric,
    pub index_name: String,
    pub copy_limit_mib: String,
}

impl Default for RehearsalForm {
    fn default() -> Self {
        Self {
            family: RehearsalIndexFamily::IvfFlat,
            num_partitions: "16".into(),
            sub_vectors: "16".into(),
            hnsw_m: "20".into(),
            ef_construction: "300".into(),
            metric: DistanceMetric::L2,
            index_name: String::new(),
            copy_limit_mib: "2048".into(),
        }
    }
}

impl RehearsalForm {
    pub const MAX_PARTITIONS: u32 = 1024;
    pub const MAX_COPY_MIB: u64 = 16 * 1024;

    pub fn candidate(&self, column: &str) -> Result<IndexCandidate, RehearsalValidation> {
        let num_partitions = self
            .num_partitions
            .trim()
            .parse::<u32>()
            .ok()
            .filter(|value| (1..=Self::MAX_PARTITIONS).contains(value))
            .ok_or(RehearsalValidation::Partitions)?;
        let name = self.index_name.trim();
        if name.len() > 128
            || !name.chars().all(|character| {
                character.is_ascii_alphanumeric() || character == '_' || character == '-'
            })
        {
            return Err(RehearsalValidation::IndexName);
        }
        let num_sub_vectors = self
            .sub_vectors
            .trim()
            .parse::<u32>()
            .ok()
            .filter(|v| *v >= 1)
            .unwrap_or(16);
        let m = self
            .hnsw_m
            .trim()
            .parse::<u32>()
            .ok()
            .filter(|v| *v >= 2)
            .unwrap_or(20);
        let ef_construction = self
            .ef_construction
            .trim()
            .parse::<u32>()
            .ok()
            .filter(|v| *v >= 1)
            .unwrap_or(300);
        let spec = match self.family {
            RehearsalIndexFamily::IvfFlat => IndexBuildSpec::IvfFlat {
                num_partitions,
                metric: self.metric,
            },
            RehearsalIndexFamily::IvfPq => IndexBuildSpec::IvfPq {
                num_partitions,
                num_sub_vectors,
                num_bits: 8,
                metric: self.metric,
            },
            RehearsalIndexFamily::IvfSq => IndexBuildSpec::IvfSq {
                num_partitions,
                metric: self.metric,
            },
            RehearsalIndexFamily::IvfHnswSq => IndexBuildSpec::IvfHnswSq {
                num_partitions,
                m,
                ef_construction,
                metric: self.metric,
            },
            RehearsalIndexFamily::IvfHnswPq => IndexBuildSpec::IvfHnswPq {
                num_partitions,
                num_sub_vectors,
                m,
                ef_construction,
                metric: self.metric,
            },
        };
        Ok(IndexCandidate {
            column: column.into(),
            name: (!name.is_empty()).then(|| name.to_owned()),
            spec,
        })
    }

    pub fn max_copy_bytes(&self) -> Result<u64, RehearsalValidation> {
        self.copy_limit_mib
            .trim()
            .parse::<u64>()
            .ok()
            .filter(|value| (1..=Self::MAX_COPY_MIB).contains(value))
            .map(|mib| mib * 1024 * 1024)
            .ok_or(RehearsalValidation::CopyLimit)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RehearsalValidation {
    Partitions,
    IndexName,
    CopyLimit,
}

/// Gate for building the rehearsed candidate on the real dataset. The user
/// must type the operation hash and grant an approval that is consumed by the
/// commit, so a second click cannot repeat the write.
#[derive(Debug, Clone, PartialEq)]
pub struct ApplyReview {
    pub preview: CatalogPreview,
    pub typed_confirmation: String,
    pub one_time_approval: bool,
}

impl ApplyReview {
    pub fn new(preview: CatalogPreview) -> Self {
        Self {
            preview,
            typed_confirmation: String::new(),
            one_time_approval: false,
        }
    }

    pub fn confirmation_matches(&self) -> bool {
        self.typed_confirmation.trim() == self.preview.operation_hash
    }

    pub fn can_commit(&self) -> bool {
        self.confirmation_matches() && self.one_time_approval
    }
}

#[cfg(test)]
#[path = "index_lab_model_tests.rs"]
pub(super) mod tests;
