//! Turning an analyzed trace into artifacts: a minimal reproducible test, a
//! judged query for the regression suite, and a Retrieval Detective case.
//! Replays cover retrieval only; rerank and generation are never re-run from
//! a trace without their own provider opt-in.

use serde::{Deserialize, Serialize};

use super::*;
use crate::detective::{DetectiveCase, DetectiveTarget};
use crate::evaluation::{JudgedQuery, Judgment, JudgmentSource, RequiredDocument};
use crate::evidence::RunProvenance;
use crate::id::RunId;
use crate::model::{ResolvedDataset, SearchConfig, SearchInput};
use crate::run::{SearchHit, SearchOutcome, SearchRun};

pub const RAG_TRACE_REPRO_SCHEMA: &str = "sqlly.rag_trace_repro";
pub const RAG_TRACE_REPRO_SCHEMA_VERSION: u32 = 1;

/// Which recorded stages may be replayed from a trace.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TraceReplayScope {
    pub replayable: Vec<String>,
    pub not_replayed: BTreeMap<String, String>,
}

impl TraceReplayScope {
    pub fn retrieval_only() -> Self {
        Self {
            replayable: vec!["retrieval".into()],
            not_replayed: BTreeMap::from([
                (
                    "rerank".into(),
                    "reranking calls a provider and needs its own explicit configuration".into(),
                ),
                (
                    "context".into(),
                    "context assembly is application code that SQLLY does not run".into(),
                ),
                (
                    "answer".into(),
                    "generation needs an opted-in provider and a cost limit".into(),
                ),
            ]),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObservedStages {
    pub retrieved: Option<Vec<RecordId>>,
    pub reranked: Option<Vec<RecordId>>,
    pub sent_to_model: Option<Vec<RecordId>>,
    pub cited: Option<Vec<RecordId>>,
}

/// The smallest artifact that reproduces a trace failure: the query, the
/// pinned dataset, the expectation and what each stage did. Content and
/// scores are left out; the query text is kept only when the trace had it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TraceRepro {
    pub schema: String,
    pub schema_version: u32,
    pub trace_id: TraceId,
    pub query: TraceQuery,
    pub dataset: Option<TraceDataset>,
    pub retrieval_top_k: Option<usize>,
    pub retrieval_mode: Option<String>,
    pub expected_chunk_ids: Vec<RecordId>,
    pub observed: ObservedStages,
    pub failing_stage: Option<String>,
    pub replay: TraceReplayScope,
}

impl TraceRepro {
    pub fn to_json_pretty(&self) -> Result<String> {
        let mut json = serde_json::to_string_pretty(self)?;
        json.push('\n');
        Ok(json)
    }

    pub fn from_json(json: &str) -> Result<Self> {
        let repro: Self = serde_json::from_str(json)?;
        if repro.schema != RAG_TRACE_REPRO_SCHEMA
            || repro.schema_version != RAG_TRACE_REPRO_SCHEMA_VERSION
        {
            return Err(RetrievalError::InvalidDomain(
                "not a supported RAG trace repro".into(),
            ));
        }
        Ok(repro)
    }
}

pub fn trace_repro(trace: &RagTrace, analysis: &TraceAnalysis) -> TraceRepro {
    let ids = |chunks: &[TraceChunk]| chunks.iter().map(|chunk| chunk.chunk_id.clone()).collect();
    TraceRepro {
        schema: RAG_TRACE_REPRO_SCHEMA.into(),
        schema_version: RAG_TRACE_REPRO_SCHEMA_VERSION,
        trace_id: trace.trace_id.clone(),
        query: trace.query.clone(),
        dataset: trace.dataset.clone(),
        retrieval_top_k: trace.retrieval.as_ref().and_then(|stage| stage.top_k),
        retrieval_mode: trace
            .retrieval
            .as_ref()
            .and_then(|stage| stage.mode.clone()),
        expected_chunk_ids: trace.expected_chunk_ids.clone().unwrap_or_default(),
        observed: ObservedStages {
            retrieved: trace.retrieval.as_ref().map(|stage| ids(&stage.chunks)),
            reranked: trace.rerank.as_ref().map(|stage| ids(&stage.chunks)),
            sent_to_model: trace.context.as_ref().map(|stage| {
                stage
                    .chunks
                    .iter()
                    .map(|chunk| chunk.chunk_id.clone())
                    .collect()
            }),
            cited: trace.answer.as_ref().map(|answer| {
                answer
                    .citations
                    .iter()
                    .filter_map(|citation| citation.chunk_id.clone())
                    .collect()
            }),
        },
        failing_stage: analysis
            .failing_stage()
            .map(|stage| stage.as_str().to_owned()),
        replay: TraceReplayScope::retrieval_only(),
    }
}

/// A regression-suite query requiring every expected chunk within the traced
/// retrieval top K. Needs the query text, dataset, top K and expectations.
pub fn trace_judged_query(trace: &RagTrace) -> Result<JudgedQuery> {
    let text = trace
        .query
        .text
        .clone()
        .filter(|text| !text.trim().is_empty())
        .ok_or_else(|| missing("the query text (the trace is redacted)"))?;
    let dataset = trace.dataset.as_ref().ok_or_else(|| missing("a dataset"))?;
    let top_k = trace
        .retrieval
        .as_ref()
        .and_then(|stage| stage.top_k)
        .ok_or_else(|| missing("retrieval.top_k"))?;
    let expected = trace
        .expected_chunk_ids
        .as_ref()
        .filter(|ids| !ids.is_empty())
        .ok_or_else(|| missing("expected_chunk_ids"))?;
    let id = trace
        .query
        .query_id
        .clone()
        .unwrap_or_else(|| QueryId::from(format!("trace-{}", trace.trace_id)));
    let mut query = JudgedQuery::new(
        id,
        dataset.dataset_id.clone(),
        SearchInput::Text(text),
        top_k,
    );
    let mut seen_expected = HashSet::with_capacity(expected.len());
    for chunk_id in expected {
        if !seen_expected.insert(chunk_id) {
            continue;
        }
        query.judgments.insert(
            chunk_id.clone(),
            Judgment {
                grade: 1,
                source: JudgmentSource::Imported,
                explanation: Some(format!(
                    "expected chunk declared by RAG trace `{}`",
                    trace.trace_id
                )),
            },
        );
        query.required.push(RequiredDocument {
            record_id: chunk_id.clone(),
            top_k,
        });
    }
    query
        .labels
        .insert("source".into(), format!("rag-trace:{}", trace.trace_id));
    query.validate()?;
    Ok(query)
}

/// Prefill for the Retrieval Detective: the expected chunk and the trace's
/// recorded retrieval, to be diagnosed against a pinned search config.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct TraceDetectiveSeed {
    pub trace_id: TraceId,
    pub target: RecordId,
    pub dataset: Option<TraceDataset>,
    pub recorded_retrieval: Option<Vec<RecordId>>,
}

impl TraceDetectiveSeed {
    /// Build a case whose "original run" is the trace's recorded retrieval.
    /// The run is labeled declared (`imported-rag-trace:<id>`), never
    /// measured, because SQLLY did not execute it. `config.input` must match
    /// the user's chosen query input; hits beyond its top K are dropped.
    pub fn detective_case(
        &self,
        config: SearchConfig,
        resolved: ResolvedDataset,
        id_column: &str,
    ) -> Result<DetectiveCase> {
        let recorded = self
            .recorded_retrieval
            .as_ref()
            .ok_or_else(|| missing("a traced retrieval stage"))?;
        if let Some(dataset) = &self.dataset
            && let Some(version) = dataset.version
            && version != resolved.version
        {
            return Err(RetrievalError::InvalidDomain(format!(
                "the trace ran against version {version}; the detective must pin the same version, not {}",
                resolved.version
            )));
        }
        let hits = recorded
            .iter()
            .take(config.top_k)
            .map(|id| SearchHit::unranked_score(id.clone()))
            .collect();
        let run = SearchRun::new(
            RunId::from(format!("trace-{}", self.trace_id)),
            QueryId::from(format!("trace-{}", self.trace_id)),
            config,
            resolved,
            RunProvenance::FixtureDeclared {
                fixture_id: format!("imported-rag-trace:{}", self.trace_id),
            },
            None,
            SearchOutcome::succeeded(hits),
            Vec::new(),
        )?;
        DetectiveCase::new(run, DetectiveTarget::new(self.target.clone(), id_column))
    }
}

/// One seed per expected chunk that did not reach the model.
pub fn trace_detective_seeds(
    trace: &RagTrace,
    analysis: &TraceAnalysis,
) -> Vec<TraceDetectiveSeed> {
    let missing_expected: Vec<&RecordId> = analysis
        .lineage
        .iter()
        .filter(|lineage| lineage.expected)
        .filter(|lineage| !matches!(lineage.fate, ChunkFate::SentToModel { .. }))
        .map(|lineage| &lineage.chunk_id)
        .collect();
    if missing_expected.is_empty() {
        return Vec::new();
    }
    let recorded_retrieval: Option<Vec<RecordId>> = trace.retrieval.as_ref().map(|stage| {
        stage
            .chunks
            .iter()
            .map(|chunk| chunk.chunk_id.clone())
            .collect()
    });
    missing_expected
        .into_iter()
        .map(|target| TraceDetectiveSeed {
            trace_id: trace.trace_id.clone(),
            target: target.clone(),
            dataset: trace.dataset.clone(),
            recorded_retrieval: recorded_retrieval.clone(),
        })
        .collect()
}

fn missing(what: &str) -> RetrievalError {
    RetrievalError::InvalidDomain(format!("this trace cannot be exported: it lacks {what}"))
}
