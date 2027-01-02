//! 2D projections of the bounded sample.
//!
//! PCA is implemented here with deterministic, seeded power iteration. UMAP is
//! listed so the UI can show it, but it is reported unavailable: no vetted
//! pure-Rust UMAP implementation is in the dependency tree, and a hand-rolled
//! approximation would not be honest to label as UMAP.

use std::collections::{BTreeMap, HashSet};

use futures::StreamExt;
use serde::{Deserialize, Serialize};

use super::scan::SampledVector;
use super::stats::{cosine_similarity, dot, splitmix64};
use super::{PcaPoint2d, PcaProjection2d};

const PCA_CAVEAT: &str = "2D PCA projection preserves linear variance directions on the bounded sample, not exact high-dimensional neighbor distances.";
const UNCHANGED_EPSILON: f32 = 1e-6;

/// Reusable 2D PCA projection basis (mean vector and first two orthonormal
/// principal axes) extracted from a base version's projection.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PcaBasis {
    pub dimensions: usize,
    pub mean: Vec<f64>,
    pub axes: [Vec<f64>; 2],
}

impl PcaBasis {
    /// Projects an arbitrary vector of matching dimensionality onto this 2D PCA
    /// basis. Returns `None` if dimensions mismatch or any input, basis entry,
    /// or projected coordinate is non-finite.
    pub fn project_vector(&self, vector: &[f32]) -> Option<(f64, f64)> {
        project_onto_basis(self.dimensions, &self.mean, &self.axes, vector)
    }

    /// Projects `vector` onto this 2D PCA basis as finite `f32` coordinates.
    pub fn project_vector_f32(&self, vector: &[f32]) -> Option<(f32, f32)> {
        let (x, y) = self.project_vector(vector)?;
        let (xf, yf) = (x as f32, y as f32);
        (xf.is_finite() && yf.is_finite()).then_some((xf, yf))
    }
}

