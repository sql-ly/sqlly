//! "Import queries…" in the Setup tab: a JSON Lines file of queries, each
//! with its own ID, so an imported judgments file matches by ID instead of
//! by typing order. Pure state, so the rules are unit tested without a
//! window.
//!
//! One object per line:
//!
//! ```text
//! {"id": "q1", "text": "refund policy"}
//! {"id": "q2", "mode": "full_text", "text": "refund", "field": "body"}
//! {"id": "q3", "mode": "similar_to_row", "record_id": "doc-7"}
//! {"id": "q4", "vector": [0.1, 0.2], "filter": "lang = 'en'"}
//! {"id": "q5", "mode": "hybrid", "text": "refund", "vector": [0.1, 0.2], "field": "body"}
//! ```
//!
//! `_id` and `query` are accepted for `id` and `text` (BEIR's
//! `queries.jsonl`). Without `mode`, a `record_id` means similar-to-row,
//! text plus vector means hybrid, a vector alone means raw vector, and text
//! alone means text-to-vector.

use serde::Deserialize;
use sqlly_retrieval::QueryId;

use super::lab_inputs_model::{LabQueryMode, QueryDraft};
use super::search_lab_model::{LabValidation, SearchLabDraft};

/// Largest query file the import reads.
pub const MAX_QUERY_IMPORT_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct QueryLine {
    #[serde(alias = "_id")]
    id: Option<serde_json::Value>,
    mode: Option<String>,
    #[serde(alias = "query")]
    text: Option<String>,
    record_id: Option<serde_json::Value>,
    exclude_source_row: Option<bool>,
    field: Option<String>,
    vector: Option<Vec<f64>>,
    rank_constant: Option<u32>,
    filter: Option<String>,
    /// BEIR carries a title and metadata next to each query; ignored.
    #[serde(default, rename = "metadata")]
    _metadata: Option<serde_json::Value>,
    #[serde(default, rename = "title")]
    _title: Option<serde_json::Value>,
}

/// Why one line of the file was not imported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LineIssue {
    /// Not a JSON object of the expected fields; the parser's message.
    Json(String),
    MissingId,
    UnknownMode(String),
    /// The mode needs input the line does not give (text, record ID or
    /// vector).
    MissingInput,
    /// The suite refused the query.
    Lab(LabValidation),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RejectedLine {
    /// 1-based line number in the file.
    pub line: usize,
    pub issue: LineIssue,
}

/// What an import did, for the status line.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QueryImportReport {
    pub added: Vec<QueryId>,
    pub rejected: Vec<RejectedLine>,
}

/// One line read into an ID and the query it describes.
fn parse_line(text: &str) -> Result<(String, QueryDraft), LineIssue> {
    let line: QueryLine =
        serde_json::from_str(text).map_err(|error| LineIssue::Json(error.to_string()))?;
    let id = match line.id {
        Some(serde_json::Value::String(id)) => id,
        Some(serde_json::Value::Number(id)) => id.to_string(),
        _ => return Err(LineIssue::MissingId),
    };
    let record_id = match line.record_id {
        Some(serde_json::Value::String(id)) => Some(id),
        Some(serde_json::Value::Number(id)) => Some(id.to_string()),
        Some(_) => return Err(LineIssue::MissingInput),
        None => None,
    };
    let mode = match line.mode.as_deref().map(str::trim) {
        Some("text" | "text_to_vector") => LabQueryMode::TextToVector,
        Some("row" | "similar_to_row") => LabQueryMode::SimilarToRow,
        Some("fts" | "full_text") => LabQueryMode::FullText,
        Some("hybrid") => LabQueryMode::Hybrid,
        Some("vector" | "raw_vector") => LabQueryMode::RawVector,
        Some(other) => return Err(LineIssue::UnknownMode(other.to_owned())),
        None => match (&line.text, &line.vector, &record_id) {
            (_, _, Some(_)) => LabQueryMode::SimilarToRow,
            (Some(_), Some(_), None) => LabQueryMode::Hybrid,
            (None, Some(_), None) => LabQueryMode::RawVector,
            (Some(_), None, None) => LabQueryMode::TextToVector,
            (None, None, None) => return Err(LineIssue::MissingInput),
        },
    };
    let has_input = match mode {
        LabQueryMode::TextToVector | LabQueryMode::FullText => line.text.is_some(),
        LabQueryMode::SimilarToRow => record_id.is_some(),
        LabQueryMode::RawVector => line.vector.is_some(),
        LabQueryMode::Hybrid => line.text.is_some() && line.vector.is_some(),
    };
    if !has_input {
        return Err(LineIssue::MissingInput);
    }
    let defaults = QueryDraft::default();
    let vector_json = line
        .vector
        .map(|vector| serde_json::to_string(&vector).unwrap_or_default())
        .unwrap_or_default();
    Ok((
        id,
        QueryDraft {
            mode,
            text: line.text.unwrap_or_default(),
            record_id: record_id.unwrap_or_default(),
            exclude_source_row: line
                .exclude_source_row
                .unwrap_or(defaults.exclude_source_row),
            fts_field: line.field,
            vector_json,
            rank_constant: line
                .rank_constant
                .map_or(defaults.rank_constant, |constant| constant.to_string()),
            filter: line.filter.unwrap_or_default(),
            ..Default::default()
        },
    ))
}

