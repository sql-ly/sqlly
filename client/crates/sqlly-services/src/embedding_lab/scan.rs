//! One bounded, streaming pass over a vector column at a pinned version.
//!
//! Batches are consumed one at a time with `try_next`; only bounded state
//! (counters, a seeded reservoir, a capped ID→vector map for drift, and capped
//! anomaly ID lists for repair planning) survives between batches.

use std::collections::{BTreeMap, HashMap};

use futures::TryStreamExt;
use sqlly_lance::{CancellationToken, LanceAdapter, LanceError, RecordBatch, ScanRequest};

use super::layout::{LayoutCounts, RowLayout};
use super::stats::{build_histogram, sorted_percentile, splitmix64};
use super::{
    AnomalyBucket, AnomalyClass, DuplicateVectorGroup, EmbeddingLabError, NormDistribution,
};
use crate::lance_util::{ScalarIdReader, VectorColumnReader, VectorLayout};

pub(super) const MAX_EXAMPLE_IDS: usize = 25;
/// Upper bound on anomalous IDs retained across all classes for repair
/// planning. Beyond this the repair plan becomes a labeled partial queue.
pub const MAX_REPAIR_IDS: usize = 10_000;
/// Vectors retained by ID for version comparison.
pub(super) const MAX_DRIFT_IDS: usize = 8_192;
const MAX_NORM_SAMPLES: usize = 8_192;
/// Explicit cap on distinct fingerprints tracked in `dup_tracker` to bound memory.
const MAX_DUP_TRACKED_HASHES: usize = 250_000;
/// Explicit cap on retained vector bytes in `dup_tracker` for exact verification.
const MAX_DUP_TRACKED_BYTES: usize = 64 * 1024 * 1024;

#[derive(Clone)]
pub(super) struct SampledVector {
    pub(super) id: String,
    pub(super) label: Option<String>,
    pub(super) norm: f64,
    pub(super) values: Vec<f32>,
}

/// Every anomalous ID seen, per class, up to [`MAX_REPAIR_IDS`] in total.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AnomalyIdIndex {
    pub ids: BTreeMap<AnomalyClass, Vec<String>>,
    /// Total anomalies counted per class, including IDs not retained.
    pub counts: BTreeMap<AnomalyClass, usize>,
    pub truncated: bool,
    /// Classes whose IDs cannot all be listed: detected only on a sample, or
    /// recorded for rows without a usable ID value.
    pub incomplete_classes: std::collections::BTreeSet<AnomalyClass>,
    retained: usize,
}

impl AnomalyIdIndex {
    fn record(&mut self, class: AnomalyClass, id: &str) {
        *self.counts.entry(class).or_insert(0) += 1;
        if self.retained >= MAX_REPAIR_IDS {
            self.truncated = true;
            return;
        }
        self.retained += 1;
        self.ids.entry(class).or_default().push(id.to_owned());
    }

    /// Whether every anomaly of `class` in the scanned rows has its ID here.
    pub fn is_complete_for(&self, class: AnomalyClass) -> bool {
        if self.incomplete_classes.contains(&class) {
            return false;
        }
        let listed = self.ids.get(&class).map_or(0, Vec::len);
        listed == self.counts.get(&class).copied().unwrap_or(0)
    }
}

pub(super) struct VersionPass {
    pub(super) scanned_rows: usize,
    pub(super) bounded_by_row_budget: bool,
    pub(super) missing: AnomalyBucket,
    pub(super) dim_mismatch: AnomalyBucket,
    pub(super) non_finite: AnomalyBucket,
    pub(super) zero: AnomalyBucket,
    pub(super) near_zero: AnomalyBucket,
    pub(super) constant: AnomalyBucket,
    pub(super) outliers: AnomalyBucket,
    pub(super) duplicate_groups: Vec<DuplicateVectorGroup>,
    pub(super) norm_distribution: NormDistribution,
    pub(super) label_counts: BTreeMap<String, usize>,
    pub(super) reservoir: Vec<SampledVector>,
    pub(super) by_id: BTreeMap<String, Vec<f32>>,
    pub(super) anomaly_ids: AnomalyIdIndex,
    pub(super) layout: LayoutCounts,
}

