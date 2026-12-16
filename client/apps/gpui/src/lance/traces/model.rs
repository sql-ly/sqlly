//! Pure state for the RAG Trace Inspector: the imported trace library, the
//! per-chunk stage columns (retrieved, reranked, sent to the model, cited)
//! and the honest cell states that keep "stage not traced" apart from "stage
//! traced and the chunk absent".

use std::borrow::Cow;

use sqlly_retrieval::{
    ChunkFate, ChunkLineage, DropReason, FindingBasis, RagTrace, StageRecord, TraceAnalysis,
    TraceFindingKind, TraceImportLimits, TraceStage, analyze_rag_trace, import_rag_traces_jsonl,
};

/// One imported trace with its analysis, computed once at import.
#[derive(Debug, Clone)]
pub(crate) struct TraceEntry {
    pub trace: RagTrace,
    pub analysis: TraceAnalysis,
}

/// The traces of one imported JSONL file. Import is atomic: a bad line
/// rejects the whole file and the previous library stays in place.
#[derive(Debug, Clone, Default)]
pub(crate) struct TraceLibrary {
    pub entries: Vec<TraceEntry>,
    pub selected: Option<usize>,
    /// Show query text as its fingerprint (the export always follows this).
    pub redacted: bool,
}

impl TraceLibrary {
    pub fn import(text: &str, limits: &TraceImportLimits) -> sqlly_retrieval::Result<Self> {
        let traces = import_rag_traces_jsonl(text, limits)?;
        let entries: Vec<TraceEntry> = traces
            .into_iter()
            .map(|trace| TraceEntry {
                analysis: analyze_rag_trace(&trace),
                trace,
            })
            .collect();
        let selected = (!entries.is_empty()).then_some(0);
        Ok(Self {
            entries,
            selected,
            redacted: true,
        })
    }

    pub fn selected(&self) -> Option<&TraceEntry> {
        self.selected.and_then(|index| self.entries.get(index))
    }

    pub fn selected_index(&self) -> Option<usize> {
        self.selected.filter(|index| *index < self.entries.len())
    }

    pub fn select(&mut self, index: usize) -> bool {
        if index < self.entries.len() && self.selected != Some(index) {
            self.selected = Some(index);
            return true;
        }
        false
    }

    /// The trace as it should be shown and exported under the redaction
    /// option.
    pub fn display_trace<'a>(&self, entry: &'a TraceEntry) -> Cow<'a, RagTrace> {
        if self.redacted {
            Cow::Owned(entry.trace.redacted())
        } else {
            Cow::Borrowed(&entry.trace)
        }
    }
}

/// What one stage column says about one chunk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StageCell {
    /// The application did not record this stage at all.
    NotTraced,
    /// The stage was recorded and the chunk is not in it.
    Absent,
    /// 1-based rank (retrieval, rerank) or prompt positions (context).
    Present {
        positions: Vec<usize>,
        truncated: bool,
    },
    /// The answer cites the chunk.
    Cited,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LineageRow {
    pub chunk_id: String,
    pub expected: bool,
    pub retrieved: StageCell,
    pub reranked: StageCell,
    pub sent: StageCell,
    pub cited: StageCell,
    pub fate: FateLabel,
    pub drop_reason: Option<DropReason>,
}

impl LineageRow {
    /// The trace lost this chunk but recorded no reason; the grid says
    /// "not recorded" rather than leaving a bare empty cell.
    pub fn drop_reason_missing(&self) -> bool {
        matches!(self.fate, FateLabel::LostAt(_)) && self.drop_reason.is_none()
    }
}

/// A chunk's fate reduced to what the grid labels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FateLabel {
    SentCited,
    SentNotCited,
    SentAnswerNotTraced,
    LostAt(TraceStage),
    NotRetrieved,
    Undetermined,
}

fn traced(analysis: &TraceAnalysis, stage: TraceStage) -> bool {
    analysis
        .stages
        .get(&stage)
        .is_some_and(|record| record.is_traced())
}

fn ranked(analysis: &TraceAnalysis, stage: TraceStage, rank: Option<usize>) -> StageCell {
    match rank {
        _ if !traced(analysis, stage) => StageCell::NotTraced,
        Some(rank) => StageCell::Present {
            positions: vec![rank],
            truncated: false,
        },
        None => StageCell::Absent,
    }
}

