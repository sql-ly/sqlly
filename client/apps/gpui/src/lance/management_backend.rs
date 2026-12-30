use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use sqlly_core::{ConnectionProfile, DatabaseType, DisplayMessage, ResultColumn};
use sqlly_lance::history::{
    self, HistoryCompareOptions, HistoryComparison, HistoryError, RestoreRehearsal,
    RestoreRehearsalRequest,
};
use sqlly_lance::mutation::audit::{JsonlAuditLog, WriteAuditContext, WriteAuditSink};
use sqlly_lance::mutation::{
    CommitReceipt, MutationIntent, MutationPreview, MutationPreviewOptions,
};
use sqlly_lance::transfer::ExportScope;
use sqlly_lance::{CancellationToken, ConnectionKind, LanceAdapter, LanceError, RecordBatch};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManagementError {
    Cancelled,
    PermissionDenied(String),
    InvalidInput(String),
    StaleHead {
        expected: u64,
        actual: u64,
    },
    ExpectedRowCount {
        expected: u64,
        actual: u64,
    },
    ApprovalExpired(String),
    InvalidApproval(String),
    OutcomeUnknown {
        operation_hash: String,
        old_version: u64,
        new_version: Option<u64>,
        /// Raw backend text, or a catalog message when SQLLY itself detected
        /// the mismatch.
        reason: Box<DisplayMessage>,
    },
    Unsupported(String),
    Failed(String),
    /// A failure SQLLY detected itself (a receipt or review that no longer
    /// matches, an unacknowledged import risk). Carried as a catalog message
    /// so it renders in the UI language; `class` picks the error framing.
    Detected {
        class: DetectedClass,
        message: Box<DisplayMessage>,
    },
}

/// How a [`ManagementError::Detected`] failure is framed and classified.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetectedClass {
    PermissionDenied,
    InvalidInput,
    InvalidApproval,
    Unsupported,
    Failed,
}

/// The error text the UI shows. Local Arrow and JSON failures carry the
/// writer's own reason in `source()` (for example which column type a CSV
/// writer refused); without it the user only sees "Arrow failed while
/// attempting to write CSV export". Other variants already name their cause
/// or may carry remote details that are redacted elsewhere.
fn lance_error_message(error: &LanceError) -> String {
    match error {
        LanceError::Arrow { source, .. } => format!("{error}: {source}"),
        LanceError::Json { source, .. } => format!("{error}: {source}"),
        LanceError::Parquet { source, .. } => format!("{error}: {source}"),
        _ => error.to_string(),
    }
}

impl ManagementError {
    pub fn failed(message: impl Into<String>) -> Self {
        Self::Failed(message.into())
    }

    pub fn unsupported(message: impl Into<String>) -> Self {
        Self::Unsupported(message.into())
    }

    pub fn invalid_input(message: impl Into<String>) -> Self {
        Self::InvalidInput(message.into())
    }

    /// A SQLLY-detected failure whose text is the catalog entry `key`. Safe
    /// to build on any thread; the UI resolves the language at render time.
    pub fn detected(class: DetectedClass, key: &'static str) -> Self {
        Self::detected_message(class, crate::localization::deferred_text(key))
    }

    /// A SQLLY-detected failure carrying a pre-built deferred `DisplayMessage`
    /// (for parameterized catalog entries). Safe to build on any thread.
    pub fn detected_message(class: DetectedClass, message: DisplayMessage) -> Self {
        Self::Detected {
            class,
            message: Box::new(message),
        }
    }

    pub fn is_outcome_unknown(&self) -> bool {
        matches!(self, Self::OutcomeUnknown { .. })
    }

