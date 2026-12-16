//! Sampling-based estimates of vector density and partition skew.
//!
//! Both are computed by SQLLY on a bounded, seeded sample. The skew estimate
//! clusters the sample with seeded k-means to show how evenly IVF-style
//! partitions *could* split the data; it is not a reading of any real index's
//! partitions, and every result says so.

use futures::TryStreamExt;
use serde::{Deserialize, Serialize};
use sqlly_lance::{CancellationToken, DistanceMetric, LanceAdapter, LanceError, ScanRequest};

use super::{IndexLabError, SplitMix64};
use crate::embedding_lab::{DensityOptions, NeighborDensity, neighbor_density};
use crate::lance_util::VectorColumnReader;

pub const MAX_ESTIMATE_SCAN_ROWS: usize = 100_000;
pub const MAX_ESTIMATE_SAMPLE: usize = 1_024;
pub const MAX_ESTIMATE_PARTITIONS: usize = 256;
/// Upper bound on `sample × partitions × dimensions × iterations`.
const MAX_KMEANS_WORK: u128 = 4_000_000_000;
const KMEANS_ITERATIONS: usize = 10;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VectorDistributionRequest {
    pub table: String,
    pub version: Option<u64>,
    pub vector_column: String,
    pub scan_rows: usize,
    pub sample_size: usize,
    pub partitions: usize,
    pub neighbors: usize,
    pub metric: DistanceMetric,
    pub seed: u64,
}