pub(crate) fn lineage_row(analysis: &TraceAnalysis, lineage: &ChunkLineage) -> LineageRow {
    let sent = if !traced(analysis, TraceStage::Context) {
        StageCell::NotTraced
    } else if lineage.context_positions.is_empty() {
        StageCell::Absent
    } else {
        StageCell::Present {
            positions: lineage.context_positions.clone(),
            truncated: lineage.truncated_in_context,
        }
    };
    let cited = if !traced(analysis, TraceStage::Answer) {
        StageCell::NotTraced
    } else if lineage.cited {
        StageCell::Cited
    } else {
        StageCell::Absent
    };
    let fate = match &lineage.fate {
        ChunkFate::SentToModel { cited: Some(true) } => FateLabel::SentCited,
        ChunkFate::SentToModel { cited: Some(false) } => FateLabel::SentNotCited,
        ChunkFate::SentToModel { cited: None } => FateLabel::SentAnswerNotTraced,
        ChunkFate::LostAt { stage, .. } => FateLabel::LostAt(*stage),
        ChunkFate::NotRetrieved => FateLabel::NotRetrieved,
        ChunkFate::Undetermined { .. } => FateLabel::Undetermined,
    };
    LineageRow {
        chunk_id: lineage.chunk_id.to_string(),
        expected: lineage.expected,
        retrieved: ranked(analysis, TraceStage::Retrieval, lineage.retrieval_rank),
        reranked: ranked(analysis, TraceStage::Rerank, lineage.rerank_rank),
        sent,
        cited,
        fate,
        drop_reason: lineage.drop_reason,
    }
}

pub(crate) fn lineage_rows(analysis: &TraceAnalysis) -> Vec<LineageRow> {
    analysis
        .lineage
        .iter()
        .map(|lineage| lineage_row(analysis, lineage))
        .collect()
}

/// One row of the stage summary: whether the stage was traced, how many
/// entries it recorded, and whether it is where an expected chunk was lost.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct StageSummary {
    pub stage: TraceStage,
    pub record: StageRecord,
    pub failing: bool,
}

pub(crate) fn stage_summaries(analysis: &TraceAnalysis) -> Vec<StageSummary> {
    let failing = analysis.failing_stage();
    TraceStage::ALL
        .iter()
        .map(|stage| StageSummary {
            stage: *stage,
            record: analysis
                .stages
                .get(stage)
                .copied()
                .unwrap_or(StageRecord::NotTraced),
            failing: failing == Some(*stage),
        })
        .collect()
}

pub(crate) fn finding_counts(analysis: &TraceAnalysis) -> (usize, usize) {
    let recorded = analysis
        .findings
        .iter()
        .filter(|finding| finding.basis == FindingBasis::Recorded)
        .count();
    (recorded, analysis.findings.len() - recorded)
}

/// Whether the trace can become a regression-suite query: the backend needs
/// query text (so not when the redaction option is on), a dataset, a top K
/// and expected chunks. Checked again by the backend on export.
pub(crate) fn judged_query_possible(trace: &RagTrace) -> bool {
    trace
        .query
        .text
        .as_deref()
        .is_some_and(|text| !text.trim().is_empty())
        && trace.dataset.is_some()
        && trace
            .retrieval
            .as_ref()
            .is_some_and(|stage| stage.top_k.is_some())
        && trace
            .expected_chunk_ids
            .as_ref()
            .is_some_and(|ids| !ids.is_empty())
}

pub(crate) fn has_kind(analysis: &TraceAnalysis, kind: TraceFindingKind) -> bool {
    analysis.findings_of(kind).next().is_some()
}

/// The panel's answer for one trace, from its expected chunks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TraceVerdict {
    /// An expected chunk was lost at `stage`; `rank` is its retrieval rank
    /// when retrieval recorded it.
    Lost {
        chunk: String,
        rank: Option<usize>,
        stage: TraceStage,
        reason: Option<DropReason>,
    },
    /// An expected chunk never came back from retrieval.
    NotRetrieved { chunk: String },
    /// Every expected chunk reached the model; `cited` of them are cited.
    Delivered { expected: usize, cited: usize },
    /// The trace names no expected chunk, so there is nothing to judge.
    NoExpectation { retrieved: usize },
}

