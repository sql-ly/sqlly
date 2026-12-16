//! The Retrieval Detective evidence tree (WOW-01): the flat, serialized
//! evidence list grouped into diagnostic stages (parent) and their checks
//! (children). The tree is derived on demand from the report, so persisted
//! reports keep their original shape and older reports render the same way.

use serde::Serialize;

use super::*;
use crate::evidence::EvidenceStatus;

/// A stage of the retrieval pipeline the detective inspects, in the order a
/// request flows through it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DetectiveStage {
    /// The original results and whether the target is among them.
    OriginalResults,
    /// The target record at the pinned version: existence, ID, text, vector.
    Target,
    /// Metadata filters and pre/post filter staging.
    Filters,
    /// Exact ranking, the top-K cutoff and duplicate crowding.
    Ranking,
    /// Approximate (ANN) search: candidates, index coverage, exact-vs-ANN rank.
    Ann,
    /// Full-text candidates.
    FullText,
    /// Reranking after retrieval.
    Reranker,
    /// Checks this build does not know how to group.
    Other,
}

impl DetectiveStage {
    pub const ALL: [Self; 8] = [
        Self::OriginalResults,
        Self::Target,
        Self::Filters,
        Self::Ranking,
        Self::Ann,
        Self::FullText,
        Self::Reranker,
        Self::Other,
    ];

    /// Stable identifier for UI keys and translation lookups.
    pub fn id(self) -> &'static str {
        match self {
            Self::OriginalResults => "original_results",
            Self::Target => "target",
            Self::Filters => "filters",
            Self::Ranking => "ranking",
            Self::Ann => "ann",
            Self::FullText => "full_text",
            Self::Reranker => "reranker",
            Self::Other => "other",
        }
    }

    pub fn for_check(check_id: &str) -> Self {
        match check_id {
            CHECK_ORIGINAL_RESULTS => Self::OriginalResults,
            CHECK_TARGET_EXISTS | CHECK_STABLE_ID | CHECK_TARGET_TEXT | CHECK_TARGET_VECTOR => {
                Self::Target
            }
            CHECK_METADATA_FILTERS | CHECK_FILTER_STAGE_EFFECT => Self::Filters,
            CHECK_EXACT_RANK | CHECK_DUPLICATE_CROWDING => Self::Ranking,
            CHECK_ANN_CANDIDATES | CHECK_ANN_INDEX_COVERAGE | CHECK_ANN_EXACT_VS_ANN => Self::Ann,
            CHECK_FTS => Self::FullText,
            CHECK_RERANKER | CHECK_RERANKER_DEMOTION => Self::Reranker,
            _ => Self::Other,
        }
    }
}

/// One check under a stage, pointing back at its evidence and at the
/// reconstructed queries that produced it (both indices into the report).
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct EvidenceTreeCheck {
    pub check_id: CheckId,
    pub status: EvidenceStatus,
    pub source: Option<EvidenceSource>,
    pub evidence_index: usize,
    pub counterfactual_query_indices: Vec<usize>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct EvidenceTreeStage {
    pub stage: DetectiveStage,
    /// Rolled up from the children: `suspected` if any child is, else
    /// `not_available` if any child is, else `verified` if any child is, else
    /// `not_run`.
    pub status: EvidenceStatus,
    pub checks: Vec<EvidenceTreeCheck>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct EvidenceTree {
    pub run_id: RunId,
    /// Stages in pipeline order; stages without checks are omitted.
    pub stages: Vec<EvidenceTreeStage>,
}

impl EvidenceTree {
    pub fn stage(&self, stage: DetectiveStage) -> Option<&EvidenceTreeStage> {
        self.stages
            .iter()
            .find(|candidate| candidate.stage == stage)
    }

    /// Suspected checks in pipeline order: the ranked list of likely blockers.
    pub fn blockers(&self) -> Vec<&EvidenceTreeCheck> {
        self.stages
            .iter()
            .flat_map(|stage| &stage.checks)
            .filter(|check| check.status == EvidenceStatus::Suspected)
            .collect()
    }
}

pub(super) fn build_tree(report: &DetectiveReport) -> EvidenceTree {
    let mut queries_by_check: HashMap<&CheckId, Vec<usize>> = HashMap::new();
    for (index, query) in report.counterfactual_queries().iter().enumerate() {
        queries_by_check
            .entry(&query.check_id)
            .or_default()
            .push(index);
    }
    let mut stages: Vec<EvidenceTreeStage> = DetectiveStage::ALL
        .iter()
        .map(|stage| EvidenceTreeStage {
            stage: *stage,
            status: EvidenceStatus::NotRun,
            checks: Vec::new(),
        })
        .collect();
    for (evidence_index, evidence) in report.evidence().iter().enumerate() {
        let stage = DetectiveStage::for_check(evidence.check_id.as_str());
        let counterfactual_query_indices = queries_by_check
            .get(&evidence.check_id)
            .cloned()
            .unwrap_or_default();
        stages[stage as usize].checks.push(EvidenceTreeCheck {
            check_id: evidence.check_id.clone(),
            status: evidence.status,
            source: evidence.source,
            evidence_index,
            counterfactual_query_indices,
        });
    }
    stages.retain(|stage| !stage.checks.is_empty());
    for stage in &mut stages {
        stage.status = roll_up(stage.checks.iter().map(|check| check.status));
    }
    EvidenceTree {
        run_id: report.run_id().clone(),
        stages,
    }
}

fn roll_up(statuses: impl Iterator<Item = EvidenceStatus>) -> EvidenceStatus {
    statuses.fold(EvidenceStatus::NotRun, |acc, status| {
        if status_priority(status) > status_priority(acc) {
            status
        } else {
            acc
        }
    })
}

const fn status_priority(status: EvidenceStatus) -> u8 {
    match status {
        EvidenceStatus::NotRun => 0,
        EvidenceStatus::Verified => 1,
        EvidenceStatus::NotAvailable => 2,
        EvidenceStatus::Suspected => 3,
    }
}