    pub fn from_lance(error: LanceError) -> Self {
        let message = lance_error_message(&error);
        match error {
            LanceError::Cancelled => Self::Cancelled,
            LanceError::MutationPermissionDenied { .. } | LanceError::PermissionDenied { .. } => {
                Self::PermissionDenied(message)
            }
            LanceError::Io { source, .. }
                if source.kind() == std::io::ErrorKind::PermissionDenied =>
            {
                Self::PermissionDenied(message)
            }
            LanceError::InvalidInput { .. } => Self::InvalidInput(message),
            LanceError::StaleHead { expected, actual } => Self::StaleHead { expected, actual },
            LanceError::ExpectedRowCount { expected, actual } => {
                Self::ExpectedRowCount { expected, actual }
            }
            LanceError::ApprovalExpired { .. } => Self::ApprovalExpired(message),
            LanceError::InvalidApproval { .. } => Self::InvalidApproval(message),
            LanceError::MutationOutcomeUnknown {
                operation_hash,
                old_version,
                new_version,
                reason,
            } => Self::OutcomeUnknown {
                operation_hash,
                old_version,
                new_version,
                reason: Box::new(DisplayMessage::raw(reason)),
            },
            LanceError::UnsupportedOperation { .. } | LanceError::ServerManaged { .. } => {
                Self::Unsupported(message)
            }
            _ => Self::Failed(message),
        }
    }

    /// Classifies a failure from the engines' Lance connection path.
    pub fn from_studio(error: sqlly_core::StudioError) -> Self {
        use sqlly_core::StudioError;
        let message = error.to_string();
        match error {
            StudioError::QueryCancelled => Self::Cancelled,
            StudioError::PermissionDenied(_) | StudioError::PermissionDeniedMessage(_) => {
                Self::PermissionDenied(message)
            }
            StudioError::InvalidProfile(_)
            | StudioError::InvalidProfileMessage(_)
            | StudioError::InvalidInput(_)
            | StudioError::InvalidInputMessage(_) => Self::InvalidInput(message),
            StudioError::CapabilityNotSupported(_)
            | StudioError::CapabilityNotSupportedMessage(_)
            | StudioError::NotImplemented(_) => Self::Unsupported(message),
            _ => Self::Failed(message),
        }
    }
}

pub type ManagementResult<T> = Result<T, ManagementError>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperationConfirmation {
    pub operation_hash: String,
    pub one_time_approved: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestorePreviewRequest {
    pub table: String,
    pub base_version: u64,
    pub target_version: u64,
    pub key_columns: Vec<String>,
    pub row_budget: u64,
    pub sample_limit: usize,
    /// Tag the current head with this name right before restoring; the
    /// restore is not attempted when the tag cannot be created.
    pub pre_restore_tag: Option<String>,
}

/// A restore rehearsal: the approvable restore plus the keyed change set it
/// would apply (current head on the before side, the restored version after).
#[derive(Debug, Clone)]
pub struct RestorePreview {
    pub preview: MutationPreview,
    pub delta: HistoryComparison,
}

#[async_trait::async_trait]
pub trait LanceMutationBackend: Send + Sync + 'static {
    async fn preview(
        &self,
        intent: MutationIntent,
        sample_limit: usize,
        cancellation: CancellationToken,
    ) -> ManagementResult<MutationPreview>;

    async fn preview_restore(
        &self,
        request: RestorePreviewRequest,
        cancellation: CancellationToken,
    ) -> ManagementResult<RestorePreview>;

    async fn commit(
        &self,
        preview: MutationPreview,
        confirmation: OperationConfirmation,
        cancellation: CancellationToken,
    ) -> ManagementResult<CommitReceipt>;

    async fn commit_restore(
        &self,
        preview: MutationPreview,
        confirmation: OperationConfirmation,
        cancellation: CancellationToken,
    ) -> ManagementResult<CommitReceipt>;
}

pub struct NativeLanceMutationBackend {
    profile: ConnectionProfile,
    adapter: tokio::sync::Mutex<Option<LanceAdapter>>,
    restore_rehearsals: tokio::sync::Mutex<BTreeMap<String, RestoreRehearsal>>,
}