/// The lineage row the verdict and the pipeline lane follow: the first
/// expected chunk that was lost or never retrieved, else the first
/// expected chunk.
pub(crate) fn focus_row(rows: &[LineageRow]) -> Option<&LineageRow> {
    rows.iter()
        .filter(|row| row.expected)
        .find(|row| matches!(row.fate, FateLabel::LostAt(_) | FateLabel::NotRetrieved))
        .or_else(|| rows.iter().find(|row| row.expected))
}

pub(crate) fn trace_verdict(rows: &[LineageRow]) -> TraceVerdict {
    let expected: Vec<&LineageRow> = rows.iter().filter(|row| row.expected).collect();
    match focus_row(rows) {
        None => TraceVerdict::NoExpectation {
            retrieved: rows
                .iter()
                .filter(|row| matches!(row.retrieved, StageCell::Present { .. }))
                .count(),
        },
        Some(row) => match row.fate {
            FateLabel::LostAt(stage) => TraceVerdict::Lost {
                chunk: row.chunk_id.clone(),
                rank: match &row.retrieved {
                    StageCell::Present { positions, .. } => positions.first().copied(),
                    _ => None,
                },
                stage,
                reason: row.drop_reason,
            },
            FateLabel::NotRetrieved => TraceVerdict::NotRetrieved {
                chunk: row.chunk_id.clone(),
            },
            _ => TraceVerdict::Delivered {
                expected: expected.len(),
                cited: expected
                    .iter()
                    .filter(|row| row.cited == StageCell::Cited)
                    .count(),
            },
        },
    }
}

/// What the pipeline strip draws for the followed chunk at one stage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LaneCell {
    /// The chunk is in this stage (its rank or prompt positions).
    Kept(StageCell),
    /// The stage dropped it: the lane ends here.
    Lost,
    /// The stage was recorded without the chunk (it was gone before).
    Absent,
    NotTraced,
}

/// The followed chunk across retrieval, rerank, context and answer.
pub(crate) fn lane_cells(row: &LineageRow) -> [LaneCell; 4] {
    let cell = |stage: TraceStage, cell: &StageCell| match cell {
        StageCell::Present { .. } | StageCell::Cited => LaneCell::Kept(cell.clone()),
        StageCell::NotTraced => LaneCell::NotTraced,
        StageCell::Absent if row.fate == FateLabel::LostAt(stage) => LaneCell::Lost,
        StageCell::Absent
            if row.fate == FateLabel::NotRetrieved && stage == TraceStage::Retrieval =>
        {
            LaneCell::Lost
        }
        StageCell::Absent => LaneCell::Absent,
    };
    [
        cell(TraceStage::Retrieval, &row.retrieved),
        cell(TraceStage::Rerank, &row.reranked),
        cell(TraceStage::Context, &row.sent),
        cell(TraceStage::Answer, &row.cited),
    ]
}

/// The stage whose chunks the panel lists first: where the expected chunk
/// was lost, else retrieval.
pub(crate) fn default_detail_stage(analysis: &TraceAnalysis) -> TraceStage {
    analysis.failing_stage().unwrap_or(TraceStage::Retrieval)
}

/// What a lineage row records for one stage.
pub(crate) fn stage_cell(row: &LineageRow, stage: TraceStage) -> &StageCell {
    match stage {
        TraceStage::Retrieval => &row.retrieved,
        TraceStage::Rerank => &row.reranked,
        TraceStage::Context => &row.sent,
        TraceStage::Answer => &row.cited,
    }
}

/// The chunks one stage's detail grid lists: those the stage kept (ranked,
/// placed in the prompt or cited) and those it dropped. Chunks gone before
/// the stage are left out; the full lineage stays under Details.
pub(crate) fn rows_at_stage(rows: &[LineageRow], stage: TraceStage) -> Vec<&LineageRow> {
    let index = TraceStage::ALL
        .iter()
        .position(|candidate| *candidate == stage)
        .unwrap_or_default();
    rows.iter()
        .filter(|row| matches!(lane_cells(row)[index], LaneCell::Kept(_) | LaneCell::Lost))
        .collect()
}

