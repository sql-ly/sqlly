use std::collections::BTreeSet;

use sqlly_retrieval::detective::{
    DetectiveCase, DetectiveReport, DetectiveStage, DetectiveTarget, EvidenceTree,
    EvidenceTreeCheck,
};
use sqlly_retrieval::{
    DatasetRef, EvidenceStatus, ExecutionMode, FilterSpec, FilterStage, ModelRef, QueryId,
    ResolvedDataset, SearchConfig, SearchInput, SearchIntent, SearchMode, SearchRun, VectorMetric,
};

use super::filter_edit::{FilterEditError, edit_filter_value};
use crate::lance::backend::TableRows;
use crate::lance::model::{MAX_SEARCH_RESULTS, VectorInputError, parse_query_vector, parse_top_k};
use crate::lance::query_input_model::{
    EmbedderDraft, EmbedderIssue, EmbedderSettings, QueryInputMode,
};
#[cfg(test)]
use crate::lance::view_model::{LanceErrorKind, OperationState};
use crate::lance::view_support::VerdictTone;

pub const MAX_DETECTIVE_VECTOR_DIMENSIONS: usize = 16_384;
pub const MAX_DETECTIVE_QUERY_TEXT_CHARS: usize = 4_096;

#[derive(Debug, Clone)]
pub struct VectorQueryTemplate {
    pub dataset: DatasetRef,
    pub model: ModelRef,
    pub resolved_dataset: ResolvedDataset,
    pub vector_column: String,
}

impl VectorQueryTemplate {
    pub fn from_run(run: &SearchRun) -> Option<Self> {
        let config = run.config();
        if config.mode != SearchMode::RawVector || !matches!(&config.input, SearchInput::Vector(_))
        {
            return None;
        }
        Some(Self {
            dataset: config.dataset.clone(),
            model: config.model.clone()?,
            resolved_dataset: run.resolved_dataset().clone(),
            vector_column: config.vector_field.clone()?,
        })
    }
}

#[derive(Debug, Clone)]
pub struct DetectiveSearchRequest {
    pub query_id: QueryId,
    pub config: SearchConfig,
    pub resolved_dataset: ResolvedDataset,
}

#[derive(Debug, Clone)]
pub struct DetectiveForm {
    pub template: VectorQueryTemplate,
    pub vector_json: String,
    pub expected_id: String,
    pub id_column: String,
    pub text_column: String,
    pub top_k: String,
    pub metric: VectorMetric,
    pub execution: ExecutionMode,
    /// `None` searches with the pasted vector; otherwise the vector is
    /// resolved first from text or a stored row, then frozen as a raw vector.
    pub query_mode: Option<QueryInputMode>,
    pub query_text: String,
    pub query_record_id: String,
    pub embedder: EmbedderDraft,
    /// Metadata filters carried over from a handed-off or replayed run, so a
    /// rerun keeps the same filter scope.
    pub filters: Vec<FilterSpec>,
    /// The filter field: the expression of the single filter the search
    /// runs with. A run carrying one filter fills it in.
    pub filter_expression: String,
}

/// How a text or row query becomes the raw vector the diagnosis freezes.
#[derive(Debug, Clone, PartialEq)]
#[allow(clippy::large_enum_variant)]
pub enum DetectiveQuerySource {
    Text {
        text: String,
        embedder: EmbedderSettings,
    },
    Row {
        record_id: String,
        id_column: String,
    },
}

/// The resolved query vector and measured evidence of how it was made.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedDetectiveQuery {
    pub vector: Vec<f64>,
    pub evidence: serde_json::Value,
}

impl DetectiveForm {
    pub fn new(template: VectorQueryTemplate) -> Self {
        Self {
            template,
            vector_json: String::new(),
            expected_id: String::new(),
            id_column: "id".into(),
            text_column: String::new(),
            top_k: "10".into(),
            metric: VectorMetric::Euclidean,
            execution: ExecutionMode::Exact,
            query_mode: None,
            query_text: String::new(),
            query_record_id: String::new(),
            embedder: EmbedderDraft::default(),
            filters: Vec::new(),
            filter_expression: String::new(),
        }
    }