impl NativeLanceMutationBackend {
    pub fn new(profile: ConnectionProfile) -> Self {
        Self {
            profile,
            adapter: tokio::sync::Mutex::new(None),
            restore_rehearsals: tokio::sync::Mutex::new(BTreeMap::new()),
        }
    }

    async fn adapter(&self, cancellation: &CancellationToken) -> ManagementResult<LanceAdapter> {
        cached_writable_adapter(&self.adapter, &self.profile, cancellation).await
    }
}

/// The adapter kind for a Lance or LanceDB profile; any other engine is
/// rejected.
pub(crate) fn connection_kind(profile: &ConnectionProfile) -> ManagementResult<ConnectionKind> {
    match profile.database_type {
        DatabaseType::Lance => Ok(ConnectionKind::RawLance),
        DatabaseType::LanceDb => Ok(ConnectionKind::EmbeddedLanceDb),
        _ => Err(ManagementError::detected(
            DetectedClass::InvalidInput,
            "lance.management.error_not_lance_profile",
        )),
    }
}

/// Opens `profile` read-only for a panel. Cloud profiles (object stores and
/// managed LanceDB) go through the engines' connection path, which resolves
/// their sign-in; local profiles open their directory directly.
pub(crate) async fn open_read_adapter(
    profile: &ConnectionProfile,
    cancellation: &CancellationToken,
) -> ManagementResult<LanceAdapter> {
    if cancellation.is_cancelled() {
        return Err(ManagementError::Cancelled);
    }
    if profile.is_lance_remote() {
        let client = sqlly_engines::lance::open_client_cancellable(profile, cancellation.clone())
            .await
            .map_err(ManagementError::from_studio)?;
        return Ok(client.adapter().clone());
    }
    let kind = connection_kind(profile)?;
    LanceAdapter::open_with_kind(&profile.server, kind, cancellation)
        .await
        .map_err(ManagementError::from_lance)
}

/// Opens `profile` for writing after the profile's own write checks. A
/// read-only profile is a permission error; any other failed check (a
/// missing directory, say) is invalid input.
pub(crate) async fn open_writable_adapter(
    profile: &ConnectionProfile,
    cancellation: &CancellationToken,
) -> ManagementResult<LanceAdapter> {
    if cancellation.is_cancelled() {
        return Err(ManagementError::Cancelled);
    }
    let kind = connection_kind(profile)?;
    if !profile.block_all_but_select
        && let Some(reason) = crate::mutation_review::direct_write_refusal(profile)
    {
        return Err(ManagementError::PermissionDenied(reason));
    }
    let validation = profile.validate_lance_local_writable();
    if !validation.is_empty() {
        if profile.selects_only() || profile.enforce_read_only {
            return Err(ManagementError::PermissionDenied(validation.join("; ")));
        }
        return Err(ManagementError::InvalidInput(validation.join("; ")));
    }
    let opened = LanceAdapter::open_writable_with_kind(
        &profile.server,
        kind,
        !profile.selects_only(),
        cancellation,
    )
    .await
    .map_err(ManagementError::from_lance)?;
    if cancellation.is_cancelled() {
        return Err(ManagementError::Cancelled);
    }
    opened.set_write_audit(WriteAuditContext {
        profile_id: Some(profile.id.0.to_string()),
        sink: write_audit_log(),
    });
    Ok(opened)
}

/// Where approved Lance writes are recorded: `<data dir>/SQLLY/lance/
/// write-audit.jsonl`, rotated at 2 MiB with four older files kept.
/// `SQLLY_LANCE_AUDIT_DIR` overrides the folder; test builds use a
/// per-process temp folder so no test writes into the real trail.
pub(crate) fn write_audit_path() -> PathBuf {
    let dir = match std::env::var_os("SQLLY_LANCE_AUDIT_DIR").filter(|dir| !dir.is_empty()) {
        Some(dir) => PathBuf::from(dir),
        None if cfg!(test) => {
            std::env::temp_dir().join(format!("sqlly-test-lance-audit-{}", std::process::id()))
        }
        None => dirs::data_dir()
            .unwrap_or_else(std::env::temp_dir)
            .join("SQLLY")
            .join("lance"),
    };
    dir.join("write-audit.jsonl")
}