/// The findings about one stage, in the trace's order.
pub(crate) fn findings_at_stage(
    analysis: &TraceAnalysis,
    stage: TraceStage,
) -> Vec<&sqlly_retrieval::TraceFinding> {
    analysis
        .findings
        .iter()
        .filter(|finding| finding.stage == Some(stage))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const BUDGET_DROP: &str = r#"{"schema":"sqlly.rag_trace","schema_version":1,"trace_id":"t-1","query":{"text":"refund window"},"dataset":{"dataset_id":"support","table":"chunks","version":4},"retrieval":{"top_k":3,"chunks":[{"chunk_id":"a"},{"chunk_id":"b"},{"chunk_id":"c"}]},"context":{"token_budget":100,"chunks":[{"chunk_id":"a"},{"chunk_id":"a"}],"dropped":[{"chunk_id":"b","reason":"token_budget"}]},"answer":{"citations":[{"chunk_id":"a"},{"chunk_id":"z"}]},"expected_chunk_ids":["b"]}
{"schema":"sqlly.rag_trace","schema_version":1,"trace_id":"t-2","query":{"text":"empty"},"retrieval":{"chunks":[]}}"#;

    fn library() -> TraceLibrary {
        TraceLibrary::import(BUDGET_DROP, &TraceImportLimits::default()).expect("valid traces")
    }

    #[test]
    fn import_selects_the_first_trace_and_redacts_by_default() {
        let library = library();
        assert_eq!(library.entries.len(), 2);
        assert_eq!(library.selected, Some(0));
        let entry = library.selected().unwrap();
        let shown = library.display_trace(entry);
        assert_eq!(shown.query.text, None);
        assert!(shown.query.text_sha256.is_some());
    }

    #[test]
    fn a_bad_line_rejects_the_whole_file() {
        let text = format!("{BUDGET_DROP}\n{{\"schema\":\"other\"}}");
        assert!(TraceLibrary::import(&text, &TraceImportLimits::default()).is_err());
    }

    #[test]
    fn budget_drop_marks_the_context_stage_as_failing() {
        let library = library();
        let analysis = &library.entries[0].analysis;
        let summaries = stage_summaries(analysis);
        let failing: Vec<_> = summaries.iter().filter(|s| s.failing).collect();
        assert_eq!(failing.len(), 1);
        assert_eq!(failing[0].stage, TraceStage::Context);
        let rows = lineage_rows(analysis);
        let b = rows.iter().find(|row| row.chunk_id == "b").unwrap();
        assert!(b.expected);
        assert_eq!(
            b.retrieved,
            StageCell::Present {
                positions: vec![2],
                truncated: false
            }
        );
        assert_eq!(b.reranked, StageCell::NotTraced);
        assert_eq!(b.sent, StageCell::Absent);
        assert_eq!(b.drop_reason, Some(DropReason::TokenBudget));
        assert_eq!(b.fate, FateLabel::LostAt(TraceStage::Context));
    }

    #[test]
    fn duplicates_and_citations_show_in_the_sent_and_cited_columns() {
        let library = library();
        let analysis = &library.entries[0].analysis;
        let rows = lineage_rows(analysis);
        let a = rows.iter().find(|row| row.chunk_id == "a").unwrap();
        assert_eq!(
            a.sent,
            StageCell::Present {
                positions: vec![1, 2],
                truncated: false
            }
        );
        assert_eq!(a.cited, StageCell::Cited);
        assert!(has_kind(analysis, TraceFindingKind::DuplicatedContext));
        assert!(has_kind(analysis, TraceFindingKind::UnverifiableCitation));
    }

    #[test]
    fn an_empty_stage_is_not_the_same_as_an_untraced_one() {
        let library = library();
        let summaries = stage_summaries(&library.entries[1].analysis);
        assert_eq!(summaries[0].record, StageRecord::Empty);
        assert_eq!(summaries[1].record, StageRecord::NotTraced);
        assert!(summaries.iter().all(|summary| !summary.failing));
    }

    #[test]
    fn judged_query_needs_text_dataset_top_k_and_expectations() {
        let library = library();
        assert!(judged_query_possible(&library.entries[0].trace));
        assert!(!judged_query_possible(&library.entries[0].trace.redacted()));
        assert!(!judged_query_possible(&library.entries[1].trace));
    }

    #[test]
    fn the_verdict_follows_the_lost_expected_chunk_through_the_pipeline() {
        let library = library();
        let rows = lineage_rows(&library.entries[0].analysis);
        assert_eq!(
            trace_verdict(&rows),
            TraceVerdict::Lost {
                chunk: "b".into(),
                rank: Some(2),
                stage: TraceStage::Context,
                reason: Some(DropReason::TokenBudget),
            }
        );
        let lane = lane_cells(focus_row(&rows).unwrap());
        assert!(matches!(lane[0], LaneCell::Kept(_)));
        assert_eq!(lane[1], LaneCell::NotTraced);
        assert_eq!(lane[2], LaneCell::Lost);
        assert_eq!(lane[3], LaneCell::Absent);
        // The second trace names no expected chunk and retrieved nothing.
        let empty = lineage_rows(&library.entries[1].analysis);
        assert_eq!(
            trace_verdict(&empty),
            TraceVerdict::NoExpectation { retrieved: 0 }
        );
    }

    #[test]
    fn delivered_and_never_retrieved_chunks_read_differently() {
        let row = |fate, cited| LineageRow {
            chunk_id: "x".into(),
            expected: true,
            retrieved: StageCell::Present {
                positions: vec![1],
                truncated: false,
            },
            reranked: StageCell::NotTraced,
            sent: StageCell::Present {
                positions: vec![1],
                truncated: false,
            },
            cited,
            fate,
            drop_reason: None,
        };
        assert_eq!(
            trace_verdict(&[row(FateLabel::SentCited, StageCell::Cited)]),
            TraceVerdict::Delivered {
                expected: 1,
                cited: 1
            }
        );
        let mut missing = row(FateLabel::NotRetrieved, StageCell::Absent);
        missing.retrieved = StageCell::Absent;
        assert_eq!(
            trace_verdict(&[missing.clone()]),
            TraceVerdict::NotRetrieved { chunk: "x".into() }
        );
        assert_eq!(lane_cells(&missing)[0], LaneCell::Lost);
    }

    #[test]
    fn select_ignores_out_of_range_and_repeat_choices() {
        let mut library = library();
        assert!(!library.select(0));
        assert!(library.select(1));
        assert!(!library.select(9));
        assert_eq!(library.selected, Some(1));
    }

    #[test]
    fn only_lost_chunks_without_a_reason_say_not_recorded() {
        let row = |fate, drop_reason| LineageRow {
            chunk_id: "chunk-1".into(),
            expected: true,
            retrieved: StageCell::NotTraced,
            reranked: StageCell::NotTraced,
            sent: StageCell::NotTraced,
            cited: StageCell::NotTraced,
            fate,
            drop_reason,
        };
        assert!(row(FateLabel::LostAt(TraceStage::Context), None).drop_reason_missing());
        assert!(!row(FateLabel::SentCited, None).drop_reason_missing());
        assert!(!row(FateLabel::NotRetrieved, None).drop_reason_missing());
    }

    #[test]
    fn the_detail_opens_on_the_losing_stage_and_lists_kept_and_dropped_chunks() {
        let library = library();
        let analysis = &library.entries[0].analysis;
        assert_eq!(default_detail_stage(analysis), TraceStage::Context);
        let rows = lineage_rows(analysis);
        let context: Vec<&str> = rows_at_stage(&rows, TraceStage::Context)
            .iter()
            .map(|row| row.chunk_id.as_str())
            .collect();
        // "a" was placed in the prompt, "b" and "c" were lost there; "z"
        // (cited, never retrieved) was gone before and is left out.
        assert!(context.contains(&"a"));
        assert!(context.contains(&"b"));
        assert!(context.contains(&"c"));
        assert!(!context.contains(&"z"));
        let retrieval: Vec<&str> = rows_at_stage(&rows, TraceStage::Retrieval)
            .iter()
            .map(|row| row.chunk_id.as_str())
            .collect();
        assert!(retrieval.contains(&"a") && retrieval.contains(&"b") && retrieval.contains(&"c"));
        assert!(rows_at_stage(&rows, TraceStage::Rerank).is_empty());
        assert_eq!(
            stage_cell(&rows[0], TraceStage::Retrieval),
            &rows[0].retrieved
        );
        assert!(
            findings_at_stage(analysis, TraceStage::Context)
                .iter()
                .all(|finding| finding.stage == Some(TraceStage::Context))
        );
        assert!(!findings_at_stage(analysis, TraceStage::Context).is_empty());
    }

    #[test]
    fn a_trace_without_a_loss_opens_on_retrieval() {
        let library = library();
        let analysis = &library.entries[1].analysis;
        assert_eq!(default_detail_stage(analysis), TraceStage::Retrieval);
    }
}
