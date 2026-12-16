use std::collections::{BTreeSet, HashMap};

use serde::{Deserialize, Serialize};

use crate::error::{Result, RetrievalError};
use crate::id::RecordId;
use crate::metric::MetricValue;
use crate::run::{SearchHit, validate_hits};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RankChange {
    Added,
    Removed,
    Moved,
    Unchanged,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TieSensitivity {
    NotApplicable,
    NotSensitive,
    Sensitive,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RankDiff {
    pub record_id: RecordId,
    pub baseline_rank: Option<usize>,
    pub candidate_rank: Option<usize>,
    pub rank_delta: Option<i64>,
    pub change: RankChange,
    pub tie_sensitivity: TieSensitivity,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RankDiffReport {
    pub rows: Vec<RankDiff>,
    pub jaccard: MetricValue<f64>,
    pub has_equal_score_ties: bool,
    pub has_unknown_tie_sensitivity: bool,
}

pub fn paired_rank_diff(baseline: &[SearchHit], candidate: &[SearchHit]) -> Result<RankDiffReport> {
    validate_hits(baseline, baseline.len())?;
    validate_hits(candidate, candidate.len())?;
    paired_rank_diff_validated(baseline, candidate)
}

pub(crate) fn paired_rank_diff_validated(
    baseline: &[SearchHit],
    candidate: &[SearchHit],
) -> Result<RankDiffReport> {
    let baseline_ranks = ranks(baseline);
    let candidate_ranks = ranks(candidate);
    let baseline_score_counts = score_counts(baseline);
    let candidate_score_counts = score_counts(candidate);
    let ids: BTreeSet<&RecordId> = baseline_ranks
        .keys()
        .chain(candidate_ranks.keys())
        .copied()
        .collect();
    let intersection = baseline_ranks
        .keys()
        .filter(|id| candidate_ranks.contains_key(*id))
        .count();
    let union = ids.len();
    let jaccard = if union == 0 {
        MetricValue::not_applicable("both rankings are empty")
    } else {
        MetricValue::available(intersection as f64 / union as f64)
    };

    let mut rows = Vec::with_capacity(ids.len());
    let mut has_equal_score_ties = false;
    let mut has_unknown_tie_sensitivity = false;
    for record_id in ids {
        let baseline_rank = baseline_ranks.get(record_id).copied();
        let candidate_rank = candidate_ranks.get(record_id).copied();
        let (change, rank_delta, tie_sensitivity) = match (baseline_rank, candidate_rank) {
            (None, Some(_)) => (RankChange::Added, None, TieSensitivity::NotApplicable),
            (Some(_), None) => (RankChange::Removed, None, TieSensitivity::NotApplicable),
            (Some(baseline), Some(candidate)) if baseline == candidate => {
                (RankChange::Unchanged, Some(0), TieSensitivity::NotSensitive)
            }
            (Some(baseline_rank_value), Some(candidate_rank_value)) => {
                let baseline_i64 = to_i64(baseline_rank_value)?;
                let candidate_i64 = to_i64(candidate_rank_value)?;
                let delta = baseline_i64.checked_sub(candidate_i64).ok_or_else(|| {
                    RetrievalError::InvalidDomain("rank delta exceeds i64".into())
                })?;
                let baseline_hit = &baseline[baseline_rank_value - 1];
                let candidate_hit = &candidate[candidate_rank_value - 1];
                let sensitivity = match (baseline_hit.score, candidate_hit.score) {
                    (Some(b_score), Some(c_score)) => {
                        if baseline_score_counts
                            .get(&b_score.to_bits())
                            .is_some_and(|&count| count > 1)
                            || candidate_score_counts
                                .get(&c_score.to_bits())
                                .is_some_and(|&count| count > 1)
                        {
                            TieSensitivity::Sensitive
                        } else {
                            TieSensitivity::NotSensitive
                        }
                    }
                    _ => TieSensitivity::Unknown,
                };
                (RankChange::Moved, Some(delta), sensitivity)
            }
            (None, None) => unreachable!("union IDs occur in at least one ranking"),
        };
        has_equal_score_ties |= tie_sensitivity == TieSensitivity::Sensitive;
        has_unknown_tie_sensitivity |= tie_sensitivity == TieSensitivity::Unknown;
        rows.push(RankDiff {
            record_id: record_id.clone(),
            baseline_rank,
            candidate_rank,
            rank_delta,
            change,
            tie_sensitivity,
        });
    }
    Ok(RankDiffReport {
        rows,
        jaccard,
        has_equal_score_ties,
        has_unknown_tie_sensitivity,
    })
}

fn ranks(hits: &[SearchHit]) -> HashMap<&RecordId, usize> {
    let mut map = HashMap::with_capacity(hits.len());
    for (index, hit) in hits.iter().enumerate() {
        map.insert(&hit.record_id, index + 1);
    }
    map
}

fn score_counts(hits: &[SearchHit]) -> HashMap<u64, usize> {
    let mut counts = HashMap::with_capacity(hits.len());
    for hit in hits {
        if let Some(score) = hit.score {
            *counts.entry(score.to_bits()).or_insert(0) += 1;
        }
    }
    counts
}

fn to_i64(rank: usize) -> Result<i64> {
    i64::try_from(rank).map_err(|_| RetrievalError::InvalidDomain("rank exceeds i64".into()))
}
