pub mod audit;
mod execute;
mod flow;
pub(crate) mod hash;
mod merge;
mod schema;
mod support;
mod validate;

pub use merge::{
    DuplicateKeyPolicy, MAX_MERGE_KEY_COLUMNS, MergeMatched, MergeNotMatched, MergeOptions,
    MergePreviewCounts, NullKeyPolicy,
};
pub use schema::{ColumnChange, MAX_SCHEMA_CHANGES, NewColumn, NewColumnValue};

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use arrow_array::{
    Array, FixedSizeListArray, Float16Array, Float32Array, Float64Array, RecordBatch,
};
use arrow_schema::{DataType, Schema as ArrowSchema};
use chrono::{DateTime, Utc};
use datafusion::common::DFSchema;
use datafusion::common::tree_node::TreeNode;
use datafusion::datasource::MemTable;
use datafusion::logical_expr::{Expr, ExprSchemable, Volatility};
use futures::TryStreamExt;
use lance::Dataset;
use lance::dataset::{
    CommitBuilder, DeleteBuilder, InsertBuilder, UpdateBuilder, WriteMode, WriteParams,
};
use tokio_util::sync::CancellationToken;

use crate::adapter::{Inner, LanceAdapter, ResolvedTable, replace_dataset, validate_table_name};
use crate::error::{LanceError, Result};
use crate::model::{BackendKind, CapabilityKind, MAX_SQL_BYTES};
use crate::stream::cancellable;

use execute::*;
use flow::*;
use support::*;
use validate::*;

pub(crate) use support::next_operation_id;

