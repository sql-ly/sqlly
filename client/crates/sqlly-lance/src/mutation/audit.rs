//! Durable audit trail for user-approved Lance writes (spec §8.6).
//!
//! A writable adapter carries an optional [`WriteAuditContext`]. Every
//! committed mutation, restore, catalog action and version cleanup appends one
//! [`WriteAuditRecord`] to its sink, as does a mutation whose outcome could not
//! be confirmed. Records hold the operation, dataset, versions, counts and the
//! approval hash only: never row values, predicates, assignments, SQL or
//! credentials. A failing sink never turns a committed write into an error;
//! the failure is logged instead.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::adapter::LanceAdapter;
use crate::ddl::{CatalogIntent, CatalogReceipt};
use crate::history::CleanupReceipt;
use crate::model::BackendKind;

use super::{CommitReceipt, MutationKind, MutationOutcome};

/// Default size at which [`JsonlAuditLog`] rotates its active file.
pub const DEFAULT_AUDIT_MAX_BYTES: u64 = 2 * 1024 * 1024;
/// Default number of rotated files [`JsonlAuditLog`] keeps besides the active one.
pub const DEFAULT_AUDIT_KEEP_FILES: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WriteAuditCategory {
    Mutation,
    Restore,
    Catalog,
    Cleanup,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WriteAuditOutcome {
    Committed,
    Restored,
    /// The engine may or may not have committed; inspect history.
    OutcomeUnknown,
}

/// One audited write. Field names are the JSONL schema; keep them stable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WriteAuditRecord {
    pub recorded_at: DateTime<Utc>,
    /// The SQLLY connection profile id, never its secrets.
    pub profile_id: Option<String>,
    pub backend: BackendKind,
    /// The local dataset directory; `None` for remote connections.
    pub dataset: Option<String>,
    pub table: String,
    pub category: WriteAuditCategory,
    /// A stable snake_case operation name such as `delete` or `create_table`.
    pub operation: String,
    pub version_before: Option<u64>,
    pub version_after: Option<u64>,
    /// Rows the write touched, when the engine reports a count.
    pub affected_rows: Option<u64>,
    /// Versions a cleanup removed.
    pub removed_versions: Option<u64>,
    /// The operation hash the user approved.
    pub approval_hash: String,
    pub outcome: WriteAuditOutcome,
}

pub trait WriteAuditSink: Send + Sync {
    fn append(&self, record: &WriteAuditRecord) -> io::Result<()>;
}

/// Who is writing and where the records go; attached with
/// [`LanceAdapter::set_write_audit`].
#[derive(Clone)]
pub struct WriteAuditContext {
    pub profile_id: Option<String>,
    pub sink: Arc<dyn WriteAuditSink>,
}

struct ActiveAuditFile {
    file: File,
    bytes: u64,
}

/// Appends records as JSON Lines, rotating `writes.jsonl` to
/// `writes.1.jsonl` … `writes.N.jsonl` once it would pass `max_bytes`, so the
/// trail stays bounded on disk.
pub struct JsonlAuditLog {
    path: PathBuf,
    max_bytes: u64,
    keep_files: usize,
    state: Mutex<Option<ActiveAuditFile>>,
}