pub(super) struct PassSpec<'a> {
    pub(super) table: &'a str,
    pub(super) version: u64,
    pub(super) vector_column: &'a str,
    pub(super) id_column: &'a str,
    pub(super) label_column: Option<&'a str>,
    pub(super) expected_dimensions: usize,
    pub(super) row_budget: usize,
    pub(super) sample_budget: usize,
    pub(super) near_zero_epsilon: f32,
    pub(super) seed: u64,
}

fn canonical_f32_bits(v: f32) -> u32 {
    if v == 0.0 { 0 } else { v.to_bits() }
}

fn vectors_canonically_equal(a: &[f32], b: &[f32]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b.iter())
            .all(|(&x, &y)| canonical_f32_bits(x) == canonical_f32_bits(y))
}

/// Compact running state for an exact vector inside a fingerprint bucket.
/// Unique vectors (count == 1) never allocate `extra_ids`.
struct DuplicateEntry {
    first_id: String,
    vector: Vec<f32>,
    count: usize,
    extra_ids: Vec<String>,
}

impl DuplicateEntry {
    fn new(first_id: String, vector: Vec<f32>) -> Self {
        Self {
            first_id,
            vector,
            count: 1,
            extra_ids: Vec::new(),
        }
    }

    fn push_duplicate(&mut self, id: &str) {
        self.count += 1;
        if 1 + self.extra_ids.len() < MAX_EXAMPLE_IDS {
            self.extra_ids.push(id.to_owned());
        }
    }

    fn into_example_ids(mut self) -> Vec<String> {
        let mut out = Vec::with_capacity(1 + self.extra_ids.len());
        out.push(self.first_id);
        out.append(&mut self.extra_ids);
        out
    }
}

/// Hash-bucketed duplicate tracker that verifies exact canonical vector
/// equality before merging rows, preventing false positives from 64-bit
/// fingerprint collisions while bounding memory.
struct DuplicateTracker {
    buckets: HashMap<u64, Vec<DuplicateEntry>>,
    tracked_entries: usize,
    tracked_bytes: usize,
    max_entries: usize,
    max_bytes: usize,
}

impl DuplicateTracker {
    fn new() -> Self {
        Self::with_caps(MAX_DUP_TRACKED_HASHES, MAX_DUP_TRACKED_BYTES)
    }

    fn with_caps(max_entries: usize, max_bytes: usize) -> Self {
        Self {
            buckets: HashMap::new(),
            tracked_entries: 0,
            tracked_bytes: 0,
            max_entries,
            max_bytes,
        }
    }

    /// Returns `false` when memory/entry caps prevent tracking a new distinct vector.
    fn record(&mut self, fp: u64, id: &str, values: &[f32]) -> bool {
        let vec_bytes = values.len().saturating_mul(std::mem::size_of::<f32>());
        if let Some(bucket) = self.buckets.get_mut(&fp) {
            if let Some(entry) = bucket
                .iter_mut()
                .find(|e| vectors_canonically_equal(&e.vector, values))
            {
                entry.push_duplicate(id);
                return true;
            }
            if self.tracked_entries < self.max_entries
                && self.tracked_bytes.saturating_add(vec_bytes) <= self.max_bytes
            {
                self.tracked_entries += 1;
                self.tracked_bytes += vec_bytes;
                bucket.push(DuplicateEntry::new(id.to_owned(), values.to_vec()));
                return true;
            }
            return false;
        }
        if self.tracked_entries < self.max_entries
            && self.tracked_bytes.saturating_add(vec_bytes) <= self.max_bytes
        {
            self.tracked_entries += 1;
            self.tracked_bytes += vec_bytes;
            self.buckets.insert(
                fp,
                vec![DuplicateEntry::new(id.to_owned(), values.to_vec())],
            );
            true
        } else {
            false
        }
    }

