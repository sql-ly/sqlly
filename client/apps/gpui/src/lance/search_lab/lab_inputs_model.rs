//! Search Lab inputs beyond lane knobs: text-to-vector, similar-to-row,
//! full-text and hybrid queries (spec 6.7), the query embedding provider,
//! and experiment budgets. Pure state, so the rules are unit tested without
//! a window.

use std::collections::BTreeMap;

use sqlly_lance::IndexList;
use sqlly_retrieval::lab::{ExperimentBudgets, ExperimentResult};
use sqlly_retrieval::{
    DEFAULT_RRF_RANK_CONSTANT, ExecutionMode, FilterSpec, FilterStage, FusionConfig,
    HybridFusionStrategy, JudgedQuery, ModelRef, QueryId, RecordId, RerankerMetadata, SearchConfig,
    SearchInput, SearchMode,
};

use super::search_lab_model::{LabValidation, MAX_LAB_QUERIES, SearchLabDraft};
pub use crate::lance::query_input_model::{
    EmbedderDraft, EmbedderIssue, EmbedderKind, EmbedderSettings, QueryInputMode,
};
use crate::lance::view_model::{HybridFusionKind, RerankerKind};

pub const MAX_QUERY_TEXT_CHARS: usize = 4_096;
/// Longest query ID an imported query file may give.
pub const MAX_QUERY_ID_CHARS: usize = 256;

/// How a query the user adds in the Setup tab is searched. Text-to-vector
/// and similar-to-row resolve to a vector; full-text runs the native BM25
/// index; hybrid fuses a raw vector search with full-text by RRF. Raw vector
/// queries come only from an imported query file (precomputed embeddings),
/// so the Setup selector does not list them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LabQueryMode {
    TextToVector,
    SimilarToRow,
    FullText,
    Hybrid,
    RawVector,
}

impl LabQueryMode {
    pub const ALL: [Self; 4] = [
        Self::TextToVector,
        Self::SimilarToRow,
        Self::FullText,
        Self::Hybrid,
    ];

    pub fn from_index(index: usize) -> Option<Self> {
        Self::ALL.get(index).copied()
    }

    pub fn search_mode(self) -> SearchMode {
        match self {
            Self::TextToVector => QueryInputMode::TextToVector.search_mode(),
            Self::SimilarToRow => QueryInputMode::SimilarToRow.search_mode(),
            Self::FullText => SearchMode::FullText,
            Self::Hybrid => SearchMode::Hybrid,
            Self::RawVector => SearchMode::RawVector,
        }
    }

    fn id_prefix(self) -> &'static str {
        match self {
            Self::TextToVector => QueryInputMode::TextToVector.id_prefix(),
            Self::SimilarToRow => QueryInputMode::SimilarToRow.id_prefix(),
            Self::FullText => "fts",
            Self::Hybrid => "hybrid",
            Self::RawVector => "vector",
        }
    }

    /// Modes whose input is the query text box.
    pub fn uses_text(self) -> bool {
        matches!(self, Self::TextToVector | Self::FullText | Self::Hybrid)
    }

    /// Modes that search one full-text-indexed field.
    pub fn uses_fts_field(self) -> bool {
        matches!(self, Self::FullText | Self::Hybrid)
    }
}

/// The query the user is composing in the Setup tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryDraft {
    pub mode: LabQueryMode,
    pub text: String,
    pub record_id: String,
    pub exclude_source_row: bool,
    /// Full-text and hybrid: the one FTS-indexed column to search.
    pub fts_field: Option<String>,
    /// Hybrid and raw vector: the query vector as a JSON array.
    pub vector_json: String,
    /// Hybrid: fusion strategy (`RRF` vs `Linear`).
    pub fusion_kind: HybridFusionKind,
    /// Hybrid: the reciprocal rank fusion constant `k` in `1 / (k + rank)`.
    pub rank_constant: String,
    /// Hybrid: linear vector weight in `0.0..=1.0`.
    pub linear_weight: String,
    /// Hybrid: optional post-fusion reranker provider.
    pub reranker_kind: RerankerKind,
    pub reranker_endpoint: String,
    pub reranker_model: String,
    pub reranker_top_n: String,
    pub reranker_api_key: String,
    /// A filter expression for this query only (imported queries); empty
    /// keeps each lane's own filter.
    pub filter: String,
}

