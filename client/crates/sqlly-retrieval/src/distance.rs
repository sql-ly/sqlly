use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashSet};

use serde::{Deserialize, Serialize};

use crate::error::{Result, RetrievalError, VectorError};
use crate::id::RecordId;
use crate::metric::MetricValue;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VectorMetric {
    Euclidean,
    Cosine,
    DotProduct,
}

impl VectorMetric {
    pub fn evaluate(self, left: &[f64], right: &[f64]) -> std::result::Result<f64, VectorError> {
        match self {
            Self::Euclidean => euclidean_distance(left, right),
            Self::Cosine => cosine_distance(left, right),
            Self::DotProduct => dot_product(left, right),
        }
    }

    fn compare(self, left: f64, right: f64) -> Ordering {
        match self {
            Self::Euclidean | Self::Cosine => left.total_cmp(&right),
            Self::DotProduct => right.total_cmp(&left),
        }
    }

    fn is_at_least_as_good(self, value: f64, cutoff: f64) -> bool {
        match self {
            Self::Euclidean | Self::Cosine => value.total_cmp(&cutoff) != Ordering::Greater,
            Self::DotProduct => value.total_cmp(&cutoff) != Ordering::Less,
        }
    }
}

fn validate_vector(vector: &[f64], name: &'static str) -> std::result::Result<(), VectorError> {
    if vector.is_empty() {
        return Err(VectorError::EmptyVector);
    }
    if let Some(index) = vector.iter().position(|value| !value.is_finite()) {
        return Err(VectorError::NonFiniteValue {
            vector: name,
            index,
        });
    }
    Ok(())
}

fn validate_pair(left: &[f64], right: &[f64]) -> std::result::Result<(), VectorError> {
    validate_vector(left, "left")?;
    validate_vector(right, "right")?;
    if left.len() != right.len() {
        return Err(VectorError::DimensionMismatch {
            left: left.len(),
            right: right.len(),
        });
    }
    Ok(())
}

pub fn euclidean_distance(left: &[f64], right: &[f64]) -> std::result::Result<f64, VectorError> {
    if left.is_empty() || left.len() != right.len() {
        validate_pair(left, right)?;
    }
    let mut s0 = 0.0_f64;
    let mut s1 = 0.0_f64;
    let mut s2 = 0.0_f64;
    let mut s3 = 0.0_f64;
    let (chunks_l, rem_l) = left.as_chunks::<4>();
    let (chunks_r, rem_r) = right.as_chunks::<4>();
    for (l, r) in chunks_l.iter().zip(chunks_r) {
        let d0 = l[0] - r[0];
        let d1 = l[1] - r[1];
        let d2 = l[2] - r[2];
        let d3 = l[3] - r[3];
        s0 += d0 * d0;
        s1 += d1 * d1;
        s2 += d2 * d2;
        s3 += d3 * d3;
    }
    for (&l, &r) in rem_l.iter().zip(rem_r) {
        let d = l - r;
        s0 += d * d;
    }
    let distance = ((s0 + s1) + (s2 + s3)).sqrt();
    if !distance.is_finite() {
        validate_pair(left, right)?;
        return Err(VectorError::NonFiniteComputation);
    }
    Ok(distance)
}

pub fn dot_product(left: &[f64], right: &[f64]) -> std::result::Result<f64, VectorError> {
    if left.is_empty() || left.len() != right.len() {
        validate_pair(left, right)?;
    }
    let mut p0 = 0.0_f64;
    let mut p1 = 0.0_f64;
    let mut p2 = 0.0_f64;
    let mut p3 = 0.0_f64;
    let (chunks_l, rem_l) = left.as_chunks::<4>();
    let (chunks_r, rem_r) = right.as_chunks::<4>();
    for (l, r) in chunks_l.iter().zip(chunks_r) {
        p0 += l[0] * r[0];
        p1 += l[1] * r[1];
        p2 += l[2] * r[2];
        p3 += l[3] * r[3];
    }
    for (&l, &r) in rem_l.iter().zip(rem_r) {
        p0 += l * r;
    }
    let product = (p0 + p1) + (p2 + p3);
    if !product.is_finite() {
        validate_pair(left, right)?;
        return Err(VectorError::NonFiniteComputation);
    }
    Ok(product)
}