pub const DEFAULT_MUTATION_SAMPLE_LIMIT: usize = 20;
pub const MAX_MUTATION_SAMPLE_LIMIT: usize = 100;
pub const MAX_MUTATION_BATCHES: usize = 1_024;
pub const MAX_MUTATION_ROWS: usize = 1_000_000;
pub const MAX_UPDATE_ASSIGNMENTS: usize = 128;
const MAX_PENDING_PREVIEWS: usize = 128;
static NEXT_MUTATION_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MutationTarget {
    pub backend: BackendKind,
    pub path: PathBuf,
    pub table: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum MutationIntent {
    Append {
        table: String,
        batches: Vec<RecordBatch>,
    },
    Delete {
        table: String,
        predicate: String,
        expected_count: u64,
    },
    Update {
        table: String,
        predicate: String,
        assignments: BTreeMap<String, String>,
        expected_count: u64,
    },
    Restore {
        table: String,
        version: u64,
    },
    /// Keyed upsert of complete rows; see [`MergeOptions`].
    Merge {
        table: String,
        batches: Vec<RecordBatch>,
        options: MergeOptions,
    },
    AddColumns {
        table: String,
        columns: Vec<NewColumn>,
    },
    DropColumns {
        table: String,
        columns: Vec<String>,
    },
    AlterColumns {
        table: String,
        changes: Vec<ColumnChange>,
    },
}

impl MutationIntent {
    pub fn append(table: impl Into<String>, batches: Vec<RecordBatch>) -> Self {
        Self::Append {
            table: table.into(),
            batches,
        }
    }

    pub fn delete(
        table: impl Into<String>,
        predicate: impl Into<String>,
        expected_count: u64,
    ) -> Self {
        Self::Delete {
            table: table.into(),
            predicate: predicate.into(),
            expected_count,
        }
    }

    pub fn update(
        table: impl Into<String>,
        predicate: impl Into<String>,
        assignments: BTreeMap<String, String>,
        expected_count: u64,
    ) -> Self {
        Self::Update {
            table: table.into(),
            predicate: predicate.into(),
            assignments,
            expected_count,
        }
    }

    pub fn restore(table: impl Into<String>, version: u64) -> Self {
        Self::Restore {
            table: table.into(),
            version,
        }
    }

    pub fn merge(
        table: impl Into<String>,
        batches: Vec<RecordBatch>,
        options: MergeOptions,
    ) -> Self {
        Self::Merge {
            table: table.into(),
            batches,
            options,
        }
    }

    pub fn add_columns(table: impl Into<String>, columns: Vec<NewColumn>) -> Self {
        Self::AddColumns {
            table: table.into(),
            columns,
        }
    }

    pub fn drop_columns(table: impl Into<String>, columns: Vec<String>) -> Self {
        Self::DropColumns {
            table: table.into(),
            columns,
        }
    }

    pub fn alter_columns(table: impl Into<String>, changes: Vec<ColumnChange>) -> Self {
        Self::AlterColumns {
            table: table.into(),
            changes,
        }
    }

    pub fn table(&self) -> &str {
        match self {
            Self::Append { table, .. }
            | Self::Delete { table, .. }
            | Self::Update { table, .. }
            | Self::Restore { table, .. }
            | Self::Merge { table, .. }
            | Self::AddColumns { table, .. }
            | Self::DropColumns { table, .. }
            | Self::AlterColumns { table, .. } => table,
        }
    }

    pub fn kind(&self) -> MutationKind {
        match self {
            Self::Append { .. } => MutationKind::Append,
            Self::Delete { .. } => MutationKind::Delete,
            Self::Update { .. } => MutationKind::Update,
            Self::Restore { .. } => MutationKind::Restore,
            Self::Merge { .. } => MutationKind::Merge,
            Self::AddColumns { .. } => MutationKind::AddColumns,
            Self::DropColumns { .. } => MutationKind::DropColumns,
            Self::AlterColumns { .. } => MutationKind::AlterColumns,
        }
    }

    /// The capability, beyond `Mutations`, that this intent needs.
    fn required_capability(&self) -> Option<CapabilityKind> {
        match self {
            Self::Merge { .. } => Some(CapabilityKind::MergeInsert),
            Self::AddColumns { .. } | Self::DropColumns { .. } | Self::AlterColumns { .. } => {
                Some(CapabilityKind::SchemaEvolution)
            }
            Self::Append { .. }
            | Self::Delete { .. }
            | Self::Update { .. }
            | Self::Restore { .. } => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MutationKind {
    Append,
    Delete,
    Update,
    Restore,
    Merge,
    AddColumns,
    DropColumns,
    AlterColumns,
}

/// Something the user must see before approving. Typed so the UI can localize it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MutationWarning {
    /// Lance does not enforce key uniqueness; the preview checked it at the observed head only.
    UniquenessNotEnforced { key_columns: Vec<String> },
    /// Source rows repeating an earlier key will be skipped.
    SourceDuplicatesSkipped { rows: u64 },
    /// New column values are computed and written for every existing row.
    BackfillWritesEveryRow,
    /// The column's data is rewritten (type change).
    ColumnRewritten { column: String },
    /// These indices cover a dropped or rewritten column and stop serving it.
    IndicesInvalidated {
        column: String,
        indices: Vec<String>,
    },
    /// Dropping is metadata-only; the bytes stay on disk until compaction and version cleanup.
    DroppedDataRetainedUntilCleanup { columns: Vec<String> },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalExpiry {
    ExpiresAfter(Duration),
    NonExpiring,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MutationPreviewOptions {
    pub sample_limit: usize,
    pub approval_expiry: ApprovalExpiry,
}

impl Default for MutationPreviewOptions {
    fn default() -> Self {
        Self {
            sample_limit: DEFAULT_MUTATION_SAMPLE_LIMIT,
            approval_expiry: ApprovalExpiry::ExpiresAfter(Duration::from_secs(300)),
        }
    }
}

impl MutationPreviewOptions {
    /// The same check a preview runs before touching the dataset, so callers can
    /// prove their options are accepted without opening one.
    pub fn validate(self) -> Result<()> {
        validate::validate_options(self)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct MutationSamples {
    pub before: Vec<RecordBatch>,
    pub after: Vec<RecordBatch>,
    pub truncated: bool,
}

#[derive(Debug, Clone)]
pub struct MutationPreview {
    preview_id: u64,
    pub intent: MutationIntent,
    pub operation_hash: String,
    pub target: MutationTarget,
    pub observed_head_version: u64,
    pub affected_rows: u64,
    pub samples: MutationSamples,
    pub expires_at: Option<DateTime<Utc>>,
    pub warnings: Vec<MutationWarning>,
    /// Exact key-match counts for merge previews.
    pub merge_counts: Option<MergePreviewCounts>,
}

pub type Preview = MutationPreview;

#[derive(Debug, Clone)]
pub struct ApprovedMutation {
    approval_id: u64,
    preview_id: u64,
    operation_hash: String,
    target: MutationTarget,
    observed_head_version: u64,
    expires_at: Option<DateTime<Utc>>,
}

impl ApprovedMutation {
    pub fn operation_hash(&self) -> &str {
        &self.operation_hash
    }

    pub fn target(&self) -> &MutationTarget {
        &self.target
    }

    pub fn observed_head_version(&self) -> u64 {
        self.observed_head_version
    }

    pub fn expires_at(&self) -> Option<DateTime<Utc>> {
        self.expires_at
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MutationOutcome {
    Committed,
    Restored,
}

#[derive(Debug, Clone)]
pub struct CommitReceipt {
    pub operation: MutationKind,
    pub operation_hash: String,
    pub target: MutationTarget,
    pub old_version: u64,
    pub new_version: u64,
    pub affected_rows: u64,
    pub outcome: MutationOutcome,
    pub restored_version: Option<u64>,
    pub committed_at: DateTime<Utc>,
}

#[derive(Default)]
pub(crate) struct MutationState {
    registry: Mutex<ApprovalRegistry>,
    commit_lock: tokio::sync::Mutex<()>,
    cleanup_plans: Mutex<crate::history::CleanupPlans>,
    audit: Mutex<Option<audit::WriteAuditContext>>,
}

impl MutationState {
    pub(crate) fn commit_lock(&self) -> &tokio::sync::Mutex<()> {
        &self.commit_lock
    }

    pub(crate) fn lock_cleanup_plans(
        &self,
    ) -> std::sync::MutexGuard<'_, crate::history::CleanupPlans> {
        self.cleanup_plans
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

#[derive(Default)]
struct ApprovalRegistry {
    previews: HashMap<u64, PreviewRecord>,
}

struct PreviewRecord {
    operation_hash: String,
    target: MutationTarget,
    observed_head_version: u64,
    expires_at: Option<DateTime<Utc>>,
    approval_id: Option<u64>,
    merge_expected: Option<(u64, u64)>,
}

struct CommitExecution {
    dataset: Dataset,
    affected_rows: u64,
    outcome: MutationOutcome,
    restored_version: Option<u64>,
}
