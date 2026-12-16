//! 2D projections of the bounded sample.
//!
//! PCA is implemented here with deterministic, seeded power iteration. UMAP is
//! listed so the UI can show it, but it is reported unavailable: no vetted
//! pure-Rust UMAP implementation is in the dependency tree, and a hand-rolled
//! approximation would not be honest to label as UMAP.

use serde::{Deserialize, Serialize};

use super::scan::SampledVector;
use super::stats::{dot, splitmix64};
use super::{PcaPoint2d, PcaProjection2d};

const PCA_CAVEAT: &str = "2D PCA projection preserves linear variance directions on the bounded sample, not exact high-dimensional neighbor distances.";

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

    let (coords2, energy2) = if dimensions >= 2 {
        let (axis2, e2) =
            power_iteration_component(&centered, dimensions, seed ^ 0x3333_4444, Some(&axis1));
        (
            centered
                .chunks_exact(dimensions)
                .map(|row| dot(row, &axis2))
                .collect(),
            e2,
        )
    } else {
        (vec![0.0; n], 0.0)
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
        caveat: PCA_CAVEAT.to_owned(),
    })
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
}