fn write_audit_log() -> Arc<dyn WriteAuditSink> {
    static LOG: std::sync::OnceLock<Arc<JsonlAuditLog>> = std::sync::OnceLock::new();
    LOG.get_or_init(|| Arc::new(JsonlAuditLog::new(write_audit_path())))
        .clone()
}

/// Sends writes from adapters SQLLY opens outside [`open_writable_adapter`]
/// (ingestion runs, Index Lab candidate builds) to the same trail.
pub(crate) fn install_default_write_audit() {
    static INSTALLED: std::sync::Once = std::sync::Once::new();
    INSTALLED
        .call_once(|| sqlly_lance::mutation::audit::set_default_write_audit(write_audit_log()));
}

/// [`open_read_adapter`] behind a per-backend cache: the first caller
/// opens the adapter, later callers share it.
pub(crate) async fn cached_read_adapter(
    slot: &tokio::sync::Mutex<Option<LanceAdapter>>,
    profile: &ConnectionProfile,
    cancellation: &CancellationToken,
) -> ManagementResult<LanceAdapter> {
    if cancellation.is_cancelled() {
        return Err(ManagementError::Cancelled);
    }
    let mut slot = slot.lock().await;
    if let Some(adapter) = slot.as_ref() {
        return Ok(adapter.clone());
    }
    let opened = open_read_adapter(profile, cancellation).await?;
    *slot = Some(opened.clone());
    Ok(opened)
}

/// [`open_writable_adapter`] behind a per-backend cache: the first caller
/// opens the adapter, later callers share it.
pub(crate) async fn cached_writable_adapter(
    slot: &tokio::sync::Mutex<Option<LanceAdapter>>,
    profile: &ConnectionProfile,
    cancellation: &CancellationToken,
) -> ManagementResult<LanceAdapter> {
    if cancellation.is_cancelled() {
        return Err(ManagementError::Cancelled);
    }
    // The connection may have been protected since the adapter was opened.
    if !profile.block_all_but_select
        && let Some(reason) = crate::mutation_review::direct_write_refusal(profile)
    {
        return Err(ManagementError::PermissionDenied(reason));
    }
    let mut slot = slot.lock().await;
    if let Some(adapter) = slot.as_ref() {
        return Ok(adapter.clone());
    }
    let opened = open_writable_adapter(profile, cancellation).await?;
    *slot = Some(opened.clone());
    Ok(opened)
}

#[async_trait::async_trait]
impl LanceMutationBackend for NativeLanceMutationBackend {
    async fn preview(
        &self,
        intent: MutationIntent,
        sample_limit: usize,
        cancellation: CancellationToken,
    ) -> ManagementResult<MutationPreview> {
        if matches!(&intent, MutationIntent::Restore { .. }) {
            return Err(ManagementError::detected(
                DetectedClass::InvalidApproval,
                "lance.management.error_restore_preview_requires_keys",
            ));
        }
        let adapter = self.adapter(&cancellation).await?;
        adapter
            .preview_mutation_with_options(
                intent,
                mutation_preview_options(sample_limit),
                &cancellation,
            )
            .await
            .map_err(ManagementError::from_lance)
    }