impl Default for QueryDraft {
    fn default() -> Self {
        Self {
            mode: LabQueryMode::TextToVector,
            text: String::new(),
            record_id: String::new(),
            exclude_source_row: true,
            fts_field: None,
            vector_json: String::new(),
            fusion_kind: HybridFusionKind::Rrf,
            rank_constant: DEFAULT_RRF_RANK_CONSTANT.to_string(),
            linear_weight: "0.5".to_string(),
            reranker_kind: RerankerKind::None,
            reranker_endpoint: String::new(),
            reranker_model: String::new(),
            reranker_top_n: String::new(),
            reranker_api_key: String::new(),
            filter: String::new(),
        }
    }
}

/// Columns full-text and hybrid queries can search: those with a
/// single-column FTS (inverted) index at the listed version, the same rule
/// the native search uses to find the index.
pub fn full_text_index_fields(indexes: &IndexList) -> Vec<String> {
    let mut fields: Vec<String> = indexes
        .indices
        .iter()
        .filter(|index| {
            index.columns.len() == 1
                && (index.index_type.eq_ignore_ascii_case("fts")
                    || index.index_type.eq_ignore_ascii_case("inverted")
                    || index
                        .type_url
                        .as_deref()
                        .is_some_and(|url| url.ends_with("InvertedIndexDetails")))
        })
        .map(|index| index.columns[0].clone())
        .collect();
    fields.sort();
    fields.dedup();
    fields
}

impl SearchLabDraft {
    /// Add a query to the suite and to every lane. Each lane keeps its own
    /// knobs (metric, top K, execution); only the mode and input change, so
    /// lanes still differ by configuration alone. Full-text queries carry no
    /// vector model, metric or ANN setting and always run exactly.
    pub fn add_query(&mut self, draft: &QueryDraft) -> Result<QueryId, LabValidation> {
        self.add_query_with_id(draft, None)
    }

