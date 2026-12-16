//! The evaluate stage: runs a regression suite file against the table the
//! run just wrote (normally the isolated test table), so a candidate is
//! measured before anything touches production. Each text query is embedded
//! with the pipeline's own provider and searched exactly; a query passes when
//! every required document is inside its top K.

use std::path::Path;

use async_trait::async_trait;
use futures::StreamExt as _;
use sqlly_core::CellValue;
use sqlly_engines::lance::arrow;
use sqlly_lance::{CancellationToken, SearchRequest};
use sqlly_retrieval::{
    EvaluationSuite, HIT_AT_K, RECALL_AT_K, RecordId, SearchHit, SearchInput, evaluate_hits,
};
use sqlly_services::ingestion::embed::{EmbedStats, embed_texts};
use sqlly_services::ingestion::{
    EmbeddingConfig, EvaluationContext, EvaluationHook, EvaluationOutcome, resolve_embedder,
};

use crate::lance::op_host::{BoundedReadError, read_bounded_text};

/// Upper bound on an evaluation suite JSON file read into memory (16 MiB).
pub(crate) const MAX_SUITE_BYTES: u64 = 16 * 1024 * 1024;

/// Failure from [`load_suite`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SuiteLoadError {
    Cancelled,
    Failed(String),
}

/// Metric names the hook records on the run.
pub(crate) const QUERIES_RUN: &str = "queries_run";
pub(crate) const QUERIES_SKIPPED: &str = "queries_skipped";
pub(crate) const REQUIRED_MET: &str = "required_met";
pub(crate) const REQUIRED_TOTAL: &str = "required_total";
pub(crate) const MEAN_RECALL: &str = "mean_recall_at_k";
pub(crate) const MEAN_HIT: &str = "mean_hit_at_k";

pub(crate) struct SuiteEvaluation {
    pub suite: EvaluationSuite,
    /// Chunk column holding the judged record IDs (`chunk_id` or `source_id`).
    pub id_column: &'static str,
    pub embedding: EmbeddingConfig,
    pub approve_network: bool,
}

/// Reads and validates a suite file up to [`MAX_SUITE_BYTES`]. A bad or
/// oversized file stops the run before it starts rather than failing after
/// the write.
pub(crate) fn load_suite(
    path: &Path,
    cancellation: &CancellationToken,
) -> Result<EvaluationSuite, SuiteLoadError> {
    load_suite_with_limit(path, MAX_SUITE_BYTES, cancellation)
}

fn load_suite_with_limit(
    path: &Path,
    max_bytes: u64,
    cancellation: &CancellationToken,
) -> Result<EvaluationSuite, SuiteLoadError> {
    let json = match read_bounded_text(path, max_bytes, cancellation) {
        Ok(json) => json,
        Err(BoundedReadError::Cancelled) => return Err(SuiteLoadError::Cancelled),
        Err(error) => {
            return Err(SuiteLoadError::Failed(format!(
                "{}: {error}",
                path.display()
            )));
        }
    };
    let suite: EvaluationSuite =
        serde_json::from_str(&json).map_err(|error| SuiteLoadError::Failed(error.to_string()))?;
    suite
        .validate()
        .map_err(|error| SuiteLoadError::Failed(error.to_string()))?;
    Ok(suite)
}

fn cell_id(cell: &CellValue) -> Option<String> {
    match cell {
        CellValue::String(text) => Some(text.clone()),
        CellValue::I64(value) => Some(value.to_string()),
        CellValue::Null => None,
        other => Some(format!("{other:?}")),
    }
}

/// Ranked IDs of the requirement check: the position of `record` among
/// `hits`, 1-based.
pub(crate) fn rank_of(hits: &[SearchHit], record: &RecordId) -> Option<usize> {
    hits.iter()
        .position(|hit| hit.record_id == *record)
        .map(|index| index + 1)
}

#[derive(Default)]
struct Tally {
    run: usize,
    skipped: usize,
    required_met: usize,
    required_total: usize,
    recall: Vec<f64>,
    hit: Vec<f64>,
    errors: Vec<String>,
}

impl Tally {
    fn outcome(self) -> EvaluationOutcome {
        let mean = |values: &[f64]| {
            (!values.is_empty()).then(|| values.iter().sum::<f64>() / values.len() as f64)
        };
        let mut metrics = std::collections::BTreeMap::new();
        metrics.insert(QUERIES_RUN.to_owned(), self.run as f64);
        metrics.insert(QUERIES_SKIPPED.to_owned(), self.skipped as f64);
        metrics.insert(REQUIRED_MET.to_owned(), self.required_met as f64);
        metrics.insert(REQUIRED_TOTAL.to_owned(), self.required_total as f64);
        if let Some(value) = mean(&self.recall) {
            metrics.insert(MEAN_RECALL.to_owned(), value);
        }
        if let Some(value) = mean(&self.hit) {
            metrics.insert(MEAN_HIT.to_owned(), value);
        }
        let passed =
            self.errors.is_empty() && self.run > 0 && self.required_met == self.required_total;
        let summary = if let Some(error) = self.errors.first() {
            format!(
                "{} queries failed to run; first error: {error}",
                self.errors.len()
            )
        } else if self.run == 0 {
            "no query in the suite could be run (only text and vector inputs are supported)".into()
        } else {
            format!(
                "{} of {} required documents within top K over {} queries",
                self.required_met, self.required_total, self.run
            )
        };
        EvaluationOutcome {
            passed,
            summary,
            metrics,
        }
    }
}

