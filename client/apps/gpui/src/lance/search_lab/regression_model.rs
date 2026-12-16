//! Regression-suite pieces of Search Lab (WOW-03): importing judged queries
//! into the lab suite, and the per-query candidate-vs-baseline deltas with
//! the regressed query handed to Retrieval Detective. Pure state, so the
//! rules are unit tested without a window.

use sqlly_retrieval::lab::ExperimentResult;
use sqlly_retrieval::{
    MetricStatus, QrelsFormat, QrelsImport, QueryDeltaReport, QueryId, RankedQueryDelta, SearchRun,
};

use super::search_lab_model::SearchLabDraft;

/// The import formats offered in the Judgments tab, in button order.
pub const IMPORT_FORMATS: [QrelsFormat; 3] =
    [QrelsFormat::JsonLines, QrelsFormat::Csv, QrelsFormat::Trec];

/// What an applied import added, for the status line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportReceipt {
    pub judgments: usize,
    pub queries: usize,
    pub file: String,
}

/// A failed import: either a catalog key plus raw detail (path or parser
/// message) or structured unknown-query IDs formatted in the active language
/// at render time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImportError {
    Detail {
        key: &'static str,
        detail: String,
    },
    UnknownQueries {
        unknown: Vec<String>,
        known: Vec<String>,
    },
}

impl ImportError {
    pub fn detail_error(key: &'static str, detail: impl Into<String>) -> Self {
        Self::Detail {
            key,
            detail: detail.into(),
        }
    }

    pub fn import_error_key(&self) -> &'static str {
        match self {
            Self::Detail { key, .. } => key,
            Self::UnknownQueries { .. } => "lance.search_lab.import_unknown_queries",
        }
    }

    pub fn detail(&self) -> String {
        match self {
            Self::Detail { detail, .. } => detail.clone(),
            Self::UnknownQueries { unknown, known } => {
                let mut unknown_list = unknown
                    .iter()
                    .take(MAX_NAMED_UNKNOWN_QUERIES)
                    .map(String::as_str)
                    .collect::<Vec<_>>()
                    .join(", ");
                if unknown.len() > MAX_NAMED_UNKNOWN_QUERIES {
                    unknown_list.push_str(", …");
                }
                let known_list = known.join(", ");
                crate::localization::format(
                    "lance.search_lab.import_unknown_queries_detail",
                    &[("unknown", &unknown_list), ("known", &known_list)],
                )
            }
        }
    }
}

/// How many unknown query IDs the error names before "…".
const MAX_NAMED_UNKNOWN_QUERIES: usize = 3;

/// Input none of the formats can read, explained in plain words before the
/// parser runs: a JSON array (such as the studio demo's `judgments.json`
/// judged-query list) is neither JSON Lines, CSV nor TREC qrels.
pub fn unsupported_input(text: &str) -> Option<ImportError> {
    text.trim_start()
        .starts_with('[')
        .then(|| ImportError::detail_error("lance.search_lab.import_json_array", String::new()))
}

/// The parser's message without the error type's generic prefix, so the
/// status line reads as one sentence with the line number kept.
pub fn parse_failure(error: &sqlly_retrieval::RetrievalError) -> ImportError {
    let detail = match error {
        sqlly_retrieval::RetrievalError::InvalidDomain(message) => message.clone(),
        other => other.to_string(),
    };
    ImportError::detail_error("lance.search_lab.import_parse_failed", detail)
}

/// Merge parsed qrels into the lab suite. Atomic: an unknown query or a
/// judgment that would replace an existing one leaves the suite unchanged.
pub fn apply_import(
    draft: &mut SearchLabDraft,
    import: &QrelsImport,
    file: String,
) -> Result<ImportReceipt, ImportError> {
    let unknown: Vec<String> = import
        .judgments()
        .keys()
        .filter(|id| draft.suite.queries.iter().all(|query| &query.id != *id))
        .map(|id| id.as_str().to_owned())
        .collect();
    if !unknown.is_empty() {
        let known = draft
            .suite
            .queries
            .iter()
            .map(|query| query.id.as_str().to_owned())
            .collect();
        return Err(ImportError::UnknownQueries { unknown, known });
    }
    let suite = import.apply_to_suite(&draft.suite).map_err(|error| {
        ImportError::detail_error("lance.search_lab.import_apply_failed", error.to_string())
    })?;
    draft.suite = suite;
    Ok(ImportReceipt {
        judgments: import.record_count(),
        queries: import.judgments().len(),
        file,
    })
}