    async fn preview_restore(
        &self,
        request: RestorePreviewRequest,
        cancellation: CancellationToken,
    ) -> ManagementResult<RestorePreview> {
        let adapter = self.adapter(&cancellation).await?;
        let mut rehearsal_request = RestoreRehearsalRequest::new(
            request.table,
            request.target_version,
            request.key_columns,
        );
        rehearsal_request.compare = HistoryCompareOptions::full(request.row_budget);
        rehearsal_request.allow_without_pre_restore_ref = true;
        rehearsal_request.capture_pre_restore_tag = request.pre_restore_tag;
        rehearsal_request.mutation_preview = mutation_preview_options(request.sample_limit);
        let rehearsal =
            history::prepare_restore_rehearsal(&adapter, rehearsal_request, cancellation)
                .await
                .map_err(history_error)?;
        if rehearsal.observed_head_version() != request.base_version
            || rehearsal.preview_delta.before_version != request.base_version
        {
            return Err(ManagementError::StaleHead {
                expected: request.base_version,
                actual: rehearsal.observed_head_version(),
            });
        }
        if !rehearsal.preview_delta.is_complete() {
            return Err(ManagementError::detected_message(
                DetectedClass::InvalidInput,
                crate::localization::deferred(
                    "lance.management.error_restore_budget_exceeded",
                    &[("budget", rehearsal.preview_delta.row_budget.to_string())],
                ),
            ));
        }
        let preview = RestorePreview {
            preview: rehearsal.mutation_preview.clone(),
            delta: rehearsal.preview_delta.clone(),
        };
        let mut rehearsals = self.restore_rehearsals.lock().await;
        rehearsals.clear();
        rehearsals.insert(preview.preview.operation_hash.clone(), rehearsal);
        drop(rehearsals);
        Ok(preview)
    }

    async fn commit(
        &self,
        preview: MutationPreview,
        confirmation: OperationConfirmation,
        cancellation: CancellationToken,
    ) -> ManagementResult<CommitReceipt> {
        if matches!(&preview.intent, MutationIntent::Restore { .. }) {
            return Err(ManagementError::detected(
                DetectedClass::InvalidApproval,
                "lance.management.error_restore_commit_requires_rehearsal",
            ));
        }
        validate_confirmation(&preview, &confirmation)?;
        let adapter = self.adapter(&cancellation).await?;
        let approval = adapter
            .approve_mutation(&preview)
            .map_err(ManagementError::from_lance)?;
        adapter
            .commit_mutation(approval, preview.intent.clone(), &cancellation)
            .await
            .map_err(ManagementError::from_lance)
    }

    async fn commit_restore(
        &self,
        preview: MutationPreview,
        confirmation: OperationConfirmation,
        cancellation: CancellationToken,
    ) -> ManagementResult<CommitReceipt> {
        validate_confirmation(&preview, &confirmation)?;
        let rehearsal = self
            .restore_rehearsals
            .lock()
            .await
            .remove(&preview.operation_hash)
            .ok_or_else(|| {
                ManagementError::detected(
                    DetectedClass::InvalidApproval,
                    "lance.management.error_restore_rehearsal_consumed",
                )
            })?;
        let rehearsal_matches = rehearsal.mutation_preview.intent == preview.intent
            && rehearsal.mutation_preview.target == preview.target
            && rehearsal.mutation_preview.observed_head_version == preview.observed_head_version
            && rehearsal.mutation_preview.affected_rows == preview.affected_rows;
        if !rehearsal_matches {
            return Err(ManagementError::detected(
                DetectedClass::InvalidApproval,
                "lance.management.error_restore_preview_mismatch",
            ));
        }
        let adapter = self.adapter(&cancellation).await?;
        let execution = history::execute_restore_rehearsal(&adapter, rehearsal, cancellation)
            .await
            .map_err(history_error)?;
        verified_restore_receipt(execution)
    }
}

pub(crate) fn mutation_preview_options(sample_limit: usize) -> MutationPreviewOptions {
    MutationPreviewOptions {
        sample_limit,
        approval_expiry: sqlly_lance::mutation::ApprovalExpiry::ExpiresAfter(Duration::from_secs(
            300,
        )),
    }
}

