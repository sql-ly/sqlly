//! `sqlly-cli retrieval project-validate` and `retrieval trace-inspect`:
//! offline checks for portable retrieval projects and RAG trace files. Neither
//! command opens a database, calls a model, or writes inside the inputs.

use std::cell::Cell;
use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::{self, BufRead, BufReader, Cursor, Read};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use anyhow::{Context, Result, bail};
use serde::Serialize;
use sqlly_retrieval::project::{
    ArtifactScanReport, PROJECT_MANIFEST_FILE, ParameterKind, scan_project_readers,
};
use sqlly_retrieval::trace::{
    TraceAnalysis, TraceImportLimits, TraceRepro, analyze_rag_trace,
    import_rag_traces_jsonl_reader, trace_repro,
};
use sqlly_retrieval::{EvaluationRun, ProjectId};

use crate::commands::retrieval_exit_code;
use crate::fs_atomic::MAX_JSON_FILE_BYTES;

/// Exit code when the manifest is invalid or the artifact scan finds a problem.
pub const EXIT_PROJECT_INVALID: i32 = 5;
/// Exit code when a stored suite replay fails its regression gate.
pub const EXIT_SUITE_GATE_FAILED: i32 = 4;

const MAX_PROJECT_FILES: usize = 10_000;
const MAX_PROJECT_BYTES: u64 = 256 * 1024 * 1024;
const PROJECT_READ_BUF_CAPACITY: usize = 64 * 1024;

#[derive(Debug)]
pub struct CommandOutput {
    pub output: String,
    pub exit_code: i32,
}

#[derive(Serialize)]
#[serde(untagged)]
enum ManifestSummary<'a> {
    Valid {
        valid: bool,
        project_id: &'a ProjectId,
    },
    Invalid {
        valid: bool,
        error: &'a str,
    },
}

#[derive(Serialize)]
struct BindAtOpenParameter<'a> {
    name: &'a str,
    kind: ParameterKind,
    description: &'a str,
}

#[derive(Serialize)]
#[serde(untagged)]
enum SuiteValidationEntry {
    NotReplayed {
        replayed: bool,
    },
    Replayed {
        replayed: bool,
        gate_passed: bool,
        evaluation: Box<EvaluationRun>,
    },
}

#[derive(Serialize)]
struct ProjectValidateReport<'a> {
    manifest: ManifestSummary<'a>,
    artifact_scan: &'a ArtifactScanReport,
    bind_at_open: Vec<BindAtOpenParameter<'a>>,
    suites: BTreeMap<String, SuiteValidationEntry>,
}

#[derive(Serialize)]
struct TraceInspectEntry {
    analysis: TraceAnalysis,
    repro: TraceRepro,
}

#[derive(Serialize)]
struct TraceInspectReport {
    traces: Vec<TraceInspectEntry>,
}