    /// Default the ID column to the table's ID role (as the Overview shows
    /// it) instead of the generic `id`; blank columns are ignored.
    pub fn with_default_id_column(mut self, column: Option<String>) -> Self {
        if let Some(column) = column.filter(|column| !column.trim().is_empty()) {
            self.id_column = column;
        }
        self
    }

    /// The text or row source to resolve before searching, or `None` for a
    /// pasted vector. Text needs a provider matching the frozen query model.
    pub fn query_source(&self) -> Result<Option<DetectiveQuerySource>, DetectiveValidation> {
        match self.query_mode {
            None => Ok(None),
            Some(QueryInputMode::TextToVector) => {
                let text = self.query_text.trim();
                if text.is_empty() || text.chars().count() > MAX_DETECTIVE_QUERY_TEXT_CHARS {
                    return Err(DetectiveValidation::QueryText {
                        max: MAX_DETECTIVE_QUERY_TEXT_CHARS,
                    });
                }
                let embedder = self
                    .embedder
                    .resolve(Some(&self.template.model))
                    .map_err(DetectiveValidation::Embedder)?;
                Ok(Some(DetectiveQuerySource::Text {
                    text: text.to_owned(),
                    embedder,
                }))
            }
            Some(QueryInputMode::SimilarToRow) => {
                let record_id = self.query_record_id.trim();
                if record_id.is_empty() || record_id.chars().any(char::is_control) {
                    return Err(DetectiveValidation::SourceRecordId);
                }
                let id_column = self.id_column.trim();
                if id_column.is_empty() {
                    return Err(DetectiveValidation::IdColumn);
                }
                Ok(Some(DetectiveQuerySource::Row {
                    record_id: record_id.to_owned(),
                    id_column: id_column.to_owned(),
                }))
            }
        }
    }

    /// Freeze a resolved vector as the pasted vector the search will use.
    pub fn use_resolved_vector(&mut self, vector: &[f64]) {
        self.vector_json = serde_json::to_string(vector).unwrap_or_default();
    }

    pub fn from_run(run: &SearchRun) -> Option<Self> {
        let template = VectorQueryTemplate::from_run(run)?;
        let SearchInput::Vector(vector) = &run.config().input else {
            return None;
        };
        let mut form = Self::new(template);
        form.vector_json = serde_json::to_string(vector).ok()?;
        form.top_k = run.config().top_k.to_string();
        form.metric = run_metric(run).unwrap_or(VectorMetric::Euclidean);
        form.execution = run.config().execution;
        form.filters = run.config().filters.clone();
        if let [only] = form.filters.as_slice() {
            form.filter_expression = only.expression.clone();
        }
        Some(form)
    }

    pub fn search_request(&self) -> Result<DetectiveSearchRequest, DetectiveValidation> {
        if self.template.model.dimensions > MAX_DETECTIVE_VECTOR_DIMENSIONS {
            return Err(DetectiveValidation::VectorBounds {
                max: MAX_DETECTIVE_VECTOR_DIMENSIONS,
            });
        }
        let top_k = parse_top_k(&self.top_k).map_err(|_| DetectiveValidation::TopK {
            max: MAX_SEARCH_RESULTS,
        })?;
        let vector = parse_query_vector(&self.vector_json, Some(self.template.model.dimensions))
            .map_err(DetectiveValidation::Vector)?
            .into_iter()
            .map(f64::from)
            .collect();
        let mut config = SearchIntent::raw_vector(
            self.template.dataset.clone(),
            self.template.model.clone(),
            self.template.vector_column.clone(),
            self.metric,
            vector,
            top_k,
        );
        config.execution = self.execution;
        config.filters = self.request_filters();
        config.dataset.selector =
            sqlly_retrieval::DatasetSelector::Version(self.template.resolved_dataset.version);
        Ok(DetectiveSearchRequest {
            query_id: QueryId::from("detective.current_query"),
            config,
            resolved_dataset: self.template.resolved_dataset.clone(),
        })
    }

