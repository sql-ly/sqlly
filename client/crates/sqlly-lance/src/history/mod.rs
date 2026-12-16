mod cleanup;
mod compare;
mod hash;
mod refs;
mod restore;
mod search_impact;
mod value;

use std::fmt;

pub(crate) use cleanup::CleanupPlans;
pub use cleanup::{
    CleanupBranchReference, CleanupCandidate, CleanupConfirmation, CleanupCounts, CleanupFile,
    CleanupPlan, CleanupReceipt, CleanupRequest, CleanupRetention, DEFAULT_CLEANUP_LISTED_FILES,
    HistoryLossNotice, MAX_CLEANUP_LISTED_FILES, ProtectedTag, ResolvedCleanupPolicy,
};
pub use compare::{compare_schemas, compare_versions};
pub use refs::{
    BranchInfo, BranchMergeSupport, CurrentRef, DatasetRefs, DisposableCopy, ExperimentTarget,
    LineageStep, MAIN_BRANCH, RefCheckout, RefSelector, TagInfo,
};
pub use restore::{execute_restore_rehearsal, prepare_restore_rehearsal};
pub use search_impact::{
    CorrelatedMovement, MAX_VERSION_SEARCH_K, MAX_VERSION_SEARCH_VERSIONS, RankMovement,
    RankMovementKind, RestoreSearchVerdict, RestoreSearchVerification, SearchChangeCorrelation,
    SearchResultDiff, VersionSearchHit, VersionSearchQuery, VersionSearchRequest,
    VersionSearchResult, VersionSearchRun, correlate_search_with_record_changes,
    diff_search_results, search_versions, verify_restore_search,
};
pub use value::HistoryValue;

use crate::{CommitReceipt, DataType, LanceError, MutationPreview};

pub const DEFAULT_HISTORY_ROW_BUDGET: u64 = 100_000;
pub const DEFAULT_HISTORY_DIFF_LIMIT: usize = 1_000;
pub const MAX_HISTORY_DIFF_LIMIT: usize = 100_000;

pub type HistoryResult<T> = std::result::Result<T, HistoryError>;

#[derive(Debug, thiserror::Error)]
pub enum HistoryError {
    #[error(transparent)]
    Lance(#[from] LanceError),
    #[error("invalid history request `{parameter}`: {reason}")]
    InvalidRequest {
        parameter: &'static str,
        reason: String,
    },
    #[error("history key column `{column}` at version {version} contains null")]
    NullKey { version: u64, column: String },
    #[error("history key {key} is duplicated at version {version}")]
    DuplicateKey { version: u64, key: HistoryKey },
    #[error(
        "history key column `{column}` has type {before} at version {before_version} but {after} at version {after_version}"
    )]
    KeyTypeMismatch {
        column: String,
        before_version: u64,
        after_version: u64,
        before: DataType,
        after: DataType,
    },
    #[error("restore target version {version} is not retained for table `{table}`")]
    TargetNotRetained { table: String, version: u64 },
    #[error(transparent)]
    RestoreGuard(#[from] RestoreGuardError),
    #[error(
        "restore committed as version {new_version}, but outcome verification failed; do not retry automatically: {reason}"
    )]
    CommittedRestoreVerificationFailed {
        new_version: u64,
        reason: String,
        receipt: Box<CommitReceipt>,
    },
}

impl HistoryError {
    pub(crate) fn invalid(parameter: &'static str, reason: impl Into<String>) -> Self {
        Self::InvalidRequest {
            parameter,
            reason: reason.into(),
        }
    }

    pub(crate) fn arrow(operation: &'static str, source: arrow::error::ArrowError) -> Self {
        Self::Lance(LanceError::Arrow { operation, source })
    }

