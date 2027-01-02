#![cfg(not(target_arch = "wasm32"))]

//! Embedding Observatory: bounded streaming profiles of a vector column,
//! sample statistics, version drift, user-defined validation rules and
//! batch-repair planning.

mod drift;
mod layout;
mod projection;
mod repair;
mod retrieval_drift;
mod rules;
mod sample;
mod scan;
mod stats;

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use sqlly_lance::{CancellationToken, DataType, LanceAdapter, LanceError};
use thiserror::Error;

pub use drift::DriftStatistics;
pub use layout::{
    FixedSizeDimensionCheck, MAX_LENGTH_BUCKETS, VariableLengthDimensionCheck, VectorLayoutProfile,
    VectorStorageKind,
};
pub use projection::{
    PcaBasis, ProjectionAlgorithm, ProjectionAvailability, ProjectionOutcome, VersionOverlayPoint,
    VersionOverlayReport, VersionPointStatus, compute_query_overlay, compute_version_overlay,
    load_version_overlay, project_vectors_2d,
};
pub use repair::{
    BatchRepairPlan, DEFAULT_MAX_PREDICATE_IDS, RepairCaveat, RepairCoverage, RepairPolicy,
    RepairPredicatePreview, RepairReviewEntry, preview_repair_predicate,
};
pub use retrieval_drift::{
    AnchorAgreement, ComparisonSpace, DEFAULT_DRIFT_ANCHORS, DEFAULT_DRIFT_CORPUS, DEFAULT_DRIFT_K,
    DriftCaveat, JudgedMetricDrift, JudgedSuiteDrift, MAX_DRIFT_ANCHORS, MAX_DRIFT_CORPUS,
    MAX_DRIFT_K, MAX_JUDGED_QUERIES, NeighborhoodMetric, RETRIEVAL_DRIFT_SCHEMA_VERSION,
    ResolvedDriftSide, RetrievalDriftReport, RetrievalDriftRequest, RetrievalDriftSide,
    SkippedJudgedQuery, retrieval_drift,
};
pub use rules::{
    EvidenceScope, MAX_VALIDATION_RULES, RuleCheck, RuleDetail, RuleEvaluation, RuleResult,
    RuleStatus, VALIDATION_RULE_SET_SCHEMA_VERSION, ValidationRule, ValidationRuleSet,
    evaluate_rules,
};
pub use sample::{
    ComponentDistributions, ComponentSummary, DensityOptions, MAX_DENSITY_K, MAX_DENSITY_SAMPLE,
    NeighborDensity, NeighborDistance, distance, neighbor_density,
};
pub use scan::{AnomalyIdIndex, MAX_REPAIR_IDS};
pub use stats::{IntervalMethod, Uncertainty};

use scan::{PassSpec, scan_single_version};

pub const EMBEDDING_REPORT_SCHEMA_VERSION: u32 = 1;
pub const DEFAULT_PROFILE_ROW_BUDGET: usize = 25_000;
pub const MAX_PROFILE_ROW_BUDGET: usize = 250_000;
pub const DEFAULT_SAMPLE_BUDGET: usize = 512;
pub const MAX_SAMPLE_BUDGET: usize = 2_048;
pub const DEFAULT_NEAR_ZERO_EPSILON: f32 = 1e-6;