    /// The filters the search runs with. A filled filter field is the one
    /// filter (keeping a carried filter's stage, else a pre-filter); an
    /// empty field runs unfiltered, except that a run carrying several
    /// filters, which the single field cannot show, keeps them all.
    pub fn request_filters(&self) -> Vec<FilterSpec> {
        let expression = self.filter_expression.trim();
        if expression.is_empty() {
            return if self.filters.len() > 1 {
                self.filters.clone()
            } else {
                Vec::new()
            };
        }
        let stage = match self.filters.as_slice() {
            [only] => only.stage,
            _ => FilterStage::PreFilter,
        };
        vec![FilterSpec {
            expression: expression.to_owned(),
            stage,
        }]
    }

    pub fn case(&self, original_run: &SearchRun) -> Result<DetectiveCase, DetectiveValidation> {
        let record_id = self.expected_id.trim();
        if record_id.is_empty() {
            return Err(DetectiveValidation::ExpectedId);
        }
        let id_column = self.id_column.trim();
        if id_column.is_empty() {
            return Err(DetectiveValidation::IdColumn);
        }
        let mut target = DetectiveTarget::new(record_id.to_owned().into(), id_column);
        let text_column = self.text_column.trim();
        if !text_column.is_empty() {
            target = target.with_text_column(text_column);
        }
        DetectiveCase::new(original_run.clone(), target)
            .map_err(|error| DetectiveValidation::Case(error.to_string()))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CounterfactualParameter {
    TopK,
    Execution,
    FilterStage,
    /// The value(s) of a single `=` / `IN` metadata filter.
    FilterValue,
}

impl CounterfactualParameter {
    pub const ALL: [Self; 4] = [
        Self::TopK,
        Self::Execution,
        Self::FilterStage,
        Self::FilterValue,
    ];

    pub fn from_index(index: usize) -> Option<Self> {
        Self::ALL.get(index).copied()
    }

    pub fn index(self) -> usize {
        match self {
            Self::TopK => 0,
            Self::Execution => 1,
            Self::FilterStage => 2,
            Self::FilterValue => 3,
        }
    }

    pub fn stable_value(self) -> &'static str {
        match self {
            Self::TopK => "top_k",
            Self::Execution => "execution",
            Self::FilterStage => "filter_stage",
            Self::FilterValue => "filter_value",
        }
    }
}

#[derive(Debug, Clone)]
pub struct CounterfactualRequest {
    pub query_id: QueryId,
    pub config: SearchConfig,
    pub resolved_dataset: ResolvedDataset,
    pub parameter: CounterfactualParameter,
    /// Set for a filter-value counterfactual: the original and the edited
    /// predicate, so the expected record can be checked against both.
    pub filter_edit: Option<FilterValueEdit>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilterValueEdit {
    pub original: String,
    pub edited: String,
}

/// The single filter whose value a counterfactual may edit.
pub fn editable_filter(run: &SearchRun) -> Option<&str> {
    match run.config().filters.as_slice() {
        [filter] => Some(filter.expression.as_str()),
        _ => None,
    }
}

/// The values the filter-value input starts with: the original predicate's
/// value list, or empty when the filter is not a simple predicate.
pub fn initial_filter_values(run: &SearchRun) -> String {
    editable_filter(run)
        .and_then(|filter| super::filter_edit::parse_simple_predicate(filter).ok())
        .map(|predicate| predicate.values_text())
        .unwrap_or_default()
}

pub fn isolate_counterfactual(
    original: &SearchRun,
    parameter: CounterfactualParameter,
    top_k: &str,
    execution: ExecutionMode,
    filter_stage: FilterStage,
    filter_values: &str,
) -> Result<CounterfactualRequest, DetectiveValidation> {
    let mut config = original.config().clone();
    let mut filter_edit = None;
    match parameter {
        CounterfactualParameter::TopK => {
            config.top_k = parse_top_k(top_k).map_err(|_| DetectiveValidation::TopK {
                max: MAX_SEARCH_RESULTS,
            })?;
        }
        CounterfactualParameter::Execution => config.execution = execution,
        CounterfactualParameter::FilterStage => {
            if config.filters.len() != 1 {
                return Err(DetectiveValidation::FilterStageUnavailable);
            }
            config.filters[0].stage = filter_stage;
        }
        CounterfactualParameter::FilterValue => {
            let Some(filter) = editable_filter(original) else {
                return Err(DetectiveValidation::FilterValue(
                    FilterEditError::NoSingleFilter,
                ));
            };
            let edited = edit_filter_value(filter, filter_values)
                .map_err(DetectiveValidation::FilterValue)?;
            filter_edit = Some(FilterValueEdit {
                original: filter.to_owned(),
                edited: edited.clone(),
            });
            config.filters[0].expression = edited;
        }
    }
    Ok(CounterfactualRequest {
        query_id: original.query_id().clone(),
        config,
        resolved_dataset: original.resolved_dataset().clone(),
        parameter,
        filter_edit,
    })
}

#[derive(Debug, Clone)]
pub struct DetectiveDiagnosis {
    pub report: DetectiveReport,
    pub expected_record: Option<TableRows>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DetectiveValidation {
    TopK { max: usize },
    Vector(VectorInputError),
    VectorBounds { max: usize },
    ExpectedId,
    IdColumn,
    Case(String),
    MissingOriginalRun,
    FilterStageUnavailable,
    FilterValue(FilterEditError),
    QueryText { max: usize },
    SourceRecordId,
    Embedder(EmbedderIssue),
}

/// Which evidence-tree stages are open. A new report opens the stages that
/// need attention (suspected or not available) and folds the rest, so the
/// first screen shows what blocked the record rather than what passed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TreeExpansion {
    expanded: BTreeSet<DetectiveStage>,
}

impl TreeExpansion {
    pub fn for_tree(tree: &EvidenceTree) -> Self {
        Self {
            expanded: tree
                .stages
                .iter()
                .filter(|stage| {
                    matches!(
                        stage.status,
                        EvidenceStatus::Suspected | EvidenceStatus::NotAvailable
                    )
                })
                .map(|stage| stage.stage)
                .collect(),
        }
    }

