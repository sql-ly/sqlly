//! Retrieval-performance drift signal between two versions of a vector
//! column, or between two vector columns (for example two embedding models)
//! of one table.
//!
//! Both sides are streamed once with a row budget. Records are sampled by a
//! seeded hash of their stable ID, so both sides keep the same IDs whatever
//! the physical row order. Anchors are the first sampled IDs in hash order;
//! for each one the exact top-K neighbors are computed on both sides within
//! the shared sample, and the baseline neighborhood is scored as the
//! reference judgment set with `sqlly-retrieval`'s own recall@K and nDCG@K.
//! Vectors from the two sides are never subtracted or compared directly.
//! An optional judged suite is evaluated on both sides with the same metrics.

use std::collections::{BTreeMap, BTreeSet, BinaryHeap};

use futures::TryStreamExt;
use serde::{Deserialize, Serialize};
use sqlly_lance::{
    CancellationToken, DataType, DistanceMetric, LanceAdapter, LanceError, ScanRequest,
};
use sqlly_retrieval::{
    JudgedQuery, Judgment, MetricStatus, NDCG_AT_K, QUALITY_METRICS, RECALL_AT_K, RecordId,
    SearchHit, SearchInput, evaluate_hits,
};

use super::sample::distance;
use super::stats::{Uncertainty, mean_interval, splitmix64};
use super::{EmbeddingLabError, MAX_PROFILE_ROW_BUDGET};
use crate::lance_util::{ScalarIdReader, VectorColumnReader};

