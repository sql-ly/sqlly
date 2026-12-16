//! Reading a saved Detective replay back: the case file "Export replay"
//! writes, or a full diagnosis report (its embedded case is used). Pure
//! parsing and compatibility rules, so they are unit tested without a window.

use std::path::Path;

use sqlly_retrieval::detective::{DetectiveCase, DetectiveReport};
use sqlly_retrieval::{DatasetId, SearchRun};

use super::detective_model::VectorQueryTemplate;

/// Replay files are small JSON documents; anything bigger is refused before
/// it is read into memory.
pub const MAX_REPLAY_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReplayLoadError {
    Read(String),
    TooLarge {
        max_bytes: u64,
    },
    /// Not a Detective replay case or report, or one that fails validation
    /// (unknown schema version, inconsistent run).
    Malformed(String),
    /// The replay was saved against a different connection or table.
    OtherDataset {
        expected: String,
        actual: String,
    },
    /// Only raw-vector runs can be re-executed by the Detective.
    NotRawVector,
}

/// Parse a replay case or report and check that this Detective can replay
/// it: same dataset, raw vector query.
pub fn parse_replay(json: &str, dataset: &DatasetId) -> Result<DetectiveCase, ReplayLoadError> {
    let case = match DetectiveCase::from_json(json) {
        Ok(case) => case,
        Err(case_error) => match DetectiveReport::from_json(json) {
            Ok(report) => report.case().clone(),
            Err(_) => return Err(ReplayLoadError::Malformed(case_error.to_string())),
        },
    };
    check_compatible(case.original_run(), dataset)?;
    Ok(case)
}

fn check_compatible(run: &SearchRun, dataset: &DatasetId) -> Result<(), ReplayLoadError> {
    let actual = &run.config().dataset.id;
    if actual != dataset {
        return Err(ReplayLoadError::OtherDataset {
            expected: dataset.as_str().to_owned(),
            actual: actual.as_str().to_owned(),
        });
    }
    if VectorQueryTemplate::from_run(run).is_none() {
        return Err(ReplayLoadError::NotRawVector);
    }
    Ok(())
}

/// Read and parse a replay file; runs off the UI thread.
#[cfg(test)]
pub fn read_replay(path: &Path, dataset: &DatasetId) -> Result<DetectiveCase, ReplayLoadError> {
    read_replay_cancellable(path, dataset, &sqlly_lance::CancellationToken::new())
}

/// Read and parse a replay file with bounded chunked I/O and cancellation checks.
pub fn read_replay_cancellable(
    path: &Path,
    dataset: &DatasetId,
    cancellation: &sqlly_lance::CancellationToken,
) -> Result<DetectiveCase, ReplayLoadError> {
    use crate::lance::op_host::{BoundedReadError, read_bounded_text};

    let json = match read_bounded_text(path, MAX_REPLAY_BYTES, cancellation) {
        Ok(json) => json,
        Err(BoundedReadError::TooLarge { max_bytes }) => {
            return Err(ReplayLoadError::TooLarge { max_bytes });
        }
        Err(BoundedReadError::Cancelled) => {
            return Err(ReplayLoadError::Read("cancelled".into()));
        }
        Err(BoundedReadError::Io(error)) => {
            return Err(ReplayLoadError::Read(error.to_string()));
        }
        Err(BoundedReadError::InvalidUtf8(error)) => {
            return Err(ReplayLoadError::Read(error.to_string()));
        }
    };
    parse_replay(&json, dataset)
}

#[cfg(test)]
mod tests {
    use sqlly_retrieval::detective::DetectiveTarget;
    use sqlly_retrieval::{
        CorpusEmbeddingRef, DatasetRef, DatasetSelector, EmbeddingSpaceId, FilterSpec, FilterStage,
        Modality, ModelId, ModelRef, QueryId, ResolvedDataset, RunId, RunProvenance, SearchHit,
        SearchInput, SearchIntent, SearchMode, SearchOutcome, VectorMetric, VectorNormalization,
    };

    use super::*;