    fn into_groups(self) -> Vec<DuplicateVectorGroup> {
        let mut duplicate_groups: Vec<DuplicateVectorGroup> = self
            .buckets
            .into_iter()
            .flat_map(|(fp, entries)| {
                entries
                    .into_iter()
                    .filter(|entry| entry.count >= 2)
                    .map(move |entry| DuplicateVectorGroup {
                        fingerprint: format!("{fp:016x}"),
                        count: entry.count,
                        example_ids: entry.into_example_ids(),
                    })
            })
            .collect();
        duplicate_groups.sort_by(|a, b| {
            b.count
                .cmp(&a.count)
                .then_with(|| a.fingerprint.cmp(&b.fingerprint))
                .then_with(|| a.example_ids.cmp(&b.example_ids))
        });
        duplicate_groups
    }
}

pub(super) async fn scan_single_version(
    adapter: &LanceAdapter,
    spec: &PassSpec<'_>,
    cancellation: &CancellationToken,
) -> Result<VersionPass, EmbeddingLabError> {
    let mut projection = vec![spec.id_column.to_owned(), spec.vector_column.to_owned()];
    if let Some(label_col) = spec.label_column
        && !projection.iter().any(|c| c == label_col)
    {
        projection.push(label_col.to_owned());
    }
    let mut scan = ScanRequest::new(spec.table);
    scan.version = Some(spec.version);
    scan.projection = projection;
    scan.limit = spec
        .row_budget
        .saturating_add(1)
        .min(sqlly_lance::MAX_SCAN_LIMIT);

    let mut stream = adapter.scan(scan, cancellation.clone()).await?.stream;
    let mut state = PassState::new(spec);
    while let Some(batch) = stream.try_next().await? {
        if cancellation.is_cancelled() {
            return Err(LanceError::Cancelled.into());
        }
        if !state.consume_batch(&batch, spec) {
            break;
        }
    }
    if cancellation.is_cancelled() {
        return Err(LanceError::Cancelled.into());
    }
    Ok(state.finish())
}

struct PassState {
    scanned_rows: usize,
    bounded_by_row_budget: bool,
    missing: AnomalyBucket,
    dim_mismatch: AnomalyBucket,
    non_finite: AnomalyBucket,
    zero: AnomalyBucket,
    near_zero: AnomalyBucket,
    constant: AnomalyBucket,
    dup_tracker: DuplicateTracker,
    label_counts: BTreeMap<String, usize>,
    reservoir: Vec<SampledVector>,
    drift_reservoir: Vec<(String, Vec<f32>)>,
    anomaly_ids: AnomalyIdIndex,
    layout: LayoutCounts,
    valid_count: usize,
    min_norm: f64,
    max_norm: f64,
    mean: f64,
    m2: f64,
    norm_samples: Vec<(String, f64)>,
    rng_state: u64,
    norm_rng_state: u64,
    drift_rng_state: u64,
}

impl PassState {
    fn new(spec: &PassSpec<'_>) -> Self {
        Self {
            scanned_rows: 0,
            bounded_by_row_budget: false,
            missing: bucket("missing_vectors", true, "Null vector cell or null element."),
            dim_mismatch: bucket(
                "dimension_mismatches",
                true,
                "Vector length differs from expected dimensions.",
            ),
            non_finite: bucket(
                "non_finite_vectors",
                true,
                "Vector contains NaN or infinite values.",
            ),
            zero: bucket(
                "zero_vectors",
                true,
                "All vector components are zero (undefined cosine direction).",
            ),
            near_zero: bucket(
                "near_zero_vectors",
                false,
                "Positive L2 norm at or below near-zero epsilon.",
            ),
            constant: bucket(
                "constant_vectors",
                false,
                "All components share one identical non-zero value.",
            ),
            dup_tracker: DuplicateTracker::new(),
            label_counts: BTreeMap::new(),
            reservoir: Vec::with_capacity(spec.sample_budget),
            drift_reservoir: Vec::with_capacity(MAX_DRIFT_IDS.min(spec.row_budget)),
            anomaly_ids: AnomalyIdIndex::default(),
            layout: LayoutCounts::default(),
            valid_count: 0,
            min_norm: f64::INFINITY,
            max_norm: f64::NEG_INFINITY,
            mean: 0.0,
            m2: 0.0,
            norm_samples: Vec::with_capacity(MAX_NORM_SAMPLES.min(spec.row_budget)),
            rng_state: spec.seed ^ 0x9e37_79b9_7f4a_7c15,
            norm_rng_state: spec.seed ^ 0x517c_c1b7_2722_0a95,
            drift_rng_state: spec.seed ^ 0x2545_f491_4f6c_dd1d,
        }
    }