pub fn cosine_distance(left: &[f64], right: &[f64]) -> std::result::Result<f64, VectorError> {
    if left.is_empty() || left.len() != right.len() {
        validate_pair(left, right)?;
    }
    let mut p0 = 0.0_f64;
    let mut p1 = 0.0_f64;
    let mut p2 = 0.0_f64;
    let mut p3 = 0.0_f64;
    let mut l0 = 0.0_f64;
    let mut l1 = 0.0_f64;
    let mut l2 = 0.0_f64;
    let mut l3 = 0.0_f64;
    let mut r0 = 0.0_f64;
    let mut r1 = 0.0_f64;
    let mut r2 = 0.0_f64;
    let mut r3 = 0.0_f64;
    let (chunks_l, rem_l) = left.as_chunks::<4>();
    let (chunks_r, rem_r) = right.as_chunks::<4>();
    for (l, r) in chunks_l.iter().zip(chunks_r) {
        p0 += l[0] * r[0];
        p1 += l[1] * r[1];
        p2 += l[2] * r[2];
        p3 += l[3] * r[3];
        l0 += l[0] * l[0];
        l1 += l[1] * l[1];
        l2 += l[2] * l[2];
        l3 += l[3] * l[3];
        r0 += r[0] * r[0];
        r1 += r[1] * r[1];
        r2 += r[2] * r[2];
        r3 += r[3] * r[3];
    }
    for (&l, &r) in rem_l.iter().zip(rem_r) {
        p0 += l * r;
        l0 += l * l;
        r0 += r * r;
    }
    let product = (p0 + p1) + (p2 + p3);
    let left_squared_norm = (l0 + l1) + (l2 + l3);
    let right_squared_norm = (r0 + r1) + (r2 + r3);
    if product.is_finite()
        && left_squared_norm.is_finite()
        && right_squared_norm.is_finite()
        && left_squared_norm >= f64::MIN_POSITIVE
        && right_squared_norm >= f64::MIN_POSITIVE
    {
        let distance = 1.0 - product / (left_squared_norm.sqrt() * right_squared_norm.sqrt());
        if distance.is_finite() {
            return Ok(distance);
        }
    }
    cosine_distance_slow(left, right)
}

fn cosine_distance_with_left_norm(
    left: &[f64],
    left_norm: f64,
    right: &[f64],
) -> std::result::Result<f64, VectorError> {
    if left.is_empty() || left.len() != right.len() {
        validate_pair(left, right)?;
    }
    let mut p0 = 0.0_f64;
    let mut p1 = 0.0_f64;
    let mut p2 = 0.0_f64;
    let mut p3 = 0.0_f64;
    let mut r0 = 0.0_f64;
    let mut r1 = 0.0_f64;
    let mut r2 = 0.0_f64;
    let mut r3 = 0.0_f64;
    let (chunks_l, rem_l) = left.as_chunks::<4>();
    let (chunks_r, rem_r) = right.as_chunks::<4>();
    for (l, r) in chunks_l.iter().zip(chunks_r) {
        p0 += l[0] * r[0];
        p1 += l[1] * r[1];
        p2 += l[2] * r[2];
        p3 += l[3] * r[3];
        r0 += r[0] * r[0];
        r1 += r[1] * r[1];
        r2 += r[2] * r[2];
        r3 += r[3] * r[3];
    }
    for (&l, &r) in rem_l.iter().zip(rem_r) {
        p0 += l * r;
        r0 += r * r;
    }
    let product = (p0 + p1) + (p2 + p3);
    let right_squared_norm = (r0 + r1) + (r2 + r3);
    if product.is_finite()
        && right_squared_norm.is_finite()
        && right_squared_norm >= f64::MIN_POSITIVE
    {
        let distance = 1.0 - product / (left_norm * right_squared_norm.sqrt());
        if distance.is_finite() {
            return Ok(distance);
        }
    }
    cosine_distance_slow(left, right)
}

#[cold]
fn cosine_distance_slow(left: &[f64], right: &[f64]) -> std::result::Result<f64, VectorError> {
    validate_pair(left, right)?;
    let left_scale = max_abs(left);
    if left_scale == 0.0 {
        return Err(VectorError::ZeroNorm { vector: "left" });
    }
    let right_scale = max_abs(right);
    if right_scale == 0.0 {
        return Err(VectorError::ZeroNorm { vector: "right" });
    }
    let mut product = 0.0_f64;
    let mut left_sq = 0.0_f64;
    let mut right_sq = 0.0_f64;
    for (&l, &r) in left.iter().zip(right) {
        let sl = l / left_scale;
        let sr = r / right_scale;
        product += sl * sr;
        left_sq += sl * sl;
        right_sq += sr * sr;
    }
    let distance = 1.0 - product / (left_sq.sqrt() * right_sq.sqrt());
    if !distance.is_finite() {
        return Err(VectorError::NonFiniteComputation);
    }
    Ok(distance)
}