pub const RETRIEVAL_DRIFT_SCHEMA_VERSION: u32 = 1;
pub const DEFAULT_DRIFT_ANCHORS: usize = 64;
pub const MAX_DRIFT_ANCHORS: usize = 256;
pub const DEFAULT_DRIFT_K: usize = 10;
pub const MAX_DRIFT_K: usize = 50;
pub const DEFAULT_DRIFT_CORPUS: usize = 4_096;
pub const MAX_DRIFT_CORPUS: usize = 8_192;
pub const MAX_JUDGED_QUERIES: usize = 500;
/// Fewer anchors than this make the normal-approximation interval rough.
const ROUGH_INTERVAL_ANCHORS: usize = 30;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetrievalDriftSide {
    /// `None` reads the current head.
    pub version: Option<u64>,
    pub vector_column: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RetrievalDriftRequest {
    pub table: String,
    pub id_column: String,
    pub baseline: RetrievalDriftSide,
    pub candidate: RetrievalDriftSide,
    pub k: usize,
    pub anchor_count: usize,
    /// Records kept per side for the exact neighbor search.
    pub corpus_budget: usize,
    /// Rows streamed per side before the scan stops.
    pub row_budget: usize,
    pub metric: DistanceMetric,
    pub seed: u64,
    /// Optional judged queries. `SimilarToRow` works for any comparison;
    /// a stored query `Vector` only when both sides are the same column.
    pub judged_queries: Vec<JudgedQuery>,
}

impl RetrievalDriftRequest {
    pub fn new(
        table: impl Into<String>,
        id_column: impl Into<String>,
        baseline: RetrievalDriftSide,
        candidate: RetrievalDriftSide,
    ) -> Self {
        Self {
            table: table.into(),
            id_column: id_column.into(),
            baseline,
            candidate,
            k: DEFAULT_DRIFT_K,
            anchor_count: DEFAULT_DRIFT_ANCHORS,
            corpus_budget: DEFAULT_DRIFT_CORPUS,
            row_budget: super::DEFAULT_PROFILE_ROW_BUDGET,
            metric: DistanceMetric::L2,
            seed: 42,
            judged_queries: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ComparisonSpace {
    /// Two versions of one column: one embedding space, if the model did not
    /// change between versions.
    SameColumn,
    /// Two columns, possibly different models: only neighborhoods and
    /// retrieval quality are comparable.
    DifferentColumns,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResolvedDriftSide {
    pub version: u64,
    pub vector_column: String,
    pub dimensions: Option<usize>,
    pub model_provenance: Option<String>,
    pub scanned_rows: usize,
    pub usable_vectors: usize,
    /// Rows without an ID, without a vector, with non-finite values, with a
    /// different length than the side's dimension, or repeating an ID.
    pub skipped_rows: usize,
    pub bounded_by_row_budget: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AnchorAgreement {
    pub id: String,
    pub shared_neighbors: usize,
    pub recall_at_k: f64,
    pub ndcg_at_k: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NeighborhoodMetric {
    pub metric: String,
    pub mean: Option<f64>,
    pub interval: Uncertainty,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JudgedMetricDrift {
    pub metric: String,
    /// Queries where the metric was computable on both sides.
    pub queries: usize,
    /// Of those, queries with unjudged hits on either side.
    pub incomplete_queries: usize,
    pub baseline_mean: Option<f64>,
    pub candidate_mean: Option<f64>,
    /// Mean of per-query `candidate - baseline`.
    pub mean_delta: Option<f64>,
    pub delta_interval: Uncertainty,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkippedJudgedQuery {
    pub query_id: String,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JudgedSuiteDrift {
    pub evaluated_queries: usize,
    pub skipped: Vec<SkippedJudgedQuery>,
    pub metrics: Vec<JudgedMetricDrift>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RetrievalDriftReport {
    pub schema_version: u32,
    /// Rerunning this request against the same resolved versions yields the
    /// same report.
    pub request: RetrievalDriftRequest,
    pub baseline: ResolvedDriftSide,
    pub candidate: ResolvedDriftSide,
    pub comparison: ComparisonSpace,
    /// `min(k, corpus_size - 1)`: the K actually scored.
    pub effective_k: usize,
    pub corpus_size: usize,
    /// True when either side had more usable records than the corpus budget.
    pub corpus_sampled: bool,
    /// Sampled IDs present on one side only; excluded from the comparison.
    pub baseline_only_ids: usize,
    pub candidate_only_ids: usize,
    pub anchors: Vec<AnchorAgreement>,
    pub recall_at_k: NeighborhoodMetric,
    pub ndcg_at_k: NeighborhoodMetric,
    pub judged: Option<JudgedSuiteDrift>,
    /// English text of `caveat_kinds`, kept for JSON and the CLI.
    pub caveats: Vec<String>,
    /// The same caveats as data, so a UI can word them in its own language.
    #[serde(default)]
    pub caveat_kinds: Vec<DriftCaveat>,
}

/// One caveat on a drift signal, with its numbers, independent of language.
/// [`DriftCaveat::english`] is the text the report's `caveats` hold.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DriftCaveat {
    NotProof,
    BaselineIsReference,
    IntervalMethod { anchors: usize },
    SameColumn,
    DifferentColumns,
    RoughInterval { anchors: usize },
    SampledCorpus { corpus_size: usize, seed: u64 },
    OneSidedIds { count: usize },
    RowBudget { row_budget: usize },
    SkippedRows { baseline: usize, candidate: usize },
    JudgedSharedSample,
}

impl DriftCaveat {
    pub fn english(&self) -> String {
        match self {
            Self::NotProof => "This is a drift signal from a seeded sample, not proof that retrieval got better or worse.".to_owned(),
            Self::BaselineIsReference => "The baseline's neighbors are the reference: recall@K is the share of each anchor's baseline top-K the candidate also returns, and nDCG@K weighs where it returns them.".to_owned(),
            Self::IntervalMethod { anchors } => format!(
                "Intervals are 95% normal approximations over {anchors} anchors and describe sampling noise among anchors only."
            ),
            Self::SameColumn => "Both sides read one column; if the embedding model changed between versions, treat this like a cross-model comparison.".to_owned(),
            Self::DifferentColumns => "The columns are compared only by neighborhood agreement and judged retrieval quality; vectors from different columns are never subtracted or compared directly.".to_owned(),
            Self::RoughInterval { anchors } => {
                format!("Only {anchors} anchors were scored; the interval is rough.")
            }
            Self::SampledCorpus { corpus_size, seed } => format!(
                "Neighbors are exact within a seeded sample of {corpus_size} shared records (seed {seed}), not the whole table; full-table neighbors may differ."
            ),
            Self::OneSidedIds { count } => {
                format!("{count} sampled IDs exist on one side only and are left out.")
            }
            Self::RowBudget { row_budget } => {
                format!("The row budget ({row_budget}) stopped at least one side's scan.")
            }
            Self::SkippedRows {
                baseline,
                candidate,
            } => format!(
                "Rows without an ID or a usable vector were skipped: {baseline} baseline, {candidate} candidate."
            ),
            Self::JudgedSharedSample => "Judged queries search the same shared sample on both sides; unjudged hits are not assumed irrelevant.".to_owned(),
        }
    }
}

/// Computes the drift signal. Read-only; cancellable between batches and
/// between anchors.
pub async fn retrieval_drift(
    adapter: &LanceAdapter,
    request: &RetrievalDriftRequest,
    cancellation: &CancellationToken,
) -> Result<RetrievalDriftReport, EmbeddingLabError> {
    validate(request)?;
    let pinned = pinned_ids(&request.judged_queries);
    let comparison = if request.baseline.vector_column == request.candidate.vector_column {
        ComparisonSpace::SameColumn
    } else {
        ComparisonSpace::DifferentColumns
    };

    let base_meta = resolve_side_meta(adapter, request, &request.baseline, cancellation).await?;
    let cand_meta = if request.baseline.version == request.candidate.version {
        resolve_side_meta_from_schema(
            &request.table,
            &request.id_column,
            &request.candidate,
            &base_meta.schema,
        )?
    } else {
        resolve_side_meta(adapter, request, &request.candidate, cancellation).await?
    };

    if base_meta.resolved_version == cand_meta.resolved_version
        && comparison == ComparisonSpace::SameColumn
    {
        return Err(EmbeddingLabError::InvalidInput(
            "baseline and candidate resolve to the same version and column".to_owned(),
        ));
    }

    let (baseline, candidate) = if base_meta.resolved_version == cand_meta.resolved_version
        && comparison == ComparisonSpace::DifferentColumns
    {
        scan_both_sides_single_pass(
            adapter,
            request,
            &base_meta,
            &cand_meta,
            &pinned,
            cancellation,
        )
        .await?
    } else {
        let baseline = scan_side(adapter, request, &base_meta, &pinned, cancellation).await?;
        let candidate = scan_side(adapter, request, &cand_meta, &pinned, cancellation).await?;
        (baseline, candidate)
    };

    let request_owned = request.clone();
    let cancel_owned = cancellation.clone();
    tokio::task::spawn_blocking(move || {
        compute_drift_report(
            request_owned,
            comparison,
            pinned,
            baseline,
            candidate,
            &cancel_owned,
        )
    })
    .await
    .map_err(|err| {
        EmbeddingLabError::InvalidInput(format!("retrieval drift worker failed: {err}"))
    })?
}

fn compute_drift_report(
    request: RetrievalDriftRequest,
    comparison: ComparisonSpace,
    pinned: BTreeSet<String>,
    baseline: ScannedSide,
    candidate: ScannedSide,
    cancellation: &CancellationToken,
) -> Result<RetrievalDriftReport, EmbeddingLabError> {
    // The shared corpus: sampled IDs kept on both sides, plus judged IDs
    // present on both sides, ordered by sampling hash.
    let mut corpus: Vec<(u64, String)> = baseline
        .sampled
        .iter()
        .filter(|(_, id)| candidate.vectors.contains_key(id))
        .cloned()
        .collect();
    let baseline_only_ids = baseline.sampled.len() - corpus.len();
    let candidate_only_ids = candidate
        .sampled
        .iter()
        .filter(|(_, id)| !baseline.vectors.contains_key(id))
        .count();
    let sampled: BTreeSet<&str> = corpus.iter().map(|(_, id)| id.as_str()).collect();
    let mut extra: Vec<(u64, String)> = pinned
        .iter()
        .filter(|id| !sampled.contains(id.as_str()))
        .filter(|id| baseline.vectors.contains_key(*id) && candidate.vectors.contains_key(*id))
        .map(|id| (id_hash(id, request.seed), id.clone()))
        .collect();
    corpus.append(&mut extra);
    corpus.sort();
    let corpus_ids: Vec<&str> = corpus.iter().map(|(_, id)| id.as_str()).collect();
    let base_flat: Vec<(&str, &[f32])> = corpus_ids
        .iter()
        .filter_map(|&id| Some((id, baseline.vectors.get(id)?.as_slice())))
        .collect();
    let cand_flat: Vec<(&str, &[f32])> = corpus_ids
        .iter()
        .filter_map(|&id| Some((id, candidate.vectors.get(id)?.as_slice())))
        .collect();
    let effective_k = request.k.min(corpus_ids.len().saturating_sub(1));

    let mut anchors = Vec::new();
    if effective_k > 0 {
        for &anchor in corpus_ids.iter().take(request.anchor_count) {
            if cancellation.is_cancelled() {
                return Err(LanceError::Cancelled.into());
            }
            let (Some(base_vec), Some(cand_vec)) =
                (baseline.vectors.get(anchor), candidate.vectors.get(anchor))
            else {
                continue;
            };
            let reference = top_k(
                base_vec,
                Some(anchor),
                &base_flat,
                request.metric,
                effective_k,
            );
            let hits = top_k(
                cand_vec,
                Some(anchor),
                &cand_flat,
                request.metric,
                effective_k,
            );
            anchors.push(score_anchor(anchor, &reference, &hits, effective_k)?);
        }
    }
    let recall: Vec<f64> = anchors.iter().map(|anchor| anchor.recall_at_k).collect();
    let ndcg: Vec<f64> = anchors.iter().map(|anchor| anchor.ndcg_at_k).collect();
    let (recall_mean, recall_interval) = mean_interval(&recall);
    let (ndcg_mean, ndcg_interval) = mean_interval(&ndcg);

    let judged = if request.judged_queries.is_empty() {
        None
    } else {
        Some(judged_drift(
            &request,
            comparison,
            corpus_ids.len(),
            &base_flat,
            &cand_flat,
            &baseline,
            &candidate,
            cancellation,
        )?)
    };

    let corpus_sampled = baseline.over_budget || candidate.over_budget;
    let caveat_kinds = caveats(
        &request,
        comparison,
        &baseline.resolved,
        &candidate.resolved,
        corpus_ids.len(),
        corpus_sampled,
        anchors.len(),
        baseline_only_ids + candidate_only_ids,
    );
    Ok(RetrievalDriftReport {
        schema_version: RETRIEVAL_DRIFT_SCHEMA_VERSION,
        request,
        baseline: baseline.resolved,
        candidate: candidate.resolved,
        comparison,
        effective_k,
        corpus_size: corpus_ids.len(),
        corpus_sampled,
        baseline_only_ids,
        candidate_only_ids,
        anchors,
        recall_at_k: NeighborhoodMetric {
            metric: RECALL_AT_K.to_owned(),
            mean: recall_mean,
            interval: recall_interval,
        },
        ndcg_at_k: NeighborhoodMetric {
            metric: NDCG_AT_K.to_owned(),
            mean: ndcg_mean,
            interval: ndcg_interval,
        },
        judged,
        caveats: caveat_kinds.iter().map(DriftCaveat::english).collect(),
        caveat_kinds,
    })
}

fn validate(request: &RetrievalDriftRequest) -> Result<(), EmbeddingLabError> {
    let invalid = |message: String| Err(EmbeddingLabError::InvalidInput(message));
    if request.k == 0 || request.k > MAX_DRIFT_K {
        return invalid(format!("K must be in 1..={MAX_DRIFT_K}"));
    }
    if request.anchor_count == 0 || request.anchor_count > MAX_DRIFT_ANCHORS {
        return invalid(format!("anchor count must be in 1..={MAX_DRIFT_ANCHORS}"));
    }
    if request.corpus_budget < 2 || request.corpus_budget > MAX_DRIFT_CORPUS {
        return invalid(format!("corpus budget must be in 2..={MAX_DRIFT_CORPUS}"));
    }
    if request.row_budget == 0 || request.row_budget > MAX_PROFILE_ROW_BUDGET {
        return invalid(format!(
            "row budget must be in 1..={MAX_PROFILE_ROW_BUDGET}"
        ));
    }
    if request.judged_queries.len() > MAX_JUDGED_QUERIES {
        return invalid(format!(
            "at most {MAX_JUDGED_QUERIES} judged queries are evaluated"
        ));
    }
    for side in [&request.baseline, &request.candidate] {
        if side.vector_column == request.id_column {
            return invalid("the ID column cannot be a vector column".to_owned());
        }
    }
    if request.baseline == request.candidate {
        return invalid("baseline and candidate are identical".to_owned());
    }
    Ok(())
}

/// Record IDs the judged queries need on both sides, whatever the sample.
fn pinned_ids(queries: &[JudgedQuery]) -> BTreeSet<String> {
    let mut ids = BTreeSet::new();
    for query in queries {
        if let SearchInput::SimilarToRow(id) = &query.input {
            ids.insert(id.as_str().to_owned());
        }
        ids.extend(query.judgments.keys().map(|id| id.as_str().to_owned()));
    }
    ids
}

/// A seeded hash of the stable ID: the same record gets the same rank on
/// both sides, so bottom-N sampling keeps matching IDs.
fn id_hash(id: &str, seed: u64) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in id.as_bytes() {
        h ^= u64::from(*byte);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    let mut state = h ^ seed;
    splitmix64(&mut state)
}

struct ScannedSide {
    resolved: ResolvedDriftSide,
    /// Bottom-N by `id_hash`, sorted.
    sampled: Vec<(u64, String)>,
    /// Vectors of the sampled and the pinned IDs.
    vectors: BTreeMap<String, Vec<f32>>,
    over_budget: bool,
}

struct ResolvedSideMeta {
    schema: sqlly_lance::SchemaMetadata,
    resolved_version: u64,
    vector_column: String,
    dimensions: Option<usize>,
    model_provenance: Option<String>,
}

async fn resolve_side_meta(
    adapter: &LanceAdapter,
    request: &RetrievalDriftRequest,
    side: &RetrievalDriftSide,
    cancellation: &CancellationToken,
) -> Result<ResolvedSideMeta, EmbeddingLabError> {
    let schema = adapter
        .schema(&request.table, side.version, cancellation)
        .await?;
    resolve_side_meta_from_schema(&request.table, &request.id_column, side, &schema)
}

fn resolve_side_meta_from_schema(
    table: &str,
    id_column: &str,
    side: &RetrievalDriftSide,
    schema: &sqlly_lance::SchemaMetadata,
) -> Result<ResolvedSideMeta, EmbeddingLabError> {
    let unknown = |column: &str| {
        EmbeddingLabError::Lance(LanceError::UnknownColumn {
            table: table.to_owned(),
            column: column.to_owned(),
        })
    };
    let field = schema
        .arrow_schema
        .field_with_name(&side.vector_column)
        .map_err(|_| unknown(&side.vector_column))?;
    schema
        .arrow_schema
        .field_with_name(id_column)
        .map_err(|_| unknown(id_column))?;
    let dimensions = match field.data_type() {
        DataType::FixedSizeList(_, size) if *size > 0 => usize::try_from(*size).ok(),
        _ => None,
    };
    let model_provenance = field
        .metadata()
        .get("embedding.model")
        .or_else(|| field.metadata().get("lance:embedding_model"))
        .or_else(|| field.metadata().get("model_id"))
        .cloned();
    Ok(ResolvedSideMeta {
        schema: schema.clone(),
        resolved_version: schema.resolved_version,
        vector_column: side.vector_column.clone(),
        dimensions,
        model_provenance,
    })
}

struct SideAccumulator {
    resolved_version: u64,
    vector_column: String,
    dimensions: Option<usize>,
    model_provenance: Option<String>,
    scanned_rows: usize,
    usable: usize,
    skipped: usize,
    bounded: bool,
    heap: BinaryHeap<(u64, String)>,
    vectors: BTreeMap<String, Vec<f32>>,
}

impl SideAccumulator {
    fn new(meta: &ResolvedSideMeta) -> Self {
        Self {
            resolved_version: meta.resolved_version,
            vector_column: meta.vector_column.clone(),
            dimensions: meta.dimensions,
            model_provenance: meta.model_provenance.clone(),
            scanned_rows: 0,
            usable: 0,
            skipped: 0,
            bounded: false,
            heap: BinaryHeap::new(),
            vectors: BTreeMap::new(),
        }
    }

    fn consume_row(
        &mut self,
        id: Option<&str>,
        values: Option<&[f32]>,
        corpus_budget: usize,
        seed: u64,
        pinned: &BTreeSet<String>,
    ) {
        self.scanned_rows += 1;
        let Some(id_str) = id else {
            self.skipped += 1;
            return;
        };
        let Some(values) = values else {
            self.skipped += 1;
            return;
        };
        let expected = *self.dimensions.get_or_insert(values.len());
        if values.is_empty() || values.len() != expected || values.iter().any(|v| !v.is_finite()) {
            self.skipped += 1;
            return;
        }
        if self.vectors.contains_key(id_str) {
            self.skipped += 1;
            return;
        }
        self.usable += 1;
        let is_pinned = pinned.contains(id_str);
        let hash = id_hash(id_str, seed);
        // Check heap admission BEFORE allocating Vec<f32> or owned String.
        let keep = self.heap.len() < corpus_budget
            || self
                .heap
                .peek()
                .is_some_and(|(top, top_id)| (hash, id_str) < (*top, top_id.as_str()));
        if keep {
            if self.heap.len() >= corpus_budget
                && let Some((_, evicted)) = self.heap.pop()
                && !pinned.contains(&evicted)
            {
                self.vectors.remove(&evicted);
            }
            let owned_id = id_str.to_owned();
            self.heap.push((hash, owned_id.clone()));
            self.vectors.insert(owned_id, values.to_vec());
        } else if is_pinned {
            self.vectors.insert(id_str.to_owned(), values.to_vec());
        }
    }

    fn finish(self, corpus_budget: usize) -> ScannedSide {
        ScannedSide {
            resolved: ResolvedDriftSide {
                version: self.resolved_version,
                vector_column: self.vector_column,
                dimensions: self.dimensions,
                model_provenance: self.model_provenance,
                scanned_rows: self.scanned_rows,
                usable_vectors: self.usable,
                skipped_rows: self.skipped,
                bounded_by_row_budget: self.bounded,
            },
            sampled: self.heap.into_sorted_vec(),
            vectors: self.vectors,
            over_budget: self.usable > corpus_budget,
        }
    }
}

async fn scan_both_sides_single_pass(
    adapter: &LanceAdapter,
    request: &RetrievalDriftRequest,
    base_meta: &ResolvedSideMeta,
    cand_meta: &ResolvedSideMeta,
    pinned: &BTreeSet<String>,
    cancellation: &CancellationToken,
) -> Result<(ScannedSide, ScannedSide), EmbeddingLabError> {
    let mut scan = ScanRequest::new(&request.table);
    scan.version = Some(base_meta.resolved_version);
    scan.projection = vec![
        request.id_column.clone(),
        base_meta.vector_column.clone(),
        cand_meta.vector_column.clone(),
    ];
    scan.limit = request
        .row_budget
        .saturating_add(1)
        .min(sqlly_lance::MAX_SCAN_LIMIT);
    let mut stream = adapter.scan(scan, cancellation.clone()).await?.stream;

    let mut base_acc = SideAccumulator::new(base_meta);
    let mut cand_acc = SideAccumulator::new(cand_meta);
    'batches: while let Some(batch) = stream.try_next().await? {
        if cancellation.is_cancelled() {
            return Err(LanceError::Cancelled.into());
        }
        let id_reader = ScalarIdReader::from_batch(&batch, &request.id_column);
        let base_reader = VectorColumnReader::from_batch(&batch, &base_meta.vector_column);
        let cand_reader = VectorColumnReader::from_batch(&batch, &cand_meta.vector_column);
        for row in 0..batch.num_rows() {
            if base_acc.scanned_rows >= request.row_budget {
                base_acc.bounded = true;
                cand_acc.bounded = true;
                break 'batches;
            }
            let id_cow = id_reader.get(row);
            let id_ref = id_cow.as_deref();
            base_acc.consume_row(
                id_ref,
                base_reader.get_slice(row),
                request.corpus_budget,
                request.seed,
                pinned,
            );
            cand_acc.consume_row(
                id_ref,
                cand_reader.get_slice(row),
                request.corpus_budget,
                request.seed,
                pinned,
            );
        }
    }
    if cancellation.is_cancelled() {
        return Err(LanceError::Cancelled.into());
    }
    Ok((
        base_acc.finish(request.corpus_budget),
        cand_acc.finish(request.corpus_budget),
    ))
}

async fn scan_side(
    adapter: &LanceAdapter,
    request: &RetrievalDriftRequest,
    meta: &ResolvedSideMeta,
    pinned: &BTreeSet<String>,
    cancellation: &CancellationToken,
) -> Result<ScannedSide, EmbeddingLabError> {
    let mut scan = ScanRequest::new(&request.table);
    scan.version = Some(meta.resolved_version);
    scan.projection = vec![request.id_column.clone(), meta.vector_column.clone()];
    scan.limit = request
        .row_budget
        .saturating_add(1)
        .min(sqlly_lance::MAX_SCAN_LIMIT);
    let mut stream = adapter.scan(scan, cancellation.clone()).await?.stream;

    let mut acc = SideAccumulator::new(meta);
    'batches: while let Some(batch) = stream.try_next().await? {
        if cancellation.is_cancelled() {
            return Err(LanceError::Cancelled.into());
        }
        let id_reader = ScalarIdReader::from_batch(&batch, &request.id_column);
        let vec_reader = VectorColumnReader::from_batch(&batch, &meta.vector_column);
        for row in 0..batch.num_rows() {
            if acc.scanned_rows >= request.row_budget {
                acc.bounded = true;
                break 'batches;
            }
            let id_cow = id_reader.get(row);
            acc.consume_row(
                id_cow.as_deref(),
                vec_reader.get_slice(row),
                request.corpus_budget,
                request.seed,
                pinned,
            );
        }
    }
    if cancellation.is_cancelled() {
        return Err(LanceError::Cancelled.into());
    }
    Ok(acc.finish(request.corpus_budget))
}

/// Exact top-K by `metric` over flattened `candidates`, ties broken by ID.
fn top_k<'a>(
    query: &[f32],
    exclude: Option<&str>,
    candidates: &[(&'a str, &[f32])],
    metric: DistanceMetric,
    k: usize,
) -> Vec<&'a str> {
    if k == 0 {
        return Vec::new();
    }
    let mut scored: Vec<(f64, &'a str)> = candidates
        .iter()
        .filter(|&&(id, vector)| Some(id) != exclude && vector.len() == query.len())
        .map(|&(id, vector)| (distance(metric, query, vector), id))
        .collect();
    let cmp = |a: &(f64, &str), b: &(f64, &str)| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(b.1));
    if scored.len() > k {
        scored.select_nth_unstable_by(k - 1, cmp);
        scored.truncate(k);
    }
    scored.sort_by(cmp);
    scored.into_iter().map(|(_, id)| id).collect()
}

fn hits(ids: &[&str]) -> Vec<SearchHit> {
    ids.iter()
        .map(|id| SearchHit::unranked_score(RecordId::new(*id)))
        .collect()
}

/// The baseline neighborhood is the judgment set: its members are grade 1
/// and every other candidate hit is explicitly grade 0, so the metrics are
/// complete by construction.
fn score_anchor(
    anchor: &str,
    reference: &[&str],
    candidate: &[&str],
    k: usize,
) -> Result<AnchorAgreement, EmbeddingLabError> {
    let mut judgments: BTreeMap<RecordId, Judgment> = reference
        .iter()
        .map(|id| (RecordId::new(*id), Judgment::fixture_declared(1)))
        .collect();
    for id in candidate {
        judgments
            .entry(RecordId::new(*id))
            .or_insert_with(|| Judgment::fixture_declared(0));
    }
    let evaluation = evaluate_hits(&judgments, &hits(candidate), k).map_err(retrieval_error)?;
    let value = |name: &str| evaluation.metrics.get(name).value.unwrap_or(0.0);
    Ok(AnchorAgreement {
        id: anchor.to_owned(),
        shared_neighbors: candidate
            .iter()
            .filter(|id| reference.contains(*id))
            .count(),
        recall_at_k: value(RECALL_AT_K),
        ndcg_at_k: value(NDCG_AT_K),
    })
}

fn retrieval_error(error: sqlly_retrieval::RetrievalError) -> EmbeddingLabError {
    EmbeddingLabError::InvalidInput(error.to_string())
}

/// Per-metric paired values: (baseline, candidate, either incomplete).
type PairedValues = BTreeMap<&'static str, Vec<(f64, f64, bool)>>;

#[allow(clippy::too_many_arguments)]
fn judged_drift(
    request: &RetrievalDriftRequest,
    comparison: ComparisonSpace,
    corpus_len: usize,
    base_flat: &[(&str, &[f32])],
    cand_flat: &[(&str, &[f32])],
    baseline: &ScannedSide,
    candidate: &ScannedSide,
    cancellation: &CancellationToken,
) -> Result<JudgedSuiteDrift, EmbeddingLabError> {
    let mut skipped = Vec::new();
    let mut paired: PairedValues = BTreeMap::new();
    let mut evaluated = 0usize;
    for query in &request.judged_queries {
        if cancellation.is_cancelled() {
            return Err(LanceError::Cancelled.into());
        }
        let skip = |reason: &str| SkippedJudgedQuery {
            query_id: query.id.as_str().to_owned(),
            reason: reason.to_owned(),
        };
        let (base_query, cand_query, exclude) = match &query.input {
            SearchInput::SimilarToRow(id) => {
                match (
                    baseline.vectors.get(id.as_str()),
                    candidate.vectors.get(id.as_str()),
                ) {
                    (Some(a), Some(b)) => (a.clone(), b.clone(), Some(id.as_str())),
                    _ => {
                        skipped.push(skip("the query record has no usable vector on both sides"));
                        continue;
                    }
                }
            }
            SearchInput::Vector(vector) if comparison == ComparisonSpace::SameColumn => {
                let vector: Vec<f32> = vector.iter().map(|v| *v as f32).collect();
                (vector.clone(), vector, None)
            }
            SearchInput::Vector(_) => {
                skipped.push(skip(
                    "a stored query vector belongs to one embedding space; it cannot query a different column",
                ));
                continue;
            }
            SearchInput::Text(_) | SearchInput::Hybrid { .. } => {
                skipped.push(skip(
                    "text queries need an embedding model; the observatory does not call models",
                ));
                continue;
            }
        };
        let k = query.evaluation_k.min(corpus_len.saturating_sub(1));
        if k == 0 {
            skipped.push(skip("the shared sample is too small to search"));
            continue;
        }
        let base_hits = top_k(&base_query, exclude, base_flat, request.metric, k);
        let cand_hits = top_k(&cand_query, exclude, cand_flat, request.metric, k);
        if base_hits.is_empty() || cand_hits.is_empty() {
            skipped.push(skip("the query vector does not match the column dimension"));
            continue;
        }
        let base_eval =
            evaluate_hits(&query.judgments, &hits(&base_hits), k).map_err(retrieval_error)?;
        let cand_eval =
            evaluate_hits(&query.judgments, &hits(&cand_hits), k).map_err(retrieval_error)?;
        evaluated += 1;
        for name in QUALITY_METRICS {
            let a = base_eval.metrics.get(name);
            let b = cand_eval.metrics.get(name);
            if let (Some(x), Some(y)) = (a.value, b.value) {
                let incomplete =
                    a.status == MetricStatus::Incomplete || b.status == MetricStatus::Incomplete;
                paired.entry(name).or_default().push((x, y, incomplete));
            }
        }
    }
    let metrics = QUALITY_METRICS
        .iter()
        .map(|name| {
            let values = paired.get(name).map(Vec::as_slice).unwrap_or_default();
            let mean = |pick: fn(&(f64, f64, bool)) -> f64| {
                (!values.is_empty())
                    .then(|| values.iter().map(pick).sum::<f64>() / values.len() as f64)
            };
            let deltas: Vec<f64> = values.iter().map(|(a, b, _)| b - a).collect();
            let (mean_delta, delta_interval) = mean_interval(&deltas);
            JudgedMetricDrift {
                metric: (*name).to_owned(),
                queries: values.len(),
                incomplete_queries: values.iter().filter(|value| value.2).count(),
                baseline_mean: mean(|value| value.0),
                candidate_mean: mean(|value| value.1),
                mean_delta,
                delta_interval,
            }
        })
        .collect();
    Ok(JudgedSuiteDrift {
        evaluated_queries: evaluated,
        skipped,
        metrics,
    })
}

#[allow(clippy::too_many_arguments)]
fn caveats(
    request: &RetrievalDriftRequest,
    comparison: ComparisonSpace,
    baseline: &ResolvedDriftSide,
    candidate: &ResolvedDriftSide,
    corpus_size: usize,
    corpus_sampled: bool,
    anchors: usize,
    one_sided: usize,
) -> Vec<DriftCaveat> {
    let mut caveats = vec![
        DriftCaveat::NotProof,
        DriftCaveat::BaselineIsReference,
        DriftCaveat::IntervalMethod { anchors },
    ];
    caveats.push(match comparison {
        ComparisonSpace::SameColumn => DriftCaveat::SameColumn,
        ComparisonSpace::DifferentColumns => DriftCaveat::DifferentColumns,
    });
    if anchors > 0 && anchors < ROUGH_INTERVAL_ANCHORS {
        caveats.push(DriftCaveat::RoughInterval { anchors });
    }
    if corpus_sampled {
        caveats.push(DriftCaveat::SampledCorpus {
            corpus_size,
            seed: request.seed,
        });
    }
    if one_sided > 0 {
        caveats.push(DriftCaveat::OneSidedIds { count: one_sided });
    }
    if baseline.bounded_by_row_budget || candidate.bounded_by_row_budget {
        caveats.push(DriftCaveat::RowBudget {
            row_budget: request.row_budget,
        });
    }
    if baseline.skipped_rows > 0 || candidate.skipped_rows > 0 {
        caveats.push(DriftCaveat::SkippedRows {
            baseline: baseline.skipped_rows,
            candidate: candidate.skipped_rows,
        });
    }
    if !request.judged_queries.is_empty() {
        caveats.push(DriftCaveat::JudgedSharedSample);
    }
    caveats
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vectors(points: &[(&str, [f32; 2])]) -> BTreeMap<String, Vec<f32>> {
        points
            .iter()
            .map(|(id, v)| ((*id).to_owned(), v.to_vec()))
            .collect()
    }

    #[test]
    fn id_hash_is_seeded_and_stable() {
        assert_eq!(id_hash("doc-1", 7), id_hash("doc-1", 7));
        assert_ne!(id_hash("doc-1", 7), id_hash("doc-1", 8));
        assert_ne!(id_hash("doc-1", 7), id_hash("doc-2", 7));
    }

    #[test]
    fn identical_neighborhoods_score_one_and_disjoint_ones_zero() {
        let full = score_anchor("a", &["b", "c"], &["b", "c"], 2).unwrap();
        assert_eq!((full.recall_at_k, full.ndcg_at_k), (1.0, 1.0));
        assert_eq!(full.shared_neighbors, 2);
        let none = score_anchor("a", &["b", "c"], &["d", "e"], 2).unwrap();
        assert_eq!((none.recall_at_k, none.ndcg_at_k), (0.0, 0.0));
        let half = score_anchor("a", &["b", "c"], &["d", "b"], 2).unwrap();
        assert_eq!(half.recall_at_k, 0.5);
        assert!(half.ndcg_at_k > 0.0 && half.ndcg_at_k < 1.0);
    }

    #[test]
    fn top_k_excludes_the_anchor_and_breaks_ties_by_id() {
        let map = vectors(&[
            ("a", [0.0, 0.0]),
            ("c", [1.0, 0.0]),
            ("b", [0.0, 1.0]),
            ("d", [5.0, 5.0]),
        ]);
        let flat: Vec<(&str, &[f32])> = ["a", "b", "c", "d"]
            .iter()
            .map(|&id| (id, map[id].as_slice()))
            .collect();
        let top = top_k(&[0.0, 0.0], Some("a"), &flat, DistanceMetric::L2, 2);
        assert_eq!(top, vec!["b", "c"]);
    }

    #[test]
    fn validation_rejects_identical_sides_and_out_of_range_budgets() {
        let side = RetrievalDriftSide {
            version: Some(1),
            vector_column: "v".into(),
        };
        let mut request = RetrievalDriftRequest::new("t", "id", side.clone(), side);
        assert!(validate(&request).is_err());
        request.candidate.version = Some(2);
        assert!(validate(&request).is_ok());
        request.k = MAX_DRIFT_K + 1;
        assert!(validate(&request).is_err());
        request.k = 5;
        request.anchor_count = 0;
        assert!(validate(&request).is_err());
        request.anchor_count = 5;
        request.corpus_budget = 1;
        assert!(validate(&request).is_err());
    }
}
