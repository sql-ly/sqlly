#![cfg(not(target_arch = "wasm32"))]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use chrono::{DateTime, Utc};
use futures::TryStreamExt;
use serde::{Deserialize, Serialize};
use sqlly_core::CellValue;
use sqlly_lance::{
    BackendKind, CancellationToken, DistanceMetric, FilterSemantics, LanceAdapter, LanceError,
    MAX_SEARCH_K, RecordBatch, SdkVersions, SearchExecution, SearchMode, SearchProvenance,
    SearchRequest,
};
use sqlly_retrieval::{
    LatencyMeasurement, LatencyPercentile, MetricStatus, WarmState, type_7_percentile,
};
use thiserror::Error;

mod candidates;
mod estimates;
mod fragments;
mod objective;
mod plan;
mod run;

pub use candidates::*;
pub use estimates::*;
pub use fragments::*;
pub use objective::*;
pub use plan::*;
pub use run::{compare_frontier, run_index_lab};

pub const INDEX_LAB_SCHEMA_VERSION: u32 = 1;
pub const MAX_QUERY_SET_SIZE: usize = 256;
pub const MAX_CONFIGURATIONS: usize = 32;
pub const MAX_REPETITIONS: usize = 20;
pub const DEFAULT_REPETITIONS: usize = 3;
pub const DEFAULT_MIN_P50_SAMPLES: usize = 3;
pub const DEFAULT_MIN_P95_SAMPLES: usize = 20;