/// One non-empty line of a JSON Lines query file, parsed off the UI thread
/// before being merged into the draft on the UI thread.
#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant)]
pub enum ParsedQueryLine {
    Valid {
        line: usize,
        id: String,
        draft: QueryDraft,
    },
    Rejected(RejectedLine),
}

/// Parses every non-empty line of a JSON Lines query file off the UI thread,
/// checking `cancellation` between lines. Returns `None` if cancelled.
pub fn parse_query_lines(
    text: &str,
    cancellation: &sqlly_lance::CancellationToken,
) -> Option<Vec<ParsedQueryLine>> {
    let mut parsed = Vec::new();
    for (index, line) in text.lines().enumerate() {
        if cancellation.is_cancelled() {
            return None;
        }
        let line_text = line.trim();
        if line_text.is_empty() {
            continue;
        }
        match parse_line(line_text) {
            Ok((id, draft)) => parsed.push(ParsedQueryLine::Valid {
                line: index + 1,
                id,
                draft,
            }),
            Err(issue) => parsed.push(ParsedQueryLine::Rejected(RejectedLine {
                line: index + 1,
                issue,
            })),
        }
    }
    Some(parsed)
}

impl SearchLabDraft {
    /// Merges already-parsed query lines into the suite and every lane.
    pub fn apply_parsed_queries(&mut self, lines: Vec<ParsedQueryLine>) -> QueryImportReport {
        let mut report = QueryImportReport::default();
        for entry in lines {
            match entry {
                ParsedQueryLine::Valid { line, id, draft } => {
                    match self.add_query_with_id(&draft, Some(&id)) {
                        Ok(id) => report.added.push(id),
                        Err(validation) => report.rejected.push(RejectedLine {
                            line,
                            issue: LineIssue::Lab(validation),
                        }),
                    }
                }
                ParsedQueryLine::Rejected(rejected) => report.rejected.push(rejected),
            }
        }
        report
    }

    /// Add every valid line of a JSON Lines query file to the suite and
    /// every lane, keeping each line's ID. Blank lines are skipped; a bad
    /// line is reported and the rest still import.
    #[cfg(test)]
    pub fn import_queries(&mut self, text: &str) -> QueryImportReport {
        let parsed =
            parse_query_lines(text, &sqlly_lance::CancellationToken::new()).unwrap_or_default();
        self.apply_parsed_queries(parsed)
    }
}

#[cfg(test)]
mod tests {
    use sqlly_retrieval::{
        CorpusEmbeddingRef, DatasetId, DatasetRef, DatasetSelector, EmbeddingSpaceId,
        EvaluationSuite, FilterStage, JudgedQuery, Modality, ModelId, ModelRef, QrelsFormat,
        QrelsImportOptions, ResolvedDataset, SearchInput, SearchIntent, SearchMode, SuiteId,
        VectorMetric, VectorNormalization, import_qrels,
    };

    use super::super::regression_model::apply_import;
    use super::super::search_lab_model::SearchLabTemplate;
    use super::*;

    fn draft() -> SearchLabDraft {
        let dataset = DatasetRef::new(
            DatasetId::from("dataset"),
            "connection".into(),
            "chunks",
            DatasetSelector::Version(7),
        );
        let model = ModelRef::new(
            ModelId::from("model"),
            "ollama:nomic-embed-text",
            "nomic-embed-text",
            "v1.5",
            Modality::Text,
            2,
            VectorNormalization::None,
            EmbeddingSpaceId::from("space"),
        );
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
        let mut draft = SearchLabDraft::new(SearchLabTemplate {
            name: "Experiment".into(),
            resolved_dataset: ResolvedDataset::new(DatasetId::from("dataset"), 7)
                .with_corpus("embedding", CorpusEmbeddingRef::new(model, "corpus")),
            suite: EvaluationSuite::new(SuiteId::from("suite"), "Suite", vec![query]),
            baseline_config: config,
        })
        .unwrap();
        draft.full_text_fields = vec!["body".into()];
        draft
    }

