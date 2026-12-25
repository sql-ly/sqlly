//! Version-to-version comparison by stable record ID.

use std::collections::{BTreeMap, HashSet};

use serde::{Deserialize, Serialize};

use super::projection::{VersionOverlayReport, compute_version_overlay};
use super::scan::{MAX_DRIFT_IDS, VersionPass};
use super::stats::{Uncertainty, cosine_similarity, mean_interval, welch_difference_interval};
use super::{PcaProjection2d, VersionDriftSummary};

const MAX_EXAMPLE_IDS: usize = 25;
const NEIGHBORHOOD_ANCHORS: usize = 64;
const NEIGHBORHOOD_K: usize = 5;

/// Drift statistics with their uncertainty, computed from the same bounded
/// passes as [`VersionDriftSummary`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DriftStatistics {
    pub base_version: u64,
    pub compare_version: u64,
    /// IDs retained per version for matching (capped); comparisons only see
    /// IDs present in both retained sets.
    pub retained_ids_per_version: usize,
    pub retained_ids_capped: bool,
    pub matched_ids: usize,
    /// `compare mean norm - base mean norm`, over each version's valid rows.
    pub mean_norm_delta: Option<f64>,
    pub mean_norm_delta_interval: Uncertainty,
    pub mean_cosine_similarity: Option<f64>,
    pub mean_cosine_interval: Uncertainty,
    pub neighborhood_agreement_at_5: Option<f64>,
    pub neighborhood_agreement_interval: Uncertainty,
    pub neighborhood_anchor_count: usize,
    /// Fraction of matched IDs whose vector bytes changed.
    pub changed_fraction: Option<f64>,
    pub changed_fraction_interval: Uncertainty,
    /// Per-label share in each version, when a label column was profiled.
    pub label_share_shift: BTreeMap<String, (f64, f64)>,
    pub caveats: Vec<String>,
}

pub(super) fn compare_passes(
    base_version: u64,
    compare_version: u64,
    base: &VersionPass,
    other: &VersionPass,
) -> (VersionDriftSummary, DriftStatistics) {
    let mut matched_ids = 0usize;
    let mut removed_ids = 0usize;
    let mut changed_vectors = 0usize;
    let mut changed_example_ids = Vec::new();
    let mut cosines = Vec::new();
    let mut shared_ids = Vec::new();

    for (id, base_vec) in &base.by_id {
        match other.by_id.get(id) {
            None => removed_ids += 1,
            Some(other_vec) => {
                matched_ids += 1;
                shared_ids.push(id.clone());
                let identical = base_vec.len() == other_vec.len()
                    && base_vec
                        .iter()
                        .zip(other_vec.iter())
                        .all(|(a, b)| a.to_bits() == b.to_bits());
                if !identical {
                    changed_vectors += 1;
                    if changed_example_ids.len() < MAX_EXAMPLE_IDS {
                        changed_example_ids.push(id.clone());
                    }
                }
                if let Some(cos) = cosine_similarity(base_vec, other_vec) {
                    cosines.push(cos);
                }
            }
        }
    }
    let added_ids = other
        .by_id
        .keys()
        .filter(|id| !base.by_id.contains_key(*id))
        .count();

    let mean_norm_delta = match (base.norm_distribution.mean, other.norm_distribution.mean) {
        (Some(base_mean), Some(other_mean)) => Some(other_mean - base_mean),
        _ => None,
    };
    let norm_interval = match (base.norm_distribution.mean, other.norm_distribution.mean) {
        (Some(a), Some(b)) => welch_difference_interval(
            (
                a,
                base.norm_distribution.std_dev,
                base.norm_distribution.valid_count,
            ),
            (
                b,
                other.norm_distribution.std_dev,
                other.norm_distribution.valid_count,
            ),
        ),
        _ => Uncertainty::unavailable(super::stats::IntervalMethod::WelchDifference, 0),
    };

    let overlaps = neighborhood_overlaps(&shared_ids, &base.by_id, &other.by_id, NEIGHBORHOOD_K);
    let (agreement, agreement_interval) = mean_interval(&overlaps);
    let (mean_cosine, cosine_interval) = mean_interval(&cosines);
    let min_cosine = cosines.iter().copied().reduce(f64::min);

    let summary = VersionDriftSummary {
        base_version,
        compare_version,
        matched_ids,
        added_ids,
        removed_ids,
        changed_vectors,
        mean_cosine_similarity: mean_cosine,
        min_cosine_similarity: min_cosine,
        mean_norm_delta,
        neighborhood_agreement_at_5: agreement,
        changed_example_ids,
        caveat: "Direct cosine similarity applies only when both versions come from the same embedding model and vector space; neighborhood agreement@5 is computed on up to 64 shared sampled IDs.".to_owned(),
    };

    let capped = base.by_id.len() >= MAX_DRIFT_IDS || other.by_id.len() >= MAX_DRIFT_IDS;
    let mut caveats = vec![
        "Intervals are 95% and describe sampling noise in the profiled rows, not model quality."
            .to_owned(),
        "Cosine comparison is meaningful only when both versions share one embedding model and space; for different models compare neighborhood agreement and retrieval quality instead.".to_owned(),
    ];
    if capped {
        caveats.push(format!(
            "Up to {MAX_DRIFT_IDS} sampled valid vectors per version are matched by ID; added/removed counts cover that retained sample, not the whole table."
        ));
    }
    if base.bounded_by_row_budget || other.bounded_by_row_budget {
        caveats.push("The row budget stopped at least one version's scan.".to_owned());
    }

    let changed_fraction_interval = super::stats::wilson_interval(changed_vectors, matched_ids);
    let label_share_shift = label_shift(&base.label_counts, &other.label_counts);

    let statistics = DriftStatistics {
        base_version,
        compare_version,
        retained_ids_per_version: MAX_DRIFT_IDS,
        retained_ids_capped: capped,
        matched_ids,
        mean_norm_delta,
        mean_norm_delta_interval: norm_interval,
        mean_cosine_similarity: mean_cosine,
        mean_cosine_interval: cosine_interval,
        neighborhood_agreement_at_5: agreement,
        neighborhood_agreement_interval: agreement_interval,
        neighborhood_anchor_count: overlaps.len(),
        changed_fraction: (matched_ids > 0).then(|| changed_vectors as f64 / matched_ids as f64),
        changed_fraction_interval,
        label_share_shift,
        caveats,
    };
    (summary, statistics)
}