#[derive(Debug, Error)]
pub enum IndexLabError {
    #[error("invalid index benchmark input: {0}")]
    InvalidInput(String),
    #[error("could not resolve the index benchmark table: {0}")]
    Resolve(#[source] LanceError),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StatSource {
    Engine,
    Environment,
    Measured,
    Derived,
    FixtureDeclared,
    NotAvailable,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourcedMetric<T> {
    pub status: MetricStatus,
    pub value: Option<T>,
    pub source: StatSource,
    pub reason: Option<String>,
    pub caveats: Vec<String>,
}

impl<T> SourcedMetric<T> {
    pub fn available(value: T, source: StatSource) -> Self {
        Self {
            status: MetricStatus::Available,
            value: Some(value),
            source,
            reason: None,
            caveats: Vec::new(),
        }
    }

    pub fn not_applicable(reason: impl Into<String>) -> Self {
        Self {
            status: MetricStatus::NotApplicable,
            value: None,
            source: StatSource::NotAvailable,
            reason: Some(reason.into()),
            caveats: Vec::new(),
        }
    }

    pub fn with_caveat(mut self, caveat: impl Into<String>) -> Self {
        self.caveats.push(caveat.into());
        self
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BenchmarkQuery {
    pub id: String,
    pub vector: Vec<f32>,
}

impl BenchmarkQuery {
    pub fn new(id: impl Into<String>, vector: Vec<f32>) -> Self {
        Self {
            id: id.into(),
            vector,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SeededQuerySet {
    pub seed: u64,
    pub candidate_count: usize,
    pub max_queries: usize,
    pub queries: Vec<BenchmarkQuery>,
}

impl SeededQuerySet {
    pub fn from_candidates(
        candidates: Vec<BenchmarkQuery>,
        seed: u64,
        max_queries: usize,
    ) -> Result<Self, IndexLabError> {
        Self::from_candidate_slice(&candidates, seed, max_queries)
    }

    pub fn from_candidate_slice(
        candidates: &[BenchmarkQuery],
        seed: u64,
        max_queries: usize,
    ) -> Result<Self, IndexLabError> {
        if candidates.is_empty() {
            return Err(IndexLabError::InvalidInput(
                "the query candidate set must not be empty".into(),
            ));
        }
        validate_query_limit(max_queries)?;
        let mut seen = BTreeSet::new();
        for query in candidates {
            validate_query(query)?;
            if !seen.insert(&query.id) {
                return Err(IndexLabError::InvalidInput(format!(
                    "duplicate query ID `{}`",
                    query.id
                )));
            }
        }

        let candidate_count = candidates.len();
        let selected = max_queries.min(candidate_count);
        let mut indices: Vec<usize> = (0..candidate_count).collect();
        let mut random = SplitMix64(seed);
        for index in 0..selected {
            let remaining = candidate_count - index;
            let swap_with = index + random.next_index(remaining);
            indices.swap(index, swap_with);
        }
        let queries = indices
            .into_iter()
            .take(selected)
            .map(|index| candidates[index].clone())
            .collect();
        Ok(Self {
            seed,
            candidate_count,
            max_queries,
            queries,
        })
    }

    fn validate(&self) -> Result<(), IndexLabError> {
        validate_query_limit(self.max_queries)?;
        if self.queries.is_empty() {
            return Err(IndexLabError::InvalidInput(
                "the selected query set must not be empty".into(),
            ));
        }
        if self.queries.len() > self.max_queries || self.queries.len() > self.candidate_count {
            return Err(IndexLabError::InvalidInput(
                "the selected query set exceeds its declared bounds".into(),
            ));
        }
        let mut seen = BTreeSet::new();
        for query in &self.queries {
            validate_query(query)?;
            if !seen.insert(&query.id) {
                return Err(IndexLabError::InvalidInput(format!(
                    "duplicate selected query ID `{}`",
                    query.id
                )));
            }
        }
        Ok(())
    }
}

struct SplitMix64(u64);

impl SplitMix64 {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut value = self.0;
        value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        value ^ (value >> 31)
    }

    fn next_index(&mut self, upper_exclusive: usize) -> usize {
        let upper = upper_exclusive as u128;
        ((self.next() as u128 * upper) >> 64) as usize
    }
}

fn validate_query_limit(max_queries: usize) -> Result<(), IndexLabError> {
    if max_queries == 0 || max_queries > MAX_QUERY_SET_SIZE {
        return Err(IndexLabError::InvalidInput(format!(
            "max_queries must be in 1..={MAX_QUERY_SET_SIZE}"
        )));
    }
    Ok(())
}

fn validate_query(query: &BenchmarkQuery) -> Result<(), IndexLabError> {
    if query.id.trim().is_empty() {
        return Err(IndexLabError::InvalidInput(
            "query IDs must not be empty".into(),
        ));
    }
    if query.vector.is_empty() {
        return Err(IndexLabError::InvalidInput(format!(
            "query `{}` has an empty vector",
            query.id
        )));
    }
    if query.vector.iter().any(|value| !value.is_finite()) {
        return Err(IndexLabError::InvalidInput(format!(
            "query `{}` contains a non-finite vector component",
            query.id
        )));
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IndexLabMode {
    Exact,
    #[default]
    Approximate,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AnnSweepParameters {
    pub nprobes: Option<u32>,
    pub refine_factor: Option<u32>,
    pub ef: Option<u32>,
    pub fast_search: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IndexLabConfiguration {
    pub id: String,
    pub mode: IndexLabMode,
    pub ann: AnnSweepParameters,
}

impl IndexLabConfiguration {
    pub fn exact() -> Self {
        Self {
            id: "exact".into(),
            mode: IndexLabMode::Exact,
            ann: AnnSweepParameters::default(),
        }
    }

    pub fn current_ann() -> Self {
        Self::approximate("ann_current")
    }

    pub fn approximate(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            mode: IndexLabMode::Approximate,
            ann: AnnSweepParameters::default(),
        }
    }

    pub fn with_ann_parameters(mut self, ann: AnnSweepParameters) -> Self {
        self.ann = ann;
        self
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExactScanBudget {
    pub max_scans: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PercentileMethod {
    Type7,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LatencyPolicy {
    pub min_p50_samples: usize,
    pub min_p95_samples: usize,
    pub method: PercentileMethod,
}

impl Default for LatencyPolicy {
    fn default() -> Self {
        Self {
            min_p50_samples: DEFAULT_MIN_P50_SAMPLES,
            min_p95_samples: DEFAULT_MIN_P95_SAMPLES,
            method: PercentileMethod::Type7,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FrontierPolicy {
    pub latency_percentile: LatencyPercentile,
}

impl Default for FrontierPolicy {
    fn default() -> Self {
        Self {
            latency_percentile: LatencyPercentile::P50,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IndexLabRequest {
    pub table: String,
    pub version: Option<u64>,
    pub vector_column: String,
    pub id_column: String,
    pub filter: Option<String>,
    pub prefilter: bool,
    pub k: usize,
    pub metric: DistanceMetric,
    pub query_set: SeededQuerySet,
    pub exact_scan_budget: ExactScanBudget,
    pub configurations: Vec<IndexLabConfiguration>,
    pub repetitions: usize,
    pub latency_policy: LatencyPolicy,
    pub frontier_policy: FrontierPolicy,
}

impl IndexLabRequest {
    pub fn new(
        table: impl Into<String>,
        vector_column: impl Into<String>,
        id_column: impl Into<String>,
        query_set: SeededQuerySet,
    ) -> Self {
        let max_scans = query_set.queries.len() * DEFAULT_REPETITIONS;
        Self {
            table: table.into(),
            version: None,
            vector_column: vector_column.into(),
            id_column: id_column.into(),
            filter: None,
            prefilter: true,
            k: 10,
            metric: DistanceMetric::L2,
            query_set,
            exact_scan_budget: ExactScanBudget { max_scans },
            configurations: vec![
                IndexLabConfiguration::exact(),
                IndexLabConfiguration::current_ann(),
            ],
            repetitions: DEFAULT_REPETITIONS,
            latency_policy: LatencyPolicy::default(),
            frontier_policy: FrontierPolicy::default(),
        }
    }

    fn validate(&self) -> Result<(), IndexLabError> {
        for (name, value) in [
            ("table", &self.table),
            ("vector_column", &self.vector_column),
            ("id_column", &self.id_column),
        ] {
            if value.trim().is_empty() {
                return Err(IndexLabError::InvalidInput(format!(
                    "{name} must not be empty"
                )));
            }
        }
        if self.version == Some(0) {
            return Err(IndexLabError::InvalidInput(
                "dataset versions start at 1".into(),
            ));
        }
        if self.k == 0 || self.k > MAX_SEARCH_K {
            return Err(IndexLabError::InvalidInput(format!(
                "K must be in 1..={MAX_SEARCH_K}"
            )));
        }
        if self
            .filter
            .as_ref()
            .is_some_and(|filter| filter.trim().is_empty())
        {
            return Err(IndexLabError::InvalidInput(
                "filter must be nonempty when supplied".into(),
            ));
        }
        if self.repetitions == 0 || self.repetitions > MAX_REPETITIONS {
            return Err(IndexLabError::InvalidInput(format!(
                "repetitions must be in 1..={MAX_REPETITIONS}"
            )));
        }
        if self.latency_policy.min_p50_samples == 0 || self.latency_policy.min_p95_samples < 2 {
            return Err(IndexLabError::InvalidInput(
                "latency policies require at least one p50 sample and two p95 samples".into(),
            ));
        }
        self.query_set.validate()?;
        if self.configurations.is_empty() || self.configurations.len() > MAX_CONFIGURATIONS {
            return Err(IndexLabError::InvalidInput(format!(
                "configurations must contain 1..={MAX_CONFIGURATIONS} entries"
            )));
        }
        let mut ids = BTreeSet::new();
        let mut exact_count = 0;
        for configuration in &self.configurations {
            if configuration.id.trim().is_empty() {
                return Err(IndexLabError::InvalidInput(
                    "configuration IDs must not be empty".into(),
                ));
            }
            if !ids.insert(&configuration.id) {
                return Err(IndexLabError::InvalidInput(format!(
                    "duplicate configuration ID `{}`",
                    configuration.id
                )));
            }
            if configuration.mode == IndexLabMode::Exact {
                exact_count += 1;
                if configuration.ann != AnnSweepParameters::default() {
                    return Err(IndexLabError::InvalidInput(
                        "exact configurations cannot declare ANN tuning".into(),
                    ));
                }
            }
            for (name, value) in [
                ("nprobes", configuration.ann.nprobes),
                ("refine_factor", configuration.ann.refine_factor),
                ("ef", configuration.ann.ef),
            ] {
                if value == Some(0) {
                    return Err(IndexLabError::InvalidInput(format!(
                        "{name} must be greater than zero"
                    )));
                }
            }
        }
        if exact_count != 1 {
            return Err(IndexLabError::InvalidInput(
                "exactly one exact reference configuration is required".into(),
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub struct IndexLabGeneration {
    value: Arc<AtomicU64>,
}

impl Default for IndexLabGeneration {
    fn default() -> Self {
        Self {
            value: Arc::new(AtomicU64::new(0)),
        }
    }
}

impl IndexLabGeneration {
    pub fn current(&self) -> u64 {
        self.value.load(Ordering::Acquire)
    }

    pub fn invalidate(&self) -> u64 {
        self.value.fetch_add(1, Ordering::AcqRel) + 1
    }

    pub fn control(&self, cancellation: CancellationToken) -> IndexLabRunControl {
        IndexLabRunControl {
            generation: self.clone(),
            expected_generation: self.current(),
            cancellation,
        }
    }
}

#[derive(Clone, Debug)]
pub struct IndexLabRunControl {
    generation: IndexLabGeneration,
    expected_generation: u64,
    cancellation: CancellationToken,
}

impl Default for IndexLabRunControl {
    fn default() -> Self {
        IndexLabGeneration::default().control(CancellationToken::new())
    }
}

impl IndexLabRunControl {
    pub fn is_current(&self) -> bool {
        !self.cancellation.is_cancelled() && self.generation.current() == self.expected_generation
    }

    fn cancellation(&self) -> Option<BenchmarkCancellation> {
        if self.cancellation.is_cancelled() {
            Some(BenchmarkCancellation::Requested)
        } else if self.generation.current() != self.expected_generation {
            Some(BenchmarkCancellation::Superseded)
        } else {
            None
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BenchmarkCancellation {
    Requested,
    Superseded,
}

impl BenchmarkCancellation {
    fn detail(self) -> &'static str {
        match self {
            Self::Requested => "the benchmark was cancelled",
            Self::Superseded => "the benchmark generation was superseded by a newer run",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HardwareContext {
    pub operating_system: SourcedMetric<String>,
    pub architecture: SourcedMetric<String>,
    pub logical_cpu_count: SourcedMetric<String>,
    pub cpu_model: SourcedMetric<String>,
    pub memory_bytes: SourcedMetric<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BenchmarkContext {
    pub backend: BackendKind,
    pub sdk: SdkVersions,
    pub engine_source: StatSource,
    pub captured_at: DateTime<Utc>,
    pub captured_at_source: StatSource,
    pub warm_state: WarmState,
    pub cache_state: SourcedMetric<String>,
    pub hardware: HardwareContext,
}

impl BenchmarkContext {
    fn capture(adapter: &LanceAdapter) -> Self {
        let logical_cpu_count = std::thread::available_parallelism()
            .map(|count| SourcedMetric::available(count.get().to_string(), StatSource::Environment))
            .unwrap_or_else(|_| {
                SourcedMetric::not_applicable("the logical CPU count is unavailable")
            });
        Self {
            backend: adapter.backend(),
            sdk: adapter.capabilities().sdk.clone(),
            engine_source: StatSource::Engine,
            captured_at: Utc::now(),
            captured_at_source: StatSource::Measured,
            warm_state: WarmState::Unknown,
            cache_state: SourcedMetric::not_applicable(
                "LanceAdapter does not expose operating-system or engine cache state",
            ),
            hardware: HardwareContext {
                operating_system: SourcedMetric::available(
                    std::env::consts::OS.to_owned(),
                    StatSource::Environment,
                ),
                architecture: SourcedMetric::available(
                    std::env::consts::ARCH.to_owned(),
                    StatSource::Environment,
                ),
                logical_cpu_count,
                cpu_model: SourcedMetric::not_applicable(
                    "CPU model collection is not available without a platform-specific probe",
                ),
                memory_bytes: SourcedMetric::not_applicable(
                    "memory size collection is not available without a platform-specific probe",
                ),
            },
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BenchmarkTarget {
    pub table: String,
    pub requested_version: Option<u64>,
    pub resolved_version: SourcedMetric<u64>,
    pub vector_column: String,
    pub id_column: String,
    pub filter: Option<String>,
    pub prefilter: bool,
    pub k: usize,
    pub metric: DistanceMetric,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExactBudgetReport {
    pub max_scans: usize,
    pub scans_used: usize,
    pub source: StatSource,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttemptStatus {
    Succeeded,
    Failed,
    Cancelled,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BenchmarkHit {
    pub id: String,
    pub distance: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SearchAttempt {
    pub repetition: usize,
    pub status: AttemptStatus,
    pub latency: Option<LatencyMeasurement>,
    pub hits: Vec<BenchmarkHit>,
    pub observed_execution: Option<SearchExecution>,
    pub raw_engine_plan: Option<String>,
    pub engine_source: StatSource,
    pub error: Option<String>,
}

impl SearchAttempt {
    fn not_run(repetition: usize, status: AttemptStatus, error: String) -> Self {
        Self {
            repetition,
            status,
            latency: None,
            hits: Vec::new(),
            observed_execution: None,
            raw_engine_plan: None,
            engine_source: StatSource::NotAvailable,
            error: Some(error),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueryBenchmarkStatus {
    Succeeded,
    Failed,
    Cancelled,
    Censored,
    SkippedUnsupported,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueryBenchmark {
    pub query_id: String,
    pub status: QueryBenchmarkStatus,
    pub detail: Option<String>,
    pub cancellation: Option<BenchmarkCancellation>,
    pub attempts: Vec<SearchAttempt>,
    pub exact_reference_count: Option<usize>,
    pub recall_at_k: SourcedMetric<f64>,
    pub missed_ids: Vec<String>,
    pub caveats: Vec<String>,
}

impl QueryBenchmark {
    fn not_run(
        query_id: &str,
        status: QueryBenchmarkStatus,
        detail: String,
        cancellation: Option<BenchmarkCancellation>,
    ) -> Self {
        Self {
            query_id: query_id.to_owned(),
            status,
            detail: Some(detail.clone()),
            cancellation,
            attempts: Vec::new(),
            exact_reference_count: None,
            recall_at_k: SourcedMetric::not_applicable("the query was not measured"),
            missed_ids: Vec::new(),
            caveats: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueryCounts {
    pub total: usize,
    pub succeeded: usize,
    pub failed: usize,
    pub cancelled: usize,
    pub censored: usize,
    pub skipped_unsupported: usize,
    pub quality_excluded: usize,
    pub source: StatSource,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LatencySummary {
    pub p50_nanos: SourcedMetric<f64>,
    pub p95_nanos: SourcedMetric<f64>,
    pub measured_sample_count: usize,
    pub sample_source: StatSource,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfigurationOutcome {
    Completed,
    Partial,
    Cancelled,
    Censored,
    SkippedUnsupported,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfigurationReport {
    pub configuration: IndexLabConfiguration,
    pub outcome: ConfigurationOutcome,
    pub skip_reason: Option<String>,
    pub queries: Vec<QueryBenchmark>,
    pub counts: QueryCounts,
    pub recall_at_k: SourcedMetric<f64>,
    pub latency: LatencySummary,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FrontierPoint {
    pub configuration_id: String,
    pub recall_at_k: SourcedMetric<f64>,
    pub latency_nanos: SourcedMetric<f64>,
    pub exclusion_reason: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FrontierEntry {
    pub configuration_id: String,
    pub included: bool,
    pub pareto_optimal: bool,
    pub dominated_by: Vec<String>,
    pub exclusion_reason: Option<String>,
    pub source: StatSource,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IndexLabReport {
    pub schema_version: u32,
    pub target: BenchmarkTarget,
    pub query_set: SeededQuerySet,
    pub repetitions: usize,
    pub exact_budget: ExactBudgetReport,
    pub latency_policy: LatencyPolicy,
    pub frontier_policy: FrontierPolicy,
    pub context: BenchmarkContext,
    pub configurations: Vec<ConfigurationReport>,
    pub frontier: Vec<FrontierEntry>,
    pub caveats: Vec<String>,
}

impl IndexLabReport {
    pub fn to_json_pretty(&self) -> serde_json::Result<String> {
        serde_json::to_string_pretty(self)
    }

    pub fn configuration(&self, id: &str) -> Option<&ConfigurationReport> {
        self.configurations
            .iter()
            .find(|configuration| configuration.configuration.id == id)
    }
}