    fn flag(&mut self, class: AnomalyClass, id: &str, synthetic_id: bool) {
        if synthetic_id {
            self.anomaly_ids.incomplete_classes.insert(class);
        }
        let bucket = match class {
            AnomalyClass::Missing => &mut self.missing,
            AnomalyClass::DimensionMismatch => &mut self.dim_mismatch,
            AnomalyClass::NonFinite => &mut self.non_finite,
            AnomalyClass::Zero => &mut self.zero,
            AnomalyClass::NearZero => &mut self.near_zero,
            AnomalyClass::Constant => &mut self.constant,
            AnomalyClass::NormOutlier | AnomalyClass::DuplicateVector => {
                unreachable!("computed after the scan")
            }
        };
        record_anomaly(bucket, id);
        self.anomaly_ids.record(class, id);
    }

    /// Returns `false` once the row budget stops the scan.
    fn consume_batch(&mut self, batch: &RecordBatch, spec: &PassSpec<'_>) -> bool {
        let id_reader = ScalarIdReader::from_batch(batch, spec.id_column);
        let label_reader = spec
            .label_column
            .map(|col| ScalarIdReader::from_batch(batch, col));
        let vector_reader = VectorColumnReader::from_batch(batch, spec.vector_column);

        for row in 0..batch.num_rows() {
            if self.scanned_rows >= spec.row_budget {
                self.bounded_by_row_budget = true;
                return false;
            }
            self.scanned_rows += 1;
            let id_cow = id_reader.get(row);
            let (id_str, synthetic): (std::borrow::Cow<'_, str>, bool) = match id_cow {
                Some(id) => (id, false),
                None => (
                    std::borrow::Cow::Owned(format!("row-{}", self.scanned_rows)),
                    true,
                ),
            };
            let id_ref = id_str.as_ref();
            let label = label_reader.as_ref().and_then(|r| r.get(row));
            if spec.label_column.is_some() {
                let key = label.as_deref().unwrap_or("<null>");
                if let Some(count) = self.label_counts.get_mut(key) {
                    *count += 1;
                } else {
                    self.label_counts.insert(key.to_owned(), 1);
                }
            }

            let (values, layout) = match vector_reader.get(row) {
                None => {
                    self.flag(AnomalyClass::Missing, id_ref, synthetic);
                    continue;
                }
                Some((values, vlayout)) => {
                    let row_layout = match vlayout {
                        VectorLayout::Fixed => RowLayout::Fixed,
                        VectorLayout::Variable => RowLayout::Variable,
                    };
                    self.layout
                        .record(row_layout, values.len(), spec.expected_dimensions);
                    (values, row_layout)
                }
            };
            let _ = layout;
            if values.len() != spec.expected_dimensions {
                self.flag(AnomalyClass::DimensionMismatch, id_ref, synthetic);
                continue;
            }

            // Single fused pass over `&[f32]`: finiteness, squared norm,
            // all-zero, constant-component, and FNV-1a bit fingerprint.
            let mut non_finite = false;
            let mut all_zero = true;
            let mut all_constant = values.len() >= 2;
            let first_bits = values.first().map_or(0, |v| v.to_bits());
            let mut sq_norm = 0.0_f64;
            let mut fp: u64 = 0xcbf2_9ce4_8422_2325;
            for &v in values {
                if !v.is_finite() {
                    non_finite = true;
                    break;
                }
                if v != 0.0 {
                    all_zero = false;
                }
                if v.to_bits() != first_bits {
                    all_constant = false;
                }
                let fv = f64::from(v);
                sq_norm += fv * fv;
                let canonical = canonical_f32_bits(v);
                for byte in canonical.to_le_bytes() {
                    fp ^= u64::from(byte);
                    fp = fp.wrapping_mul(0x0100_0000_01b3);
                }
            }
            if non_finite {
                self.flag(AnomalyClass::NonFinite, id_ref, synthetic);
                continue;
            }
            let norm = sq_norm.sqrt();
            if all_zero {
                self.flag(AnomalyClass::Zero, id_ref, synthetic);
            } else if norm <= f64::from(spec.near_zero_epsilon) {
                self.flag(AnomalyClass::NearZero, id_ref, synthetic);
            } else if all_constant {
                self.flag(AnomalyClass::Constant, id_ref, synthetic);
            }

            if synthetic {
                self.anomaly_ids
                    .incomplete_classes
                    .insert(AnomalyClass::DuplicateVector);
            }
            if !self.dup_tracker.record(fp, id_ref, values) {
                self.anomaly_ids
                    .incomplete_classes
                    .insert(AnomalyClass::DuplicateVector);
            }

            self.valid_count += 1;
            self.min_norm = self.min_norm.min(norm);
            self.max_norm = self.max_norm.max(norm);
            let delta = norm - self.mean;
            self.mean += delta / (self.valid_count as f64);
            self.m2 += delta * (norm - self.mean);
            if self.norm_samples.len() < MAX_NORM_SAMPLES {
                self.norm_samples.push((id_ref.to_owned(), norm));
            } else {
                let pick = (splitmix64(&mut self.norm_rng_state) as usize) % self.valid_count;
                if pick < MAX_NORM_SAMPLES {
                    self.norm_samples[pick] = (id_ref.to_owned(), norm);
                }
            }
            // Deterministic seeded Algorithm R reservoir sample for version drift.
            if self.drift_reservoir.len() < MAX_DRIFT_IDS {
                self.drift_reservoir
                    .push((id_ref.to_owned(), values.to_vec()));
            } else {
                let pick = (splitmix64(&mut self.drift_rng_state) as usize) % self.valid_count;
                if pick < MAX_DRIFT_IDS {
                    self.drift_reservoir[pick] = (id_ref.to_owned(), values.to_vec());
                }
            }
            let reservoir_slot = if self.reservoir.len() < spec.sample_budget {
                Some(None)
            } else {
                let pick = (splitmix64(&mut self.rng_state) as usize) % self.valid_count;
                (pick < spec.sample_budget).then_some(Some(pick))
            };
            if let Some(slot) = reservoir_slot {
                let candidate = SampledVector {
                    id: id_str.into_owned(),
                    label: label.map(std::borrow::Cow::into_owned),
                    norm,
                    values: values.to_vec(),
                };
                match slot {
                    None => self.reservoir.push(candidate),
                    Some(pick) => self.reservoir[pick] = candidate,
                }
            }
        }
        true
    }