    pub fn is_expanded(&self, stage: DetectiveStage) -> bool {
        self.expanded.contains(&stage)
    }

    pub fn toggle(&mut self, stage: DetectiveStage) {
        if !self.expanded.remove(&stage) {
            self.expanded.insert(stage);
        }
    }

    pub fn expand_all(&mut self, tree: &EvidenceTree) {
        self.expanded = tree.stages.iter().map(|stage| stage.stage).collect();
    }

    pub fn collapse_all(&mut self) {
        self.expanded.clear();
    }

    /// Open the stage holding `check_id`; false when the tree has no such check.
    pub fn reveal(&mut self, tree: &EvidenceTree, check_id: &str) -> bool {
        let Some(stage) = tree.stages.iter().find(|stage| {
            stage
                .checks
                .iter()
                .any(|check| check.check_id.as_str() == check_id)
        }) else {
            return false;
        };
        self.expanded.insert(stage.stage);
        true
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum TreeRow {
    Stage {
        stage: DetectiveStage,
        status: EvidenceStatus,
        check_count: usize,
        expanded: bool,
    },
    Check {
        stage: DetectiveStage,
        check: EvidenceTreeCheck,
    },
}

/// The rows the tree pane shows, in pipeline order: every stage header, and
/// the checks of the stages that are open.
pub fn visible_rows(tree: &EvidenceTree, expansion: &TreeExpansion) -> Vec<TreeRow> {
    let mut rows = Vec::new();
    for stage in &tree.stages {
        let expanded = expansion.is_expanded(stage.stage);
        rows.push(TreeRow::Stage {
            stage: stage.stage,
            status: stage.status,
            check_count: stage.checks.len(),
            expanded,
        });
        if expanded {
            rows.extend(stage.checks.iter().map(|check| TreeRow::Check {
                stage: stage.stage,
                check: check.clone(),
            }));
        }
    }
    rows
}

/// The stage a check belongs to in this tree.
pub fn stage_of(tree: &EvidenceTree, check_id: &str) -> Option<DetectiveStage> {
    tree.stages
        .iter()
        .find(|stage| {
            stage
                .checks
                .iter()
                .any(|check| check.check_id.as_str() == check_id)
        })
        .map(|stage| stage.stage)
}

/// Where the expected record landed in the original run and in the isolated
/// rerun, so the counterfactual tab can say what the one change did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutcomeChange {
    /// Missing originally, returned after the change.
    Recovered {
        rank: usize,
    },
    /// Returned originally, missing after the change.
    Lost {
        rank: usize,
    },
    Moved {
        from: usize,
        to: usize,
    },
    Unchanged {
        rank: usize,
    },
    AbsentInBoth,
}

pub fn target_rank(run: &SearchRun, record_id: &str) -> Option<usize> {
    run.outcome()
        .observed_hits()
        .iter()
        .position(|hit| hit.record_id.as_str() == record_id)
        .map(|index| index + 1)
}

pub fn outcome_change(original: &SearchRun, rerun: &SearchRun, record_id: &str) -> OutcomeChange {
    match (
        target_rank(original, record_id),
        target_rank(rerun, record_id),
    ) {
        (None, Some(rank)) => OutcomeChange::Recovered { rank },
        (Some(rank), None) => OutcomeChange::Lost { rank },
        (Some(from), Some(to)) if from == to => OutcomeChange::Unchanged { rank: to },
        (Some(from), Some(to)) => OutcomeChange::Moved { from, to },
        (None, None) => OutcomeChange::AbsentInBoth,
    }
}

#[cfg(test)]
pub fn finish_operation(
    operation: &mut OperationState,
    generation: u64,
    result: Result<(), LanceErrorKind>,
) -> bool {
    match result {
        Ok(()) => operation.succeed(generation),
        Err(kind) => operation.fail(generation, kind),
    }
}

/// What a run's score column measures and which way is better, for the
/// grid heading. `Unknown` when neither the run's recorded score evidence
/// nor its configuration settles it (a reranker, a dot-product run whose
/// engine score could be a distance or a similarity).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ScoreMeaning {
    Distance(VectorMetric),
    Bm25,
    FusedRelevance,
    /// Only the direction is recorded.
    Directed {
        smaller_is_better: bool,
    },
    Unknown,
}

/// The metric a run actually searched with: the engine's recorded
/// `score.semantics` evidence first (a lane that left the metric to the
/// index records it there), then the run's configuration. The metric picker
/// and the results grid's score heading both read this, so they agree.
pub(super) fn run_metric(run: &SearchRun) -> Option<VectorMetric> {
    run.diagnostics()
        .iter()
        .find(|evidence| evidence.check_id.as_str() == "score.semantics")
        .and_then(|evidence| evidence.actual.as_ref())
        .and_then(|actual| actual.get("metric"))
        .and_then(|metric| metric.as_str())
        .and_then(evidence_metric)
        .or(run.config().metric)
}

fn evidence_metric(metric: &str) -> Option<VectorMetric> {
    match metric {
        "l2" | "euclidean" => Some(VectorMetric::Euclidean),
        "cosine" => Some(VectorMetric::Cosine),
        "dot" | "dot_product" => Some(VectorMetric::DotProduct),
        _ => None,
    }
}

/// Recorded `score.semantics` evidence first (Search Lab runs carry it),
/// then the run's search configuration.
pub(super) fn score_meaning(run: &SearchRun) -> ScoreMeaning {
    if let Some(actual) = run
        .diagnostics()
        .iter()
        .find(|evidence| evidence.check_id.as_str() == "score.semantics")
        .and_then(|evidence| evidence.actual.as_ref())
    {
        let metric = actual
            .get("metric")
            .and_then(|metric| metric.as_str())
            .and_then(evidence_metric);
        let smaller = actual.get("smaller_is_better").and_then(|v| v.as_bool());
        match actual.get("role").and_then(|role| role.as_str()) {
            Some("bm25") if smaller != Some(true) => return ScoreMeaning::Bm25,
            Some("rrf_relevance") if smaller != Some(true) => {
                return ScoreMeaning::FusedRelevance;
            }
            Some("distance") if smaller == Some(true) => {
                if let Some(metric) = metric {
                    return ScoreMeaning::Distance(metric);
                }
            }
            _ => {}
        }
        if let Some(smaller_is_better) = smaller {
            return ScoreMeaning::Directed { smaller_is_better };
        }
    }
    let config = run.config();
    if config.reranker.is_some() {
        return ScoreMeaning::Unknown;
    }
    match config.mode {
        SearchMode::FullText => ScoreMeaning::Bm25,
        SearchMode::Hybrid => ScoreMeaning::FusedRelevance,
        SearchMode::RawVector | SearchMode::TextToVector | SearchMode::SimilarToRow => {
            match config.metric {
                Some(metric @ (VectorMetric::Euclidean | VectorMetric::Cosine)) => {
                    ScoreMeaning::Distance(metric)
                }
                _ => ScoreMeaning::Unknown,
            }
        }
    }
}

/// Where the expected record sits against the original ranking: its rank
/// there, and (from the exact-rank check) where exact search puts it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ExpectedPlacement {
    pub original_rank: Option<usize>,
    pub returned: usize,
    pub top_k: usize,
    pub exact_rank: Option<usize>,
}

/// Which summary line [`ExpectedPlacement`] reads as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PlacementCase {
    InResults {
        rank: usize,
        count: usize,
    },
    BelowCutoff {
        top_k: usize,
        rank: usize,
        gap: usize,
    },
    InsideCutoff {
        top_k: usize,
        rank: usize,
    },
    Unknown {
        top_k: usize,
    },
}