impl VectorDistributionRequest {
    pub fn new(table: impl Into<String>, vector_column: impl Into<String>) -> Self {
        Self {
            table: table.into(),
            version: None,
            vector_column: vector_column.into(),
            scan_rows: 20_000,
            sample_size: 512,
            partitions: 16,
            neighbors: 5,
            metric: DistanceMetric::L2,
            seed: 42,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PartitionSkewEstimate {
    pub partitions: usize,
    /// Sample members per cluster, largest first.
    pub cluster_sizes: Vec<usize>,
    pub empty_clusters: usize,
    pub max_over_mean: f64,
    pub coefficient_of_variation: f64,
    pub iterations: usize,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VectorDistributionEstimate {
    pub table: String,
    pub version: u64,
    pub rows_scanned: usize,
    pub scan_limited: bool,
    pub sample_size: usize,
    pub seed: u64,
    pub density: Option<NeighborDensity>,
    pub skew: Option<PartitionSkewEstimate>,
    pub caveats: Vec<String>,
}

pub async fn estimate_vector_distribution(
    adapter: &LanceAdapter,
    request: &VectorDistributionRequest,
    cancellation: &CancellationToken,
) -> Result<VectorDistributionEstimate, IndexLabError> {
    let invalid = |msg: String| Err(IndexLabError::InvalidInput(msg));
    if request.scan_rows == 0 || request.scan_rows > MAX_ESTIMATE_SCAN_ROWS {
        return invalid(format!("scan_rows must be in 1..={MAX_ESTIMATE_SCAN_ROWS}"));
    }
    if request.sample_size < 2 || request.sample_size > MAX_ESTIMATE_SAMPLE {
        return invalid(format!("sample_size must be in 2..={MAX_ESTIMATE_SAMPLE}"));
    }
    if request.partitions == 0 || request.partitions > MAX_ESTIMATE_PARTITIONS {
        return invalid(format!(
            "partitions must be in 1..={MAX_ESTIMATE_PARTITIONS}"
        ));
    }
    let schema = adapter
        .schema(&request.table, request.version, cancellation)
        .await
        .map_err(IndexLabError::Resolve)?;
    let mut scan = ScanRequest::new(&request.table);
    scan.version = Some(schema.resolved_version);
    scan.projection = vec![request.vector_column.clone()];
    scan.limit = request.scan_rows;
    let mut stream = adapter
        .scan(scan, cancellation.clone())
        .await
        .map_err(IndexLabError::Resolve)?
        .stream;

    let mut rng = SplitMix64(request.seed ^ 0x5e_ed0f_d157);
    let mut reservoir: Vec<(String, Vec<f32>)> = Vec::with_capacity(request.sample_size);
    let mut rows_scanned = 0usize;
    let mut valid = 0usize;
    while let Some(batch) = stream.try_next().await.map_err(IndexLabError::Resolve)? {
        if cancellation.is_cancelled() {
            return Err(IndexLabError::Resolve(LanceError::Cancelled));
        }
        let reader = VectorColumnReader::from_batch(&batch, &request.vector_column);
        if !matches!(reader, VectorColumnReader::Fixed { .. }) {
            return invalid("the vector column must be a fixed-size Float32 list".to_owned());
        }
        for row in 0..batch.num_rows() {
            rows_scanned += 1;
            let Some(values) = reader.get_slice(row) else {
                continue;
            };
            if values.iter().any(|v| !v.is_finite()) {
                continue;
            }
            valid += 1;
            if reservoir.len() < request.sample_size {
                reservoir.push((format!("row-{}", rows_scanned - 1), values.to_vec()));
            } else {
                let pick = rng.next_index(valid);
                if pick < request.sample_size {
                    reservoir[pick] = (format!("row-{}", rows_scanned - 1), values.to_vec());
                }
            }
        }
    }

    let options = DensityOptions {
        k: request.neighbors,
        max_points: request.sample_size,
        metric: request.metric,
    };
    let seed = request.seed;
    let partitions = request.partitions;
    let (density, skew) = tokio::task::spawn_blocking(move || {
        let borrowed: Vec<(&str, &[f32])> = reservoir
            .iter()
            .map(|(id, v)| (id.as_str(), v.as_slice()))
            .collect();
        let density = neighbor_density(&borrowed, options);
        let skew = kmeans_skew(&reservoir, partitions, seed);
        (density, skew)
    })
    .await
    .map_err(|err| IndexLabError::InvalidInput(format!("estimate worker failed: {err}")))?;
    let skew = skew?;

    let sample_size = valid.min(request.sample_size);
    let mut caveats = vec![
        format!("Estimate from a seeded sample of {sample_size} valid vectors among {rows_scanned} scanned rows."),
        "Partition skew comes from k-means run by SQLLY on the sample; it is not the layout of any existing index.".to_owned(),
    ];
    let scan_limited = rows_scanned >= request.scan_rows;
    if scan_limited {
        caveats
            .push("The scan stopped at its row limit; rows beyond it were not sampled.".to_owned());
    }
    Ok(VectorDistributionEstimate {
        table: request.table.clone(),
        version: schema.resolved_version,
        rows_scanned,
        scan_limited,
        sample_size,
        seed,
        density,
        skew,
        caveats,
    })
}

fn kmeans_skew(
    points: &[(String, Vec<f32>)],
    partitions: usize,
    seed: u64,
) -> Result<Option<PartitionSkewEstimate>, IndexLabError> {
    let n = points.len();
    if n < 2 || partitions > n {
        return Ok(None);
    }
    let dims = points[0].1.len();
    let work = n as u128 * partitions as u128 * dims as u128 * KMEANS_ITERATIONS as u128;
    if work > MAX_KMEANS_WORK {
        return Err(IndexLabError::InvalidInput(
            "the skew estimate is too large; lower the sample size or partition count".to_owned(),
        ));
    }
    let dist = |a: &[f32], b: &[f64]| -> f64 {
        a.iter()
            .zip(b)
            .map(|(x, y)| (f64::from(*x) - y).powi(2))
            .sum()
    };
    // k-means++ seeding into a flat contiguous `partitions * dims` buffer.
    let mut rng = SplitMix64(seed ^ 0x6b6d_6561_6e73);
    let mut centroids = Vec::with_capacity(partitions * dims);
    let first = rng.next_index(n);
    centroids.extend(points[first].1.iter().map(|v| f64::from(*v)));
    let mut nearest: Vec<f64> = points
        .iter()
        .map(|p| dist(&p.1, &centroids[..dims]))
        .collect();
    let mut chosen = 1usize;
    while chosen < partitions {
        let total: f64 = nearest.iter().sum();
        let pick = if total <= 0.0 {
            rng.next_index(n)
        } else {
            let target = (rng.next() as f64 / u64::MAX as f64) * total;
            let mut acc = 0.0;
            nearest
                .iter()
                .position(|d| {
                    acc += d;
                    acc >= target
                })
                .unwrap_or(n - 1)
        };
        let start = centroids.len();
        centroids.extend(points[pick].1.iter().map(|v| f64::from(*v)));
        let new_centroid = &centroids[start..start + dims];
        for (i, p) in points.iter().enumerate() {
            nearest[i] = nearest[i].min(dist(&p.1, new_centroid));
        }
        chosen += 1;
    }

    let mut assignment = vec![0usize; n];
    let mut sums = vec![0.0_f64; partitions * dims];
    let mut counts = vec![0usize; partitions];
    let mut iterations = 0;
    for _ in 0..KMEANS_ITERATIONS {
        iterations += 1;
        let mut changed = false;
        for (i, p) in points.iter().enumerate() {
            let best = centroids
                .chunks_exact(dims)
                .enumerate()
                .map(|(c, centroid)| (c, dist(&p.1, centroid)))
                .min_by(|a, b| a.1.total_cmp(&b.1))
                .map_or(0, |(c, _)| c);
            changed |= assignment[i] != best;
            assignment[i] = best;
        }
        sums.fill(0.0);
        counts.fill(0);
        for (i, p) in points.iter().enumerate() {
            let cluster = assignment[i];
            counts[cluster] += 1;
            let dst = &mut sums[cluster * dims..(cluster + 1) * dims];
            for (s, v) in dst.iter_mut().zip(&p.1) {
                *s += f64::from(*v);
            }
        }
        for c in 0..partitions {
            if counts[c] > 0 {
                let inv = 1.0 / counts[c] as f64;
                let dst = &mut centroids[c * dims..(c + 1) * dims];
                let src = &sums[c * dims..(c + 1) * dims];
                for (d, &sum) in dst.iter_mut().zip(src) {
                    *d = sum * inv;
                }
            }
        }
        if !changed && iterations > 1 {
            break;
        }
    }
    let mut sizes = vec![0usize; partitions];
    for a in assignment {
        sizes[a] += 1;
    }
    sizes.sort_unstable_by(|a, b| b.cmp(a));
    let mean = n as f64 / partitions as f64;
    let variance = sizes
        .iter()
        .map(|s| (*s as f64 - mean).powi(2))
        .sum::<f64>()
        / partitions as f64;
    Ok(Some(PartitionSkewEstimate {
        partitions,
        empty_clusters: sizes.iter().filter(|s| **s == 0).count(),
        max_over_mean: sizes[0] as f64 / mean,
        coefficient_of_variation: variance.sqrt() / mean,
        cluster_sizes: sizes,
        iterations,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kmeans_skew_is_deterministic_and_detects_a_dominant_cluster() {
        let mut points: Vec<(String, Vec<f32>)> = (0..30)
            .map(|i| (format!("a{i}"), vec![0.0 + i as f32 * 0.001, 0.0]))
            .collect();
        points.extend((0..3).map(|i| (format!("b{i}"), vec![100.0 + i as f32, 100.0])));
        let first = kmeans_skew(&points, 2, 9).unwrap().unwrap();
        let second = kmeans_skew(&points, 2, 9).unwrap().unwrap();
        assert_eq!(first, second);
        assert_eq!(first.cluster_sizes, vec![30, 3]);
        assert!(first.max_over_mean > 1.5);
        assert!(kmeans_skew(&points[..1], 2, 9).unwrap().is_none());
    }
}