/// Whether a delta row is an improvement or a regression. Shown as text, not
/// only as color.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeltaDirection {
    Improvement,
    Regression,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DeltaRow {
    pub rank: usize,
    pub query_id: String,
    pub direction: DeltaDirection,
    pub delta: f64,
    pub baseline: f64,
    pub candidate: f64,
    /// Unjudged hits on either side may still change the value.
    pub incomplete: bool,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct DeltaSummary {
    pub metric: String,
    /// Regressions first (worst first), then improvements (best first).
    pub rows: Vec<DeltaRow>,
    pub unchanged: usize,
    pub not_comparable: usize,
}

/// How many regressions and improvements the panel lists each.
pub const MAX_DELTA_ROWS: usize = 20;

/// The per-query deltas of `candidate` against the experiment's baseline
/// lane. `None` when the result has no such evaluation or no baseline.
pub fn delta_summary(result: &ExperimentResult, candidate: &str) -> Option<DeltaSummary> {
    let report = result.evaluations().get(candidate)?.query_deltas.as_ref()?;
    Some(summary_from_report(report))
}

fn summary_from_report(report: &QueryDeltaReport) -> DeltaSummary {
    let row = |rank: usize, entry: &RankedQueryDelta, direction| DeltaRow {
        rank,
        query_id: entry.query_id.as_str().to_owned(),
        direction,
        delta: entry.delta,
        baseline: entry.baseline,
        candidate: entry.candidate,
        incomplete: entry.status == MetricStatus::Incomplete,
    };
    let mut rows = Vec::new();
    for (index, entry) in report
        .largest_regressions
        .iter()
        .take(MAX_DELTA_ROWS)
        .enumerate()
    {
        rows.push(row(index + 1, entry, DeltaDirection::Regression));
    }
    for (index, entry) in report
        .largest_improvements
        .iter()
        .take(MAX_DELTA_ROWS)
        .enumerate()
    {
        rows.push(row(index + 1, entry, DeltaDirection::Improvement));
    }
    DeltaSummary {
        metric: report.ranking_metric.clone(),
        rows,
        unchanged: report.unchanged.len(),
        not_comparable: report.not_comparable.len(),
    }
}

/// What Retrieval Detective needs to investigate one regressed query.
#[derive(Debug, Clone)]
pub struct Drilldown {
    pub run: SearchRun,
    /// The relevant record the candidate lost or ranked lowest, when known.
    pub expected_id: Option<String>,
}

/// The candidate run for `query_id` plus the record to investigate: the
/// highest-graded relevant judgment missing from the candidate's top K, or
/// failing that the highest-graded one present (lowest rank on a grade tie).
/// Remaining ties go to the smaller ID.
pub fn drilldown(result: &ExperimentResult, candidate: &str, query_id: &str) -> Option<Drilldown> {
    let id = QueryId::from(query_id.to_owned());
    let run = result.runs().get(candidate)?.get(&id)?.clone();
    let query = result
        .spec()
        .suite()
        .queries
        .iter()
        .find(|query| query.id == id)?;
    let hits: Vec<_> = run
        .outcome()
        .observed_hits()
        .iter()
        .take(query.evaluation_k)
        .map(|hit| hit.record_id.clone())
        .collect();
    let mut relevant: Vec<_> = query
        .judgments
        .iter()
        .filter(|(_, judgment)| judgment.grade > 0)
        .map(|(record, judgment)| {
            let rank = hits.iter().position(|hit| hit == record);
            (record.as_str().to_owned(), judgment.grade, rank)
        })
        .collect();
    // Missing first, then by grade (high first), then lowest rank, then ID.
    relevant.sort_by(|left, right| {
        right
            .2
            .is_none()
            .cmp(&left.2.is_none())
            .then_with(|| right.1.cmp(&left.1))
            .then_with(|| right.2.cmp(&left.2))
            .then_with(|| left.0.cmp(&right.0))
    });
    Some(Drilldown {
        run,
        expected_id: relevant.into_iter().next().map(|(id, _, _)| id),
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use sqlly_retrieval::{MetricStatus, QueryDeltaReport, RankedQueryDelta};

    use super::*;

    fn entry(id: &str, delta: f64, status: MetricStatus) -> RankedQueryDelta {
        RankedQueryDelta {
            query_id: id.into(),
            metric: "ndcg_at_k".into(),
            candidate: 0.5 + delta,
            baseline: 0.5,
            delta,
            status,
        }
    }

    #[test]
    fn summary_lists_regressions_before_improvements_with_ranks() {
        let report = QueryDeltaReport {
            ranking_metric: "ndcg_at_k".into(),
            per_query: BTreeMap::new(),
            largest_improvements: vec![entry("up", 0.25, MetricStatus::Available)],
            largest_regressions: vec![
                entry("worst", -0.5, MetricStatus::Incomplete),
                entry("bad", -0.25, MetricStatus::Available),
            ],
            unchanged: vec!["same".into()],
            not_comparable: BTreeMap::from([("na".into(), "N/A".into())]),
        };
        let summary = summary_from_report(&report);
        let ids: Vec<_> = summary
            .rows
            .iter()
            .map(|row| (row.rank, row.query_id.as_str(), row.direction))
            .collect();
        assert_eq!(
            ids,
            [
                (1, "worst", DeltaDirection::Regression),
                (2, "bad", DeltaDirection::Regression),
                (1, "up", DeltaDirection::Improvement),
            ]
        );
        assert!(summary.rows[0].incomplete);
        assert!(!summary.rows[1].incomplete);
        assert_eq!((summary.unchanged, summary.not_comparable), (1, 1));
    }

    fn template() -> super::super::SearchLabTemplate {
        use sqlly_retrieval::{
            CorpusEmbeddingRef, DatasetId, DatasetRef, DatasetSelector, EmbeddingSpaceId,
            EvaluationSuite, JudgedQuery, Judgment, Modality, ModelId, ModelRef, ResolvedDataset,
            SearchInput, SearchIntent, SuiteId, VectorMetric, VectorNormalization,
        };
        let dataset = DatasetRef::new(
            DatasetId::from("dataset"),
            "connection".into(),
            "chunks",
            DatasetSelector::Version(7),
        );
        let model = ModelRef::new(
            ModelId::from("model"),
            "test",
            "model",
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
            vec![0.0, 1.0],
            3,
        );
        let resolved = ResolvedDataset::new(DatasetId::from("dataset"), 7)
            .with_corpus("embedding", CorpusEmbeddingRef::new(model, "corpus"));
        let mut query = JudgedQuery::new(
            QueryId::from("query"),
            DatasetId::from("dataset"),
            SearchInput::Vector(vec![0.0, 1.0]),
            3,
        );
        query.judgments.insert("a".into(), Judgment::human(3));
        query.judgments.insert("b".into(), Judgment::human(0));
        query.judgments.insert("c".into(), Judgment::human(0));
        query.judgments.insert("e".into(), Judgment::human(1));
        super::super::SearchLabTemplate {
            name: "Experiment".into(),
            resolved_dataset: resolved,
            suite: EvaluationSuite::new(SuiteId::from("suite"), "Suite", vec![query]),
            baseline_config: config,
        }
    }

    fn result(candidate_hits: &[&str]) -> ExperimentResult {
        use sqlly_retrieval::{
            EngineProvenance, ExecutionMode, LatencyMeasurement, RunId, RunProvenance, SearchHit,
            SearchOutcome, WarmState,
        };
        let draft = SearchLabDraft::new(template()).unwrap();
        let spec = draft.build_spec().unwrap();
        let query_id = spec.suite().queries[0].id.clone();
        let run = |lane: &str, ids: &[&str]| {
            let mut provenance =
                EngineProvenance::new("lance", "test", "native", "test", ExecutionMode::Exact);
            provenance.warm_state = WarmState::Cold;
            provenance.sample_count = Some(1);
            SearchRun::new(
                RunId::from(format!("{lane}-run")),
                query_id.clone(),
                spec.lanes()[lane].configs()[&query_id].clone(),
                spec.resolved_dataset().clone(),
                RunProvenance::Engine(provenance),
                Some(LatencyMeasurement::measured(1_000_000)),
                SearchOutcome::succeeded(
                    ids.iter()
                        .enumerate()
                        .map(|(index, id)| SearchHit::new((*id).into(), Some(index as f64)))
                        .collect(),
                ),
                Vec::new(),
            )
            .unwrap()
        };
        let runs = BTreeMap::from([
            (
                "baseline".to_owned(),
                BTreeMap::from([(query_id.clone(), run("baseline", &["a", "e", "b"]))]),
            ),
            (
                "candidate-1".to_owned(),
                BTreeMap::from([(query_id.clone(), run("candidate-1", candidate_hits))]),
            ),
        ]);
        ExperimentResult::new(spec, runs).unwrap()
    }

    #[test]
    fn regressed_query_drills_down_to_the_lost_relevant_record() {
        // Baseline [a(3), e(1), b(0)]: DCG = 7 + 1/log2(3) = IDCG, nDCG 1.
        // Candidate [b, c, a]: DCG = 7/log2(4) = 3.5; nDCG = 3.5 / IDCG.
        let result = result(&["b", "c", "a"]);
        let summary = delta_summary(&result, "candidate-1").unwrap();
        assert_eq!(summary.metric, "ndcg_at_k");
        assert_eq!(summary.rows.len(), 1);
        let row = &summary.rows[0];
        assert_eq!(row.direction, DeltaDirection::Regression);
        let idcg = 7.0 + 1.0 / 3.0_f64.log2();
        assert!((row.baseline - 1.0).abs() < 1e-9);
        assert!((row.candidate - 3.5 / idcg).abs() < 1e-9);
        assert!((row.delta - (3.5 / idcg - 1.0)).abs() < 1e-9);
        assert!(!row.incomplete);
        // `e` is relevant and missing from the candidate's top 3; `a` is
        // still present (at rank 3), so `e` is the record to investigate.
        let drill = drilldown(&result, "candidate-1", "query").unwrap();
        assert_eq!(drill.expected_id.as_deref(), Some("e"));
        assert_eq!(drill.run.query_id().as_str(), "query");
        assert!(drilldown(&result, "candidate-1", "unknown").is_none());
        assert!(delta_summary(&result, "baseline").is_none());
    }

    #[test]
    fn drilldown_prefers_the_highest_graded_relevant_record_when_none_is_missing() {
        let result = result(&["e", "b", "a"]);
        let drill = drilldown(&result, "candidate-1", "query").unwrap();
        assert_eq!(drill.expected_id.as_deref(), Some("a"));
    }

    #[test]
    fn imports_merge_atomically_into_the_lab_suite() {
        use sqlly_retrieval::{QrelsImportOptions, import_qrels};
        let mut draft = SearchLabDraft::new(template()).unwrap();
        let options = QrelsImportOptions::imported();
        let import =
            import_qrels("query 0 f 2\nquery 0 g 0\n", QrelsFormat::Trec, &options).unwrap();
        let receipt = apply_import(&mut draft, &import, "judged.qrels".into()).unwrap();
        assert_eq!(
            receipt,
            ImportReceipt {
                judgments: 2,
                queries: 1,
                file: "judged.qrels".into()
            }
        );
        assert_eq!(
            draft.suite.queries[0].judgments[&sqlly_retrieval::RecordId::from("f")].grade,
            2
        );
        // An unknown query or a replaced judgment changes nothing.
        let before = draft.suite.clone();
        for (text, key) in [
            ("missing 0 f 1\n", "lance.search_lab.import_unknown_queries"),
            ("query 0 a 0\n", "lance.search_lab.import_apply_failed"),
        ] {
            let import = import_qrels(text, QrelsFormat::Trec, &options).unwrap();
            let error = apply_import(&mut draft, &import, "x".into()).unwrap_err();
            assert_eq!(error.import_error_key(), key);
            assert_eq!(draft.suite, before);
        }
    }

    #[test]
    fn unknown_queries_are_named_with_the_suites_own_ids() {
        use sqlly_retrieval::{QrelsImportOptions, import_qrels};
        let mut draft = SearchLabDraft::new(template()).unwrap();
        let text = "q1 0 f 1\nq2 0 f 1\nq3 0 f 1\nq4 0 f 1\nquery 0 f 2\n";
        let import =
            import_qrels(text, QrelsFormat::Trec, &QrelsImportOptions::imported()).unwrap();
        let error = apply_import(&mut draft, &import, "x".into()).unwrap_err();
        assert_eq!(
            error.import_error_key(),
            "lance.search_lab.import_unknown_queries"
        );
        assert_eq!(
            error,
            ImportError::UnknownQueries {
                unknown: vec!["q1".into(), "q2".into(), "q3".into(), "q4".into()],
                known: vec!["query".into()],
            }
        );
        let detail = error.detail();
        assert!(detail.contains("q1, q2, q3, …"), "{detail}");
        assert!(!detail.contains("q4"));
        assert!(detail.contains("query"));
    }

    #[test]
    fn json_arrays_are_explained_before_parsing() {
        use sqlly_retrieval::{QrelsImportOptions, import_qrels};
        let demo = "[\n  {\"query_id\": \"query-000\", \"relevant_chunk_id\": \"chunk-00042\"}\n]";
        let error = unsupported_input(demo).unwrap();
        assert_eq!(
            error.import_error_key(),
            "lance.search_lab.import_json_array"
        );
        assert!(
            unsupported_input("{\"query_id\":\"q\",\"record_id\":\"r\",\"grade\":1}\n").is_none()
        );
        let parse = import_qrels(
            "{\"query_id\": 1}\n",
            QrelsFormat::JsonLines,
            &QrelsImportOptions::imported(),
        )
        .unwrap_err();
        // The studio demo's search-lab-judgments.jsonl lines import as is.
        let demo_lines = "{\"query_id\":\"lance.current_search\",\"record_id\":\"chunk-00042\",\"grade\":2}\n\
            {\"query_id\":\"lance.current_search\",\"record_id\":\"chunk-00043\",\"grade\":0}\n";
        assert!(unsupported_input(demo_lines).is_none());
        let demo = import_qrels(
            demo_lines,
            QrelsFormat::JsonLines,
            &QrelsImportOptions::imported(),
        )
        .unwrap();
        assert_eq!(demo.record_count(), 2);
        let error = parse_failure(&parse);
        assert_eq!(
            error.import_error_key(),
            "lance.search_lab.import_parse_failed"
        );
        let detail = error.detail();
        assert!(detail.starts_with("qrels line 1"), "{detail}");
    }

    #[test]
    fn summary_caps_each_list() {
        let report = QueryDeltaReport {
            ranking_metric: "ndcg_at_k".into(),
            per_query: BTreeMap::new(),
            largest_improvements: Vec::new(),
            largest_regressions: (0..MAX_DELTA_ROWS + 5)
                .map(|index| entry(&format!("q{index:03}"), -0.1, MetricStatus::Available))
                .collect(),
            unchanged: Vec::new(),
            not_comparable: BTreeMap::new(),
        };
        assert_eq!(summary_from_report(&report).rows.len(), MAX_DELTA_ROWS);
    }
}