impl ExpectedPlacement {
    pub fn case(&self) -> PlacementCase {
        match (self.original_rank, self.exact_rank) {
            (Some(rank), _) => PlacementCase::InResults {
                rank,
                count: self.returned,
            },
            (None, Some(rank)) if rank > self.top_k => PlacementCase::BelowCutoff {
                top_k: self.top_k,
                rank,
                gap: rank - self.top_k,
            },
            (None, Some(rank)) => PlacementCase::InsideCutoff {
                top_k: self.top_k,
                rank,
            },
            (None, None) => PlacementCase::Unknown { top_k: self.top_k },
        }
    }
}

/// The suspected check the verdict names: the first blocker in pipeline
/// order, if any.
pub(super) fn likely_cause(tree: &EvidenceTree) -> Option<String> {
    tree.blockers()
        .first()
        .map(|check| check.check_id.as_str().to_owned())
}

/// Where a trace lost the record after retrieval, when this diagnosis agrees
/// retrieval was fine: the re-run ranks it inside the cutoff (or, with no
/// re-run, the original results hold it). Then the verdict leads with that
/// stage instead of naming a retrieval check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct LostAfterRetrieval {
    /// The rank that shows retrieval worked: the re-run's, else the original.
    pub rank: usize,
    pub top_k: usize,
    pub stage: sqlly_retrieval::TraceStage,
    pub reason: Option<sqlly_retrieval::DropReason>,
    /// `rank` comes from the exact re-run, not the traced run's results.
    pub from_exact: bool,
    /// Where the traced run had it, and how many it returned, when that
    /// differs from `rank`: the verdict then names both ranks.
    pub traced: Option<(usize, usize)>,
}

