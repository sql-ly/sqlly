//! Stage analysis of an imported RAG trace: which chunks were retrieved,
//! reranked, sent to the model and cited, and the stage at which an expected
//! chunk disappeared. "Cited" means the answer's citation list names the
//! chunk; nothing here claims the model relied on a chunk because it was
//! supplied.

use std::collections::{BTreeSet, HashMap, HashSet};

use serde::Serialize;

use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TraceStage {
    Retrieval,
    Rerank,
    Context,
    Answer,
}

impl TraceStage {
    pub const ALL: [Self; 4] = [Self::Retrieval, Self::Rerank, Self::Context, Self::Answer];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Retrieval => "retrieval",
            Self::Rerank => "rerank",
            Self::Context => "context",
            Self::Answer => "answer",
        }
    }
}

/// Whether a stage was traced, and if so how many entries it recorded.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum StageRecord {
    /// The stage key was omitted or null.
    NotTraced,
    /// The stage was traced and recorded no entries.
    Empty,
    Recorded {
        entries: usize,
    },
}

impl StageRecord {
    fn from_len(len: Option<usize>) -> Self {
        match len {
            None => Self::NotTraced,
            Some(0) => Self::Empty,
            Some(entries) => Self::Recorded { entries },
        }
    }

    pub fn is_traced(self) -> bool {
        self != Self::NotTraced
    }
}