    fn finish(mut self) -> VersionPass {
        let valid_count = self.valid_count;
        let std_dev = (valid_count >= 2).then(|| (self.m2 / ((valid_count - 1) as f64)).sqrt());

        let mut outliers = bucket(
            "norm_outliers",
            false,
            "Sampled norm lies more than 3 standard deviations from the mean; unusual norm, not a verified error.",
        );
        if self.norm_samples.len() < valid_count {
            self.anomaly_ids
                .incomplete_classes
                .insert(AnomalyClass::NormOutlier);
        }
        if let Some(sd) = std_dev
            && sd > 1e-12
        {
            for (id, norm) in &self.norm_samples {
                if (norm - self.mean).abs() > 3.0 * sd {
                    record_anomaly(&mut outliers, id);
                    self.anomaly_ids.record(AnomalyClass::NormOutlier, id);
                }
            }
        }

        let mut sorted_norms: Vec<f64> = self.norm_samples.iter().map(|(_, n)| *n).collect();
        sorted_norms.sort_by(f64::total_cmp);
        let histogram = if valid_count == 0 {
            Vec::new()
        } else {
            build_histogram(&sorted_norms, self.min_norm, self.max_norm, 8)
        };
        let norm_distribution = NormDistribution {
            valid_count,
            min: (valid_count > 0).then_some(self.min_norm),
            p10: sorted_percentile(&sorted_norms, 0.10),
            p50: sorted_percentile(&sorted_norms, 0.50),
            p90: sorted_percentile(&sorted_norms, 0.90),
            p95: sorted_percentile(&sorted_norms, 0.95),
            max: (valid_count > 0).then_some(self.max_norm),
            mean: (valid_count > 0).then_some(self.mean),
            std_dev,
            histogram,
        };

        let duplicate_groups = self.dup_tracker.into_groups();
        for group in &duplicate_groups {
            // Every member after the first is a redundant copy. Only the
            // retained example IDs can be listed; the count stays exact.
            for id in group.example_ids.iter().skip(1) {
                self.anomaly_ids.record(AnomalyClass::DuplicateVector, id);
            }
            let unlisted = group.count.saturating_sub(group.example_ids.len().max(1));
            if unlisted > 0 {
                *self
                    .anomaly_ids
                    .counts
                    .entry(AnomalyClass::DuplicateVector)
                    .or_insert(0) += unlisted;
            }
        }

        let by_id: BTreeMap<String, Vec<f32>> = self.drift_reservoir.into_iter().collect();

        VersionPass {
            scanned_rows: self.scanned_rows,
            bounded_by_row_budget: self.bounded_by_row_budget,
            missing: self.missing,
            dim_mismatch: self.dim_mismatch,
            non_finite: self.non_finite,
            zero: self.zero,
            near_zero: self.near_zero,
            constant: self.constant,
            outliers,
            duplicate_groups,
            norm_distribution,
            label_counts: self.label_counts,
            reservoir: self.reservoir,
            by_id,
            anomaly_ids: self.anomaly_ids,
            layout: self.layout,
        }
    }
}

