//! `sqlly-cli retrieval import-qrels`: merge judged relevance (JSONL, CSV or
//! TREC qrels) into an evaluation suite, a replay bundle, or one suite of a
//! retrieval project. Offline: it opens no database and calls no model.
//! Existing judgments are never replaced; the input file is never rewritten
//! unless `--output` names it.

use std::io::{BufRead, Cursor};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use sqlly_retrieval::project::ProjectManifest;
use sqlly_retrieval::{
    EvaluationSuite, QrelsFormat, QrelsImport, QrelsImportOptions, ReplayBundle,
    import_qrels_reader,
};

use crate::retrieval_project_cmd::CommandOutput;

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum QrelsFormatArg {
    Jsonl,
    Csv,
    Trec,
}

impl From<QrelsFormatArg> for QrelsFormat {
    fn from(value: QrelsFormatArg) -> Self {
        match value {
            QrelsFormatArg::Jsonl => QrelsFormat::JsonLines,
            QrelsFormatArg::Csv => QrelsFormat::Csv,
            QrelsFormatArg::Trec => QrelsFormat::Trec,
        }
    }
}

/// Who produced the judgments. Human labels made in SQLLY are never imported
/// through this path; files are `imported`, or model-labeled with the model
/// named so the judgments stay separate and reviewable.
pub struct QrelsSource<'a> {
    /// `provider:model:revision` for model-labeled judgments.
    pub judge_model: Option<&'a str>,
    pub reviewed: bool,
}

pub struct ImportRequest<'a> {
    pub qrels: &'a str,
    pub format: QrelsFormat,
    pub source: QrelsSource<'a>,
    /// Suite, replay bundle or project manifest JSON to merge into.
    pub target: Option<&'a str>,
    /// Required when `target` is a project manifest.
    pub suite_name: Option<&'a str>,
}

pub struct ImportReaderRequest<'a, R> {
    pub qrels: R,
    pub format: QrelsFormat,
    pub source: QrelsSource<'a>,
    /// Suite, replay bundle or project manifest JSON to merge into.
    pub target: Option<&'a str>,
    /// Required when `target` is a project manifest.
    pub suite_name: Option<&'a str>,
}

#[derive(Serialize)]
struct NormalizedQrelsOutput<'a> {
    format: &'static str,
    import: &'a QrelsImport,
}

#[derive(Deserialize)]
struct TargetProbe {
    candidate_runs: Option<serde::de::IgnoredAny>,
    suites: Option<serde::de::IgnoredAny>,
}

/// Parse the qrels from a string and, with a target, return the target with the
/// judgments merged. Without a target, return the normalized import.
#[cfg_attr(not(test), allow(dead_code))]
pub fn import_qrels_command(request: ImportRequest<'_>) -> Result<CommandOutput> {
    import_qrels_reader_command(ImportReaderRequest {
        qrels: Cursor::new(request.qrels.as_bytes()),
        format: request.format,
        source: request.source,
        target: request.target,
        suite_name: request.suite_name,
    })
}

/// Stream-parse the qrels from a buffered reader and, with a target, return the
/// target with the judgments merged. Without a target, return the normalized
/// import.
pub fn import_qrels_reader_command<R: BufRead>(
    request: ImportReaderRequest<'_, R>,
) -> Result<CommandOutput> {
    let options = match request.source.judge_model {
        None => {
            if request.source.reviewed {
                bail!("--reviewed only applies to model-labeled judgments (--judge-model)");
            }
            QrelsImportOptions::imported()
        }
        Some(spec) => {
            let mut parts = spec.splitn(3, ':');
            let (Some(provider), Some(model), Some(revision)) =
                (parts.next(), parts.next(), parts.next())
            else {
                bail!("--judge-model must be provider:model:revision");
            };
            QrelsImportOptions::model_labeled(provider, model, revision, request.source.reviewed)
        }
    };
    let imported = import_qrels_reader(request.qrels, request.format, &options)
        .context("cannot import the qrels file")?;
    let Some(target) = request.target else {
        let mut output = serde_json::to_string_pretty(&NormalizedQrelsOutput {
            format: request.format.as_str(),
            import: &imported,
        })?;
        output.push('\n');
        return Ok(CommandOutput {
            output,
            exit_code: 0,
        });
    };
    let output = merge_into(target, request.suite_name, &imported)?;
    Ok(CommandOutput {
        output,
        exit_code: 0,
    })
}

