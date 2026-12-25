//! The `IngestionRun` record (spec 8.4) and its checkpoint store. A run is
//! saved after every destination commit, so a failed or cancelled run leaves
//! an accurate account of what reached Lance. Source text is never persisted
//! here: only ids, hashes, counts and the rejected-row reasons.

use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::IngestionError;
use super::chunking::TruncationWarning;
use super::config::{DeletePolicy, FieldMapping, TargetIsolation};
use super::embed::CostEstimate;
use super::lineage::ModelLineage;
use super::source::{ColumnClassification, ReadOnlyEvidence, RejectedRecord};

pub const INGESTION_RUN_SCHEMA_VERSION: u32 = 1;
pub const MAX_RECORDED_WARNINGS: usize = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    /// Dry run: nothing was written; counts describe what a run would do.
    Planned,
    Running,
    Completed,
    CompletedWithWarnings,
    /// Destination already matched the source; nothing was written.
    NoOp,
    Failed,
    Cancelled,
}

impl RunStatus {
    pub fn is_terminal_success(self) -> bool {
        matches!(
            self,
            Self::Completed | Self::CompletedWithWarnings | Self::NoOp
        )
    }

    pub fn is_resumable(self) -> bool {
        matches!(self, Self::Running | Self::Failed | Self::Cancelled)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SourceSummary {
    pub kind: String,
    pub identity: String,
    pub snapshot_time: DateTime<Utc>,
    pub records: u64,
    pub fingerprint: String,
    pub truncated: bool,
    pub read_only: Option<ReadOnlyEvidence>,
    pub columns: Vec<ColumnClassification>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetSummary {
    pub path: PathBuf,
    pub table: String,
    pub isolation: TargetIsolation,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunCounts {
    pub source_records: u64,
    pub unchanged: u64,
    pub new_records: u64,
    pub changed_records: u64,
    /// Records whose current chunks exist but stale duplicates remained
    /// (an interrupted earlier run); only the stale rows are deleted.
    pub cleanup_only: u64,
    pub orphaned_records: u64,
    pub orphaned_deleted: u64,
    pub records_processed: u64,
    pub chunks_written: u64,
    pub chunks_deleted: u64,
    pub rejected_records: u64,
    pub embedding_calls: u64,
    pub embedding_retries: u64,
    pub texts_embedded: u64,
    /// Number of source files/objects skipped unchanged during incremental sync
    /// or checkpoint resume.
    #[serde(default)]
    pub skipped_unchanged: u64,
    /// Number of source files/objects newly processed during streaming or
    /// incremental sync.
    #[serde(default)]
    pub sources_processed: u64,
}

impl RunCounts {
    pub fn changes_planned(&self, delete_policy: DeletePolicy) -> bool {
        self.new_records + self.changed_records + self.cleanup_only > 0
            || (delete_policy == DeletePolicy::Propagate && self.orphaned_records > 0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DestinationCommit {
    pub operation: String,
    pub old_version: u64,
    pub new_version: u64,
    pub rows: u64,
    pub committed_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexOutcome {
    pub column: String,
    pub name: Option<String>,
    pub status: String,
    pub detail: Option<String>,
    pub new_version: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvaluationOutcome {
    pub passed: bool,
    pub summary: String,
    #[serde(default)]
    pub metrics: std::collections::BTreeMap<String, f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecordWarning {
    pub source_id: String,
    pub warning: TruncationWarning,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IngestionRun {
    pub schema_version: u32,
    pub run_id: String,
    /// sha256(config hash + source snapshot fingerprint). The same key means
    /// the same inputs; rerunning it writes nothing.
    pub run_key: String,
    pub resumed_from_run: Option<String>,
    pub pipeline_name: String,
    pub config_hash: String,
    pub chunking_config_hash: String,
    pub source: SourceSummary,
    pub mapping: FieldMapping,
    pub model: ModelLineage,
    pub target: TargetSummary,
    pub delete_policy: DeletePolicy,
    pub status: RunStatus,
    pub counts: RunCounts,
    pub cost_estimate: Option<CostEstimate>,
    pub truncation_warnings: Vec<RecordWarning>,
    pub rejected: Vec<RejectedRecord>,
    pub destination_commits: Vec<DestinationCommit>,
    pub destination_version: Option<u64>,
    pub indexes: Vec<IndexOutcome>,
    pub evaluation: Option<EvaluationOutcome>,
    pub warnings: Vec<String>,
    pub error: Option<String>,
    pub started_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
}

impl IngestionRun {
    pub fn warn(&mut self, message: impl Into<String>) {
        if self.warnings.len() < MAX_RECORDED_WARNINGS {
            self.warnings.push(message.into());
        }
    }
}

/// JSON checkpoints, one file per run id, written atomically.
#[derive(Debug, Clone)]
pub struct CheckpointStore {
    dir: PathBuf,
}

impl CheckpointStore {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn save(&self, run: &mut IngestionRun) -> Result<(), IngestionError> {
        validate_run_id(&run.run_id)?;
        run.updated_at = Utc::now();
        let path = self.dir.join(format!("{}.json", run.run_id));
        crate::lance_util::write_json_atomic(&path, run).map_err(io_error)
    }

    /// Every readable run, newest first. Unreadable files are skipped: a
    /// checkpoint is a convenience, the Lance lineage columns are the truth.
    pub fn list(&self) -> Result<Vec<IngestionRun>, IngestionError> {
        let entries = match std::fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(io_error(error)),
        };
        let mut runs: Vec<IngestionRun> = entries
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| {
                path.extension().is_some_and(|ext| ext == "json")
                    && !path
                        .file_name()
                        .is_some_and(|name| name.to_string_lossy().starts_with('.'))
            })
            .filter_map(|path| std::fs::read(path).ok())
            .filter_map(|bytes| serde_json::from_slice(&bytes).ok())
            .collect();
        runs.sort_by_key(|run| std::cmp::Reverse(run.updated_at));
        Ok(runs)
    }

    /// The most recent run with this key that stopped before finishing.
    pub fn resumable(&self, run_key: &str) -> Result<Option<IngestionRun>, IngestionError> {
        Ok(self
            .list()?
            .into_iter()
            .find(|run| run.run_key == run_key)
            .filter(|run| run.status.is_resumable()))
    }
}

const MAX_RUN_ID_LEN: usize = 128;

fn is_windows_reserved_device_name(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

fn validate_run_id(run_id: &str) -> Result<(), IngestionError> {
    if run_id.is_empty()
        || run_id.len() > MAX_RUN_ID_LEN
        || !run_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        || is_windows_reserved_device_name(run_id)
    {
        return Err(IngestionError::Checkpoint(format!(
            "invalid run_id `{run_id}`"
        )));
    }
    Ok(())
}

fn io_error(error: std::io::Error) -> IngestionError {
    IngestionError::Checkpoint(error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_run_id_rejects_path_traversal_and_separators() {
        for invalid in [
            "",
            ".",
            "..",
            "../escape",
            "a/b",
            "a\\b",
            ".hidden",
            "C:evil",
            "run:stream",
            "run.",
            "run ",
            "run\nid",
            "run\0id",
            "CON",
            "con",
            "NUL",
            "PRN",
            "AUX",
            "COM1",
            "com9",
            "LPT1",
            "lpt9",
        ] {
            assert!(
                validate_run_id(invalid).is_err(),
                "expected `{invalid:?}` to be rejected"
            );
        }
        assert!(validate_run_id(&"a".repeat(MAX_RUN_ID_LEN + 1)).is_err());
        assert!(validate_run_id(&"a".repeat(MAX_RUN_ID_LEN)).is_ok());
        assert!(validate_run_id("run-123_abc").is_ok());
        assert!(validate_run_id("550e8400-e29b-41d4-a716-446655440000").is_ok());
    }
}
