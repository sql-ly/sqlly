use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::compare::{RankDiffReport, paired_rank_diff_validated};
use crate::error::{Result, RetrievalError};
use crate::evidence::{DiagnosticEvidence, EvidenceSource};
use crate::id::{CheckId, RecordId, RunId};
use crate::model::SearchConfig;
use crate::run::SearchRun;

pub const DETECTIVE_CASE_SCHEMA_VERSION: u32 = 1;
pub const DETECTIVE_REPORT_SCHEMA_VERSION: u32 = 1;
pub const MAX_DETECTIVE_EXACT_ROWS: usize = 10_000;
pub const MAX_DETECTIVE_TARGET_MATCHES: usize = 128;
pub const MAX_DETECTIVE_VECTOR_DIMENSIONS: usize = 16_384;

pub const CHECK_ORIGINAL_RESULTS: &str = "original.result_membership";
pub const CHECK_TARGET_EXISTS: &str = "target.exists_at_version";
pub const CHECK_STABLE_ID: &str = "target.stable_id_mapping";
pub const CHECK_TARGET_TEXT: &str = "target.text_populated";
pub const CHECK_TARGET_VECTOR: &str = "target.vector_valid";
pub const CHECK_METADATA_FILTERS: &str = "target.metadata_filters";
pub const CHECK_EXACT_RANK: &str = "rank.exact_and_cutoff";
pub const CHECK_FILTER_STAGE_EFFECT: &str = "filters.pre_post_counterfactual";
pub const CHECK_DUPLICATE_CROWDING: &str = "rank.duplicate_crowding";
pub const CHECK_ANN_CANDIDATES: &str = "ann.internal_candidates";
pub const CHECK_ANN_INDEX_COVERAGE: &str = "ann.index_coverage";
pub const CHECK_RERANKER: &str = "reranker.evidence";
pub const CHECK_FTS: &str = "fts.evidence";
/// Exact rank versus a re-executed ANN rank at the pinned version.
pub const CHECK_ANN_EXACT_VS_ANN: &str = "ann.exact_vs_ann_rank";
/// The same search re-executed without the configured reranker.
pub const CHECK_RERANKER_DEMOTION: &str = "reranker.demotion";

#[path = "detective_tree.rs"]
mod tree;
pub use tree::*;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DetectiveTarget {
    pub record_id: RecordId,
    pub id_column: String,
    pub text_column: Option<String>,
}

impl DetectiveTarget {
    pub fn new(record_id: RecordId, id_column: impl Into<String>) -> Self {
        Self {
            record_id,
            id_column: id_column.into(),
            text_column: None,
        }
    }

    pub fn with_text_column(mut self, text_column: impl Into<String>) -> Self {
        self.text_column = Some(text_column.into());
        self
    }