    /// `add_query` with the ID the caller chose (an imported query file),
    /// so judgments keyed by that ID match whatever order queries arrive
    /// in. `None` numbers the query by its mode (`text-1`, `fts-2`, …).
    pub fn add_query_with_id(
        &mut self,
        draft: &QueryDraft,
        id: Option<&str>,
    ) -> Result<QueryId, LabValidation> {
        let explicit_id = match id {
            Some(id) => {
                if id.is_empty()
                    || id.trim() != id
                    || id.chars().count() > MAX_QUERY_ID_CHARS
                    || id.chars().any(char::is_control)
                {
                    return Err(LabValidation::QueryId {
                        max: MAX_QUERY_ID_CHARS,
                    });
                }
                let id = QueryId::from(id.to_owned());
                if self.suite.queries.iter().any(|query| query.id == id) {
                    return Err(LabValidation::DuplicateQueryId);
                }
                Some(id)
            }
            None => None,
        };
        if self.suite.queries.len() >= MAX_LAB_QUERIES {
            return Err(LabValidation::QueryBounds {
                max: MAX_LAB_QUERIES,
            });
        }
        let text = || {
            let text = draft.text.trim();
            if text.is_empty() || text.chars().count() > MAX_QUERY_TEXT_CHARS {
                return Err(LabValidation::QueryText {
                    max: MAX_QUERY_TEXT_CHARS,
                });
            }
            Ok(text.to_owned())
        };
        let fts_field = if draft.mode.uses_fts_field() {
            if self.full_text_fields.is_empty() {
                return Err(LabValidation::FullTextUnavailable);
            }
            let field = draft
                .fts_field
                .as_ref()
                .filter(|field| self.full_text_fields.contains(field))
                .ok_or(LabValidation::FtsField)?;
            Some(field.clone())
        } else {
            None
        };
        let mode = draft.mode.search_mode();
        let filter = draft.filter.trim();
        if filter.chars().any(char::is_control) || filter.chars().count() > MAX_QUERY_TEXT_CHARS {
            return Err(LabValidation::QueryFilter {
                max: MAX_QUERY_TEXT_CHARS,
            });
        }
        let input = match draft.mode {
            LabQueryMode::TextToVector | LabQueryMode::FullText => SearchInput::Text(text()?),
            LabQueryMode::SimilarToRow => {
                let record_id = draft.record_id.trim();
                if record_id.is_empty() || record_id.chars().any(char::is_control) {
                    return Err(LabValidation::RecordId);
                }
                SearchInput::SimilarToRow(RecordId::from(record_id.to_owned()))
            }
            LabQueryMode::RawVector => {
                let dimensions = self
                    .frozen_query_model()
                    .map(|model| model.dimensions)
                    .ok_or(LabValidation::ModeUnavailable)?;
                let vector =
                    crate::lance::model::parse_query_vector(&draft.vector_json, Some(dimensions))
                        .map_err(|_| LabValidation::QueryVector { dimensions })?;
                SearchInput::Vector(vector.into_iter().map(f64::from).collect())
            }
            LabQueryMode::Hybrid => {
                let text = text()?;
                let dimensions = self
                    .frozen_query_model()
                    .map(|model| model.dimensions)
                    .ok_or(LabValidation::ModeUnavailable)?;
                let vector =
                    crate::lance::model::parse_query_vector(&draft.vector_json, Some(dimensions))
                        .map_err(|_| LabValidation::HybridVector { dimensions })?;
                SearchInput::Hybrid {
                    text,
                    vector: Some(vector.into_iter().map(f64::from).collect()),
                }
            }
        };
        let (fusion, fusion_strategy, linear_weight, reranker_metadata) =
            if draft.mode == LabQueryMode::Hybrid {
                let (fusion, strategy, weight) = match draft.fusion_kind {
                    HybridFusionKind::Rrf => {
                        let rank_constant = draft
                            .rank_constant
                            .trim()
                            .parse::<u32>()
                            .ok()
                            .filter(|value| *value > 0)
                            .ok_or(LabValidation::RankConstant)?;
                        (
                            Some(FusionConfig::ReciprocalRankFusion { rank_constant }),
                            Some(HybridFusionStrategy::Rrf),
                            None,
                        )
                    }
                    HybridFusionKind::Linear => {
                        let weight = draft
                            .linear_weight
                            .trim()
                            .parse::<f32>()
                            .ok()
                            .filter(|value| value.is_finite() && (0.0..=1.0).contains(value))
                            .ok_or(LabValidation::LinearWeight)?;
                        (
                            Some(FusionConfig::ReciprocalRankFusion {
                                rank_constant: DEFAULT_RRF_RANK_CONSTANT,
                            }),
                            Some(HybridFusionStrategy::Linear),
                            Some(weight),
                        )
                    }
                };
                let reranker = if let Some(provider) = draft.reranker_kind.provider_name() {
                    let model = draft.reranker_model.trim().to_owned();
                    if model.is_empty() {
                        return Err(LabValidation::Reranker(
                            "Reranker model must not be empty".to_string(),
                        ));
                    }
                    let endpoint = (!draft.reranker_endpoint.trim().is_empty())
                        .then(|| draft.reranker_endpoint.trim().to_owned());
                    let top_n = if draft.reranker_top_n.trim().is_empty() {
                        None
                    } else {
                        let n = draft
                            .reranker_top_n
                            .trim()
                            .parse::<usize>()
                            .ok()
                            .filter(|v| *v > 0)
                            .ok_or_else(|| {
                                LabValidation::Reranker(
                                    "Reranker top-N must be a positive integer".to_string(),
                                )
                            })?;
                        Some(n)
                    };
                    Some(RerankerMetadata {
                        provider: provider.to_owned(),
                        model,
                        endpoint,
                        top_n,
                    })
                } else {
                    None
                };
                (fusion, strategy, weight, reranker)
            } else {
                (None, None, None, None)
            };
        let exclude_source_row =
            draft.mode == LabQueryMode::SimilarToRow && draft.exclude_source_row;
        let fts_fields: Vec<String> = fts_field.iter().cloned().collect();
        // An imported filter replaces the lane's own for this query, at the
        // stage the lane already filters at (pre-filter when it has none).
        let with_filter = |config: &mut SearchConfig| {
            if filter.is_empty() {
                return;
            }
            let stage = config
                .filters
                .first()
                .map_or(FilterStage::PreFilter, |existing| existing.stage);
            config.filters = vec![FilterSpec {
                expression: filter.to_owned(),
                stage,
            }];
        };
        if self.lanes[0].configs().values().any(|config| {
            let mut probe = config.clone();
            with_filter(&mut probe);
            config.mode == mode
                && config.input == input
                && config.exclude_source_row == exclude_source_row
                && config.fts_fields == fts_fields
                && (filter.is_empty() || config.filters == probe.filters)
        }) {
            return Err(LabValidation::DuplicateQuery);
        }
        let first = self
            .suite
            .queries
            .first()
            .ok_or(LabValidation::QueryBounds {
                max: MAX_LAB_QUERIES,
            })?;
        let (dataset, evaluation_k) = (first.dataset.clone(), first.evaluation_k);
        let id = explicit_id.unwrap_or_else(|| {
            (1..)
                .map(|n| QueryId::from(format!("{}-{n}", draft.mode.id_prefix())))
                .find(|id| self.suite.queries.iter().all(|query| &query.id != id))
                .expect("an unused query ID exists")
        });
        let mut lanes = Vec::with_capacity(self.lanes.len());
        for lane in &self.lanes {
            let config = match draft.mode {
                LabQueryMode::FullText => {
                    let base = lane
                        .configs()
                        .values()
                        .next()
                        .ok_or(LabValidation::ModeUnavailable)?;
                    full_text_config(base, input.clone(), fts_fields.clone())?
                }
                _ => {
                    let base = lane
                        .configs()
                        .values()
                        .find(|config| config.model.is_some() && config.vector_field.is_some())
                        .ok_or(LabValidation::ModeUnavailable)?;
                    let mut config =
                        vector_mode_config(base, mode, input.clone(), exclude_source_row)?;
                    if draft.mode == LabQueryMode::Hybrid {
                        config.fts_fields = fts_fields.clone();
                        config.fusion = fusion;
                        config.fusion_strategy = fusion_strategy;
                        config.linear_weight = linear_weight;
                        config.reranker_metadata = reranker_metadata.clone();
                        config
                            .validate()
                            .map_err(|error| LabValidation::Spec(error.to_string()))?;
                    }
                    config
                }
            };
            let mut config = config;
            with_filter(&mut config);
            let mut configs = lane.configs().clone();
            configs.insert(id.clone(), config);
            lanes.push(lane.with_configs(configs, lane.execution()));
        }
        let mut suite = self.suite.clone();
        suite
            .queries
            .push(JudgedQuery::new(id.clone(), dataset, input, evaluation_k));
        suite
            .validate()
            .map_err(|error| LabValidation::Spec(error.to_string()))?;
        self.suite = suite;
        self.lanes = lanes;
        Ok(id)
    }