/// Validate a project directory: manifest, artifact scan, and offline replay
/// of every suite that stores frozen runs.
pub fn project_validate(directory: &Path) -> Result<CommandOutput> {
    let entries = collect_project_file_paths(directory)?;
    let paths: Vec<String> = entries.iter().map(|(rel, _)| rel.clone()).collect();
    let path_lookup: HashMap<&str, &Path> = entries
        .iter()
        .map(|(rel, full)| (rel.as_str(), full.as_path()))
        .collect();
    let remaining_total = Rc::new(Cell::new(MAX_PROJECT_BYTES));

    let (scan, manifest) = scan_project_readers(&paths, |relative| {
        let full_path = path_lookup.get(relative).copied().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("missing project file: {relative}"),
            )
        })?;
        let file = File::open(full_path)?;
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("project contains a non-regular file: {relative}"),
            ));
        }
        let file_cap = if relative == PROJECT_MANIFEST_FILE {
            MAX_JSON_FILE_BYTES
        } else {
            MAX_PROJECT_BYTES
        };
        if metadata.len() > file_cap {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{relative} exceeds the {file_cap} byte limit"),
            ));
        }
        Ok(BoundedProjectReader {
            inner: BufReader::with_capacity(PROJECT_READ_BUF_CAPACITY, file),
            remaining_file: file_cap,
            remaining_total: Rc::clone(&remaining_total),
            relative: relative.to_owned(),
        })
    })
    .with_context(|| format!("failed to scan project directory {}", directory.display()))?;

    let mut exit_code = 0;
    let mut suites = BTreeMap::new();
    let (manifest_summary, parameters) = match &manifest {
        Some(Ok(manifest)) => {
            for (name, suite) in &manifest.suites {
                let Some(bundle) = &suite.replay else {
                    suites.insert(
                        name.clone(),
                        SuiteValidationEntry::NotReplayed { replayed: false },
                    );
                    continue;
                };
                let evaluation = bundle.replay()?;
                let suite_code = retrieval_exit_code(&evaluation);
                if suite_exit_priority(suite_code) > suite_exit_priority(exit_code) {
                    exit_code = suite_code;
                }
                let passed = evaluation.gate_passed();
                suites.insert(
                    name.clone(),
                    SuiteValidationEntry::Replayed {
                        replayed: true,
                        gate_passed: passed,
                        evaluation: Box::new(evaluation),
                    },
                );
            }
            let parameters = manifest
                .parameters
                .iter()
                .map(|(name, parameter)| BindAtOpenParameter {
                    name: name.as_str(),
                    kind: parameter.kind,
                    description: parameter.description.as_str(),
                })
                .collect();
            (
                ManifestSummary::Valid {
                    valid: true,
                    project_id: &manifest.project_id,
                },
                parameters,
            )
        }
        Some(Err(error)) => (
            ManifestSummary::Invalid {
                valid: false,
                error: error.as_str(),
            },
            Vec::new(),
        ),
        None => (
            ManifestSummary::Invalid {
                valid: false,
                error: "no manifest",
            },
            Vec::new(),
        ),
    };
    if !matches!(manifest, Some(Ok(_))) || !scan.passed() {
        exit_code = EXIT_PROJECT_INVALID;
    }
    let report = ProjectValidateReport {
        manifest: manifest_summary,
        artifact_scan: &scan,
        bind_at_open: parameters,
        suites,
    };
    let mut output = serde_json::to_string_pretty(&report)?;
    output.push('\n');
    Ok(CommandOutput { output, exit_code })
}

fn suite_exit_priority(code: i32) -> u8 {
    match code {
        0 => 0,
        EXIT_SUITE_GATE_FAILED => 1,
        1 => 2,
        130 => 3,
        _ => 2,
    }
}

/// Analyze every trace in a JSONL string and emit the stage analysis plus a
/// minimal repro per trace.
#[cfg_attr(not(test), allow(dead_code))]
pub fn trace_inspect(text: &str) -> Result<CommandOutput> {
    trace_inspect_reader(Cursor::new(text.as_bytes()))
}

/// Stream-analyze every trace in a JSONL reader and emit the stage analysis
/// plus a minimal repro per trace without loading the whole file in memory.
pub fn trace_inspect_reader<R: BufRead>(reader: R) -> Result<CommandOutput> {
    let traces = import_rag_traces_jsonl_reader(reader, &TraceImportLimits::default())?;
    let entries: Vec<TraceInspectEntry> = traces
        .iter()
        .map(|trace| {
            let analysis = analyze_rag_trace(trace);
            let repro = trace_repro(&trace.redacted(), &analysis);
            TraceInspectEntry { analysis, repro }
        })
        .collect();
    let mut output = serde_json::to_string_pretty(&TraceInspectReport { traces: entries })?;
    output.push('\n');
    Ok(CommandOutput {
        output,
        exit_code: 0,
    })
}