fn validate_confirmation(
    preview: &MutationPreview,
    confirmation: &OperationConfirmation,
) -> ManagementResult<()> {
    if !confirmation.one_time_approved {
        return Err(ManagementError::detected(
            DetectedClass::InvalidApproval,
            "lance.management.error_approval_not_recorded",
        ));
    }
    if confirmation.operation_hash.trim() != preview.operation_hash {
        return Err(ManagementError::detected(
            DetectedClass::InvalidApproval,
            "lance.management.error_confirmation_hash_mismatch",
        ));
    }
    Ok(())
}

fn verified_restore_receipt(
    execution: history::RestoreExecution,
) -> ManagementResult<CommitReceipt> {
    let receipt = execution.receipt;
    let verification = &execution.verification;
    let verified = execution.resulting_head_version == receipt.new_version
        && receipt.operation == sqlly_lance::mutation::MutationKind::Restore
        && receipt.outcome == sqlly_lance::mutation::MutationOutcome::Restored
        && receipt.new_version > receipt.old_version
        && receipt.restored_version == Some(verification.before_version)
        && verification.after_version == receipt.new_version
        && verification.is_complete()
        && verification.counts.added == 0
        && verification.counts.removed == 0
        && verification.counts.changed == 0
        && verification.schema.is_unchanged();
    if !verified {
        return Err(ManagementError::OutcomeUnknown {
            operation_hash: receipt.operation_hash,
            old_version: receipt.old_version,
            new_version: Some(receipt.new_version),
            reason: Box::new(crate::localization::deferred_text(
                "lance.management.error_restore_verification_failed",
            )),
        });
    }
    Ok(receipt)
}