#[derive(Debug, Error)]
pub enum EmbeddingLabError {
    #[error("invalid embedding profile request: {0}")]
    InvalidInput(String),
    #[error(transparent)]
    Lance(#[from] LanceError),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EmbeddingProfileRequest {
    pub table: String,
    pub version: Option<u64>,
    pub compare_version: Option<u64>,
    pub vector_column: String,
    pub id_column: String,
    pub label_column: Option<String>,
    pub expected_dimensions: Option<usize>,
    pub row_budget: usize,
    pub sample_budget: usize,
    pub near_zero_epsilon: f32,
    pub seed: u64,
}

impl EmbeddingProfileRequest {
    pub fn new(
        table: impl Into<String>,
        vector_column: impl Into<String>,
        id_column: impl Into<String>,
    ) -> Self {
        Self {
            table: table.into(),
            version: None,
            compare_version: None,
            vector_column: vector_column.into(),
            id_column: id_column.into(),
            label_column: None,
            expected_dimensions: None,
            row_budget: DEFAULT_PROFILE_ROW_BUDGET,
            sample_budget: DEFAULT_SAMPLE_BUDGET,
            near_zero_epsilon: DEFAULT_NEAR_ZERO_EPSILON,
            seed: 42,
        }
    }
}

/// The anomaly classes the profile counts. Only the first four are verified
/// invalid; the rest are unusual and may be legitimate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnomalyClass {
    Missing,
    DimensionMismatch,
    NonFinite,
    Zero,
    NearZero,
    Constant,
    NormOutlier,
    DuplicateVector,
}

impl AnomalyClass {
    pub const ALL: [Self; 8] = [
        Self::Missing,
        Self::DimensionMismatch,
        Self::NonFinite,
        Self::Zero,
        Self::NearZero,
        Self::Constant,
        Self::NormOutlier,
        Self::DuplicateVector,
    ];