fn merge_into(target: &str, suite_name: Option<&str>, imported: &QrelsImport) -> Result<String> {
    let probe: TargetProbe =
        serde_json::from_str(target).context("the target must be a JSON object")?;
    if probe.candidate_runs.is_some() {
        if suite_name.is_some() {
            bail!("--suite only applies to a retrieval project manifest");
        }
        let mut bundle = ReplayBundle::from_json(target).context("invalid replay bundle")?;
        bundle.suite = imported.apply_to_suite(&bundle.suite)?;
        return Ok(bundle.to_json_pretty()?);
    }
    if probe.suites.is_some() {
        let mut manifest =
            ProjectManifest::from_json(target).context("invalid project manifest")?;
        let Some(name) = suite_name else {
            let names: Vec<_> = manifest.suites.keys().cloned().collect();
            bail!(
                "--suite is required for a project manifest; suites: {}",
                names.join(", ")
            );
        };
        let suite = manifest
            .suites
            .get_mut(name)
            .with_context(|| format!("the project has no suite `{name}`"))?;
        suite.suite = imported.apply_to_suite(&suite.suite)?;
        if let Some(replay) = &mut suite.replay {
            replay.suite = suite.suite.clone();
        }
        return Ok(manifest.to_canonical_json()?);
    }
    if suite_name.is_some() {
        bail!("--suite only applies to a retrieval project manifest");
    }
    let suite: EvaluationSuite =
        serde_json::from_str(target).context("invalid evaluation suite")?;
    let merged = imported.apply_to_suite(&suite)?;
    let mut json = serde_json::to_string_pretty(&merged)?;
    json.push('\n');
    Ok(json)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_retrieval::{DatasetId, JudgedQuery, JudgmentSource, QueryId, RecordId, SearchInput};

    fn suite_json() -> String {
        let suite = EvaluationSuite::new(
            "suite".into(),
            "Suite",
            vec![JudgedQuery::new(
                QueryId::from("q1"),
                DatasetId::from("dataset"),
                SearchInput::Text("refund policy".into()),
                3,
            )],
        );
        serde_json::to_string(&suite).unwrap()
    }

    fn request<'a>(qrels: &'a str, target: Option<&'a str>) -> ImportRequest<'a> {
        ImportRequest {
            qrels,
            format: QrelsFormat::Trec,
            source: QrelsSource {
                judge_model: None,
                reviewed: false,
            },
            target,
            suite_name: None,
        }
    }

    #[test]
    fn trec_qrels_merge_into_a_suite_without_replacing_judgments() {
        let target = suite_json();
        let result = import_qrels_command(request("q1 0 doc-a 2\n", Some(&target))).unwrap();
        let merged: EvaluationSuite = serde_json::from_str(&result.output).unwrap();
        let judgment = &merged.queries[0].judgments[&RecordId::from("doc-a")];
        assert_eq!(judgment.grade, 2);
        assert_eq!(judgment.source, JudgmentSource::Imported);
        // A second import of the same pair is refused, not silently replaced.
        let again = import_qrels_command(request("q1 0 doc-a 0\n", Some(&result.output)));
        assert!(again.is_err());
        // Unknown queries are refused.
        assert!(import_qrels_command(request("q9 0 doc-a 1\n", Some(&target))).is_err());
    }

    #[test]
    fn model_labeled_imports_name_the_model() {
        let mut req = request("q1 0 doc-a 1\n", None);
        req.source = QrelsSource {
            judge_model: Some("ollama:judge:rev-1"),
            reviewed: true,
        };
        let result = import_qrels_command(req).unwrap();
        assert!(result.output.contains("\"model_id\": \"judge\""));
        let mut bad = request("q1 0 doc-a 1\n", None);
        bad.source.judge_model = Some("judge-only");
        assert!(import_qrels_command(bad).is_err());
        let mut reviewed_human = request("q1 0 doc-a 1\n", None);
        reviewed_human.source.reviewed = true;
        assert!(import_qrels_command(reviewed_human).is_err());
    }
}