    /// Remove a query the user added; the suite always keeps one query.
    pub fn remove_query(&mut self, query_id: &str) -> Result<(), LabValidation> {
        if self.suite.queries.len() <= 1 {
            return Err(LabValidation::QueryRemoval);
        }
        let id = QueryId::from(query_id.to_owned());
        let before = self.suite.queries.len();
        self.suite.queries.retain(|query| query.id != id);
        if self.suite.queries.len() == before {
            return Err(LabValidation::UnknownQuery);
        }
        self.lanes = self
            .lanes
            .iter()
            .map(|lane| {
                let mut configs: BTreeMap<_, _> = lane.configs().clone();
                configs.remove(&id);
                lane.with_configs(configs, lane.execution())
            })
            .collect();
        Ok(())
    }

    /// The query model the baseline lane freezes; text is embedded only with
    /// exactly this model.
    pub fn frozen_query_model(&self) -> Option<&ModelRef> {
        self.lanes
            .first()?
            .configs()
            .values()
            .find_map(|config| config.model.as_ref())
    }

    pub fn requires_embedder(&self) -> bool {
        self.lanes.iter().any(|lane| {
            lane.configs()
                .values()
                .any(|config| config.mode == SearchMode::TextToVector)
        })
    }
}

fn vector_mode_config(
    base: &SearchConfig,
    mode: SearchMode,
    input: SearchInput,
    exclude_source_row: bool,
) -> Result<SearchConfig, LabValidation> {
    let mut config = base.clone();
    config.mode = mode;
    config.input = input;
    config.exclude_source_row = exclude_source_row;
    config.fts_fields.clear();
    config.fusion = None;
    config.reranker = None;
    if config.metric.is_none() {
        return Err(LabValidation::ModeUnavailable);
    }
    if mode != SearchMode::Hybrid {
        config
            .validate()
            .map_err(|error| LabValidation::Spec(error.to_string()))?;
    }
    Ok(config)
}

/// A full-text lane config: no vector model, field, metric or ANN knobs, a
/// single FTS field, exact execution, no fusion or reranking. Dataset, top K
/// and filters stay the lane's.
fn full_text_config(
    base: &SearchConfig,
    input: SearchInput,
    fts_fields: Vec<String>,
) -> Result<SearchConfig, LabValidation> {
    let mut config = base.clone();
    config.mode = SearchMode::FullText;
    config.input = input;
    config.model = None;
    config.vector_field = None;
    config.metric = None;
    config.execution = ExecutionMode::Exact;
    config.index_params.clear();
    config.fts_fields = fts_fields;
    config.fusion = None;
    config.reranker = None;
    config.exclude_source_row = false;
    config
        .validate()
        .map_err(|error| LabValidation::Spec(error.to_string()))?;
    Ok(config)
}