    pub(crate) fn committed_verification(
        receipt: CommitReceipt,
        reason: impl Into<String>,
    ) -> Self {
        Self::CommittedRestoreVerificationFailed {
            new_version: receipt.new_version,
            reason: reason.into(),
            receipt: Box::new(receipt),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryCompareMode {
    Bounded,
    Full,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryCompareOptions {
    pub mode: HistoryCompareMode,
    pub row_budget: u64,
    pub diff_limit: usize,
    pub filter: Option<String>,
    pub include_unchanged: bool,
}

impl Default for HistoryCompareOptions {
    fn default() -> Self {
        Self {
            mode: HistoryCompareMode::Bounded,
            row_budget: DEFAULT_HISTORY_ROW_BUDGET,
            diff_limit: DEFAULT_HISTORY_DIFF_LIMIT,
            filter: None,
            include_unchanged: false,
        }
    }
}

impl HistoryCompareOptions {
    pub fn full(row_budget: u64) -> Self {
        Self {
            mode: HistoryCompareMode::Full,
            row_budget,
            ..Self::default()
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryCompareRequest {
    pub table: String,
    pub before_version: u64,
    pub after_version: u64,
    pub key_columns: Vec<String>,
    pub options: HistoryCompareOptions,
}

impl HistoryCompareRequest {
    pub fn new(
        table: impl Into<String>,
        before_version: u64,
        after_version: u64,
        key_columns: Vec<String>,
    ) -> Self {
        Self {
            table: table.into(),
            before_version,
            after_version,
            key_columns,
            options: HistoryCompareOptions::default(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryComparisonStatus {
    Complete,
    Partial,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryChange {
    Added,
    Removed,
    Changed,
    Unchanged,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HistoryDiffCounts {
    pub added: u64,
    pub removed: u64,
    pub changed: u64,
    pub unchanged: u64,
}

impl HistoryDiffCounts {
    pub fn matched(&self) -> u64 {
        self.changed + self.unchanged
    }

    pub fn total(&self) -> u64 {
        self.added + self.removed + self.changed + self.unchanged
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct HistoryKey {
    pub values: Vec<HistoryValue>,
}

impl fmt::Display for HistoryKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, value) in self.values.iter().enumerate() {
            if index != 0 {
                f.write_str(", ")?;
            }
            write!(f, "{value}")?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HistoryRecord {
    pub values: std::collections::BTreeMap<String, HistoryValue>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryFieldChange {
    pub column: String,
    pub change: HistoryChange,
    pub before: Option<HistoryValue>,
    pub after: Option<HistoryValue>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryRecordDiff {
    pub key: HistoryKey,
    pub change: HistoryChange,
    pub before: Option<HistoryRecord>,
    pub after: Option<HistoryRecord>,
    pub fields: Vec<HistoryFieldChange>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistorySchemaField {
    pub data_type: DataType,
    pub nullable: bool,
    pub metadata: std::collections::BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistorySchemaFieldDiff {
    pub path: String,
    pub change: HistoryChange,
    pub before: Option<HistorySchemaField>,
    pub after: Option<HistorySchemaField>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryMetadataDiff {
    pub key: String,
    pub before: Option<String>,
    pub after: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistorySchemaDiff {
    pub fields: Vec<HistorySchemaFieldDiff>,
    pub metadata: Vec<HistoryMetadataDiff>,
}

impl HistorySchemaDiff {
    pub fn is_unchanged(&self) -> bool {
        self.metadata.is_empty()
            && self
                .fields
                .iter()
                .all(|field| field.change == HistoryChange::Unchanged)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct HistoryComparison {
    pub table: String,
    pub before_version: u64,
    pub after_version: u64,
    pub key_columns: Vec<String>,
    pub mode: HistoryCompareMode,
    pub row_budget: u64,
    pub filter: Option<String>,
    pub status: HistoryComparisonStatus,
    pub before_budget_exceeded: bool,
    pub after_budget_exceeded: bool,
    pub before_rows: u64,
    pub after_rows: u64,
    pub counts: HistoryDiffCounts,
    pub schema: HistorySchemaDiff,
    pub records: Vec<HistoryRecordDiff>,
    pub records_truncated: bool,
}

impl HistoryComparison {
    pub fn is_complete(&self) -> bool {
        self.status == HistoryComparisonStatus::Complete
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CorrelationOnly {
    CorrelationNotCausation,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetrievalRegressionCorrelation {
    pub interpretation: CorrelationOnly,
    pub comparison_status: HistoryComparisonStatus,
    pub records_truncated: bool,
    pub overlapping_keys: Vec<HistoryKey>,
}

/// Intersects emitted changed keys with retrieval regression IDs without implying causation.
///
/// Partial comparison coverage and truncated record output are carried into the result so callers
/// cannot present this intersection as a complete regression explanation.
pub fn correlate_retrieval_regressions(
    comparison: &HistoryComparison,
    regression_keys: &[HistoryKey],
) -> RetrievalRegressionCorrelation {
    let regressions = regression_keys
        .iter()
        .cloned()
        .collect::<std::collections::BTreeSet<_>>();
    let mut overlapping_keys = comparison
        .records
        .iter()
        .filter(|record| {
            record.change != HistoryChange::Unchanged && regressions.contains(&record.key)
        })
        .map(|record| record.key.clone())
        .collect::<Vec<_>>();
    overlapping_keys.sort();
    overlapping_keys.dedup();
    RetrievalRegressionCorrelation {
        interpretation: CorrelationOnly::CorrelationNotCausation,
        comparison_status: comparison.status,
        records_truncated: comparison.records_truncated,
        overlapping_keys,
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct RestoreRehearsalRequest {
    pub table: String,
    pub target_version: u64,
    pub key_columns: Vec<String>,
    pub compare: HistoryCompareOptions,
    pub pre_restore_ref: Option<String>,
    /// Tag the current head with this name immediately before restoring. The restore is not
    /// attempted if the tag cannot be created.
    pub capture_pre_restore_tag: Option<String>,
    pub allow_without_pre_restore_ref: bool,
    pub mutation_preview: crate::MutationPreviewOptions,
}

impl RestoreRehearsalRequest {
    pub fn new(table: impl Into<String>, target_version: u64, key_columns: Vec<String>) -> Self {
        Self {
            table: table.into(),
            target_version,
            key_columns,
            compare: HistoryCompareOptions::default(),
            pre_restore_ref: None,
            capture_pre_restore_tag: None,
            allow_without_pre_restore_ref: false,
            mutation_preview: crate::MutationPreviewOptions::default(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestoreRehearsalWarning {
    PreRestoreReferenceUnavailable { head_version: u64 },
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RestoreGuardError {
    #[error(
        "restore rehearsal requires a complete preview delta; rerun with a sufficient full-compare budget"
    )]
    IncompletePreviewDelta,
    #[error("restore rehearsal observed head {expected}, but current head is {actual}")]
    StaleHead { expected: u64, actual: u64 },
    #[error("restore target version {version} is no longer retained")]
    TargetNotRetained { version: u64 },
    #[error(
        "no pre-restore reference is available for head {head_version}; provide one or explicitly acknowledge its absence"
    )]
    PreRestoreReferenceUnavailable { head_version: u64 },
}

#[derive(Debug, Clone)]
pub struct RestoreRehearsal {
    pub preview_delta: HistoryComparison,
    pub mutation_preview: MutationPreview,
    pub target_retained: bool,
    pub pre_restore_ref: Option<String>,
    pub allow_without_pre_restore_ref: bool,
    capture_tag: Option<String>,
    key_columns: Vec<String>,
    compare: HistoryCompareOptions,
}

impl RestoreRehearsal {
    pub fn table(&self) -> &str {
        &self.preview_delta.table
    }

    pub fn target_version(&self) -> u64 {
        self.preview_delta.after_version
    }

    pub fn observed_head_version(&self) -> u64 {
        self.mutation_preview.observed_head_version
    }

    /// The tag that will be created at the observed head right before restoring.
    pub fn pre_restore_tag(&self) -> Option<&str> {
        self.capture_tag.as_deref()
    }

    pub fn warnings(&self) -> Vec<RestoreRehearsalWarning> {
        if self.pre_restore_ref.is_some() || self.capture_tag.is_some() {
            Vec::new()
        } else {
            vec![RestoreRehearsalWarning::PreRestoreReferenceUnavailable {
                head_version: self.observed_head_version(),
            }]
        }
    }

    pub fn guard(
        &self,
        current_head_version: u64,
        target_still_retained: bool,
    ) -> Result<(), RestoreGuardError> {
        if !self.preview_delta.is_complete() {
            return Err(RestoreGuardError::IncompletePreviewDelta);
        }
        let observed = self.observed_head_version();
        if self.preview_delta.before_version != observed {
            return Err(RestoreGuardError::StaleHead {
                expected: self.preview_delta.before_version,
                actual: observed,
            });
        }
        if current_head_version != observed {
            return Err(RestoreGuardError::StaleHead {
                expected: observed,
                actual: current_head_version,
            });
        }
        if !self.target_retained || !target_still_retained {
            return Err(RestoreGuardError::TargetNotRetained {
                version: self.target_version(),
            });
        }
        if self.pre_restore_ref.is_none()
            && self.capture_tag.is_none()
            && !self.allow_without_pre_restore_ref
        {
            return Err(RestoreGuardError::PreRestoreReferenceUnavailable {
                head_version: observed,
            });
        }
        Ok(())
    }
}

#[derive(Debug)]
pub struct RestoreExecution {
    pub receipt: CommitReceipt,
    pub resulting_head_version: u64,
    pub verification: HistoryComparison,
}