fn max_abs(vector: &[f64]) -> f64 {
    vector.iter().fold(0.0_f64, |acc, &v| acc.max(v.abs()))
}

fn squared_norm(vector: &[f64]) -> f64 {
    let mut s0 = 0.0_f64;
    let mut s1 = 0.0_f64;
    let mut s2 = 0.0_f64;
    let mut s3 = 0.0_f64;
    let (chunks, rem) = vector.as_chunks::<4>();
    for chunk in chunks {
        s0 += chunk[0] * chunk[0];
        s1 += chunk[1] * chunk[1];
        s2 += chunk[2] * chunk[2];
        s3 += chunk[3] * chunk[3];
    }
    for &value in rem {
        s0 += value * value;
    }
    (s0 + s1) + (s2 + s3)
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExactNeighbor {
    pub record_id: RecordId,
    pub metric_value: f64,
}

fn score_corpus<'a>(
    query: &[f64],
    corpus: &'a BTreeMap<RecordId, Vec<f64>>,
    metric: VectorMetric,
) -> Result<Vec<(&'a RecordId, f64)>> {
    validate_vector(query, "query")?;
    let query_norm = if metric == VectorMetric::Cosine {
        let sq = squared_norm(query);
        (sq.is_finite() && sq >= f64::MIN_POSITIVE).then(|| sq.sqrt())
    } else {
        None
    };
    let mut scored = Vec::with_capacity(corpus.len());
    for (record_id, vector) in corpus {
        record_id.validate("corpus record ID")?;
        let metric_value = match (metric, query_norm) {
            (VectorMetric::Cosine, Some(norm)) => {
                cosine_distance_with_left_norm(query, norm, vector)?
            }
            _ => metric.evaluate(query, vector)?,
        };
        scored.push((record_id, metric_value));
    }
    Ok(scored)
}