/// The `query.vector_source` evidence the native runner recorded for one
/// lane and query: how a text or row query became a vector.
pub fn query_vector_source<'a>(
    result: &'a sqlly_retrieval::lab::ExperimentResult,
    lane_id: &str,
    query_id: &str,
) -> Option<&'a serde_json::Value> {
    let run = result
        .runs()
        .get(lane_id)?
        .get(&QueryId::from(query_id.to_owned()))?;
    run.diagnostics()
        .iter()
        .find(|evidence| {
            evidence.check_id.as_str()
                == sqlly_services::retrieval_lab::lab::CHECK_QUERY_VECTOR_SOURCE
        })
        .and_then(|evidence| evidence.actual.as_ref())
}

/// How to read one lane's scores for one query. Vector modes need no note;
/// full-text scores are the index's native BM25; hybrid scores are RRF that
/// SQLLY derived from independently run components.
#[derive(Debug, Clone, PartialEq)]
pub enum LaneScoreNote {
    FullTextBm25 {
        field: String,
    },
    HybridRrf {
        rank_constant: u32,
        field: String,
        reranker: Option<RerankerMetadata>,
        /// Per fused hit, the component ranks the runner measured; empty
        /// when the run recorded no component evidence.
        components: Vec<HybridComponentRanks>,
    },
    HybridLinear {
        vector_weight: f32,
        field: String,
        reranker: Option<RerankerMetadata>,
        /// Per fused hit, the component ranks the runner measured; empty
        /// when the run recorded no component evidence.
        components: Vec<HybridComponentRanks>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HybridComponentRanks {
    pub record_id: String,
    pub fused_rank: u64,
    /// `None` when the hit was not in that component's top K.
    pub vector_rank: Option<u64>,
    pub full_text_rank: Option<u64>,
}

pub fn lane_score_note(
    result: &ExperimentResult,
    lane_id: &str,
    query_id: &str,
) -> Option<LaneScoreNote> {
    let run = result
        .runs()
        .get(lane_id)?
        .get(&QueryId::from(query_id.to_owned()))?;
    let config = run.config();
    let field = config.fts_fields.first().cloned().unwrap_or_default();
    match config.mode {
        SearchMode::FullText => Some(LaneScoreNote::FullTextBm25 { field }),
        SearchMode::Hybrid => {
            let components = run
                .diagnostics()
                .iter()
                .find(|evidence| {
                    evidence.check_id.as_str()
                        == sqlly_services::retrieval_lab::lab::CHECK_HYBRID_COMPONENTS
                })
                .and_then(|evidence| evidence.actual.as_ref())
                .and_then(|actual| actual.get("hits"))
                .and_then(|hits| hits.as_array())
                .map(|hits| hits.iter().filter_map(component_ranks).collect())
                .unwrap_or_default();
            let reranker = config.reranker_metadata.clone();
            match config.effective_fusion_strategy() {
                HybridFusionStrategy::Linear => Some(LaneScoreNote::HybridLinear {
                    vector_weight: config.effective_linear_weight(),
                    field,
                    reranker,
                    components,
                }),
                HybridFusionStrategy::Rrf => {
                    let rank_constant = match config.fusion {
                        Some(FusionConfig::ReciprocalRankFusion { rank_constant }) => rank_constant,
                        None => DEFAULT_RRF_RANK_CONSTANT,
                    };
                    Some(LaneScoreNote::HybridRrf {
                        rank_constant,
                        field,
                        reranker,
                        components,
                    })
                }
            }
        }
        _ => None,
    }
}

fn component_ranks(hit: &serde_json::Value) -> Option<HybridComponentRanks> {
    let record_id = match hit.get("record_id")? {
        serde_json::Value::String(id) => id.clone(),
        other => other.to_string(),
    };
    Some(HybridComponentRanks {
        record_id,
        fused_rank: hit.get("fused_rank")?.as_u64()?,
        vector_rank: hit.get("_vector_rank").and_then(serde_json::Value::as_u64),
        full_text_rank: hit.get("_fts_rank").and_then(serde_json::Value::as_u64),
    })
}

/// Budget inputs as typed; empty fields mean "no budget".
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BudgetDraft {
    pub latency_p95_ms: String,
    pub max_external_cost: String,
    pub currency: String,
}

impl BudgetDraft {
    pub fn parse(&self) -> Result<ExperimentBudgets, LabValidation> {
        let latency = self.latency_p95_ms.trim();
        let max_latency_p95_nanos = if latency.is_empty() {
            None
        } else {
            let ms: f64 = latency.parse().map_err(|_| LabValidation::LatencyBudget)?;
            let nanos = ms * 1_000_000.0;
            if !nanos.is_finite() || nanos < 1.0 || nanos > u64::MAX as f64 {
                return Err(LabValidation::LatencyBudget);
            }
            Some(nanos.round() as u64)
        };
        let cost = self.max_external_cost.trim();
        let currency = self.currency.trim();
        let (max_external_cost, cost_currency) = match (cost.is_empty(), currency.is_empty()) {
            (true, true) => (None, None),
            (false, false) => {
                let amount: f64 = cost.parse().map_err(|_| LabValidation::CostBudget)?;
                if !amount.is_finite() || amount < 0.0 {
                    return Err(LabValidation::CostBudget);
                }
                (Some(amount), Some(currency.to_owned()))
            }
            _ => return Err(LabValidation::CostBudget),
        };
        Ok(ExperimentBudgets {
            max_queries: None,
            max_latency_p95_nanos,
            max_external_cost,
            cost_currency,
        })
    }
}

#[cfg(test)]
mod tests {
    use sqlly_retrieval::{
        CorpusEmbeddingRef, DatasetId, DatasetRef, DatasetSelector, EmbeddingSpaceId,
        EvaluationSuite, Modality, ModelId, ResolvedDataset, SearchIntent, SuiteId, VectorMetric,
        VectorNormalization,
    };

    use super::super::search_lab_model::SearchLabTemplate;
    use super::*;

    fn model(provider: &str) -> ModelRef {
        ModelRef::new(
            ModelId::from("model"),
            provider,
            "nomic-embed-text",
            "v1.5",
            Modality::Text,
            2,
            VectorNormalization::None,
            EmbeddingSpaceId::from("space"),
        )
    }

    fn draft() -> SearchLabDraft {
        let dataset = DatasetRef::new(
            DatasetId::from("dataset"),
            "connection".into(),
            "chunks",
            DatasetSelector::Version(7),
        );
        let model = model("ollama:nomic-embed-text");
        let config = SearchIntent::raw_vector(
            dataset,
            model.clone(),
            "embedding",
            VectorMetric::Cosine,
            vec![0.0, 1.0],
            3,
        );
        let query = JudgedQuery::new(
            QueryId::from("query"),
            DatasetId::from("dataset"),
            SearchInput::Vector(vec![0.0, 1.0]),
            3,
        );
        SearchLabDraft::new(SearchLabTemplate {
            name: "Experiment".into(),
            resolved_dataset: ResolvedDataset::new(DatasetId::from("dataset"), 7)
                .with_corpus("embedding", CorpusEmbeddingRef::new(model, "corpus")),
            suite: EvaluationSuite::new(SuiteId::from("suite"), "Suite", vec![query]),
            baseline_config: config,
        })
        .unwrap()
    }

    #[test]
    fn text_and_row_queries_join_every_lane_with_their_own_knobs() {
        let mut draft = draft();
        draft
            .set_metric(1, VectorMetric::DotProduct)
            .expect("candidate metric");
        let text = draft
            .add_query(&QueryDraft {
                text: "  refund policy ".into(),
                ..QueryDraft::default()
            })
            .unwrap();
        let row = draft
            .add_query(&QueryDraft {
                mode: LabQueryMode::SimilarToRow,
                record_id: "doc-7".into(),
                ..QueryDraft::default()
            })
            .unwrap();
        assert_eq!(text.as_str(), "text-1");
        assert_eq!(row.as_str(), "row-1");
        assert!(draft.requires_embedder());
        let candidate = &draft.lanes[1].configs()[&row];
        assert_eq!(candidate.mode, SearchMode::SimilarToRow);
        assert_eq!(candidate.metric, Some(VectorMetric::DotProduct));
        assert!(candidate.exclude_source_row);
        assert_eq!(
            draft.lanes[0].configs()[&text].input,
            SearchInput::Text("refund policy".into())
        );
        assert!(draft.build_spec().is_ok());
        assert_eq!(
            draft.add_query(&QueryDraft {
                text: "refund policy".into(),
                ..QueryDraft::default()
            }),
            Err(LabValidation::DuplicateQuery)
        );
    }

    #[test]
    fn query_modes_validate_their_input_and_removal_keeps_one_query() {
        let mut draft = draft();
        assert_eq!(
            draft.add_query(&QueryDraft::default()),
            Err(LabValidation::QueryText {
                max: MAX_QUERY_TEXT_CHARS
            })
        );
        assert_eq!(
            draft.add_query(&QueryDraft {
                mode: LabQueryMode::SimilarToRow,
                record_id: "a\u{7}".into(),
                ..QueryDraft::default()
            }),
            Err(LabValidation::RecordId)
        );
        let row = draft
            .add_query(&QueryDraft {
                mode: LabQueryMode::SimilarToRow,
                record_id: "doc-1".into(),
                exclude_source_row: false,
                ..QueryDraft::default()
            })
            .unwrap();
        assert!(!draft.lanes[0].configs()[&row].exclude_source_row);
        assert!(!draft.requires_embedder());
        draft.remove_query(row.as_str()).unwrap();
        assert_eq!(draft.suite.queries.len(), 1);
        assert!(draft.lanes.iter().all(|lane| lane.configs().len() == 1));
        assert_eq!(
            draft.remove_query("query"),
            Err(LabValidation::QueryRemoval)
        );
    }

    #[test]
    fn full_text_queries_drop_vector_knobs_and_run_exact_in_every_lane() {
        let mut draft = draft();
        let query = QueryDraft {
            mode: LabQueryMode::FullText,
            text: "refund policy".into(),
            fts_field: Some("body".into()),
            ..QueryDraft::default()
        };
        assert_eq!(
            draft.add_query(&query),
            Err(LabValidation::FullTextUnavailable)
        );
        draft.full_text_fields = vec!["body".into(), "title".into()];
        assert_eq!(
            draft.add_query(&QueryDraft {
                fts_field: Some("summary".into()),
                ..query.clone()
            }),
            Err(LabValidation::FtsField)
        );
        draft
            .set_execution(1, ExecutionMode::Approximate)
            .expect("vector lane execution");
        let id = draft.add_query(&query).unwrap();
        assert_eq!(id.as_str(), "fts-1");
        for lane in &draft.lanes {
            let config = &lane.configs()[&id];
            assert_eq!(config.mode, SearchMode::FullText);
            assert_eq!(config.input, SearchInput::Text("refund policy".into()));
            assert_eq!(config.fts_fields, vec!["body".to_owned()]);
            assert_eq!(config.execution, ExecutionMode::Exact);
            assert!(config.model.is_none() && config.metric.is_none());
            assert!(config.vector_field.is_none() && config.fusion.is_none());
        }
        // Lane knobs still change the vector queries and leave full-text exact.
        draft.set_metric(1, VectorMetric::DotProduct).unwrap();
        draft.set_execution(1, ExecutionMode::Approximate).unwrap();
        let candidate = draft.lanes[1].configs();
        assert_eq!(candidate[&id].metric, None);
        assert_eq!(candidate[&id].execution, ExecutionMode::Exact);
        let vector = &candidate[&QueryId::from("query")];
        assert_eq!(vector.metric, Some(VectorMetric::DotProduct));
        assert_eq!(vector.execution, ExecutionMode::Approximate);
        assert!(!draft.requires_embedder());
        assert!(draft.build_spec().is_ok());
        assert_eq!(draft.add_query(&query), Err(LabValidation::DuplicateQuery));
        // The same text on a different field is a different query.
        let title = draft
            .add_query(&QueryDraft {
                fts_field: Some("title".into()),
                ..query
            })
            .unwrap();
        assert_eq!(title.as_str(), "fts-2");
    }

    #[test]
    fn hybrid_queries_need_a_matching_vector_text_field_and_positive_rrf_constant() {
        let mut draft = draft();
        draft.full_text_fields = vec!["body".into()];
        let query = QueryDraft {
            mode: LabQueryMode::Hybrid,
            text: "refund".into(),
            fts_field: Some("body".into()),
            vector_json: "[0.5, 0.25]".into(),
            ..QueryDraft::default()
        };
        assert_eq!(
            draft.add_query(&QueryDraft {
                vector_json: "[1, 2, 3]".into(),
                ..query.clone()
            }),
            Err(LabValidation::HybridVector { dimensions: 2 })
        );
        for constant in ["0", "-1", "sixty", ""] {
            assert_eq!(
                draft.add_query(&QueryDraft {
                    rank_constant: constant.into(),
                    ..query.clone()
                }),
                Err(LabValidation::RankConstant)
            );
        }
        assert_eq!(
            draft.add_query(&QueryDraft {
                fts_field: None,
                ..query.clone()
            }),
            Err(LabValidation::FtsField)
        );
        draft.set_metric(1, VectorMetric::DotProduct).unwrap();
        let id = draft
            .add_query(&QueryDraft {
                rank_constant: " 20 ".into(),
                ..query.clone()
            })
            .unwrap();
        assert_eq!(id.as_str(), "hybrid-1");
        let baseline = &draft.lanes[0].configs()[&id];
        assert_eq!(baseline.mode, SearchMode::Hybrid);
        assert_eq!(
            baseline.input,
            SearchInput::Hybrid {
                text: "refund".into(),
                vector: Some(vec![0.5, 0.25]),
            }
        );
        assert_eq!(baseline.fts_fields, vec!["body".to_owned()]);
        assert_eq!(
            baseline.fusion,
            Some(FusionConfig::ReciprocalRankFusion { rank_constant: 20 })
        );
        assert_eq!(baseline.metric, Some(VectorMetric::Cosine));
        assert_eq!(
            draft.lanes[1].configs()[&id].metric,
            Some(VectorMetric::DotProduct)
        );
        assert!(!draft.requires_embedder());
        assert!(draft.build_spec().is_ok());
        assert_eq!(QueryDraft::default().rank_constant, "60");
    }

    #[test]
    fn full_text_fields_are_single_column_inverted_indexes() {
        let index = |name: &str, kind: &str, url: Option<&str>, columns: &[&str]| {
            sqlly_lance::IndexMetadata {
                id: None,
                name: name.into(),
                index_type: kind.into(),
                type_url: url.map(str::to_owned),
                columns: columns.iter().map(|column| (*column).to_owned()).collect(),
                field_ids: None,
                dataset_versions: None,
                index_versions: None,
                created_at: None,
                indexed_rows: None,
                unindexed_rows: None,
                size_bytes: None,
                segment_count: None,
                details: None,
            }
        };
        let list = IndexList {
            table: "chunks".into(),
            resolved_version: 7,
            indices: vec![
                index("title_fts", "FTS", None, &["title"]),
                index(
                    "body_idx",
                    "Unknown",
                    Some("x.InvertedIndexDetails"),
                    &["body"],
                ),
                index("vec_idx", "IVF_PQ", None, &["embedding"]),
                index("pair", "INVERTED", None, &["a", "b"]),
                index("title_again", "Inverted", None, &["title"]),
            ],
        };
        assert_eq!(full_text_index_fields(&list), vec!["body", "title"]);
    }

    #[test]
    fn embedder_must_match_the_frozen_query_model() {
        let draft = draft();
        let frozen = draft.frozen_query_model();
        let mut embedder = EmbedderDraft::default();
        assert_eq!(embedder.resolve(frozen), Err(EmbedderIssue::NotConfigured));
        embedder.kind = EmbedderKind::Ollama;
        assert_eq!(
            embedder.resolve(frozen),
            Err(EmbedderIssue::ModelNameRequired)
        );
        embedder.model_name = "mxbai-embed-large".into();
        assert_eq!(
            embedder.resolve(frozen),
            Err(EmbedderIssue::ProviderMismatch {
                expected: "ollama:nomic-embed-text".into(),
                configured: "ollama:mxbai-embed-large".into(),
            })
        );
        embedder.kind = EmbedderKind::Mlx;
        embedder.model_name = "nomic-embed-text".into();
        assert!(matches!(
            embedder.resolve(frozen),
            Err(EmbedderIssue::ProviderMismatch { .. })
        ));
        embedder.kind = EmbedderKind::Ollama;
        embedder.network_opt_in = true;
        let settings = embedder.resolve(frozen).unwrap();
        assert_eq!(&settings.model, frozen.unwrap());
        assert!(settings.network_opt_in);
        assert_eq!(embedder.resolve(None), Err(EmbedderIssue::NoFrozenModel));
        let unverified = model("precomputed");
        assert!(matches!(
            embedder.resolve(Some(&unverified)),
            Err(EmbedderIssue::ProviderMismatch { .. })
        ));
    }

    #[test]
    fn budgets_parse_milliseconds_and_require_a_currency() {
        let empty = BudgetDraft::default().parse().unwrap();
        assert!(empty.is_empty());
        let parsed = BudgetDraft {
            latency_p95_ms: "12.5".into(),
            max_external_cost: "0.25".into(),
            currency: "USD".into(),
        }
        .parse()
        .unwrap();
        assert_eq!(parsed.max_latency_p95_nanos, Some(12_500_000));
        assert_eq!(parsed.max_external_cost, Some(0.25));
        assert_eq!(parsed.cost_currency.as_deref(), Some("USD"));
        for (latency, cost, currency, error) in [
            ("0", "", "", LabValidation::LatencyBudget),
            ("fast", "", "", LabValidation::LatencyBudget),
            ("", "1", "", LabValidation::CostBudget),
            ("", "", "EUR", LabValidation::CostBudget),
            ("", "-1", "EUR", LabValidation::CostBudget),
        ] {
            let draft = BudgetDraft {
                latency_p95_ms: latency.into(),
                max_external_cost: cost.into(),
                currency: currency.into(),
            };
            assert_eq!(draft.parse(), Err(error));
        }
    }
}