/// Every regular file under `directory` as `(relative forward-slash path, full path)`.
/// The `.git` directory is skipped; symbolic links and non-regular files (FIFOs,
/// sockets, device nodes) are refused before opening.
fn collect_project_file_paths(directory: &Path) -> Result<Vec<(String, PathBuf)>> {
    let metadata = std::fs::symlink_metadata(directory)
        .with_context(|| format!("cannot read project directory {}", directory.display()))?;
    if !metadata.is_dir() {
        bail!("{} is not a directory", directory.display());
    }
    let mut files = Vec::new();
    let mut total = 0_u64;
    let mut pending = vec![directory.to_path_buf()];
    while let Some(current) = pending.pop() {
        let mut entries: Vec<_> = std::fs::read_dir(&current)
            .with_context(|| format!("cannot read directory {}", current.display()))?
            .collect::<std::io::Result<Vec<_>>>()?
            .into_iter()
            .map(|entry| entry.path())
            .collect();
        entries.sort();
        for path in entries {
            let relative = path
                .strip_prefix(directory)
                .expect("walked paths stay under the root")
                .components()
                .map(|part| part.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/");
            let metadata = std::fs::symlink_metadata(&path)
                .with_context(|| format!("cannot inspect {}", path.display()))?;
            if metadata.file_type().is_symlink() {
                bail!("project contains a symbolic link: {relative}");
            }
            if metadata.is_dir() {
                if relative != ".git" {
                    pending.push(path);
                }
                continue;
            }
            if !metadata.is_file() {
                bail!("project contains a non-regular file: {relative}");
            }
            total = total.saturating_add(metadata.len());
            if files.len() >= MAX_PROJECT_FILES || total > MAX_PROJECT_BYTES {
                bail!("project exceeds {MAX_PROJECT_FILES} files or {MAX_PROJECT_BYTES} bytes");
            }
            files.push((relative, path));
        }
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(files)
}

struct BoundedProjectReader {
    inner: BufReader<File>,
    remaining_file: u64,
    remaining_total: Rc<Cell<u64>>,
    relative: String,
}

impl Read for BoundedProjectReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let total_rem = self.remaining_total.get();
        let cap = self.remaining_file.min(total_rem);
        let max_read = (buf.len() as u64).min(cap.saturating_add(1)) as usize;
        if max_read == 0 {
            return Ok(0);
        }
        let n = self.inner.read(&mut buf[..max_read])?;
        let n_u64 = n as u64;
        if n_u64 > self.remaining_file {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{} exceeds the file size limit", self.relative),
            ));
        }
        if n_u64 > total_rem {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("project exceeds {MAX_PROJECT_FILES} files or {MAX_PROJECT_BYTES} bytes"),
            ));
        }
        self.remaining_file -= n_u64;
        self.remaining_total.set(total_rem - n_u64);
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use sqlly_retrieval::project::{
        ParameterKind, ProjectDataset, ProjectManifest, ProjectParameter, ProjectSuite,
    };
    use sqlly_retrieval::{
        DatasetId, DatasetRef, DatasetSelector, EvaluationSuite, JudgedQuery, Judgment, QueryId,
        RecordId, RegressionAssertion, ReplayBundle, RequiredDocument, ResolvedDataset, RunId,
        RunProvenance, SearchHit, SearchInput, SearchIntent, SearchOutcome, SearchRun, SuiteId,
    };

    fn bundle_with_outcome(outcome: SearchOutcome) -> ReplayBundle {
        let dataset = DatasetRef::new(
            DatasetId::from("dataset"),
            "connection".into(),
            "chunks",
            DatasetSelector::Version(1),
        );
        let run = SearchRun::new(
            RunId::from("candidate"),
            QueryId::from("query"),
            SearchIntent::full_text(dataset, "error code", 2),
            ResolvedDataset::new(DatasetId::from("dataset"), 1),
            RunProvenance::FixtureDeclared {
                fixture_id: "project-validate-test".into(),
            },
            None,
            outcome,
            Vec::new(),
        )
        .unwrap();
        let mut query = JudgedQuery::new(
            QueryId::from("query"),
            DatasetId::from("dataset"),
            SearchInput::Text("error code".into()),
            2,
        );
        query
            .judgments
            .insert(RecordId::from("A"), Judgment::fixture_declared(1));
        query.required.push(RequiredDocument {
            record_id: RecordId::from("A"),
            top_k: 2,
        });
        let mut suite = EvaluationSuite::new(SuiteId::from("suite"), "Suite", vec![query]);
        suite.assertions.push(RegressionAssertion::NoErrors);
        ReplayBundle::new(
            suite,
            BTreeMap::from([(QueryId::from("query"), run)]),
            BTreeMap::new(),
        )
        .unwrap()
    }

    fn write_project_manifest(dir: &Path, suites: BTreeMap<String, ReplayBundle>) {
        let mut manifest = ProjectManifest::new("proj".into(), "Project");
        manifest.parameters.insert(
            "kb".into(),
            ProjectParameter {
                description: "local".into(),
                kind: ParameterKind::Connection,
            },
        );
        manifest.datasets.insert(
            "kb".into(),
            ProjectDataset {
                dataset_id: DatasetId::from("dataset"),
                connection: "kb".into(),
                table: "chunks".into(),
                namespace: None,
                branch: None,
                pin: DatasetSelector::Version(1),
                schema_fingerprint: None,
                format_version: None,
            },
        );
        for (name, bundle) in suites {
            manifest.suites.insert(
                name,
                ProjectSuite {
                    dataset: "kb".into(),
                    suite: bundle.suite.clone(),
                    replay: Some(bundle),
                },
            );
        }
        std::fs::write(
            dir.join(PROJECT_MANIFEST_FILE),
            manifest.to_canonical_json().unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn missing_manifest_and_undeclared_files_fail_validation() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("notes.txt"), "hello").unwrap();
        let result = project_validate(dir.path()).unwrap();
        assert_eq!(result.exit_code, EXIT_PROJECT_INVALID);
        let report: Value = serde_json::from_str(&result.output).unwrap();
        assert_eq!(report["manifest"]["valid"], false);
    }

    #[test]
    fn project_validate_propagates_execution_failure_and_cancellation_codes() {
        let failed_dir = tempfile::tempdir().unwrap();
        write_project_manifest(
            failed_dir.path(),
            BTreeMap::from([
                (
                    "a-gate".into(),
                    bundle_with_outcome(SearchOutcome::succeeded(vec![SearchHit::unranked_score(
                        RecordId::from("B"),
                    )])),
                ),
                (
                    "b-failed".into(),
                    bundle_with_outcome(SearchOutcome::failed("adapter error")),
                ),
            ]),
        );
        let result = project_validate(failed_dir.path()).unwrap();
        assert_eq!(result.exit_code, 1);

        let cancelled_dir = tempfile::tempdir().unwrap();
        write_project_manifest(
            cancelled_dir.path(),
            BTreeMap::from([
                (
                    "a-failed".into(),
                    bundle_with_outcome(SearchOutcome::failed("adapter error")),
                ),
                (
                    "b-cancelled".into(),
                    bundle_with_outcome(SearchOutcome::cancelled("user cancelled")),
                ),
            ]),
        );
        let result = project_validate(cancelled_dir.path()).unwrap();
        assert_eq!(result.exit_code, 130);

        // Artifact scan failure (5) still takes highest priority over 130.
        std::fs::write(cancelled_dir.path().join("stray.txt"), "nope").unwrap();
        let result = project_validate(cancelled_dir.path()).unwrap();
        assert_eq!(result.exit_code, EXIT_PROJECT_INVALID);
    }

    #[cfg(unix)]
    #[test]
    fn project_validate_rejects_fifo_without_hanging() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("pipe.fifo");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("mkfifo should be available on unix");
        assert!(status.success());

        let err = project_validate(dir.path()).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("non-regular file"), "{msg}");
    }

    #[test]
    fn trace_inspect_reports_the_failing_stage_without_query_text() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/lance-studio/traces/context-budget-drop.jsonl");
        let text = std::fs::read_to_string(path).unwrap();
        let result = trace_inspect(&text).unwrap();
        assert_eq!(result.exit_code, 0);
        assert!(!result.output.contains("billing sync"));
        let report: Value = serde_json::from_str(&result.output).unwrap();
        assert_eq!(report["traces"][0]["repro"]["failing_stage"], "context");
    }
}