#[async_trait]
impl EvaluationHook for SuiteEvaluation {
    async fn evaluate(&self, context: EvaluationContext<'_>) -> EvaluationOutcome {
        let cancel = CancellationToken::new();
        let resolved;
        let embedder = match context.embedder {
            Some(embedder) => Some(embedder),
            None => match resolve_embedder(&self.embedding, self.approve_network).await {
                Ok(embedder) => {
                    resolved = embedder;
                    Some(&resolved)
                }
                Err(_) => None,
            },
        };
        let mut tally = Tally::default();
        for query in &self.suite.queries {
            let vector = match (&query.input, embedder) {
                (SearchInput::Vector(vector), _) => vector.iter().map(|v| *v as f32).collect(),
                (SearchInput::Text(text), Some(embedder)) => {
                    match embed_texts(
                        embedder,
                        &self.embedding,
                        vec![text.clone()],
                        &EmbedStats::default(),
                        &cancel,
                    )
                    .await
                    {
                        Ok(mut vectors) => vectors.pop().unwrap_or_default(),
                        Err(error) => {
                            tally.errors.push(error.to_string());
                            continue;
                        }
                    }
                }
                _ => {
                    tally.skipped += 1;
                    continue;
                }
            };
            let mut request = SearchRequest::new(context.table, "vector", vector);
            request.version = context.version;
            request.k = query.evaluation_k;
            request.projection = vec![self.id_column.to_owned()];
            let mut result = match context.adapter.search(request, cancel.clone()).await {
                Ok(result) => result,
                Err(error) => {
                    tally.errors.push(error.to_string());
                    continue;
                }
            };
            let mut hits = Vec::new();
            while let Some(batch) = result.stream.next().await {
                let Ok(batch) = batch else {
                    break;
                };
                let Some(index) = batch.schema().index_of(self.id_column).ok() else {
                    break;
                };
                for row in 0..batch.num_rows() {
                    if let Some(id) = arrow::row_values(&batch, row).get(index).and_then(cell_id) {
                        hits.push(SearchHit::unranked_score(RecordId::from(id)));
                    }
                }
            }
            tally.run += 1;
            if let Ok(evaluation) = evaluate_hits(&query.judgments, &hits, query.evaluation_k) {
                if let Some(value) = evaluation.metrics.get(RECALL_AT_K).value {
                    tally.recall.push(value);
                }
                if let Some(value) = evaluation.metrics.get(HIT_AT_K).value {
                    tally.hit.push(value);
                }
            }
            for required in &query.required {
                tally.required_total += 1;
                if rank_of(&hits, &required.record_id).is_some_and(|rank| rank <= required.top_k) {
                    tally.required_met += 1;
                }
            }
        }
        tally.outcome()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranks_are_one_based_and_absent_records_have_none() {
        let hits = vec![
            SearchHit::unranked_score(RecordId::from("a")),
            SearchHit::unranked_score(RecordId::from("b")),
        ];
        assert_eq!(rank_of(&hits, &RecordId::from("b")), Some(2));
        assert_eq!(rank_of(&hits, &RecordId::from("z")), None);
    }

    #[test]
    fn an_empty_tally_does_not_pass() {
        let outcome = Tally::default().outcome();
        assert!(!outcome.passed);
        assert_eq!(outcome.metrics[QUERIES_RUN], 0.0);
        assert!(!outcome.metrics.contains_key(MEAN_RECALL));
    }

    #[test]
    fn all_requirements_met_passes() {
        let tally = Tally {
            run: 2,
            required_met: 3,
            required_total: 3,
            recall: vec![1.0, 0.5],
            ..Tally::default()
        };
        let outcome = tally.outcome();
        assert!(outcome.passed);
        assert_eq!(outcome.metrics[MEAN_RECALL], 0.75);
    }

    #[test]
    fn a_missing_suite_file_is_reported() {
        let cancel = CancellationToken::new();
        assert!(matches!(
            load_suite(Path::new("/nonexistent/suite.json"), &cancel),
            Err(SuiteLoadError::Failed(_))
        ));
    }

    #[test]
    fn oversized_or_cancelled_suite_load_is_rejected() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("big.json");
        std::fs::write(&path, vec![b' '; 128]).expect("write");
        let cancel = CancellationToken::new();
        assert!(matches!(
            load_suite_with_limit(&path, 64, &cancel),
            Err(SuiteLoadError::Failed(_))
        ));
        cancel.cancel();
        assert_eq!(
            load_suite_with_limit(&path, 1024, &cancel),
            Err(SuiteLoadError::Cancelled)
        );
    }
}