/// Where a chunk ended up.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "fate", rename_all = "snake_case")]
pub enum ChunkFate {
    /// Sent to the model; `cited` is `None` when the answer was not traced.
    SentToModel { cited: Option<bool> },
    /// Present before `stage` and absent from it. `reason` comes only from the
    /// trace's own drop records.
    LostAt {
        stage: TraceStage,
        reason: Option<DropReason>,
    },
    /// Retrieval was traced and did not return the chunk.
    NotRetrieved,
    /// The trace stops before the chunk's fate is known.
    Undetermined { reason: String },
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ChunkLineage {
    pub chunk_id: RecordId,
    pub expected: bool,
    pub retrieval_rank: Option<usize>,
    pub rerank_rank: Option<usize>,
    /// 1-based positions in the context; more than one means duplication.
    pub context_positions: Vec<usize>,
    pub truncated_in_context: bool,
    pub drop_reason: Option<DropReason>,
    pub cited: bool,
    pub fate: ChunkFate,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TraceFindingKind {
    MissingExpectedChunk,
    TruncationDrop,
    TruncatedInContext,
    DuplicatedContext,
    UnverifiableCitation,
    ContextOverBudget,
    VersionMismatch,
}

/// `Recorded` findings restate what the trace says; `Inferred` findings are
/// SQLLY's reading of the recorded stages and say so in their detail.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FindingBasis {
    Recorded,
    Inferred,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct TraceFinding {
    pub kind: TraceFindingKind,
    pub basis: FindingBasis,
    pub stage: Option<TraceStage>,
    pub chunk_id: Option<RecordId>,
    pub detail: String,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct TraceAnalysis {
    pub trace_id: TraceId,
    pub stages: BTreeMap<TraceStage, StageRecord>,
    /// Every chunk named anywhere in the trace, in first-appearance order.
    pub lineage: Vec<ChunkLineage>,
    pub findings: Vec<TraceFinding>,
}

impl TraceAnalysis {
    pub fn lineage_for(&self, chunk_id: &str) -> Option<&ChunkLineage> {
        self.lineage
            .iter()
            .find(|lineage| lineage.chunk_id.as_str() == chunk_id)
    }

    pub fn findings_of(&self, kind: TraceFindingKind) -> impl Iterator<Item = &TraceFinding> {
        self.findings
            .iter()
            .filter(move |finding| finding.kind == kind)
    }

    /// The earliest stage at which an expected chunk was lost, if any.
    pub fn failing_stage(&self) -> Option<TraceStage> {
        self.lineage
            .iter()
            .filter(|lineage| lineage.expected)
            .filter_map(|lineage| match &lineage.fate {
                ChunkFate::LostAt { stage, .. } => Some(*stage),
                ChunkFate::NotRetrieved => Some(TraceStage::Retrieval),
                _ => None,
            })
            .min()
    }
}

pub fn analyze_rag_trace(trace: &RagTrace) -> TraceAnalysis {
    let retrieval_traced = trace.retrieval.is_some();
    let rerank_traced = trace.rerank.is_some();
    let context_traced = trace.context.is_some();

    let mut retrieval_ranks: HashMap<&RecordId, usize> = HashMap::new();
    if let Some(stage) = &trace.retrieval {
        retrieval_ranks.reserve(stage.chunks.len());
        for (index, chunk) in stage.chunks.iter().enumerate() {
            retrieval_ranks.entry(&chunk.chunk_id).or_insert(index + 1);
        }
    }
    let mut rerank_ranks: HashMap<&RecordId, usize> = HashMap::new();
    if let Some(stage) = &trace.rerank {
        rerank_ranks.reserve(stage.chunks.len());
        for (index, chunk) in stage.chunks.iter().enumerate() {
            rerank_ranks.entry(&chunk.chunk_id).or_insert(index + 1);
        }
    }
    let mut context_info: HashMap<&RecordId, (Vec<usize>, bool)> = HashMap::new();
    if let Some(stage) = &trace.context {
        context_info.reserve(stage.chunks.len());
        for (index, chunk) in stage.chunks.iter().enumerate() {
            let entry = context_info
                .entry(&chunk.chunk_id)
                .or_insert_with(|| (Vec::new(), false));
            entry.0.push(index + 1);
            entry.1 |= chunk.truncated == Some(true);
        }
    }
    let dropped = trace
        .context
        .as_ref()
        .and_then(|stage| stage.dropped.as_ref());
    let mut drop_reasons: HashMap<&RecordId, DropReason> = HashMap::new();
    if let Some(dropped) = dropped {
        drop_reasons.reserve(dropped.len());
        for drop in dropped {
            drop_reasons.entry(&drop.chunk_id).or_insert(drop.reason);
        }
    }
    let cited: Option<BTreeSet<&RecordId>> = trace.answer.as_ref().map(|answer| {
        answer
            .citations
            .iter()
            .filter_map(|citation| citation.chunk_id.as_ref())
            .collect()
    });
    let expected: BTreeSet<&RecordId> = trace.expected_chunk_ids.iter().flatten().collect();

    let mut stages = BTreeMap::new();
    stages.insert(
        TraceStage::Retrieval,
        StageRecord::from_len(trace.retrieval.as_ref().map(|stage| stage.chunks.len())),
    );
    stages.insert(
        TraceStage::Rerank,
        StageRecord::from_len(trace.rerank.as_ref().map(|stage| stage.chunks.len())),
    );
    stages.insert(
        TraceStage::Context,
        StageRecord::from_len(trace.context.as_ref().map(|stage| stage.chunks.len())),
    );
    stages.insert(
        TraceStage::Answer,
        StageRecord::from_len(trace.answer.as_ref().map(|answer| answer.citations.len())),
    );

    let mut order: Vec<&RecordId> = Vec::new();
    let mut seen: HashSet<&RecordId> = HashSet::new();
    for id in trace
        .retrieval
        .iter()
        .flat_map(|stage| stage.chunks.iter().map(|chunk| &chunk.chunk_id))
        .chain(
            trace
                .rerank
                .iter()
                .flat_map(|stage| stage.chunks.iter().map(|chunk| &chunk.chunk_id)),
        )
        .chain(
            trace
                .context
                .iter()
                .flat_map(|stage| stage.chunks.iter().map(|chunk| &chunk.chunk_id)),
        )
        .chain(dropped.into_iter().flatten().map(|drop| &drop.chunk_id))
        .chain(cited.iter().flatten().copied())
        .chain(expected.iter().copied())
    {
        if seen.insert(id) {
            order.push(id);
        }
    }

    let lineage: Vec<ChunkLineage> = order
        .into_iter()
        .map(|id| {
            let retrieval_rank = retrieval_ranks.get(id).copied();
            let rerank_rank = rerank_ranks.get(id).copied();
            let (context_positions, truncated_in_context) = context_info
                .remove(id)
                .unwrap_or_else(|| (Vec::new(), false));
            let drop_reason = drop_reasons.get(id).copied();
            let is_cited = cited.as_ref().is_some_and(|cited| cited.contains(id));
            let fate = fate(
                retrieval_traced,
                rerank_traced,
                context_traced,
                !context_positions.is_empty(),
                retrieval_rank,
                rerank_rank,
                drop_reason,
                cited.as_ref().map(|_| is_cited),
            );
            ChunkLineage {
                chunk_id: id.clone(),
                expected: expected.contains(id),
                retrieval_rank,
                rerank_rank,
                context_positions,
                truncated_in_context,
                drop_reason,
                cited: is_cited,
                fate,
            }
        })
        .collect();

    let findings = findings(trace, &lineage, context_traced);
    TraceAnalysis {
        trace_id: trace.trace_id.clone(),
        stages,
        lineage,
        findings,
    }
}

#[allow(clippy::too_many_arguments)]
fn fate(
    retrieval_traced: bool,
    rerank_traced: bool,
    context_traced: bool,
    in_context: bool,
    retrieval_rank: Option<usize>,
    rerank_rank: Option<usize>,
    drop_reason: Option<DropReason>,
    cited: Option<bool>,
) -> ChunkFate {
    if in_context {
        return ChunkFate::SentToModel { cited };
    }
    // Walk the traced stages in order and report the first one that no longer
    // contains the chunk after an earlier stage did.
    let mut present_before = if retrieval_traced {
        if retrieval_rank.is_none() {
            return ChunkFate::NotRetrieved;
        }
        true
    } else {
        false
    };
    if rerank_traced {
        if rerank_rank.is_none() && present_before {
            return ChunkFate::LostAt {
                stage: TraceStage::Rerank,
                reason: drop_reason,
            };
        }
        present_before |= rerank_rank.is_some();
    }
    if context_traced && (present_before || drop_reason.is_some()) {
        return ChunkFate::LostAt {
            stage: TraceStage::Context,
            reason: drop_reason,
        };
    }
    ChunkFate::Undetermined {
        reason: if !context_traced {
            "the context stage was not traced".into()
        } else {
            "no traced retrieval or rerank stage names this chunk".into()
        },
    }
}

fn findings(trace: &RagTrace, lineage: &[ChunkLineage], context_traced: bool) -> Vec<TraceFinding> {
    let mut findings = Vec::new();
    let context = trace.context.as_ref();
    for chunk in lineage {
        if chunk.expected && !matches!(chunk.fate, ChunkFate::SentToModel { .. }) {
            let (stage, detail) = match &chunk.fate {
                ChunkFate::LostAt { stage, reason } => (
                    Some(*stage),
                    format!(
                        "expected chunk was lost at the {} stage{}",
                        stage_name(*stage),
                        reason
                            .map(|reason| format!(" (recorded reason: {})", reason_name(reason)))
                            .unwrap_or_default()
                    ),
                ),
                ChunkFate::NotRetrieved => (
                    Some(TraceStage::Retrieval),
                    "expected chunk was not among the retrieved chunks".into(),
                ),
                ChunkFate::Undetermined { reason } => {
                    (None, format!("expected chunk's fate is unknown: {reason}"))
                }
                ChunkFate::SentToModel { .. } => unreachable!("filtered above"),
            };
            findings.push(TraceFinding {
                kind: TraceFindingKind::MissingExpectedChunk,
                basis: FindingBasis::Inferred,
                stage,
                chunk_id: Some(chunk.chunk_id.clone()),
                detail,
            });
        }
        if let ChunkFate::LostAt {
            stage: TraceStage::Context,
            reason,
        } = chunk.fate
        {
            match reason {
                Some(DropReason::TokenBudget) => findings.push(TraceFinding {
                    kind: TraceFindingKind::TruncationDrop,
                    basis: FindingBasis::Recorded,
                    stage: Some(TraceStage::Context),
                    chunk_id: Some(chunk.chunk_id.clone()),
                    detail: "the context assembler recorded dropping this chunk for the token budget"
                        .into(),
                }),
                None if context.and_then(|stage| stage.truncated) == Some(true) => {
                    findings.push(TraceFinding {
                        kind: TraceFindingKind::TruncationDrop,
                        basis: FindingBasis::Inferred,
                        stage: Some(TraceStage::Context),
                        chunk_id: Some(chunk.chunk_id.clone()),
                        detail: "the context reports truncation and this retrieved chunk is absent; the trace names no drop reason".into(),
                    })
                }
                _ => {}
            }
        }
        if chunk.truncated_in_context {
            findings.push(TraceFinding {
                kind: TraceFindingKind::TruncatedInContext,
                basis: FindingBasis::Recorded,
                stage: Some(TraceStage::Context),
                chunk_id: Some(chunk.chunk_id.clone()),
                detail: "the chunk was cut to fit the context".into(),
            });
        }
        if chunk.context_positions.len() > 1 {
            findings.push(TraceFinding {
                kind: TraceFindingKind::DuplicatedContext,
                basis: FindingBasis::Recorded,
                stage: Some(TraceStage::Context),
                chunk_id: Some(chunk.chunk_id.clone()),
                detail: format!(
                    "the chunk appears {} times in the context",
                    chunk.context_positions.len()
                ),
            });
        }
        if chunk.cited && chunk.context_positions.is_empty() {
            findings.push(TraceFinding {
                kind: TraceFindingKind::UnverifiableCitation,
                basis: FindingBasis::Inferred,
                stage: Some(TraceStage::Answer),
                chunk_id: Some(chunk.chunk_id.clone()),
                detail: if context_traced {
                    "the answer cites a chunk that was not in the recorded context".into()
                } else {
                    "the answer cites a chunk but the context stage was not traced".into()
                },
            });
        }
    }
    duplicate_content(context, &mut findings);
    if let Some(answer) = &trace.answer {
        let unmapped = answer
            .citations
            .iter()
            .filter(|citation| citation.chunk_id.is_none())
            .count();
        if unmapped > 0 {
            findings.push(TraceFinding {
                kind: TraceFindingKind::UnverifiableCitation,
                basis: FindingBasis::Recorded,
                stage: Some(TraceStage::Answer),
                chunk_id: None,
                detail: format!("{unmapped} citation(s) name no chunk ID"),
            });
        }
    }
    if let Some(stage) = context
        && let (Some(budget), Some(used)) = (stage.token_budget, stage.tokens_used)
        && used > budget
    {
        findings.push(TraceFinding {
            kind: TraceFindingKind::ContextOverBudget,
            basis: FindingBasis::Recorded,
            stage: Some(TraceStage::Context),
            chunk_id: None,
            detail: format!("the context used {used} tokens against a budget of {budget}"),
        });
    }
    if let Some(version) = trace.dataset.as_ref().and_then(|dataset| dataset.version) {
        let chunks = trace
            .retrieval
            .iter()
            .flat_map(|stage| &stage.chunks)
            .chain(trace.rerank.iter().flat_map(|stage| &stage.chunks));
        for chunk in chunks {
            if let Some(chunk_version) = chunk.dataset_version
                && chunk_version != version
            {
                findings.push(TraceFinding {
                    kind: TraceFindingKind::VersionMismatch,
                    basis: FindingBasis::Recorded,
                    stage: None,
                    chunk_id: Some(chunk.chunk_id.clone()),
                    detail: format!(
                        "chunk is recorded at dataset version {chunk_version}, the trace names version {version}"
                    ),
                });
            }
        }
    }
    findings
}

/// Distinct chunk IDs whose recorded content fingerprints are identical.
fn duplicate_content(context: Option<&ContextStage>, findings: &mut Vec<TraceFinding>) {
    let mut by_content: BTreeMap<&str, BTreeSet<&RecordId>> = BTreeMap::new();
    for chunk in context.iter().flat_map(|stage| &stage.chunks) {
        if let Some(fingerprint) = &chunk.content_sha256 {
            by_content
                .entry(fingerprint)
                .or_default()
                .insert(&chunk.chunk_id);
        }
    }
    for chunk_ids in by_content.values().filter(|ids| ids.len() > 1) {
        let names: Vec<&str> = chunk_ids.iter().map(|id| id.as_str()).collect();
        findings.push(TraceFinding {
            kind: TraceFindingKind::DuplicatedContext,
            basis: FindingBasis::Recorded,
            stage: Some(TraceStage::Context),
            chunk_id: None,
            detail: format!(
                "chunks {} have identical recorded content fingerprints",
                names.join(", ")
            ),
        });
    }
}

fn stage_name(stage: TraceStage) -> &'static str {
    match stage {
        TraceStage::Retrieval => "retrieval",
        TraceStage::Rerank => "rerank",
        TraceStage::Context => "context assembly",
        TraceStage::Answer => "answer",
    }
}

fn reason_name(reason: DropReason) -> &'static str {
    match reason {
        DropReason::TokenBudget => "token budget",
        DropReason::Duplicate => "duplicate",
        DropReason::Filtered => "filtered",
        DropReason::Other => "other",
    }
}