    pub fn is_verified_invalid(self) -> bool {
        matches!(
            self,
            Self::Missing | Self::DimensionMismatch | Self::NonFinite | Self::Zero
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnomalyBucket {
    /// Stable, untranslated id of the anomaly (`missing_vectors`,
    /// `norm_outliers`, ...) so a report reader or a localized front end can
    /// key on it; [`AnomalyBucket::note`] is only the English fallback.
    #[serde(default)]
    pub kind: String,
    pub count: usize,
    pub is_verified_invalid: bool,
    pub example_ids: Vec<String>,
    /// What the anomaly means, in English. Front ends replace it with the
    /// catalog text for `kind` before showing or exporting it.
    pub note: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DuplicateVectorGroup {
    pub fingerprint: String,
    pub count: usize,
    pub example_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NormHistogramBin {
    pub lower: f64,
    pub upper: f64,
    pub count: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NormDistribution {
    pub valid_count: usize,
    pub min: Option<f64>,
    pub p10: Option<f64>,
    pub p50: Option<f64>,
    pub p90: Option<f64>,
    pub p95: Option<f64>,
    pub max: Option<f64>,
    pub mean: Option<f64>,
    pub std_dev: Option<f64>,
    pub histogram: Vec<NormHistogramBin>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PcaPoint2d {
    pub id: String,
    pub label: Option<String>,
    pub norm: f64,
    pub x: f64,
    pub y: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PcaProjection2d {
    pub sample_size: usize,
    pub dimensions: usize,
    pub seed: u64,
    pub explained_variance_ratio: [f64; 2],
    pub points: Vec<PcaPoint2d>,
    #[serde(default)]
    pub mean: Vec<f64>,
    #[serde(default)]
    pub axes: [Vec<f64>; 2],
    pub caveat: String,
}

impl PcaProjection2d {
    /// Extracts the reusable PCA basis (`mean` + orthonormal `axes`) for
    /// projecting query or compare-version vectors onto the exact same 2D
    /// coordinate space.
    pub fn basis(&self) -> PcaBasis {
        PcaBasis {
            dimensions: self.dimensions,
            mean: self.mean.clone(),
            axes: self.axes.clone(),
        }
    }

    /// Projects an arbitrary vector of the same dimensionality onto this PCA
    /// basis (centered by `self.mean`, dotted with `self.axes`).
    pub fn project_vector(&self, vector: &[f32]) -> Option<(f64, f64)> {
        projection::project_onto_basis(self.dimensions, &self.mean, &self.axes, vector)
    }
}

/// Result of projecting a live query vector onto a 2D PCA map and comparing
/// its Exact top-K neighbors against its ANN top-K neighbors.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QueryOverlayResult {
    pub query_xy: (f64, f64),
    pub both_ids: Vec<String>,
    pub exact_only_ids: Vec<String>,
    pub ann_only_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VersionDriftSummary {
    pub base_version: u64,
    pub compare_version: u64,
    pub matched_ids: usize,
    pub added_ids: usize,
    pub removed_ids: usize,
    pub changed_vectors: usize,
    pub mean_cosine_similarity: Option<f64>,
    pub min_cosine_similarity: Option<f64>,
    pub mean_norm_delta: Option<f64>,
    pub neighborhood_agreement_at_5: Option<f64>,
    pub changed_example_ids: Vec<String>,
    pub caveat: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EmbeddingProfileReport {
    pub schema_version: u32,
    pub table: String,
    pub resolved_version: u64,
    pub vector_column: String,
    pub id_column: String,
    pub expected_dimensions: usize,
    /// Storage type plus dimension checks split into fixed-size and
    /// variable-length sections.
    #[serde(default)]
    pub vector_layout: VectorLayoutProfile,
    pub model_provenance: Option<String>,
    pub scanned_rows: usize,
    pub bounded_by_row_budget: bool,
    pub missing_vectors: AnomalyBucket,
    pub dimension_mismatches: AnomalyBucket,
    pub non_finite_vectors: AnomalyBucket,
    pub zero_vectors: AnomalyBucket,
    pub near_zero_vectors: AnomalyBucket,
    pub constant_vectors: AnomalyBucket,
    pub suspicious_norm_outliers: AnomalyBucket,
    pub duplicate_groups: Vec<DuplicateVectorGroup>,
    pub norm_distribution: NormDistribution,
    pub label_counts: BTreeMap<String, usize>,
    pub pca: Option<PcaProjection2d>,
    pub drift: Option<VersionDriftSummary>,
    pub cleanup_predicate: Option<String>,
}

/// Optional extras for [`run_embedding_observatory`]. Everything is bounded
/// by the request's sample budget.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ObservatoryOptions {
    pub projection: ProjectionAlgorithm,
    pub component_distributions: bool,
    pub density: Option<DensityOptions>,
    pub rules: Option<ValidationRuleSet>,
}

impl Default for ObservatoryOptions {
    fn default() -> Self {
        Self {
            projection: ProjectionAlgorithm::Pca,
            component_distributions: true,
            density: Some(DensityOptions::default()),
            rules: None,
        }
    }
}

/// Inputs that fully determine a run. Rerunning with an equal key against the
/// same dataset version yields the same report.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ObservatoryRerunKey {
    pub request: EmbeddingProfileRequest,
    pub resolved_version: u64,
    pub compare_version: Option<u64>,
    pub options: ObservatoryOptions,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EmbeddingObservatoryRun {
    pub rerun_key: ObservatoryRerunKey,
    pub profile: EmbeddingProfileReport,
    pub projection: ProjectionOutcome,
    pub components: Option<ComponentDistributions>,
    pub density: Option<NeighborDensity>,
    pub drift_statistics: Option<DriftStatistics>,
    #[serde(default)]
    pub version_overlay: Option<VersionOverlayReport>,
    pub rule_evaluation: Option<RuleEvaluation>,
    /// Every anomalous ID retained for repair planning (bounded).
    pub anomaly_ids: AnomalyIdIndex,
    pub id_is_numeric: bool,
}

impl EmbeddingObservatoryRun {
    pub fn plan_batch_repair(
        &self,
        policy: &RepairPolicy,
    ) -> Result<BatchRepairPlan, EmbeddingLabError> {
        repair::plan(&self.profile, &self.anomaly_ids, self.id_is_numeric, policy)
    }

    /// Re-checks a (possibly newer revision of a) rule set without rescanning.
    pub fn evaluate(&self, rules: &ValidationRuleSet) -> Result<RuleEvaluation, EmbeddingLabError> {
        evaluate_rules(&self.profile, self.drift_statistics.as_ref(), rules)
    }
}

pub async fn profile_embeddings(
    adapter: &LanceAdapter,
    request: &EmbeddingProfileRequest,
    cancellation: &CancellationToken,
) -> Result<EmbeddingProfileReport, EmbeddingLabError> {
    let options = ObservatoryOptions {
        component_distributions: false,
        density: None,
        ..ObservatoryOptions::default()
    };
    Ok(
        run_embedding_observatory(adapter, request, &options, cancellation)
            .await?
            .profile,
    )
}

pub async fn run_embedding_observatory(
    adapter: &LanceAdapter,
    request: &EmbeddingProfileRequest,
    options: &ObservatoryOptions,
    cancellation: &CancellationToken,
) -> Result<EmbeddingObservatoryRun, EmbeddingLabError> {
    validate_request(request)?;
    if let Some(rules) = &options.rules {
        rules.validate()?;
    }

    let schema = adapter
        .schema(&request.table, request.version, cancellation)
        .await?;
    let unknown = |column: &str| {
        EmbeddingLabError::Lance(LanceError::UnknownColumn {
            table: request.table.clone(),
            column: column.to_owned(),
        })
    };
    let vector_field = schema
        .arrow_schema
        .field_with_name(&request.vector_column)
        .map_err(|_| unknown(&request.vector_column))?;
    let id_field = schema
        .arrow_schema
        .field_with_name(&request.id_column)
        .map_err(|_| unknown(&request.id_column))?;
    if let Some(label_col) = request.label_column.as_deref()
        && schema.arrow_schema.field_with_name(label_col).is_err()
    {
        return Err(unknown(label_col));
    }
    let id_is_numeric = id_field.data_type().is_integer();

    let inferred_dim = match vector_field.data_type() {
        DataType::FixedSizeList(_, size) if *size > 0 => Some(*size as usize),
        _ => None,
    };
    let expected_dimensions = request
        .expected_dimensions
        .or(inferred_dim)
        .ok_or_else(|| {
            EmbeddingLabError::InvalidInput(
                "expected vector dimensions must be specified for variable-length list columns"
                    .to_owned(),
            )
        })?;
    if expected_dimensions == 0 {
        return Err(EmbeddingLabError::InvalidInput(
            "expected vector dimensions must be positive".to_owned(),
        ));
    }

    let model_provenance = vector_field
        .metadata()
        .get("embedding.model")
        .or_else(|| vector_field.metadata().get("lance:embedding_model"))
        .or_else(|| vector_field.metadata().get("model_id"))
        .cloned();

    let spec = |version: u64| PassSpec {
        table: &request.table,
        version,
        vector_column: &request.vector_column,
        id_column: &request.id_column,
        label_column: request.label_column.as_deref(),
        expected_dimensions,
        row_budget: request.row_budget,
        sample_budget: request.sample_budget,
        near_zero_epsilon: request.near_zero_epsilon,
        seed: request.seed,
    };
    let resolved_version = schema.resolved_version;
    let pass = scan_single_version(adapter, &spec(resolved_version), cancellation).await?;
    let other_pass = match request.compare_version {
        Some(compare) => Some((
            compare,
            scan_single_version(adapter, &spec(compare), cancellation).await?,
        )),
        None => None,
    };

    let projection_alg = options.projection;
    let want_components = options.component_distributions;
    let density_opts = options.density;
    let seed = request.seed;
    let sample_budget = request.sample_budget;
    let (pass, projection, components, density, drift_pair, version_overlay) =
        tokio::task::spawn_blocking(move || {
            let projection =
                projection::project(projection_alg, &pass.reservoir, expected_dimensions, seed);
            let components = want_components
                .then(|| {
                    sample::component_distributions(&pass.reservoir, expected_dimensions, seed)
                })
                .flatten();
            let density =
                density_opts.and_then(|d| sample::density_from_reservoir(&pass.reservoir, d));
            let (drift_pair, version_overlay) = match other_pass {
                Some((compare, other)) => {
                    let drift_pair =
                        drift::compare_passes(resolved_version, compare, &pass, &other);
                    let overlay = match &projection {
                        ProjectionOutcome::Projected { projection, .. } => {
                            Some(drift::overlay_from_passes(
                                resolved_version,
                                compare,
                                projection,
                                &pass,
                                &other,
                                sample_budget,
                            ))
                        }
                        _ => None,
                    };
                    (Some(drift_pair), overlay)
                }
                None => (None, None),
            };
            (
                pass,
                projection,
                components,
                density,
                drift_pair,
                version_overlay,
            )
        })
        .await
        .map_err(|err| {
            EmbeddingLabError::InvalidInput(format!("embedding observatory worker failed: {err}"))
        })?;
    let (drift, drift_statistics) = match drift_pair {
        Some((summary, statistics)) => (Some(summary), Some(statistics)),
        None => (None, None),
    };

    let anomaly_ids = pass.anomaly_ids;
    let vector_layout = pass.layout.into_profile(
        vector_field.data_type(),
        expected_dimensions,
        request.expected_dimensions.is_none(),
    );
    let pca = match &projection {
        ProjectionOutcome::Projected { projection, .. } => Some(projection.clone()),
        _ => None,
    };
    let mut profile = EmbeddingProfileReport {
        schema_version: EMBEDDING_REPORT_SCHEMA_VERSION,
        table: request.table.clone(),
        resolved_version: schema.resolved_version,
        vector_column: request.vector_column.clone(),
        id_column: request.id_column.clone(),
        expected_dimensions,
        vector_layout,
        model_provenance,
        scanned_rows: pass.scanned_rows,
        bounded_by_row_budget: pass.bounded_by_row_budget,
        missing_vectors: pass.missing,
        dimension_mismatches: pass.dim_mismatch,
        non_finite_vectors: pass.non_finite,
        zero_vectors: pass.zero,
        near_zero_vectors: pass.near_zero,
        constant_vectors: pass.constant,
        suspicious_norm_outliers: pass.outliers,
        duplicate_groups: pass.duplicate_groups,
        norm_distribution: pass.norm_distribution,
        label_counts: pass.label_counts,
        pca,
        drift,
        cleanup_predicate: None,
    };
    // The legacy single-string predicate only appears when it provably covers
    // every verified-invalid row found; otherwise callers use a repair plan.
    profile.cleanup_predicate = repair::plan(
        &profile,
        &anomaly_ids,
        id_is_numeric,
        &RepairPolicy::verified_invalid(),
    )?
    .predicate;
    let rule_evaluation = options
        .rules
        .as_ref()
        .map(|rules| evaluate_rules(&profile, drift_statistics.as_ref(), rules))
        .transpose()?;

    Ok(EmbeddingObservatoryRun {
        rerun_key: ObservatoryRerunKey {
            request: request.clone(),
            resolved_version: profile.resolved_version,
            compare_version: request.compare_version,
            options: options.clone(),
        },
        projection,
        components,
        density,
        drift_statistics,
        version_overlay,
        rule_evaluation,
        anomaly_ids,
        id_is_numeric,
        profile,
    })
}

fn validate_request(request: &EmbeddingProfileRequest) -> Result<(), EmbeddingLabError> {
    if request.row_budget == 0 || request.row_budget > MAX_PROFILE_ROW_BUDGET {
        return Err(EmbeddingLabError::InvalidInput(format!(
            "row budget must be in 1..={MAX_PROFILE_ROW_BUDGET}"
        )));
    }
    if request.sample_budget == 0 || request.sample_budget > MAX_SAMPLE_BUDGET {
        return Err(EmbeddingLabError::InvalidInput(format!(
            "sample budget must be in 1..={MAX_SAMPLE_BUDGET}"
        )));
    }
    if !request.near_zero_epsilon.is_finite() || request.near_zero_epsilon < 0.0 {
        return Err(EmbeddingLabError::InvalidInput(
            "near-zero epsilon must be a non-negative finite number".to_owned(),
        ));
    }
    Ok(())
}