pub(super) fn lost_after_retrieval(
    placement: ExpectedPlacement,
    record: &str,
    finding: Option<&crate::lance::traces::TraceSeedFinding>,
) -> Option<LostAfterRetrieval> {
    let crate::lance::traces::TraceSeedFinding::LostAt {
        record: lost,
        stage,
        reason,
        ..
    } = finding?
    else {
        return None;
    };
    if lost != record || *stage == sqlly_retrieval::TraceStage::Retrieval {
        return None;
    }
    let (rank, from_exact) = match placement.exact_rank {
        Some(rank) if rank <= placement.top_k => (rank, true),
        Some(_) => return None,
        None => (placement.original_rank?, false),
    };
    let traced = placement
        .original_rank
        .filter(|traced| from_exact && *traced != rank)
        .map(|traced| (traced, placement.returned));
    Some(LostAfterRetrieval {
        rank,
        top_k: placement.top_k,
        stage: *stage,
        reason: *reason,
        from_exact,
        traced,
    })
}

/// The check the verdict sentence rests on, so the evidence pane opens on
/// it: the re-run's rank check (or the original results) when a trace loss
/// was reconciled, else the top suspected blocker, else the check behind
/// the placement line, else the first check.
pub(super) fn cited_check(
    tree: &EvidenceTree,
    placement: ExpectedPlacement,
    reconciled: Option<&LostAfterRetrieval>,
) -> Option<String> {
    use sqlly_retrieval::detective::{CHECK_EXACT_RANK, CHECK_ORIGINAL_RESULTS};
    let present = |id: &str| {
        tree.stages
            .iter()
            .flat_map(|stage| &stage.checks)
            .any(|check| check.check_id.as_str() == id)
            .then(|| id.to_owned())
    };
    let first = || {
        tree.stages
            .iter()
            .flat_map(|stage| &stage.checks)
            .next()
            .map(|check| check.check_id.as_str().to_owned())
    };
    if let Some(lost) = reconciled {
        let id = if lost.from_exact {
            CHECK_EXACT_RANK
        } else {
            CHECK_ORIGINAL_RESULTS
        };
        return present(id).or_else(first);
    }
    if let Some(cause) = likely_cause(tree) {
        return Some(cause);
    }
    let id = match placement.case() {
        PlacementCase::InResults { .. } => CHECK_ORIGINAL_RESULTS,
        PlacementCase::BelowCutoff { .. } | PlacementCase::InsideCutoff { .. } => CHECK_EXACT_RANK,
        PlacementCase::Unknown { .. } => return first(),
    };
    present(id).or_else(first)
}

/// Ink for a record that came back and nothing blocks it; a warning when
/// it is missing or a check is suspected.
pub(super) fn verdict_tone(placement: PlacementCase, has_cause: bool) -> VerdictTone {
    match placement {
        PlacementCase::InResults { .. } if !has_cause => VerdictTone::Good,
        _ => VerdictTone::Warning,
    }
}

pub(super) fn expected_placement(report: &DetectiveReport) -> ExpectedPlacement {
    let case = report.case();
    let hits = case.original_run().outcome().observed_hits();
    let target = &case.target().record_id;
    ExpectedPlacement {
        original_rank: hits
            .iter()
            .position(|hit| &hit.record_id == target)
            .map(|index| index + 1),
        returned: hits.len(),
        top_k: case.original_run().config().top_k,
        exact_rank: report
            .evidence_for(sqlly_retrieval::detective::CHECK_EXACT_RANK)
            .and_then(|evidence| evidence.actual.as_ref())
            .and_then(|actual| actual.get("rank"))
            .and_then(|rank| rank.as_u64())
            .map(|rank| rank as usize),
    }
}

#[cfg(test)]
#[path = "detective_model_tests.rs"]
mod tests;
