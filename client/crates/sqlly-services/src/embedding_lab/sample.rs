//! Statistics computed on the bounded, seeded reservoir sample: per-component
//! distributions and within-sample nearest-neighbor density.

use serde::{Deserialize, Serialize};
use sqlly_lance::DistanceMetric;

use super::NormHistogramBin;
use super::scan::SampledVector;
use super::stats::{build_histogram, cosine_similarity, sorted_percentile, squared_l2};

pub const MAX_DENSITY_SAMPLE: usize = 1_024;
pub const MAX_DENSITY_K: usize = 32;
const EXTREME_EXAMPLES: usize = 10;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ComponentSummary {
    pub index: usize,
    pub mean: f64,
    pub std_dev: f64,
    pub min: f64,
    pub p05: f64,
    pub p50: f64,
    pub p95: f64,
    pub max: f64,
    pub zero_fraction: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ComponentDistributions {
    pub sample_size: usize,
    pub dimensions: usize,
    pub seed: u64,
    pub components: Vec<ComponentSummary>,
    /// Components whose value never varies in the sample. A fact about the
    /// sample, not proof of a broken model.
    pub constant_component_indices: Vec<usize>,
    pub caveat: String,
}

pub(super) fn component_distributions(
    samples: &[SampledVector],
    dimensions: usize,
    seed: u64,
) -> Option<ComponentDistributions> {
    if samples.is_empty() || dimensions == 0 {
        return None;
    }
    let n = samples.len();
    let mut column = Vec::with_capacity(n);
    let mut components = Vec::with_capacity(dimensions);
    let mut constant_component_indices = Vec::new();
    for index in 0..dimensions {
        column.clear();
        column.extend(samples.iter().map(|s| f64::from(s.values[index])));
        let mean = column.iter().sum::<f64>() / n as f64;
        let std_dev = if n >= 2 {
            (column.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / (n - 1) as f64).sqrt()
        } else {
            0.0
        };
        let zero_fraction = column.iter().filter(|v| **v == 0.0).count() as f64 / n as f64;
        column.sort_by(f64::total_cmp);
        if column.first() == column.last() {
            constant_component_indices.push(index);
        }
        components.push(ComponentSummary {
            index,
            mean,
            std_dev,
            min: column[0],
            p05: sorted_percentile(&column, 0.05).unwrap_or(column[0]),
            p50: sorted_percentile(&column, 0.50).unwrap_or(column[0]),
            p95: sorted_percentile(&column, 0.95).unwrap_or(column[n - 1]),
            max: column[n - 1],
            zero_fraction,
        });
    }
    Some(ComponentDistributions {
        sample_size: n,
        dimensions,
        seed,
        components,
        constant_component_indices,
        caveat: format!(
            "Per-component statistics come from a seeded sample of {n} valid vectors, not the full column."
        ),
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DensityOptions {
    /// Neighbors averaged per point for the k-NN distance.
    pub k: usize,
    /// How many sampled vectors to compare all-pairs (O(n²·d)).
    pub max_points: usize,
    pub metric: DistanceMetric,
}

impl Default for DensityOptions {
    fn default() -> Self {
        Self {
            k: 5,
            max_points: 512,
            metric: DistanceMetric::L2,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NeighborDistance {
    pub id: String,
    pub nearest: f64,
    pub mean_k: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NeighborDensity {
    pub metric: DistanceMetric,
    pub k: usize,
    pub sample_size: usize,
    pub nearest_p10: Option<f64>,
    pub nearest_p50: Option<f64>,
    pub nearest_p90: Option<f64>,
    pub mean_k_p50: Option<f64>,
    pub mean_k_histogram: Vec<NormHistogramBin>,
    /// Smallest mean k-NN distance first.
    pub densest: Vec<NeighborDistance>,
    /// Largest mean k-NN distance first.
    pub sparsest: Vec<NeighborDistance>,
    /// Points whose nearest sampled neighbor is at distance zero.
    pub zero_distance_points: usize,
    pub caveat: String,
}

/// All-pairs k-NN distances inside a bounded sample. Neighbors are only other
/// sampled vectors, so real corpus neighbors can be closer: this is labeled a
/// sample estimate everywhere it is shown.
pub fn neighbor_density(
    points: &[(&str, &[f32])],
    options: DensityOptions,
) -> Option<NeighborDensity> {
    let n = points.len().min(options.max_points.min(MAX_DENSITY_SAMPLE));
    let k = options.k.clamp(1, MAX_DENSITY_K);
    if n < 2 {
        return None;
    }
    let points = &points[..n];
    let k = k.min(n - 1);

    // Pre-normalize once for Cosine so each pair reduces to a single dot product.
    let unit_cosine: Option<Vec<Option<Vec<f64>>>> = if options.metric == DistanceMetric::Cosine {
        Some(
            points
                .iter()
                .map(|(_, v)| {
                    let norm_sq: f64 = v.iter().map(|&x| f64::from(x) * f64::from(x)).sum();
                    let norm = norm_sq.sqrt();
                    if norm > 0.0 && norm.is_finite() {
                        Some(v.iter().map(|&x| f64::from(x) / norm).collect())
                    } else {
                        None
                    }
                })
                .collect(),
        )
    } else {
        None
    };

    // Compute only upper triangle (j > i) and mirror into a symmetric flat matrix.
    let mut matrix = vec![0.0_f64; n * n];
    for i in 0..n {
        for j in (i + 1)..n {
            let d = match (&unit_cosine, options.metric) {
                (Some(units), DistanceMetric::Cosine) => match (&units[i], &units[j]) {
                    (Some(a), Some(b)) if a.len() == b.len() => {
                        let dot: f64 = a.iter().zip(b.iter()).map(|(x, y)| x * y).sum();
                        1.0 - dot.clamp(-1.0, 1.0)
                    }
                    _ => 1.0,
                },
                _ => distance(options.metric, points[i].1, points[j].1),
            };
            matrix[i * n + j] = d;
            matrix[j * n + i] = d;
        }
    }

    let mut rows = Vec::with_capacity(n);
    let mut row_dists = Vec::with_capacity(n - 1);
    for (i, &(id, _)) in points.iter().enumerate() {
        row_dists.clear();
        let row = &matrix[i * n..(i + 1) * n];
        row_dists.extend_from_slice(&row[..i]);
        row_dists.extend_from_slice(&row[i + 1..]);
        if row_dists.len() > k {
            row_dists.select_nth_unstable_by(k - 1, f64::total_cmp);
        }
        let top_k = &row_dists[..k];
        let nearest = top_k.iter().copied().fold(f64::INFINITY, f64::min);
        let mean_k = top_k.iter().sum::<f64>() / k as f64;
        rows.push(NeighborDistance {
            id: id.to_owned(),
            nearest,
            mean_k,
        });
    }
    let mut nearest: Vec<f64> = rows.iter().map(|r| r.nearest).collect();
    nearest.sort_by(f64::total_cmp);
    let mut mean_k: Vec<f64> = rows.iter().map(|r| r.mean_k).collect();
    mean_k.sort_by(f64::total_cmp);
    let zero_distance_points = nearest.iter().filter(|d| **d == 0.0).count();

    rows.sort_by(|a, b| a.mean_k.total_cmp(&b.mean_k).then_with(|| a.id.cmp(&b.id)));
    let densest = rows.iter().take(EXTREME_EXAMPLES).cloned().collect();
    let sparsest = rows.iter().rev().take(EXTREME_EXAMPLES).cloned().collect();

    Some(NeighborDensity {
        metric: options.metric,
        k,
        sample_size: n,
        nearest_p10: sorted_percentile(&nearest, 0.10),
        nearest_p50: sorted_percentile(&nearest, 0.50),
        nearest_p90: sorted_percentile(&nearest, 0.90),
        mean_k_p50: sorted_percentile(&mean_k, 0.50),
        mean_k_histogram: build_histogram(&mean_k, mean_k[0], mean_k[n - 1], 8),
        densest,
        sparsest,
        zero_distance_points,
        caveat: format!(
            "Estimate: neighbors are searched only among {n} sampled vectors, so true corpus neighbors may be closer. Sparse points are unusual, not necessarily wrong."
        ),
    })
}

pub(super) fn density_from_reservoir(
    samples: &[SampledVector],
    options: DensityOptions,
) -> Option<NeighborDensity> {
    let points: Vec<(&str, &[f32])> = samples
        .iter()
        .take(options.max_points.min(MAX_DENSITY_SAMPLE))
        .map(|s| (s.id.as_str(), s.values.as_slice()))
        .collect();
    neighbor_density(&points, options)
}

/// Distance under `metric`, matching Lance's conventions: L2 is squared
/// Euclidean, cosine is `1 - cos`, dot is `1 - a·b`.
pub fn distance(metric: DistanceMetric, a: &[f32], b: &[f32]) -> f64 {
    match metric {
        DistanceMetric::L2 => squared_l2(a, b),
        DistanceMetric::Cosine => 1.0 - cosine_similarity(a, b).unwrap_or(0.0),
        DistanceMetric::Dot => {
            crate::lance_util::dot_product(a, b).map_or(f64::INFINITY, |dot| 1.0 - dot)
        }
        DistanceMetric::Hamming => {
            if a.len() != b.len() {
                f64::INFINITY
            } else {
                a.iter()
                    .zip(b.iter())
                    .filter(|(x, y)| x.to_bits() != y.to_bits())
                    .count() as f64
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn density_separates_a_tight_cluster_from_an_isolated_point() {
        let mut points: Vec<(String, Vec<f32>)> = (0..6)
            .map(|i| (format!("c{i}"), vec![1.0 + i as f32 * 0.01, 0.0]))
            .collect();
        points.push(("far".to_owned(), vec![50.0, 50.0]));
        let borrowed: Vec<(&str, &[f32])> = points
            .iter()
            .map(|(id, vec)| (id.as_str(), vec.as_slice()))
            .collect();
        let density = neighbor_density(
            &borrowed,
            DensityOptions {
                k: 2,
                ..DensityOptions::default()
            },
        )
        .unwrap();
        assert_eq!(density.sparsest[0].id, "far");
        assert_eq!(density.sample_size, 7);
        assert!(density.caveat.starts_with("Estimate"));
        assert!(neighbor_density(&borrowed[..1], DensityOptions::default()).is_none());
    }

    #[test]
    fn component_distributions_flag_constant_components() {
        let samples: Vec<SampledVector> = (0..4)
            .map(|i| SampledVector {
                id: format!("v{i}"),
                label: None,
                norm: 1.0,
                values: vec![i as f32, 0.5],
            })
            .collect();
        let dist = component_distributions(&samples, 2, 7).unwrap();
        assert_eq!(dist.constant_component_indices, vec![1]);
        assert_eq!(dist.components[0].min, 0.0);
        assert_eq!(dist.components[0].max, 3.0);
        assert_eq!(dist.components[0].zero_fraction, 0.25);
    }

    #[test]
    fn dot_distance_validates_length_and_finiteness_and_density_handles_non_finite() {
        assert_eq!(
            distance(DistanceMetric::Dot, &[2.0, 3.0], &[4.0, 5.0]),
            -22.0
        );
        assert_eq!(
            distance(DistanceMetric::Dot, &[1.0, 2.0], &[1.0]),
            f64::INFINITY
        );
        assert_eq!(
            distance(DistanceMetric::Dot, &[f32::NAN, 1.0], &[1.0, 1.0]),
            f64::INFINITY
        );
        assert_eq!(
            distance(DistanceMetric::Dot, &[f32::INFINITY, 1.0], &[1.0, 1.0]),
            f64::INFINITY
        );

        let a = [1.0_f32, 0.0];
        let b = [f32::NAN, 0.0];
        let density = neighbor_density(
            &[("a", &a), ("b", &b)],
            DensityOptions {
                k: 1,
                metric: DistanceMetric::Dot,
                ..DensityOptions::default()
            },
        )
        .unwrap();
        assert!(density.mean_k_histogram.is_empty());
    }
}