impl JsonlAuditLog {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self::with_limits(path, DEFAULT_AUDIT_MAX_BYTES, DEFAULT_AUDIT_KEEP_FILES)
    }

    pub fn with_limits(path: impl Into<PathBuf>, max_bytes: u64, keep_files: usize) -> Self {
        Self {
            path: path.into(),
            max_bytes: max_bytes.max(1),
            keep_files,
            state: Mutex::new(None),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The rotated file `index` (1 is the newest).
    pub fn rotated_path(&self, index: usize) -> PathBuf {
        let stem = self
            .path
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_else(|| "writes".to_owned());
        let extension = self
            .path
            .extension()
            .map(|extension| format!(".{}", extension.to_string_lossy()))
            .unwrap_or_default();
        self.path
            .with_file_name(format!("{stem}.{index}{extension}"))
    }

    fn rotate(&self) -> io::Result<()> {
        if self.keep_files == 0 {
            return fs::remove_file(&self.path);
        }
        let oldest = self.rotated_path(self.keep_files);
        if oldest.exists() {
            fs::remove_file(&oldest)?;
        }
        for index in (1..self.keep_files).rev() {
            let from = self.rotated_path(index);
            if from.exists() {
                fs::rename(&from, self.rotated_path(index + 1))?;
            }
        }
        fs::rename(&self.path, self.rotated_path(1))
    }
}

impl WriteAuditSink for JsonlAuditLog {
    fn append(&self, record: &WriteAuditRecord) -> io::Result<()> {
        let mut line = serde_json::to_vec(record).map_err(io::Error::other)?;
        line.push(b'\n');
        let line_len = line.len() as u64;
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.is_none() {
            if let Some(parent) = self.path.parent() {
                fs::create_dir_all(parent)?;
            }
            let file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.path)?;
            let bytes = file.metadata()?.len();
            *state = Some(ActiveAuditFile { file, bytes });
        }
        let needs_rotate = state
            .as_ref()
            .is_some_and(|active| active.bytes > 0 && active.bytes + line_len > self.max_bytes);
        if needs_rotate {
            // Release the file handle before renaming/deleting (required on Windows).
            *state = None;
            self.rotate()?;
            let file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.path)?;
            *state = Some(ActiveAuditFile { file, bytes: 0 });
        }
        let active = state.as_mut().expect("active audit file opened above");
        if let Err(error) = active.file.write_all(&line) {
            *state = None;
            return Err(error);
        }
        active.bytes += line_len;
        Ok(())
    }
}

fn mutation_operation(kind: MutationKind) -> &'static str {
    match kind {
        MutationKind::Append => "append",
        MutationKind::Delete => "delete",
        MutationKind::Update => "update",
        MutationKind::Restore => "restore",
        MutationKind::Merge => "merge",
        MutationKind::AddColumns => "add_columns",
        MutationKind::DropColumns => "drop_columns",
        MutationKind::AlterColumns => "alter_columns",
    }
}

fn catalog_operation(intent: &CatalogIntent) -> &'static str {
    match intent {
        CatalogIntent::CreateTable { .. } => "create_table",
        CatalogIntent::DropTable { .. } => "drop_table",
        CatalogIntent::CreateIndex { .. } => "create_index",
        CatalogIntent::DropIndex { .. } => "drop_index",
        CatalogIntent::CompactTable { .. } => "compact_table",
        CatalogIntent::OptimizeIndices { .. } => "optimize_indices",
        CatalogIntent::RenameTable { .. } => "rename_table",
    }
}

/// The process-wide sink for writable adapters that carry no context of
/// their own (ingestion runs, Index Lab candidate builds and other service
/// writes), so every approved write lands in the same trail.
static DEFAULT_AUDIT: Mutex<Option<WriteAuditContext>> = Mutex::new(None);

/// Installs the process-wide audit sink. A context attached with
/// [`LanceAdapter::set_write_audit`] still wins for that adapter.
pub fn set_default_write_audit(sink: Arc<dyn WriteAuditSink>) {
    *DEFAULT_AUDIT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(WriteAuditContext {
        profile_id: None,
        sink,
    });
}

/// Removes the process-wide audit sink (tests).
pub fn clear_default_write_audit() {
    *DEFAULT_AUDIT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
}