fn label_shift(
    base: &BTreeMap<String, usize>,
    other: &BTreeMap<String, usize>,
) -> BTreeMap<String, (f64, f64)> {
    let base_total: usize = base.values().sum();
    let other_total: usize = other.values().sum();
    if base_total == 0 || other_total == 0 {
        return BTreeMap::new();
    }
    base.keys()
        .chain(other.keys())
        .map(|label| {
            let a = base.get(label).copied().unwrap_or(0) as f64 / base_total as f64;
            let b = other.get(label).copied().unwrap_or(0) as f64 / other_total as f64;
            (label.clone(), (a, b))
        })
        .collect()
}

/// Per-anchor top-k overlap between the two versions, over IDs present in
/// both.
fn neighborhood_overlaps(
    shared_ids: &[String],
    base_map: &BTreeMap<String, Vec<f32>>,
    other_map: &BTreeMap<String, Vec<f32>>,
    k: usize,
) -> Vec<f64> {
    if shared_ids.len() <= 1 {
        return Vec::new();
    }
    let base_flat: Vec<(&str, &[f32])> = shared_ids
        .iter()
        .filter_map(|id| Some((id.as_str(), base_map.get(id)?.as_slice())))
        .collect();
    let other_flat: Vec<(&str, &[f32])> = shared_ids
        .iter()
        .filter_map(|id| Some((id.as_str(), other_map.get(id)?.as_slice())))
        .collect();
    let denom = k.min(shared_ids.len() - 1);
    shared_ids
        .iter()
        .take(NEIGHBORHOOD_ANCHORS)
        .filter_map(|anchor| {
            let base_vec = base_map.get(anchor)?.as_slice();
            let other_vec = other_map.get(anchor)?.as_slice();
            let base_top = top_k_l2_neighbors(anchor, base_vec, &base_flat, denom);
            let other_top = top_k_l2_neighbors(anchor, other_vec, &other_flat, denom);
            let overlap = base_top.iter().filter(|id| other_top.contains(id)).count();
            Some(overlap as f64 / denom as f64)
        })
        .collect()
}

fn top_k_l2_neighbors<'a>(
    anchor: &str,
    anchor_vec: &[f32],
    candidates: &[(&'a str, &[f32])],
    k: usize,
) -> Vec<&'a str> {
    if k == 0 {
        return Vec::new();
    }
    let mut scored: Vec<(&'a str, f64)> = candidates
        .iter()
        .filter(|(id, _)| *id != anchor)
        .filter_map(|&(id, vec)| {
            crate::lance_util::squared_l2(anchor_vec, vec).map(|dist| (id, dist))
        })
        .collect();
    let cmp = |a: &(&str, f64), b: &(&str, f64)| a.1.total_cmp(&b.1).then_with(|| a.0.cmp(b.0));
    if scored.len() > k {
        scored.select_nth_unstable_by(k - 1, cmp);
        scored.truncate(k);
    }
    scored.sort_by(cmp);
    scored.into_iter().map(|(id, _)| id).collect()
}

/// Builds a [`VersionOverlayReport`] from two scanned [`VersionPass`]es and
/// Version A's [`PcaProjection2d`], ensuring un-sampled rows that already
/// existed in Version A's retained ID map are not falsely reported as
/// `OnlyInCompare`.
pub(super) fn overlay_from_passes(
    base_version: u64,
    compare_version: u64,
    projection: &PcaProjection2d,
    base: &VersionPass,
    other: &VersionPass,
    max_added: usize,
) -> VersionOverlayReport {
    let base_point_ids: HashSet<&str> = projection.points.iter().map(|p| p.id.as_str()).collect();

    let mut base_vectors = BTreeMap::new();
    for sample in &base.reservoir {
        if base_point_ids.contains(sample.id.as_str()) {
            base_vectors
                .entry(sample.id.clone())
                .or_insert_with(|| sample.values.clone());
        }
    }
    for id in &base_point_ids {
        if !base_vectors.contains_key(*id)
            && let Some(vec_a) = base.by_id.get(*id)
        {
            base_vectors.insert((*id).to_owned(), vec_a.clone());
        }
    }

    let mut compare_vectors = BTreeMap::new();
    for id in &base_point_ids {
        if let Some(vec_b) = other.by_id.get(*id) {
            compare_vectors.insert((*id).to_owned(), vec_b.clone());
        }
    }
    let mut added_budget = 0usize;
    for (id, vec_b) in &other.by_id {
        if added_budget >= max_added {
            break;
        }
        if !base_point_ids.contains(id.as_str()) && !base.by_id.contains_key(id) {
            compare_vectors.insert(id.clone(), vec_b.clone());
            added_budget += 1;
        }
    }

    compute_version_overlay(
        &projection.basis(),
        base_version,
        compare_version,
        &projection.points,
        Some(&base_vectors),
        &compare_vectors,
    )
}