    fn run(dataset: &str) -> SearchRun {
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
        let mut config = SearchIntent::raw_vector(
            DatasetRef::new(
                DatasetId::from(dataset),
                "connection".into(),
                "chunks",
                DatasetSelector::Version(3),
            ),
            model.clone(),
            "embedding",
            VectorMetric::Cosine,
            vec![0.5, 0.25],
            4,
        );
        config.filters = vec![FilterSpec {
            expression: "region = 'US'".into(),
            stage: FilterStage::PreFilter,
        }];
        SearchRun::new(
            RunId::from("run"),
            QueryId::from("query"),
            config,
            ResolvedDataset::new(DatasetId::from(dataset), 3)
                .with_corpus("embedding", CorpusEmbeddingRef::new(model, "corpus")),
            RunProvenance::FixtureDeclared {
                fixture_id: "replay-load".into(),
            },
            None,
            SearchOutcome::succeeded(vec![SearchHit::unranked_score("other".into())]),
            Vec::new(),
        )
        .unwrap()
    }

    fn case_json(dataset: &str) -> String {
        DetectiveCase::new(
            run(dataset),
            DetectiveTarget::new("doc-7".into(), "id").with_text_column("body"),
        )
        .unwrap()
        .to_json_pretty()
        .unwrap()
    }

    #[test]
    fn exported_case_round_trips_with_its_pinned_version_and_filter() {
        let dataset = DatasetId::from("profile:chunks");
        let case = parse_replay(&case_json("profile:chunks"), &dataset).unwrap();
        assert_eq!(case.target().record_id.as_str(), "doc-7");
        assert_eq!(case.target().text_column.as_deref(), Some("body"));
        assert_eq!(case.original_run().resolved_dataset().version, 3);
        assert_eq!(
            case.original_run().config().filters[0].expression,
            "region = 'US'"
        );
        // Windows checkouts and editors may rewrite line endings.
        let crlf = case_json("profile:chunks").replace('\n', "\r\n");
        assert!(parse_replay(&crlf, &dataset).is_ok());
    }

    #[test]
    fn malformed_other_dataset_and_non_vector_replays_are_refused() {
        let dataset = DatasetId::from("profile:chunks");
        assert!(matches!(
            parse_replay("{not json", &dataset),
            Err(ReplayLoadError::Malformed(_))
        ));
        assert!(matches!(
            parse_replay("{\"schema_version\": 1}", &dataset),
            Err(ReplayLoadError::Malformed(_))
        ));
        let future = case_json("profile:chunks").replacen(
            "\"schema_version\": 1",
            "\"schema_version\": 999",
            1,
        );
        assert!(matches!(
            parse_replay(&future, &dataset),
            Err(ReplayLoadError::Malformed(_))
        ));
        assert_eq!(
            parse_replay(&case_json("other:chunks"), &dataset),
            Err(ReplayLoadError::OtherDataset {
                expected: "profile:chunks".into(),
                actual: "other:chunks".into(),
            })
        );
        let mut text_run = run("profile:chunks");
        let mut config = text_run.config().clone();
        config.mode = SearchMode::TextToVector;
        config.input = SearchInput::Text("refund".into());
        text_run = SearchRun::new(
            text_run.run_id().clone(),
            text_run.query_id().clone(),
            config,
            text_run.resolved_dataset().clone(),
            text_run.provenance().clone(),
            None,
            text_run.outcome().clone(),
            Vec::new(),
        )
        .unwrap();
        assert_eq!(
            check_compatible(&text_run, &dataset),
            Err(ReplayLoadError::NotRawVector)
        );
    }

    #[test]
    fn files_are_size_bounded_and_read_errors_are_reported() {
        let directory = tempfile::tempdir().unwrap();
        let dataset = DatasetId::from("profile:chunks");
        let path = directory.path().join("replay.json");
        std::fs::write(&path, case_json("profile:chunks")).unwrap();
        assert!(read_replay(&path, &dataset).is_ok());
        assert!(matches!(
            read_replay(&directory.path().join("missing.json"), &dataset),
            Err(ReplayLoadError::Read(_))
        ));
        let large = directory.path().join("large.json");
        let file = std::fs::File::create(&large).unwrap();
        file.set_len(MAX_REPLAY_BYTES + 1).unwrap();
        assert_eq!(
            read_replay(&large, &dataset),
            Err(ReplayLoadError::TooLarge {
                max_bytes: MAX_REPLAY_BYTES
            })
        );
    }
}