fn default_write_audit() -> Option<WriteAuditContext> {
    DEFAULT_AUDIT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

impl LanceAdapter {
    /// Sends a record for every approved write on this adapter (and its
    /// clones) to `sink`. Returns false, attaching nothing, on a read-only
    /// adapter, which can never write.
    pub fn set_write_audit(&self, context: WriteAuditContext) -> bool {
        let Some(state) = self.mutations.as_ref() else {
            return false;
        };
        *state
            .audit
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(context);
        true
    }

    /// The adapter's own context, else the process-wide default. Only
    /// writable adapters have mutation state, so read-only ones never audit.
    fn audit_context(&self) -> Option<WriteAuditContext> {
        let state = self.mutations.as_ref()?;
        state
            .audit
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .or_else(default_write_audit)
    }

    fn audit_dataset(&self) -> Option<String> {
        self.info()
            .remote
            .is_none()
            .then(|| self.info().path.to_string_lossy().into_owned())
    }

    #[allow(clippy::too_many_arguments)]
    fn build_audit_entry(
        &self,
        table: &str,
        category: WriteAuditCategory,
        operation: &str,
        version_before: Option<u64>,
        version_after: Option<u64>,
        affected_rows: Option<u64>,
        removed_versions: Option<u64>,
        approval_hash: &str,
        outcome: WriteAuditOutcome,
    ) -> Option<(Arc<dyn WriteAuditSink>, WriteAuditRecord)> {
        let context = self.audit_context()?;
        let record = WriteAuditRecord {
            recorded_at: Utc::now(),
            profile_id: context.profile_id,
            backend: self.backend(),
            dataset: self.audit_dataset(),
            table: table.to_owned(),
            category,
            operation: operation.to_owned(),
            version_before,
            version_after,
            affected_rows,
            removed_versions,
            approval_hash: approval_hash.to_owned(),
            outcome,
        };
        Some((context.sink, record))
    }

    fn append_audit_record(sink: &dyn WriteAuditSink, record: &WriteAuditRecord) {
        if let Err(error) = sink.append(record) {
            tracing::warn!(
                table = %record.table,
                operation = %record.operation,
                "could not append the Lance write audit record: {error}"
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn record_write_async(
        &self,
        table: &str,
        category: WriteAuditCategory,
        operation: &str,
        version_before: Option<u64>,
        version_after: Option<u64>,
        affected_rows: Option<u64>,
        removed_versions: Option<u64>,
        approval_hash: &str,
        outcome: WriteAuditOutcome,
    ) {
        let Some((sink, record)) = self.build_audit_entry(
            table,
            category,
            operation,
            version_before,
            version_after,
            affected_rows,
            removed_versions,
            approval_hash,
            outcome,
        ) else {
            return;
        };
        if let Err(error) = tokio::task::spawn_blocking(move || {
            Self::append_audit_record(sink.as_ref(), &record);
        })
        .await
        {
            tracing::warn!("Lance write audit task failed: {error}");
        }
    }

    pub(crate) async fn audit_commit(&self, receipt: &CommitReceipt) {
        let restore = receipt.operation == MutationKind::Restore;
        self.record_write_async(
            &receipt.target.table,
            if restore {
                WriteAuditCategory::Restore
            } else {
                WriteAuditCategory::Mutation
            },
            mutation_operation(receipt.operation),
            Some(receipt.old_version),
            Some(receipt.new_version),
            Some(receipt.affected_rows),
            None,
            &receipt.operation_hash,
            match receipt.outcome {
                MutationOutcome::Committed => WriteAuditOutcome::Committed,
                MutationOutcome::Restored => WriteAuditOutcome::Restored,
            },
        )
        .await;
    }

    pub(crate) async fn audit_unknown_mutation(
        &self,
        table: &str,
        kind: MutationKind,
        operation_hash: &str,
        old_version: u64,
        new_version: Option<u64>,
    ) {
        self.record_write_async(
            table,
            if kind == MutationKind::Restore {
                WriteAuditCategory::Restore
            } else {
                WriteAuditCategory::Mutation
            },
            mutation_operation(kind),
            Some(old_version),
            new_version,
            None,
            None,
            operation_hash,
            WriteAuditOutcome::OutcomeUnknown,
        )
        .await;
    }

    pub(crate) async fn audit_catalog(&self, intent: &CatalogIntent, receipt: &CatalogReceipt) {
        self.record_write_async(
            &receipt.table,
            WriteAuditCategory::Catalog,
            catalog_operation(intent),
            receipt.previous_version,
            receipt.new_version,
            None,
            None,
            &receipt.operation_hash,
            WriteAuditOutcome::Committed,
        )
        .await;
    }

    pub(crate) async fn audit_cleanup(&self, receipt: &CleanupReceipt, operation_hash: &str) {
        self.record_write_async(
            &receipt.table,
            WriteAuditCategory::Cleanup,
            "cleanup_versions",
            Some(receipt.head_version),
            Some(receipt.head_version),
            None,
            Some(receipt.removed.versions),
            operation_hash,
            WriteAuditOutcome::Committed,
        )
        .await;
    }
}

/// Reads every record in `log`'s active and rotated files, oldest first.
/// Malformed lines are skipped. For diagnostics and tests.
pub fn read_audit_records(log: &JsonlAuditLog) -> io::Result<Vec<WriteAuditRecord>> {
    let mut paths: Vec<PathBuf> = (1..=log.keep_files)
        .rev()
        .map(|index| log.rotated_path(index))
        .collect();
    paths.push(log.path.clone());
    let mut records = Vec::new();
    for path in paths {
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        records.extend(
            text.lines()
                .filter_map(|line| serde_json::from_str::<WriteAuditRecord>(line).ok()),
        );
    }
    Ok(records)
}