    const FILE: &str = r#"{"id": "q-refund", "text": "refund policy"}

{"_id": "42", "query": "shipping times", "title": "", "metadata": {}}
{"id": "q-fts", "mode": "full_text", "text": "refund", "field": "body"}
{"id": "q-row", "record_id": "doc-7", "exclude_source_row": false}
{"id": "q-vec", "vector": [0.5, 0.25], "filter": "lang = 'en'"}
{"id": "q-hybrid", "text": "refund", "vector": [0.5, 0.25], "field": "body", "rank_constant": 20}
not json
{"text": "no id"}
{"id": "q-refund", "text": "the same id again"}
{"id": "q-bad-mode", "mode": "sparse", "text": "x"}
{"id": "q-short", "vector": [1.0]}
{"id": "q-row-missing", "mode": "similar_to_row"}
"#;

    #[test]
    fn valid_lines_keep_their_ids_and_bad_lines_are_reported() {
        let mut draft = draft();
        let report = draft.import_queries(FILE);
        let added: Vec<&str> = report.added.iter().map(QueryId::as_str).collect();
        assert_eq!(
            added,
            ["q-refund", "42", "q-fts", "q-row", "q-vec", "q-hybrid"]
        );
        let rejected: Vec<(usize, &LineIssue)> = report
            .rejected
            .iter()
            .map(|line| (line.line, &line.issue))
            .collect();
        assert!(matches!(rejected[0], (8, LineIssue::Json(_))));
        assert_eq!(rejected[1], (9, &LineIssue::MissingId));
        assert_eq!(
            rejected[2],
            (10, &LineIssue::Lab(LabValidation::DuplicateQueryId))
        );
        assert_eq!(rejected[3], (11, &LineIssue::UnknownMode("sparse".into())));
        assert_eq!(
            rejected[4],
            (
                12,
                &LineIssue::Lab(LabValidation::QueryVector { dimensions: 2 })
            )
        );
        assert_eq!(rejected[5], (13, &LineIssue::MissingInput));
        assert_eq!(rejected.len(), 6);

        // Every lane holds every imported query, with its mode and input.
        for lane in &draft.lanes {
            let configs = lane.configs();
            assert_eq!(configs.len(), 7);
            let row = &configs[&QueryId::from("q-row")];
            assert_eq!(row.mode, SearchMode::SimilarToRow);
            assert!(!row.exclude_source_row);
            let vector = &configs[&QueryId::from("q-vec")];
            assert_eq!(vector.mode, SearchMode::RawVector);
            assert_eq!(vector.input, SearchInput::Vector(vec![0.5, 0.25]));
            assert_eq!(vector.filters.len(), 1);
            assert_eq!(vector.filters[0].expression, "lang = 'en'");
            assert_eq!(vector.filters[0].stage, FilterStage::PreFilter);
            assert_eq!(configs[&QueryId::from("q-fts")].mode, SearchMode::FullText);
            assert_eq!(configs[&QueryId::from("q-hybrid")].mode, SearchMode::Hybrid);
        }
        assert!(draft.build_spec().is_ok());
    }

    #[test]
    fn judgments_match_imported_queries_by_id_not_by_order() {
        let mut draft = draft();
        let report = draft.import_queries(
            "{\"id\": \"b\", \"text\": \"second\"}\n{\"id\": \"a\", \"text\": \"first\"}\n",
        );
        assert!(report.rejected.is_empty(), "{report:?}");
        let options = QrelsImportOptions::imported();
        let qrels =
            import_qrels("a 0 doc-1 3\nb 0 doc-2 1\n", QrelsFormat::Trec, &options).unwrap();
        apply_import(&mut draft, &qrels, "judged.qrels".into()).unwrap();
        let grade = |query: &str, record: &str| {
            draft
                .suite
                .queries
                .iter()
                .find(|q| q.id.as_str() == query)
                .and_then(|q| q.judgments.get(&sqlly_retrieval::RecordId::from(record)))
                .map(|judgment| judgment.grade)
        };
        assert_eq!(grade("a", "doc-1"), Some(3));
        assert_eq!(grade("b", "doc-2"), Some(1));
    }

    #[test]
    fn ids_must_be_clean_and_the_suite_stays_bounded() {
        let mut draft = draft();
        let report = draft.import_queries(
            "{\"id\": \" padded\", \"text\": \"x\"}\n{\"id\": \"\", \"text\": \"y\"}\n",
        );
        assert!(report.added.is_empty());
        assert!(
            report
                .rejected
                .iter()
                .all(|line| matches!(line.issue, LineIssue::Lab(LabValidation::QueryId { .. })))
        );
        let many: String = (0..200)
            .map(|n| format!("{{\"id\": \"q{n}\", \"text\": \"query {n}\"}}\n"))
            .collect();
        let report = draft.import_queries(&many);
        assert_eq!(
            draft.suite.queries.len(),
            super::super::search_lab_model::MAX_LAB_QUERIES
        );
        assert!(report.rejected.iter().all(|line| matches!(
            line.issue,
            LineIssue::Lab(LabValidation::QueryBounds { .. })
        )));
    }
}