pub(super) fn bucket(kind: &str, is_verified_invalid: bool, note: &str) -> AnomalyBucket {
    AnomalyBucket {
        kind: kind.to_owned(),
        count: 0,
        is_verified_invalid,
        example_ids: Vec::new(),
        note: note.to_owned(),
    }
}

fn record_anomaly(bucket: &mut AnomalyBucket, id: &str) {
    bucket.count += 1;
    if bucket.example_ids.len() < MAX_EXAMPLE_IDS {
        bucket.example_ids.push(id.to_owned());
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use arrow_array::{FixedSizeListArray, Float32Array, StringArray};
    use arrow_schema::{DataType, Field, Schema};

    use super::*;

    #[test]
    fn norm_samples_reservoir_captures_distribution_shift_past_prefix() {
        let total = MAX_NORM_SAMPLES * 2;
        let ids: Vec<String> = (0..total).map(|i| format!("row-{i}")).collect();
        let mut flat = Vec::with_capacity(total * 2);
        for i in 0..total {
            if i < MAX_NORM_SAMPLES {
                flat.push(1.0_f32);
                flat.push(0.0_f32);
            } else {
                flat.push(10.0_f32);
                flat.push(0.0_f32);
            }
        }
        let item_field = Arc::new(Field::new("item", DataType::Float32, false));
        let vec_array = FixedSizeListArray::new(
            Arc::clone(&item_field),
            2,
            Arc::new(Float32Array::from(flat)),
            None,
        );
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Utf8, false),
            Field::new("vec", DataType::FixedSizeList(item_field, 2), false),
        ]));
        let batch = RecordBatch::try_new(
            schema,
            vec![Arc::new(StringArray::from(ids)), Arc::new(vec_array)],
        )
        .unwrap();

        let spec = PassSpec {
            table: "t",
            version: 1,
            vector_column: "vec",
            id_column: "id",
            label_column: None,
            expected_dimensions: 2,
            row_budget: total,
            sample_budget: 64,
            near_zero_epsilon: 1e-6,
            seed: 42,
        };
        let mut state = PassState::new(&spec);
        assert!(state.consume_batch(&batch, &spec));
        let pass = state.finish();

        let dist = &pass.norm_distribution;
        assert_eq!(dist.valid_count, total);
        assert_eq!(dist.min, Some(1.0));
        assert_eq!(dist.max, Some(10.0));
        // Prefix-only sampling would have seen only 1.0 and reported p90 = p95 = 1.0.
        assert_eq!(dist.p10, Some(1.0));
        assert_eq!(dist.p90, Some(10.0));
        assert_eq!(dist.p95, Some(10.0));
        assert!(
            dist.histogram.first().unwrap().count > 3_000
                && dist.histogram.last().unwrap().count > 3_000,
            "expected both regimes in histogram, got {:?}",
            dist.histogram
        );
    }

    #[test]
    fn duplicate_tracker_does_not_merge_distinct_vectors_on_hash_collision() {
        let mut tracker = DuplicateTracker::new();
        let colliding_fp: u64 = 0xdead_beef_cafe_babe;

        // Two distinct vectors forced into the same 64-bit hash bucket must NOT merge.
        assert!(tracker.record(colliding_fp, "a1", &[1.0, 0.0, 2.0]));
        assert!(tracker.record(colliding_fp, "b1", &[0.0, 1.0, 2.0]));
        // Exact match with -0.0 vs +0.0 canonicalization MUST match `a1`, not `b1`.
        assert!(tracker.record(colliding_fp, "a2", &[1.0, -0.0, 2.0]));

        let groups = tracker.into_groups();
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].count, 2);
        assert_eq!(groups[0].example_ids, vec!["a1", "a2"]);
    }

    #[test]
    fn drift_reservoir_samples_across_full_stream_deterministically() {
        let total = MAX_DRIFT_IDS * 2;
        let ids: Vec<String> = (0..total).map(|i| format!("row-{i:05}")).collect();
        let mut flat = Vec::with_capacity(total * 2);
        for i in 0..total {
            flat.push(1.0_f32);
            flat.push(i as f32);
        }
        let item_field = Arc::new(Field::new("item", DataType::Float32, false));
        let vec_array = FixedSizeListArray::new(
            Arc::clone(&item_field),
            2,
            Arc::new(Float32Array::from(flat)),
            None,
        );
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Utf8, false),
            Field::new("vec", DataType::FixedSizeList(item_field, 2), false),
        ]));
        let batch = RecordBatch::try_new(
            schema,
            vec![Arc::new(StringArray::from(ids)), Arc::new(vec_array)],
        )
        .unwrap();

        let run_with_seed = |seed: u64| {
            let spec = PassSpec {
                table: "t",
                version: 1,
                vector_column: "vec",
                id_column: "id",
                label_column: None,
                expected_dimensions: 2,
                row_budget: total,
                sample_budget: 64,
                near_zero_epsilon: 1e-6,
                seed,
            };
            let mut state = PassState::new(&spec);
            assert!(state.consume_batch(&batch, &spec));
            state.finish().by_id
        };

        let sample_a = run_with_seed(42);
        let sample_b = run_with_seed(42);
        let sample_c = run_with_seed(99);

        assert_eq!(sample_a.len(), MAX_DRIFT_IDS);
        // Same seed produces the exact same drift sample.
        assert_eq!(sample_a, sample_b);
        // Different seed produces a different drift sample.
        assert_ne!(sample_a, sample_c);

        // Both halves of the stream must be well-represented (prefix-only would have 0 from the second half).
        let cutoff = format!("row-{MAX_DRIFT_IDS:05}");
        let from_first_half = sample_a.keys().filter(|k| **k < cutoff).count();
        let from_second_half = sample_a.keys().filter(|k| **k >= cutoff).count();
        assert!(
            from_first_half > 3_000 && from_second_half > 3_000,
            "expected balanced reservoir across full stream, got first={from_first_half}, second={from_second_half}"
        );
    }
}