pub(super) fn project_onto_basis(
    dimensions: usize,
    mean: &[f64],
    axes: &[Vec<f64>; 2],
    vector: &[f32],
) -> Option<(f64, f64)> {
    if dimensions == 0
        || vector.len() != dimensions
        || mean.len() != dimensions
        || axes[0].len() != dimensions
        || axes[1].len() != dimensions
    {
        return None;
    }
    let mut x = 0.0_f64;
    let mut y = 0.0_f64;
    for i in 0..dimensions {
        let v = f64::from(vector[i]);
        let m = mean[i];
        let a0 = axes[0][i];
        let a1 = axes[1][i];
        if !v.is_finite() || !m.is_finite() || !a0.is_finite() || !a1.is_finite() {
            return None;
        }
        let c = v - m;
        x += c * a0;
        y += c * a1;
    }
    (x.is_finite() && y.is_finite()).then_some((x, y))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VersionPointStatus {
    Moved,
    Unchanged,
    OnlyInBase,
    OnlyInCompare,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VersionOverlayPoint {
    pub key: String,
    /// Base-version 2D x-coordinate (for `OnlyInCompare`, matches `x_b`).
    pub x_a: f32,
    /// Base-version 2D y-coordinate (for `OnlyInCompare`, matches `y_b`).
    pub y_a: f32,
    /// Compare-version 2D x-coordinate projected onto Version A's PCA basis.
    pub x_b: Option<f32>,
    /// Compare-version 2D y-coordinate projected onto Version A's PCA basis.
    pub y_b: Option<f32>,
    /// Euclidean 2D displacement `hypot(x_b - x_a, y_b - y_a)` for matched points.
    pub displacement: Option<f32>,
    /// High-dimensional cosine drift `1.0 - cosine_similarity(v_a, v_b)` in
    /// `[0.0, 2.0]` for matched points when both raw vectors are available and
    /// have non-zero norms.
    pub cosine_drift: Option<f32>,
    pub status: VersionPointStatus,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VersionOverlayReport {
    pub base_version: u64,
    pub compare_version: u64,
    pub points: Vec<VersionOverlayPoint>,
    pub matched_count: usize,
    pub added_count: usize,
    pub removed_count: usize,
    pub mean_displacement: f32,
    pub max_displacement: f32,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectionAlgorithm {
    #[default]
    Pca,
    Umap,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "state")]
pub enum ProjectionAvailability {
    Available,
    Unavailable { reason: String },
}

impl ProjectionAlgorithm {
    pub const ALL: [Self; 2] = [Self::Pca, Self::Umap];

    pub fn availability(self) -> ProjectionAvailability {
        match self {
            Self::Pca => ProjectionAvailability::Available,
            Self::Umap => ProjectionAvailability::Unavailable {
                reason: "UMAP is not available: SQLLY does not ship a vetted UMAP implementation."
                    .to_owned(),
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "outcome")]
pub enum ProjectionOutcome {
    Projected {
        algorithm: ProjectionAlgorithm,
        projection: PcaProjection2d,
    },
    TooFewSamples {
        algorithm: ProjectionAlgorithm,
        sample_size: usize,
    },
    Unavailable {
        algorithm: ProjectionAlgorithm,
        reason: String,
    },
}

pub(super) fn project(
    algorithm: ProjectionAlgorithm,
    samples: &[SampledVector],
    dimensions: usize,
    seed: u64,
) -> ProjectionOutcome {
    if let ProjectionAvailability::Unavailable { reason } = algorithm.availability() {
        return ProjectionOutcome::Unavailable { algorithm, reason };
    }
    match compute_pca_2d(samples, dimensions, seed) {
        Some(projection) => ProjectionOutcome::Projected {
            algorithm,
            projection,
        },
        None => ProjectionOutcome::TooFewSamples {
            algorithm,
            sample_size: samples.len(),
        },
    }
}

pub(super) fn compute_pca_2d(
    samples: &[SampledVector],
    dimensions: usize,
    seed: u64,
) -> Option<PcaProjection2d> {
    if samples.len() < 2 || dimensions == 0 || samples.iter().any(|s| s.values.len() != dimensions)
    {
        return None;
    }
    let n = samples.len();
    let mut mean = vec![0.0_f64; dimensions];
    for s in samples {
        for (j, &v) in s.values.iter().enumerate() {
            mean[j] += f64::from(v);
        }
    }
    for m in &mut mean {
        *m /= n as f64;
    }

    let mut centered = Vec::with_capacity(n * dimensions);
    let mut total_energy = 0.0_f64;
    for s in samples {
        for (j, &v) in s.values.iter().enumerate() {
            let c = f64::from(v) - mean[j];
            total_energy += c * c;
            centered.push(c);
        }
    }

    let point = |s: &SampledVector, x: f64, y: f64| PcaPoint2d {
        id: s.id.clone(),
        label: s.label.clone(),
        norm: s.norm,
        x,
        y,
    };

    if total_energy <= 1e-18 {
        return Some(PcaProjection2d {
            sample_size: n,
            dimensions,
            seed,
            explained_variance_ratio: [0.0, 0.0],
            points: samples.iter().map(|s| point(s, 0.0, 0.0)).collect(),
            mean,
            axes: [vec![0.0; dimensions], vec![0.0; dimensions]],
            caveat: PCA_CAVEAT.to_owned(),
        });
    }

    let (axis1, energy1) =
        power_iteration_component(&centered, dimensions, seed ^ 0x1111_2222, None);
    let coords1: Vec<f64> = centered
        .chunks_exact(dimensions)
        .map(|row| dot(row, &axis1))
        .collect();
    for (row, &score) in centered.chunks_exact_mut(dimensions).zip(&coords1) {
        for (val, &a) in row.iter_mut().zip(&axis1) {
            *val -= score * a;
        }
    }

    let (axis2, coords2, energy2) = if dimensions >= 2 {
        let (axis2, e2) =
            power_iteration_component(&centered, dimensions, seed ^ 0x3333_4444, Some(&axis1));
        let coords2 = centered
            .chunks_exact(dimensions)
            .map(|row| dot(row, &axis2))
            .collect();
        (axis2, coords2, e2)
    } else {
        (vec![0.0; dimensions], vec![0.0; n], 0.0)
    };

    Some(PcaProjection2d {
        sample_size: n,
        dimensions,
        seed,
        explained_variance_ratio: [
            (energy1 / total_energy).clamp(0.0, 1.0),
            (energy2 / total_energy).clamp(0.0, 1.0),
        ],
        points: samples
            .iter()
            .enumerate()
            .map(|(i, s)| point(s, coords1[i], coords2[i]))
            .collect(),
        mean,
        axes: [axis1, axis2],
        caveat: PCA_CAVEAT.to_owned(),
    })
}

/// The same projection for vectors read from somewhere else than Lance: id,
/// label, values. `None` for fewer than two, or for unequal lengths.
pub fn project_vectors_2d(
    vectors: Vec<(String, Option<String>, Vec<f32>)>,
    seed: u64,
) -> Option<PcaProjection2d> {
    let dimensions = vectors.first()?.2.len();
    let samples: Vec<SampledVector> = vectors
        .into_iter()
        .map(|(id, label, values)| SampledVector {
            id,
            label,
            norm: values
                .iter()
                .map(|v| f64::from(*v).powi(2))
                .sum::<f64>()
                .sqrt(),
            values,
        })
        .collect();
    compute_pca_2d(&samples, dimensions, seed)
}

const MAX_POWER_ITERATIONS: usize = 128;

fn orthogonalize_against(v: &mut [f64], basis: &[f64]) {
    let proj = dot(v, basis);
    for (val, &b) in v.iter_mut().zip(basis) {
        *val -= proj * b;
    }
}

fn power_iteration_component(
    centered: &[f64],
    dimensions: usize,
    mut seed: u64,
    orthogonal_to: Option<&[f64]>,
) -> (Vec<f64>, f64) {
    let mut v: Vec<f64> = (0..dimensions)
        .map(|_| {
            let bits = splitmix64(&mut seed);
            ((bits as f64) / (u64::MAX as f64)) * 2.0 - 1.0
        })
        .collect();
    if let Some(basis) = orthogonal_to {
        orthogonalize_against(&mut v, basis);
    }
    if !normalize_in_place(&mut v) {
        return (vec![0.0; dimensions], 0.0);
    }

    let mut next = vec![0.0_f64; dimensions];
    for _ in 0..MAX_POWER_ITERATIONS {
        next.fill(0.0);
        for row in centered.chunks_exact(dimensions) {
            let proj = dot(row, &v);
            for (out, &val) in next.iter_mut().zip(row) {
                *out += proj * val;
            }
        }
        if let Some(basis) = orthogonal_to {
            orthogonalize_against(&mut next, basis);
        }
        if !normalize_in_place(&mut next) {
            return (vec![0.0; dimensions], 0.0);
        }
        let aligned = dot(&v, &next).abs();
        std::mem::swap(&mut v, &mut next);
        if 1.0 - aligned < 1e-12 {
            break;
        }
    }

    if let Some(first_nz) = v.iter().copied().find(|x| x.abs() > 1e-12)
        && first_nz < 0.0
    {
        for x in &mut v {
            *x = -*x;
        }
    }

    let energy: f64 = centered
        .chunks_exact(dimensions)
        .map(|row| {
            let p = dot(row, &v);
            p * p
        })
        .sum();
    (v, energy)
}

fn normalize_in_place(v: &mut [f64]) -> bool {
    let norm = dot(v, v).sqrt();
    if norm <= 1e-15 || !norm.is_finite() {
        return false;
    }
    for x in v {
        *x /= norm;
    }
    true
}

/// Projects a live query vector onto an existing 2D PCA basis and runs both
/// Exact and Approximate (ANN) top-K searches so the scatter map can highlight
/// where the query lands and which Exact neighbors ANN missed.
#[allow(clippy::too_many_arguments)]
pub async fn compute_query_overlay(
    adapter: &sqlly_lance::LanceAdapter,
    table: &str,
    version: Option<u64>,
    vector_column: &str,
    id_column: Option<&str>,
    metric: sqlly_lance::DistanceMetric,
    query_vector: &[f32],
    k: usize,
    projection: &PcaProjection2d,
    cancellation: &sqlly_lance::CancellationToken,
) -> Result<super::QueryOverlayResult, super::EmbeddingLabError> {
    let Some(query_xy) = projection.project_vector(query_vector) else {
        return Err(super::EmbeddingLabError::InvalidInput(format!(
            "query vector length {} does not match projection dimensions {}",
            query_vector.len(),
            projection.dimensions
        )));
    };
    let k = k.clamp(1, 200);
    let mut exact_req =
        sqlly_lance::SearchRequest::new(table, vector_column, query_vector.to_vec());
    exact_req.version = version;
    exact_req.k = k;
    exact_req.metric = metric;
    exact_req.mode = sqlly_lance::SearchMode::Exact;
    let exact_res = adapter
        .search(exact_req, cancellation.clone())
        .await
        .map_err(super::EmbeddingLabError::Lance)?;
    let mut exact_batches = Vec::new();
    let mut exact_stream = exact_res.stream;
    while let Some(batch) = exact_stream.next().await {
        exact_batches.push(batch.map_err(super::EmbeddingLabError::Lance)?);
    }

    let mut ann_req = sqlly_lance::SearchRequest::new(table, vector_column, query_vector.to_vec());
    ann_req.version = version;
    ann_req.k = k;
    ann_req.metric = metric;
    ann_req.mode = sqlly_lance::SearchMode::Approximate;
    let ann_res = adapter
        .search(ann_req, cancellation.clone())
        .await
        .map_err(super::EmbeddingLabError::Lance)?;
    let mut ann_batches = Vec::new();
    let mut ann_stream = ann_res.stream;
    while let Some(batch) = ann_stream.next().await {
        ann_batches.push(batch.map_err(super::EmbeddingLabError::Lance)?);
    }

    let extract_ids = |batches: &[sqlly_lance::RecordBatch]| -> Vec<String> {
        let rows = sqlly_lance::batches_to_json_rows(batches).unwrap_or_default();
        rows.into_iter()
            .filter_map(|row| {
                let obj = row.as_object()?;
                if let Some(col) = id_column
                    && let Some(val) = obj.get(col)
                {
                    return Some(match val {
                        serde_json::Value::String(s) => s.clone(),
                        other => other.to_string(),
                    });
                }
                obj.get("id")
                    .or_else(|| obj.get("_rowid"))
                    .map(|val| match val {
                        serde_json::Value::String(s) => s.clone(),
                        other => other.to_string(),
                    })
            })
            .collect()
    };

    let exact_ids = extract_ids(&exact_batches);
    let ann_ids = extract_ids(&ann_batches);
    let exact_set: std::collections::HashSet<&str> = exact_ids.iter().map(String::as_str).collect();
    let ann_set: std::collections::HashSet<&str> = ann_ids.iter().map(String::as_str).collect();

    let both_ids: Vec<String> = exact_ids
        .iter()
        .filter(|id| ann_set.contains(id.as_str()))
        .cloned()
        .collect();
    let exact_only_ids: Vec<String> = exact_ids
        .iter()
        .filter(|id| !ann_set.contains(id.as_str()))
        .cloned()
        .collect();
    let ann_only_ids: Vec<String> = ann_ids
        .iter()
        .filter(|id| !exact_set.contains(id.as_str()))
        .cloned()
        .collect();

    Ok(super::QueryOverlayResult {
        query_xy,
        both_ids,
        exact_only_ids,
        ann_only_ids,
    })
}

fn canonical_f32_bits(v: f32) -> u32 {
    if v == 0.0 { 0 } else { v.to_bits() }
}

fn vectors_identical(a: &[f32], b: &[f32]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b.iter()).all(|(&x, &y)| {
            x.is_finite() && y.is_finite() && canonical_f32_bits(x) == canonical_f32_bits(y)
        })
}

fn finite_non_neg_f32(value: f64) -> f32 {
    if !value.is_finite() || value <= 0.0 {
        return 0.0;
    }
    let clamped = value.min(f64::from(f32::MAX)) as f32;
    if clamped.is_finite() {
        clamped
    } else {
        f32::MAX
    }
}

/// Computes a 2D version-diff overlay by projecting Version B (compare version)
/// vectors onto Version A's exact PCA basis (`basis`).
///
/// - `base_points`: Version A's projected 2D points (from [`PcaProjection2d::points`]).
/// - `base_vectors`: Optional map of Version A raw vectors by key, used to
///   compute `cosine_drift` (`1.0 - cosine_similarity`) and exact identity
///   checks for matched keys.
/// - `compare_vectors`: Map of Version B raw vectors by key.
///
/// Non-finite (`NaN`/`Inf`) coordinates, displacements, and cosine drifts are
/// filtered or rejected so no non-finite value can appear in the returned report.
pub fn compute_version_overlay(
    basis: &PcaBasis,
    base_version: u64,
    compare_version: u64,
    base_points: &[PcaPoint2d],
    base_vectors: Option<&BTreeMap<String, Vec<f32>>>,
    compare_vectors: &BTreeMap<String, Vec<f32>>,
) -> VersionOverlayReport {
    let mut points = Vec::with_capacity(base_points.len() + compare_vectors.len());
    let mut seen_base_keys: HashSet<&str> = HashSet::with_capacity(base_points.len());
    let mut matched_count = 0usize;
    let mut added_count = 0usize;
    let mut removed_count = 0usize;
    let mut displacement_sum = 0.0_f64;
    let mut max_displacement_f64 = 0.0_f64;

    for base_point in base_points {
        seen_base_keys.insert(base_point.id.as_str());
        let (x_a, y_a) = (base_point.x as f32, base_point.y as f32);
        if !base_point.x.is_finite()
            || !base_point.y.is_finite()
            || !x_a.is_finite()
            || !y_a.is_finite()
        {
            continue;
        }

        if let Some(vec_b) = compare_vectors.get(&base_point.id)
            && let Some((x_b_f64, y_b_f64)) = basis.project_vector(vec_b)
        {
            let (x_b, y_b) = (x_b_f64 as f32, y_b_f64 as f32);
            if x_b.is_finite() && y_b.is_finite() {
                let raw_a = base_vectors.and_then(|map| map.get(&base_point.id));
                let identical = raw_a.is_some_and(|vec_a| vectors_identical(vec_a, vec_b));
                let (x_b, y_b, displacement, cosine_drift, status) = if identical {
                    let cos_drift = raw_a
                        .and_then(|vec_a| cosine_similarity(vec_a, vec_b))
                        .map(|_| 0.0_f32);
                    (x_a, y_a, 0.0_f32, cos_drift, VersionPointStatus::Unchanged)
                } else {
                    let disp_f64 = (x_b_f64 - base_point.x).hypot(y_b_f64 - base_point.y);
                    let displacement = finite_non_neg_f32(disp_f64);
                    let cosine_drift = raw_a
                        .and_then(|vec_a| cosine_similarity(vec_a, vec_b))
                        .map(|cos| ((1.0 - cos.clamp(-1.0, 1.0)).clamp(0.0, 2.0)) as f32)
                        .filter(|d| d.is_finite());
                    let unchanged = displacement <= UNCHANGED_EPSILON
                        && cosine_drift.is_none_or(|d| d <= UNCHANGED_EPSILON);
                    let status = if unchanged {
                        VersionPointStatus::Unchanged
                    } else {
                        VersionPointStatus::Moved
                    };
                    (x_b, y_b, displacement, cosine_drift, status)
                };

                matched_count += 1;
                displacement_sum += f64::from(displacement);
                max_displacement_f64 = max_displacement_f64.max(f64::from(displacement));
                points.push(VersionOverlayPoint {
                    key: base_point.id.clone(),
                    x_a,
                    y_a,
                    x_b: Some(x_b),
                    y_b: Some(y_b),
                    displacement: Some(displacement),
                    cosine_drift,
                    status,
                });
                continue;
            }
        }

        removed_count += 1;
        points.push(VersionOverlayPoint {
            key: base_point.id.clone(),
            x_a,
            y_a,
            x_b: None,
            y_b: None,
            displacement: None,
            cosine_drift: None,
            status: VersionPointStatus::OnlyInBase,
        });
    }

    for (key, vec_b) in compare_vectors {
        if seen_base_keys.contains(key.as_str()) {
            continue;
        }
        if let Some((x_b, y_b)) = basis.project_vector_f32(vec_b) {
            added_count += 1;
            points.push(VersionOverlayPoint {
                key: key.clone(),
                x_a: x_b,
                y_a: y_b,
                x_b: Some(x_b),
                y_b: Some(y_b),
                displacement: None,
                cosine_drift: None,
                status: VersionPointStatus::OnlyInCompare,
            });
        }
    }

    let mean_displacement = if matched_count > 0 {
        finite_non_neg_f32(displacement_sum / matched_count as f64)
    } else {
        0.0
    };
    let max_displacement = if matched_count > 0 {
        finite_non_neg_f32(max_displacement_f64)
    } else {
        0.0
    };

    VersionOverlayReport {
        base_version,
        compare_version,
        points,
        matched_count,
        added_count,
        removed_count,
        mean_displacement,
        max_displacement,
    }
}

/// Scans `base_version` and `compare_version` for a table and projects
/// `compare_version` onto the existing `projection` PCA basis on demand.
pub async fn load_version_overlay(
    adapter: &sqlly_lance::LanceAdapter,
    request: &super::EmbeddingProfileRequest,
    base_version: u64,
    compare_version: u64,
    projection: &PcaProjection2d,
    cancellation: &sqlly_lance::CancellationToken,
) -> Result<VersionOverlayReport, super::EmbeddingLabError> {
    super::validate_request(request)?;
    if projection.dimensions == 0 {
        return Err(super::EmbeddingLabError::InvalidInput(
            "projection dimensions must be positive".to_owned(),
        ));
    }

    let spec = |version: u64| super::scan::PassSpec {
        table: &request.table,
        version,
        vector_column: &request.vector_column,
        id_column: &request.id_column,
        label_column: request.label_column.as_deref(),
        expected_dimensions: projection.dimensions,
        row_budget: request.row_budget,
        sample_budget: request.sample_budget,
        near_zero_epsilon: request.near_zero_epsilon,
        seed: request.seed,
    };

    let base_pass =
        super::scan::scan_single_version(adapter, &spec(base_version), cancellation).await?;
    let compare_pass =
        super::scan::scan_single_version(adapter, &spec(compare_version), cancellation).await?;
    let projection_owned = projection.clone();
    let max_added = request.sample_budget;

    tokio::task::spawn_blocking(move || {
        super::drift::overlay_from_passes(
            base_version,
            compare_version,
            &projection_owned,
            &base_pass,
            &compare_pass,
            max_added,
        )
    })
    .await
    .map_err(|err| {
        super::EmbeddingLabError::InvalidInput(format!("version overlay worker failed: {err}"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(id: &str, values: Vec<f32>) -> SampledVector {
        let norm = values
            .iter()
            .map(|v| f64::from(*v).powi(2))
            .sum::<f64>()
            .sqrt();
        SampledVector {
            id: id.to_owned(),
            label: Some("cat".to_owned()),
            norm,
            values,
        }
    }

    #[test]
    fn deterministic_pca_repeats_identically_for_same_seed() {
        let samples = vec![
            sample("a", vec![1.0, 0.0, 0.0, 0.0]),
            sample("b", vec![2.0, 0.2, 0.0, 0.0]),
            sample("c", vec![-1.5, 0.5, 0.1, 0.0]),
        ];
        let first = compute_pca_2d(&samples, 4, 99).unwrap();
        let second = compute_pca_2d(&samples, 4, 99).unwrap();
        assert_eq!(first, second);
        assert!(first.explained_variance_ratio[0] >= first.explained_variance_ratio[1]);
        assert!(first.caveat.contains("2D PCA"));
    }

    #[test]
    fn umap_is_reported_unavailable_instead_of_faked() {
        let samples = vec![sample("a", vec![1.0, 0.0]), sample("b", vec![0.0, 1.0])];
        assert!(matches!(
            project(ProjectionAlgorithm::Umap, &samples, 2, 1),
            ProjectionOutcome::Unavailable { .. }
        ));
        assert!(matches!(
            project(ProjectionAlgorithm::Pca, &samples, 2, 1),
            ProjectionOutcome::Projected { .. }
        ));
        assert!(matches!(
            project(ProjectionAlgorithm::Pca, &samples[..1], 2, 1),
            ProjectionOutcome::TooFewSamples { sample_size: 1, .. }
        ));
    }

    #[test]
    fn pca_rejects_mismatched_sample_dimensions_and_keeps_axes_orthogonal() {
        let short = vec![sample("a", vec![1.0, 0.0]), sample("b", vec![0.0])];
        assert!(compute_pca_2d(&short, 2, 7).is_none());
        let long = vec![
            sample("a", vec![1.0, 0.0]),
            sample("b", vec![0.0, 1.0, 2.0]),
        ];
        assert!(compute_pca_2d(&long, 2, 7).is_none());

        // Closely spaced eigenvalues: Gram-Schmidt keeps axis2 strictly orthogonal to axis1.
        let centered = vec![
            1.0, 0.0, 0.0, //
            -1.0, 0.0, 0.0, //
            0.0, 0.99, 0.0, //
            0.0, -0.99, 0.0, //
            0.0, 0.0, 0.1, //
            0.0, 0.0, -0.1, //
        ];
        let (axis1, _) = power_iteration_component(&centered, 3, 42 ^ 0x1111_2222, None);
        let (axis2, _) = power_iteration_component(&centered, 3, 42 ^ 0x3333_4444, Some(&axis1));
        assert!(
            dot(&axis1, &axis2).abs() < 1e-12,
            "axes not orthogonal: dot={}",
            dot(&axis1, &axis2)
        );
    }

    fn assert_all_finite(report: &VersionOverlayReport) {
        assert!(report.mean_displacement.is_finite());
        assert!(report.max_displacement.is_finite());
        assert!(report.mean_displacement >= 0.0);
        assert!(report.max_displacement >= 0.0);
        for p in &report.points {
            assert!(p.x_a.is_finite(), "x_a non-finite for {}", p.key);
            assert!(p.y_a.is_finite(), "y_a non-finite for {}", p.key);
            if let Some(xb) = p.x_b {
                assert!(xb.is_finite(), "x_b non-finite for {}", p.key);
            }
            if let Some(yb) = p.y_b {
                assert!(yb.is_finite(), "y_b non-finite for {}", p.key);
            }
            if let Some(d) = p.displacement {
                assert!(
                    d.is_finite() && d >= 0.0,
                    "displacement invalid for {}",
                    p.key
                );
            }
            if let Some(c) = p.cosine_drift {
                assert!(
                    c.is_finite() && (0.0..=2.0).contains(&c),
                    "cosine_drift invalid for {}: {}",
                    p.key,
                    c
                );
            }
        }
    }

    #[test]
    fn version_overlay_projects_compare_vectors_onto_exact_same_pca_basis() {
        let base_samples = vec![
            sample("keep", vec![1.0, 0.0, 0.0]),
            sample("move", vec![-1.0, 0.0, 0.0]),
            sample("drop", vec![0.0, 2.0, 0.0]),
            sample("anchor", vec![0.0, -2.0, 0.0]),
        ];
        let pca = compute_pca_2d(&base_samples, 3, 42).unwrap();
        let basis = pca.basis();

        let base_vectors: BTreeMap<String, Vec<f32>> = base_samples
            .iter()
            .map(|s| (s.id.clone(), s.values.clone()))
            .collect();
        let mut compare_vectors = BTreeMap::new();
        compare_vectors.insert("keep".to_owned(), vec![1.0, 0.0, 0.0]);
        compare_vectors.insert("move".to_owned(), vec![2.5, 1.5, 0.0]);
        compare_vectors.insert("anchor".to_owned(), vec![0.0, -2.0, 0.0]);
        compare_vectors.insert("added".to_owned(), vec![0.5, 1.0, 0.0]);

        let report = compute_version_overlay(
            &basis,
            1,
            2,
            &pca.points,
            Some(&base_vectors),
            &compare_vectors,
        );
        assert_all_finite(&report);
        assert_eq!(report.base_version, 1);
        assert_eq!(report.compare_version, 2);
        assert_eq!(report.matched_count, 3);
        assert_eq!(report.added_count, 1);
        assert_eq!(report.removed_count, 1);
        assert_eq!(report.points.len(), 5);

        let by_key: BTreeMap<&str, &VersionOverlayPoint> =
            report.points.iter().map(|p| (p.key.as_str(), p)).collect();

        let keep = by_key["keep"];
        assert_eq!(keep.status, VersionPointStatus::Unchanged);
        assert_eq!(keep.displacement, Some(0.0));
        assert_eq!(keep.cosine_drift, Some(0.0));

        let moved = by_key["move"];
        assert_eq!(moved.status, VersionPointStatus::Moved);
        let expected_move_xy = basis.project_vector_f32(&compare_vectors["move"]).unwrap();
        assert_eq!(moved.x_b, Some(expected_move_xy.0));
        assert_eq!(moved.y_b, Some(expected_move_xy.1));
        assert!(moved.displacement.unwrap() > 1.0);
        assert!(moved.cosine_drift.unwrap() > 1.0);

        let dropped = by_key["drop"];
        assert_eq!(dropped.status, VersionPointStatus::OnlyInBase);
        assert_eq!(dropped.x_b, None);
        assert_eq!(dropped.y_b, None);
        assert_eq!(dropped.displacement, None);
        assert_eq!(dropped.cosine_drift, None);

        let added = by_key["added"];
        assert_eq!(added.status, VersionPointStatus::OnlyInCompare);
        let expected_add_xy = basis.project_vector_f32(&compare_vectors["added"]).unwrap();
        assert_eq!(added.x_a, expected_add_xy.0);
        assert_eq!(added.y_a, expected_add_xy.1);
        assert_eq!(added.x_b, Some(expected_add_xy.0));
        assert_eq!(added.y_b, Some(expected_add_xy.1));
        assert_eq!(added.displacement, None);
        assert_eq!(added.cosine_drift, None);
    }

    #[test]
    fn version_overlay_displacement_and_cosine_drift_magnitudes() {
        let basis = PcaBasis {
            dimensions: 3,
            mean: vec![0.0, 0.0, 0.0],
            axes: [vec![1.0, 0.0, 0.0], vec![0.0, 1.0, 0.0]],
        };
        let base_points = vec![
            PcaPoint2d {
                id: "p1".to_owned(),
                label: None,
                norm: 1.0,
                x: 0.0,
                y: 0.0,
            },
            PcaPoint2d {
                id: "p2".to_owned(),
                label: None,
                norm: 1.0,
                x: 1.0,
                y: 0.0,
            },
            PcaPoint2d {
                id: "p3".to_owned(),
                label: None,
                norm: 1.0,
                x: 1.0,
                y: 0.0,
            },
        ];
        let mut base_vectors = BTreeMap::new();
        base_vectors.insert("p1".to_owned(), vec![0.0, 0.0, 1.0]);
        base_vectors.insert("p2".to_owned(), vec![1.0, 0.0, 0.0]);
        base_vectors.insert("p3".to_owned(), vec![1.0, 0.0, 0.0]);

        let mut compare_vectors = BTreeMap::new();
        compare_vectors.insert("p1".to_owned(), vec![3.0, 4.0, 1.0]);
        compare_vectors.insert("p2".to_owned(), vec![0.0, 1.0, 0.0]);
        compare_vectors.insert("p3".to_owned(), vec![-1.0, 0.0, 0.0]);

        let report = compute_version_overlay(
            &basis,
            10,
            11,
            &base_points,
            Some(&base_vectors),
            &compare_vectors,
        );
        assert_all_finite(&report);
        assert_eq!(report.matched_count, 3);
        assert_eq!(report.added_count, 0);
        assert_eq!(report.removed_count, 0);

        let p1 = report.points.iter().find(|p| p.key == "p1").unwrap();
        assert!((p1.displacement.unwrap() - 5.0).abs() < 1e-5);

        let p2 = report.points.iter().find(|p| p.key == "p2").unwrap();
        assert!((p2.displacement.unwrap() - std::f32::consts::SQRT_2).abs() < 1e-5);
        assert!((p2.cosine_drift.unwrap() - 1.0).abs() < 1e-5);

        let p3 = report.points.iter().find(|p| p.key == "p3").unwrap();
        assert!((p3.displacement.unwrap() - 2.0).abs() < 1e-5);
        assert!((p3.cosine_drift.unwrap() - 2.0).abs() < 1e-5);

        let expected_mean = (5.0 + std::f32::consts::SQRT_2 + 2.0) / 3.0;
        assert!((report.mean_displacement - expected_mean).abs() < 1e-5);
        assert!((report.max_displacement - 5.0).abs() < 1e-5);
    }

    #[test]
    fn version_overlay_zero_drift_identity_case() {
        let samples = vec![
            sample("a", vec![1.0, 2.0, 3.0, 4.0]),
            sample("b", vec![-2.0, 0.5, 1.5, -1.0]),
            sample("c", vec![0.25, -3.0, 0.0, 2.0]),
        ];
        let pca = compute_pca_2d(&samples, 4, 7).unwrap();
        let vectors: BTreeMap<String, Vec<f32>> = samples
            .iter()
            .map(|s| (s.id.clone(), s.values.clone()))
            .collect();

        let report =
            compute_version_overlay(&pca.basis(), 5, 5, &pca.points, Some(&vectors), &vectors);
        assert_all_finite(&report);
        assert_eq!(report.matched_count, 3);
        assert_eq!(report.added_count, 0);
        assert_eq!(report.removed_count, 0);
        assert_eq!(report.mean_displacement, 0.0);
        assert_eq!(report.max_displacement, 0.0);
        for p in &report.points {
            assert_eq!(p.status, VersionPointStatus::Unchanged);
            assert_eq!(p.x_b, Some(p.x_a));
            assert_eq!(p.y_b, Some(p.y_a));
            assert_eq!(p.displacement, Some(0.0));
            assert_eq!(p.cosine_drift, Some(0.0));
        }
    }

    #[test]
    fn version_overlay_guards_against_nan_inf_and_invalid_dimensions() {
        let basis = PcaBasis {
            dimensions: 2,
            mean: vec![0.0, 0.0],
            axes: [vec![1.0, 0.0], vec![0.0, 1.0]],
        };
        let base_points = vec![
            PcaPoint2d {
                id: "bad_base".to_owned(),
                label: None,
                norm: 1.0,
                x: f64::NAN,
                y: 0.0,
            },
            PcaPoint2d {
                id: "inf_base".to_owned(),
                label: None,
                norm: 1.0,
                x: f64::INFINITY,
                y: 1.0,
            },
            PcaPoint2d {
                id: "good".to_owned(),
                label: None,
                norm: 1.0,
                x: 1.0,
                y: 0.0,
            },
            PcaPoint2d {
                id: "nan_compare".to_owned(),
                label: None,
                norm: 1.0,
                x: 2.0,
                y: 0.0,
            },
            PcaPoint2d {
                id: "wrong_dim".to_owned(),
                label: None,
                norm: 1.0,
                x: 3.0,
                y: 0.0,
            },
        ];
        let mut compare_vectors = BTreeMap::new();
        compare_vectors.insert("good".to_owned(), vec![1.0, 0.0]);
        compare_vectors.insert("nan_compare".to_owned(), vec![f32::NAN, 1.0]);
        compare_vectors.insert("wrong_dim".to_owned(), vec![1.0, 2.0, 3.0]);
        compare_vectors.insert("added_inf".to_owned(), vec![f32::INFINITY, 0.0]);

        let report = compute_version_overlay(&basis, 1, 2, &base_points, None, &compare_vectors);
        assert_all_finite(&report);
        assert_eq!(report.matched_count, 1);
        assert_eq!(report.removed_count, 2);
        assert_eq!(report.added_count, 0);

        let poisoned_basis = PcaBasis {
            dimensions: 2,
            mean: vec![f64::NAN, 0.0],
            axes: [vec![1.0, 0.0], vec![0.0, 1.0]],
        };
        assert!(poisoned_basis.project_vector(&[1.0, 0.0]).is_none());
        let poisoned_report =
            compute_version_overlay(&poisoned_basis, 1, 2, &base_points, None, &compare_vectors);
        assert_all_finite(&poisoned_report);
        assert_eq!(poisoned_report.matched_count, 0);
    }

    #[test]
    fn version_overlay_marks_orthogonal_drift_as_moved() {
        let basis = PcaBasis {
            dimensions: 3,
            mean: vec![0.0, 0.0, 0.0],
            axes: [vec![1.0, 0.0, 0.0], vec![0.0, 1.0, 0.0]],
        };
        let base_points = vec![PcaPoint2d {
            id: "orth".to_owned(),
            label: None,
            norm: 1.0,
            x: 1.0,
            y: 0.0,
        }];
        let mut base_vectors = BTreeMap::new();
        base_vectors.insert("orth".to_owned(), vec![1.0, 0.0, 0.0]);
        let mut compare_vectors = BTreeMap::new();
        compare_vectors.insert("orth".to_owned(), vec![1.0, 0.0, 1.0]);

        let report = compute_version_overlay(
            &basis,
            1,
            2,
            &base_points,
            Some(&base_vectors),
            &compare_vectors,
        );
        assert_all_finite(&report);
        assert_eq!(report.points.len(), 1);
        assert_eq!(report.points[0].status, VersionPointStatus::Moved);
        assert_eq!(report.points[0].displacement, Some(0.0));
        assert!(report.points[0].cosine_drift.unwrap() > 0.25);
    }
}