pub fn exact_neighbors(
    query: &[f64],
    corpus: &BTreeMap<RecordId, Vec<f64>>,
    metric: VectorMetric,
    top_k: usize,
) -> Result<Vec<ExactNeighbor>> {
    if top_k == 0 {
        return Err(RetrievalError::ZeroK);
    }
    let mut scored = score_corpus(query, corpus, metric)?;
    let cmp = |left: &(&RecordId, f64), right: &(&RecordId, f64)| {
        metric
            .compare(left.1, right.1)
            .then_with(|| left.0.cmp(right.0))
    };
    if scored.len() > top_k {
        scored.select_nth_unstable_by(top_k, cmp);
        scored.truncate(top_k);
    }
    scored.sort_unstable_by(cmp);
    Ok(scored
        .into_iter()
        .map(|(record_id, metric_value)| ExactNeighbor {
            record_id: record_id.clone(),
            metric_value,
        })
        .collect())
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AnnRecall {
    pub recall: MetricValue<f64>,
    pub exact_at_k: Vec<ExactNeighbor>,
    pub tie_inclusive_ids: BTreeSet<RecordId>,
    pub matched_ids: BTreeSet<RecordId>,
}

pub fn tie_inclusive_ann_recall(
    query: &[f64],
    corpus: &BTreeMap<RecordId, Vec<f64>>,
    ann_ids: &[RecordId],
    metric: VectorMetric,
    top_k: usize,
) -> Result<AnnRecall> {
    if top_k == 0 {
        return Err(RetrievalError::ZeroK);
    }
    let mut scored = score_corpus(query, corpus, metric)?;
    if scored.is_empty() {
        return Ok(AnnRecall {
            recall: MetricValue::not_applicable("the exact corpus is empty"),
            exact_at_k: Vec::new(),
            tie_inclusive_ids: BTreeSet::new(),
            matched_ids: BTreeSet::new(),
        });
    }
    let cmp = |left: &(&RecordId, f64), right: &(&RecordId, f64)| {
        metric
            .compare(left.1, right.1)
            .then_with(|| left.0.cmp(right.0))
    };
    let k = top_k.min(scored.len());
    if scored.len() > k {
        scored.select_nth_unstable_by(k - 1, cmp);
    }
    scored[..k].sort_unstable_by(cmp);
    let cutoff = scored[k - 1].1;
    let exact_at_k: Vec<_> = scored[..k]
        .iter()
        .map(|&(record_id, metric_value)| ExactNeighbor {
            record_id: record_id.clone(),
            metric_value,
        })
        .collect();
    let tie_inclusive_ids: BTreeSet<_> = scored
        .iter()
        .filter(|&&(_, value)| metric.is_at_least_as_good(value, cutoff))
        .map(|&(record_id, _)| record_id.clone())
        .collect();
    let mut seen = HashSet::with_capacity(ann_ids.len());
    for record_id in ann_ids {
        if !seen.insert(record_id) {
            return Err(RetrievalError::DuplicateRecord(record_id.clone()));
        }
    }
    let matched_ids = ann_ids
        .iter()
        .take(top_k)
        .filter(|record_id| tie_inclusive_ids.contains(*record_id))
        .cloned()
        .collect::<BTreeSet<_>>();
    // The tie set only decides which ANN hits count as correct; the
    // denominator stays the K exact slots, so a perfect ANN answer that picks
    // any members of a tie at the cutoff scores 1.0 rather than being
    // penalized for neighbors it had no room to return.
    let recall = (matched_ids.len() as f64 / exact_at_k.len() as f64).min(1.0);
    Ok(AnnRecall {
        recall: MetricValue::available(recall),
        exact_at_k,
        tie_inclusive_ids,
        matched_ids,
    })
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RankingList {
    pub channel: String,
    pub ordered_ids: Vec<RecordId>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FusedRecord {
    pub record_id: RecordId,
    pub score: f64,
    pub component_ranks: BTreeMap<String, usize>,
}

/// The conventional RRF `k`: each list contributes `1 / (k + rank)` with
/// one-based ranks. Shared by every adapter so fused scores agree everywhere.
pub const DEFAULT_RRF_RANK_CONSTANT: u32 = 60;

/// Reciprocal rank fusion over named ranked lists. Records are ordered by fused
/// score, ties broken by record ID; `component_ranks` keeps each list's rank.
/// This is the single RRF implementation; adapters (for example the Lance
/// hybrid search) map their native row identities onto [`RecordId`]s and call it.
pub fn reciprocal_rank_fusion(
    rankings: &[RankingList],
    rank_constant: u32,
) -> Result<Vec<FusedRecord>> {
    if rank_constant == 0 {
        return Err(RetrievalError::InvalidDomain(
            "RRF rank constant must be greater than zero".into(),
        ));
    }
    let mut rankings: Vec<_> = rankings.iter().collect();
    rankings.sort_by(|left, right| left.channel.cmp(&right.channel));
    let mut channels = HashSet::with_capacity(rankings.len());
    let mut accumulated: BTreeMap<RecordId, (f64, BTreeMap<String, usize>)> = BTreeMap::new();
    for ranking in rankings {
        if ranking.channel.trim().is_empty() {
            return Err(RetrievalError::InvalidDomain(
                "RRF channel must not be empty".into(),
            ));
        }
        if !channels.insert(ranking.channel.as_str()) {
            return Err(RetrievalError::InvalidDomain(format!(
                "duplicate RRF channel `{}`",
                ranking.channel
            )));
        }
        let mut seen = HashSet::with_capacity(ranking.ordered_ids.len());
        for (index, record_id) in ranking.ordered_ids.iter().enumerate() {
            record_id.validate("RRF record ID")?;
            if !seen.insert(record_id) {
                return Err(RetrievalError::DuplicateRecord(record_id.clone()));
            }
            let rank = index + 1;
            let contribution = 1.0_f64 / (rank_constant as f64 + rank as f64);
            let entry = accumulated
                .entry(record_id.clone())
                .or_insert_with(|| (0.0_f64, BTreeMap::new()));
            entry.0 += contribution;
            entry.1.insert(ranking.channel.clone(), rank);
        }
    }

    let mut fused: Vec<_> = accumulated
        .into_iter()
        .map(|(record_id, (score, component_ranks))| FusedRecord {
            record_id,
            score,
            component_ranks,
        })
        .collect();
    fused.sort_by(|left, right| {
        right
            .score
            .total_cmp(&left.score)
            .then_with(|| left.record_id.cmp(&right.record_id))
    });
    Ok(fused)
}