    fn validate(&self) -> Result<()> {
        self.record_id.validate("detective target record ID")?;
        if self.record_id.as_str().contains('\0') {
            return Err(RetrievalError::InvalidDomain(
                "detective target record ID must contain no NUL".into(),
            ));
        }
        validate_column(&self.id_column, "detective ID column")?;
        if let Some(column) = &self.text_column {
            validate_column(column, "detective text column")?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DetectiveLimits {
    pub max_exact_rows: usize,
    pub max_target_matches: usize,
    pub max_vector_dimensions: usize,
}

impl Default for DetectiveLimits {
    fn default() -> Self {
        Self {
            max_exact_rows: 1_024,
            max_target_matches: 16,
            max_vector_dimensions: 4_096,
        }
    }
}

impl DetectiveLimits {
    fn validate(&self, top_k: usize) -> Result<()> {
        if self.max_exact_rows == 0
            || self.max_exact_rows > MAX_DETECTIVE_EXACT_ROWS
            || self.max_exact_rows < top_k
        {
            return Err(RetrievalError::InvalidDomain(format!(
                "detective exact-row limit must be in {top_k}..={MAX_DETECTIVE_EXACT_ROWS}"
            )));
        }
        if self.max_target_matches == 0 || self.max_target_matches > MAX_DETECTIVE_TARGET_MATCHES {
            return Err(RetrievalError::InvalidDomain(format!(
                "detective target-match limit must be in 1..={MAX_DETECTIVE_TARGET_MATCHES}"
            )));
        }
        if self.max_vector_dimensions == 0
            || self.max_vector_dimensions > MAX_DETECTIVE_VECTOR_DIMENSIONS
        {
            return Err(RetrievalError::InvalidDomain(format!(
                "detective vector-dimension limit must be in 1..={MAX_DETECTIVE_VECTOR_DIMENSIONS}"
            )));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DetectiveCase {
    schema_version: u32,
    target: DetectiveTarget,
    limits: DetectiveLimits,
    original_run: SearchRun,
    known_good_run: Option<SearchRun>,
}

pub type DetectiveReplayCase = DetectiveCase;

impl DetectiveCase {
    pub fn new(original_run: SearchRun, target: DetectiveTarget) -> Result<Self> {
        let mut limits = DetectiveLimits::default();
        limits.max_exact_rows = limits.max_exact_rows.max(original_run.config().top_k);
        let case = Self {
            schema_version: DETECTIVE_CASE_SCHEMA_VERSION,
            target,
            limits,
            original_run,
            known_good_run: None,
        };
        case.validate()?;
        Ok(case)
    }

    pub fn with_limits(mut self, limits: DetectiveLimits) -> Result<Self> {
        self.limits = limits;
        self.validate()?;
        Ok(self)
    }

    pub fn with_known_good(mut self, known_good: SearchRun) -> Result<Self> {
        self.known_good_run = Some(known_good);
        self.validate()?;
        Ok(self)
    }

    pub fn schema_version(&self) -> u32 {
        self.schema_version
    }

    pub fn target(&self) -> &DetectiveTarget {
        &self.target
    }

    pub fn limits(&self) -> DetectiveLimits {
        self.limits
    }

    pub fn original_run(&self) -> &SearchRun {
        &self.original_run
    }

    pub fn known_good_run(&self) -> Option<&SearchRun> {
        self.known_good_run.as_ref()
    }

    pub fn validate(&self) -> Result<()> {
        if self.schema_version != DETECTIVE_CASE_SCHEMA_VERSION {
            return Err(RetrievalError::UnsupportedSchema {
                kind: "detective replay case",
                expected: DETECTIVE_CASE_SCHEMA_VERSION,
                actual: self.schema_version,
            });
        }
        self.target.validate()?;
        self.original_run.validate()?;
        self.limits.validate(self.original_run.config().top_k)?;
        if let Some(known_good) = &self.known_good_run {
            known_good.validate()?;
            if known_good.query_id() != self.original_run.query_id()
                || known_good.config().dataset.id != self.original_run.config().dataset.id
                || known_good.config().input != self.original_run.config().input
            {
                return Err(RetrievalError::InvalidDomain(
                    "known-good run must use the original query, dataset, and input".into(),
                ));
            }
        }
        Ok(())
    }

    pub fn to_json_pretty(&self) -> Result<String> {
        self.validate()?;
        let mut json = serde_json::to_string_pretty(self)?;
        json.push('\n');
        Ok(json)
    }

    pub fn from_json(json: &str) -> Result<Self> {
        let case: Self = serde_json::from_str(json)?;
        case.validate()?;
        Ok(case)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CounterfactualQueryKind {
    TargetLookup,
    MetadataFilterAcceptance,
    ExactRank,
    FilterStageEffect,
    DuplicateCrowding,
    AnnRankComparison,
    RerankerRemoved,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CounterfactualQuery {
    pub check_id: CheckId,
    pub kind: CounterfactualQueryKind,
    pub sql: Option<String>,
    pub search: Option<SearchConfig>,
}

impl CounterfactualQuery {
    pub fn sql(check_id: CheckId, kind: CounterfactualQueryKind, sql: impl Into<String>) -> Self {
        Self {
            check_id,
            kind,
            sql: Some(sql.into()),
            search: None,
        }
    }

    pub fn search(check_id: CheckId, kind: CounterfactualQueryKind, search: SearchConfig) -> Self {
        Self {
            check_id,
            kind,
            sql: None,
            search: Some(search),
        }
    }

    fn validate(&self, case: &DetectiveCase) -> Result<()> {
        self.check_id.validate("counterfactual check ID")?;
        match (&self.sql, &self.search) {
            (Some(sql), None) if !sql.trim().is_empty() => Ok(()),
            (None, Some(search)) => search.validate_resolved(case.original_run.resolved_dataset()),
            _ => Err(RetrievalError::InvalidDomain(
                "a counterfactual query requires exactly one nonempty SQL statement or search config"
                    .into(),
            )),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DetectiveReport {
    schema_version: u32,
    case: DetectiveCase,
    evidence: Vec<DiagnosticEvidence>,
    counterfactual_queries: Vec<CounterfactualQuery>,
    known_good_comparison: Option<RankDiffReport>,
}

impl DetectiveReport {
    pub fn new(
        case: DetectiveCase,
        evidence: Vec<DiagnosticEvidence>,
        counterfactual_queries: Vec<CounterfactualQuery>,
    ) -> Result<Self> {
        let mut report = Self {
            schema_version: DETECTIVE_REPORT_SCHEMA_VERSION,
            case,
            evidence,
            counterfactual_queries,
            known_good_comparison: None,
        };
        report.validate_without_comparison()?;
        report.known_good_comparison = compute_known_good_comparison(&report.case)?;
        Ok(report)
    }

    pub fn schema_version(&self) -> u32 {
        self.schema_version
    }

    pub fn case(&self) -> &DetectiveCase {
        &self.case
    }

    pub fn run_id(&self) -> &RunId {
        self.case.original_run.run_id()
    }

    pub fn evidence(&self) -> &[DiagnosticEvidence] {
        &self.evidence
    }

    pub fn evidence_for(&self, check_id: &str) -> Option<&DiagnosticEvidence> {
        self.evidence
            .iter()
            .find(|evidence| evidence.check_id.as_str() == check_id)
    }

    pub fn counterfactual_queries(&self) -> &[CounterfactualQuery] {
        &self.counterfactual_queries
    }

    pub fn known_good_comparison(&self) -> Option<&RankDiffReport> {
        self.known_good_comparison.as_ref()
    }

    /// The evidence grouped by pipeline stage (parent) and check (child).
    pub fn tree(&self) -> EvidenceTree {
        tree::build_tree(self)
    }

    pub fn validate(&self) -> Result<()> {
        self.validate_without_comparison()?;
        let expected_comparison = compute_known_good_comparison(&self.case)?;
        if self.known_good_comparison != expected_comparison {
            return Err(RetrievalError::InvalidDomain(
                "known-good comparison does not match the frozen runs".into(),
            ));
        }
        Ok(())
    }

    fn validate_without_comparison(&self) -> Result<()> {
        if self.schema_version != DETECTIVE_REPORT_SCHEMA_VERSION {
            return Err(RetrievalError::UnsupportedSchema {
                kind: "detective report",
                expected: DETECTIVE_REPORT_SCHEMA_VERSION,
                actual: self.schema_version,
            });
        }
        self.case.validate()?;
        let run_id = self.case.original_run.run_id();
        let mut evidence_by_check: HashMap<&CheckId, &DiagnosticEvidence> =
            HashMap::with_capacity(self.evidence.len());
        for evidence in &self.evidence {
            evidence.validate()?;
            if &evidence.run_id != run_id {
                return Err(RetrievalError::InvalidDomain(
                    "detective evidence run ID differs from the original run".into(),
                ));
            }
            if evidence_by_check
                .insert(&evidence.check_id, evidence)
                .is_some()
            {
                return Err(RetrievalError::InvalidDomain(format!(
                    "duplicate detective check `{}`",
                    evidence.check_id
                )));
            }
        }
        for query in &self.counterfactual_queries {
            query.validate(&self.case)?;
            let evidence = evidence_by_check.get(&query.check_id).ok_or_else(|| {
                RetrievalError::InvalidDomain(format!(
                    "counterfactual query references missing check `{}`",
                    query.check_id
                ))
            })?;
            if evidence.source != Some(EvidenceSource::Counterfactual) {
                return Err(RetrievalError::InvalidDomain(format!(
                    "reconstructed query check `{}` is not labeled counterfactual",
                    query.check_id
                )));
            }
        }
        Ok(())
    }

    pub fn to_json_pretty(&self) -> Result<String> {
        self.validate()?;
        let mut json = serde_json::to_string_pretty(self)?;
        json.push('\n');
        Ok(json)
    }

    pub fn from_json(json: &str) -> Result<Self> {
        let report: Self = serde_json::from_str(json)?;
        report.validate()?;
        Ok(report)
    }
}

fn compute_known_good_comparison(case: &DetectiveCase) -> Result<Option<RankDiffReport>> {
    match (
        case.known_good_run.as_ref(),
        case.original_run.outcome().successful_hits(),
    ) {
        (Some(known_good), Some(original_hits)) => known_good
            .outcome()
            .successful_hits()
            .map(|known_good_hits| paired_rank_diff_validated(known_good_hits, original_hits))
            .transpose(),
        _ => Ok(None),
    }
}

fn validate_column(column: &str, field: &'static str) -> Result<()> {
    if column.trim().is_empty() || column.contains('\0') {
        return Err(RetrievalError::InvalidDomain(format!(
            "{field} must be nonempty and contain no NUL"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::distance::VectorMetric;
    use crate::evidence::{EvidenceStatus, RunProvenance};
    use crate::id::{DatasetId, EmbeddingSpaceId, ModelId, QueryId};
    use crate::model::{
        CorpusEmbeddingRef, DatasetRef, DatasetSelector, Modality, ModelRef, ResolvedDataset,
        SearchIntent, VectorNormalization,
    };
    use crate::run::{SearchHit, SearchOutcome};

    fn run(run_id: &str, hits: Vec<SearchHit>) -> SearchRun {
        let dataset = DatasetRef::new(
            DatasetId::from("dataset"),
            "connection".into(),
            "items",
            DatasetSelector::Version(3),
        );
        let model = ModelRef::new(
            ModelId::from("model"),
            "test",
            "test-model",
            "revision",
            Modality::Text,
            2,
            VectorNormalization::None,
            EmbeddingSpaceId::from("space"),
        );
        let config = SearchIntent::raw_vector(
            dataset,
            model.clone(),
            "embedding",
            VectorMetric::Euclidean,
            vec![0.0, 0.0],
            2,
        );
        let resolved = ResolvedDataset::new(DatasetId::from("dataset"), 3).with_corpus(
            "embedding",
            CorpusEmbeddingRef::new(model, "corpus-fingerprint"),
        );
        SearchRun::new(
            RunId::from(run_id),
            QueryId::from("query"),
            config,
            resolved,
            RunProvenance::FixtureDeclared {
                fixture_id: "detective-unit".into(),
            },
            None,
            SearchOutcome::succeeded(hits),
            Vec::new(),
        )
        .unwrap()
    }

    fn case() -> DetectiveCase {
        DetectiveCase::new(
            run("original", vec![SearchHit::unranked_score("near".into())]),
            DetectiveTarget::new("target".into(), "id"),
        )
        .unwrap()
        .with_known_good(run(
            "known-good",
            vec![
                SearchHit::unranked_score("target".into()),
                SearchHit::unranked_score("near".into()),
            ],
        ))
        .unwrap()
    }

    #[test]
    fn replay_case_and_report_round_trip_with_frozen_comparison() {
        let case = case();
        let evidence = vec![
            DiagnosticEvidence::verified(
                RunId::from("original"),
                CheckId::from(CHECK_ORIGINAL_RESULTS),
                EvidenceSource::Measured,
                serde_json::json!({"target_present": false}),
            ),
            DiagnosticEvidence::suspected(
                RunId::from("original"),
                CheckId::from(CHECK_EXACT_RANK),
                EvidenceSource::Counterfactual,
                "exact rank exceeds the cutoff",
            )
            .with_actual(serde_json::json!({"rank": 2, "top_k": 1})),
        ];
        let mut search = case.original_run().config().clone();
        search.top_k = case.limits().max_exact_rows;
        let queries = vec![CounterfactualQuery::search(
            CheckId::from(CHECK_EXACT_RANK),
            CounterfactualQueryKind::ExactRank,
            search,
        )];
        let report = DetectiveReport::new(case.clone(), evidence, queries).unwrap();

        let case_json = case.to_json_pretty().unwrap();
        assert_eq!(DetectiveCase::from_json(&case_json).unwrap(), case);
        let report_json = report.to_json_pretty().unwrap();
        let restored = DetectiveReport::from_json(&report_json).unwrap();
        assert_eq!(restored, report);
        assert_eq!(
            restored
                .known_good_comparison()
                .unwrap()
                .rows
                .iter()
                .find(|row| row.record_id.as_str() == "target")
                .unwrap()
                .change,
            crate::compare::RankChange::Removed
        );
        assert!(!report_json.contains("/tmp/"));
        let future = report_json.replacen("\"schema_version\": 1", "\"schema_version\": 99", 1);
        assert!(DetectiveReport::from_json(&future).is_err());
    }

    #[test]
    fn reconstructed_queries_cannot_be_labeled_as_measured() {
        let case = case();
        let evidence = vec![DiagnosticEvidence::verified(
            RunId::from("original"),
            CheckId::from(CHECK_EXACT_RANK),
            EvidenceSource::Measured,
            serde_json::json!({"rank": 2}),
        )];
        let query = CounterfactualQuery::sql(
            CheckId::from(CHECK_EXACT_RANK),
            CounterfactualQueryKind::ExactRank,
            "SELECT 1",
        );
        assert!(DetectiveReport::new(case, evidence, vec![query]).is_err());
    }

    #[test]
    fn exact_row_bound_must_cover_the_original_cutoff() {
        let error = case()
            .with_limits(DetectiveLimits {
                max_exact_rows: 1,
                ..DetectiveLimits::default()
            })
            .unwrap_err();
        assert!(error.to_string().contains("exact-row limit"));
    }

    #[test]
    fn evidence_tree_groups_checks_by_stage_and_rolls_up_status() {
        let case = case();
        let run_id = || RunId::from("original");
        let evidence = vec![
            DiagnosticEvidence::verified(
                run_id(),
                CheckId::from(CHECK_TARGET_EXISTS),
                EvidenceSource::Counterfactual,
                serde_json::json!({"exists": true}),
            ),
            DiagnosticEvidence::not_run(run_id(), CheckId::from(CHECK_TARGET_TEXT)),
            DiagnosticEvidence::suspected(
                run_id(),
                CheckId::from(CHECK_ANN_EXACT_VS_ANN),
                EvidenceSource::Counterfactual,
                "ANN missed an exact top-K neighbor",
            ),
            DiagnosticEvidence::check_failed(
                run_id(),
                CheckId::from(CHECK_ANN_CANDIDATES),
                "unavailable",
            ),
            DiagnosticEvidence::verified(
                run_id(),
                CheckId::from("future.unknown_check"),
                EvidenceSource::Engine,
                serde_json::json!({}),
            ),
            DiagnosticEvidence::not_run(run_id(), CheckId::from(CHECK_RERANKER_DEMOTION)),
        ];
        let mut search = case.original_run().config().clone();
        search.top_k = case.limits().max_exact_rows;
        let queries = vec![CounterfactualQuery::search(
            CheckId::from(CHECK_ANN_EXACT_VS_ANN),
            CounterfactualQueryKind::AnnRankComparison,
            search,
        )];
        let report = DetectiveReport::new(case, evidence, queries).unwrap();
        let tree = report.tree();
        let stages: Vec<_> = tree.stages.iter().map(|stage| stage.stage).collect();
        assert_eq!(
            stages,
            [
                DetectiveStage::Target,
                DetectiveStage::Ann,
                DetectiveStage::Reranker,
                DetectiveStage::Other
            ]
        );
        let target = tree.stage(DetectiveStage::Target).unwrap();
        assert_eq!(target.status, EvidenceStatus::Verified);
        assert_eq!(target.checks.len(), 2);
        let ann = tree.stage(DetectiveStage::Ann).unwrap();
        assert_eq!(ann.status, EvidenceStatus::Suspected);
        assert_eq!(ann.checks[0].counterfactual_query_indices, [0]);
        assert_eq!(
            tree.stage(DetectiveStage::Reranker).unwrap().status,
            EvidenceStatus::NotRun
        );
        let blockers: Vec<_> = tree
            .blockers()
            .iter()
            .map(|check| check.check_id.as_str())
            .collect();
        assert_eq!(blockers, [CHECK_ANN_EXACT_VS_ANN]);
        // The tree is derived; the serialized report keeps its flat shape.
        let json = report.to_json_pretty().unwrap();
        assert!(!json.contains("\"stages\""));
        assert_eq!(DetectiveReport::from_json(&json).unwrap().tree(), tree);
    }

    #[test]
    fn evidence_statuses_remain_distinct_in_a_restored_report() {
        let case = case();
        let evidence = vec![DiagnosticEvidence::check_failed(
            RunId::from("original"),
            CheckId::from(CHECK_TARGET_EXISTS),
            "read failed",
        )];
        let report = DetectiveReport::new(case, evidence, Vec::new()).unwrap();
        let restored = DetectiveReport::from_json(&report.to_json_pretty().unwrap()).unwrap();
        assert_eq!(
            restored.evidence_for(CHECK_TARGET_EXISTS).unwrap().status,
            EvidenceStatus::NotAvailable
        );
    }
}