pub(crate) fn history_error(error: HistoryError) -> ManagementError {
    match error {
        HistoryError::Lance(error) => ManagementError::from_lance(error),
        HistoryError::RestoreGuard(history::RestoreGuardError::StaleHead { expected, actual }) => {
            ManagementError::StaleHead { expected, actual }
        }
        HistoryError::CommittedRestoreVerificationFailed {
            new_version,
            reason,
            receipt,
        } => ManagementError::OutcomeUnknown {
            operation_hash: receipt.operation_hash.clone(),
            old_version: receipt.old_version,
            new_version: Some(new_version),
            reason: Box::new(DisplayMessage::raw(reason)),
        },
        other => ManagementError::failed(other.to_string()),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportFormat {
    Csv,
    Json,
    Parquet,
    ArrowIpc,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportFormat {
    Csv,
    Json,
    Parquet,
    ArrowIpc,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnMapping {
    pub source: String,
    pub target: String,
}

/// Where an import reads rows from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImportSource {
    File {
        path: PathBuf,
        format: ImportFormat,
    },
    /// The rows of one read-only query on a SQLLY relational connection.
    Query(Box<QueryImportSource>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryImportSource {
    /// The saved connection to read; it is always run read-only.
    pub profile: ConnectionProfile,
    pub sql: String,
    /// The import fails, writing nothing, when the query returns more rows.
    pub max_rows: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportReviewRequest {
    pub source: ImportSource,
    pub target_table: String,
    pub mapping: Vec<ColumnMapping>,
    pub reject_limit: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MappingStatus {
    Mapped,
    Skipped,
    MissingSource,
    MissingTarget,
    TypeMismatch,
    Lossy,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewedColumnMapping {
    pub source: String,
    pub target: Option<String>,
    pub source_type: Option<String>,
    pub target_type: Option<String>,
    pub status: MappingStatus,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportReject {
    pub row_number: Option<u64>,
    pub column: Option<String>,
    pub value: Option<String>,
    pub reason: String,
}

#[derive(Debug, Clone)]
pub struct ImportReview {
    pub review_id: String,
    pub request: ImportReviewRequest,
    pub source_schema: Vec<ResultColumn>,
    pub target_schema: Vec<ResultColumn>,
    pub mapping: Vec<ReviewedColumnMapping>,
    pub rejects: Vec<ImportReject>,
    pub total_rows: Option<u64>,
    pub accepted_rows: Option<u64>,
    pub rejected_rows: Option<u64>,
    pub rejects_truncated: bool,
    pub lossy_csv: bool,
    /// Deferred warnings resolved on the UI thread in the active language.
    pub warnings: Vec<DisplayMessage>,
}

impl ImportReview {
    pub fn has_blocking_mapping(&self) -> bool {
        self.mapping.iter().any(|mapping| {
            matches!(
                mapping.status,
                MappingStatus::MissingSource
                    | MappingStatus::MissingTarget
                    | MappingStatus::TypeMismatch
            )
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImportPreparationOptions {
    pub accept_lossy_csv: bool,
    pub accept_rejects: bool,
}

#[derive(Debug, Clone)]
pub struct PreparedImport {
    pub review_id: String,
    pub batches: Vec<RecordBatch>,
    pub accepted_rows: u64,
    pub rejected_rows: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportRequest {
    pub table: String,
    pub version: Option<u64>,
    /// The whole table, a filtered subset, selected rows or a query.
    pub scope: ExportScope,
    pub destination: PathBuf,
    pub format: ExportFormat,
    pub overwrite: bool,
    /// Keep search score columns (`_distance`, `_score`,
    /// `_relevance_score`) in the output.
    pub include_score_fields: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportReceipt {
    pub table: String,
    pub format: ExportFormat,
    pub destination: PathBuf,
    pub resolved_version: u64,
    pub rows_written: u64,
    pub bytes_written: Option<u64>,
    /// Score columns left out because the request excluded them.
    pub omitted_columns: Vec<String>,
    /// The writer reported the CSV fidelity warning (nulls vs empty strings,
    /// nested, binary and vector values).
    pub lossy_csv: bool,
    /// Other writer warnings, as reported.
    pub warnings: Vec<String>,
}

/// Latest transfer progress written by a background import/export task and
/// polled on the UI thread.
pub type TransferProgressCell =
    Arc<std::sync::Mutex<Option<sqlly_lance::transfer::TransferProgress>>>;

#[async_trait::async_trait]
pub trait LanceTransferBackend: Send + Sync + 'static {
    async fn review_import(
        &self,
        request: ImportReviewRequest,
        cancellation: CancellationToken,
    ) -> ManagementResult<ImportReview>;

    async fn review_import_with_progress(
        &self,
        request: ImportReviewRequest,
        _progress: Option<TransferProgressCell>,
        cancellation: CancellationToken,
    ) -> ManagementResult<ImportReview> {
        self.review_import(request, cancellation).await
    }

    async fn prepare_import(
        &self,
        review: ImportReview,
        options: ImportPreparationOptions,
        cancellation: CancellationToken,
    ) -> ManagementResult<PreparedImport>;

    async fn export(
        &self,
        request: ExportRequest,
        cancellation: CancellationToken,
    ) -> ManagementResult<ExportReceipt>;

    async fn export_with_progress(
        &self,
        request: ExportRequest,
        _progress: Option<TransferProgressCell>,
        cancellation: CancellationToken,
    ) -> ManagementResult<ExportReceipt> {
        self.export(request, cancellation).await
    }

    /// Drops any retained planned imports when the panel invalidates or shuts
    /// down so buffered Arrow batches are not held unnecessarily.
    fn clear_pending_plans(&self) {}

    /// The table's columns at `version` (latest when `None`), read-only.
    /// Used for input hints, so callers ignore failures.
    async fn table_columns(
        &self,
        table: &str,
        version: Option<u64>,
        cancellation: CancellationToken,
    ) -> ManagementResult<Vec<ResultColumn>>;
}

pub type SharedMutationBackend = Arc<dyn LanceMutationBackend>;
pub type SharedTransferBackend = Arc<dyn LanceTransferBackend>;

#[cfg(test)]
#[path = "management_backend_tests.rs"]
mod tests;
