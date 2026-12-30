use std::collections::BTreeMap;

use sqlly_core::ConnectionProfile;
use sqlly_lance::RecordBatch;
use sqlly_lance::mutation::{MutationIntent, MutationKind};

use super::management::evolution_model::{self, MergeDraft};

/// The operations the Change rows form offers, in the order of its picker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MutationFormKind {
    Update,
    Append,
    Delete,
    /// Keyed upsert of reviewed import rows.
    Merge,
    AddColumns,
    DropColumns,
    AlterColumns,
    /// A catalog action, checked against the engine and never committed
    /// from this form: every current backend reports it as unsupported.
    RenameTable,
}

impl MutationFormKind {
    pub const ALL: [Self; 8] = [
        Self::Update,
        Self::Append,
        Self::Delete,
        Self::Merge,
        Self::AddColumns,
        Self::DropColumns,
        Self::AlterColumns,
        Self::RenameTable,
    ];

    pub fn index(self) -> usize {
        Self::ALL
            .iter()
            .position(|kind| *kind == self)
            .expect("every kind is listed")
    }

    pub fn at(index: usize) -> Option<Self> {
        Self::ALL.get(index).copied()
    }

    /// Update and delete select rows with a predicate and an expected count.
    pub fn uses_predicate(self) -> bool {
        matches!(self, Self::Update | Self::Delete)
    }

    /// Append and merge take their rows from a reviewed import.
    pub fn needs_import_batches(self) -> bool {
        matches!(self, Self::Append | Self::Merge)
    }

    /// Schema changes are typed one per line in the schema editor.
    pub fn uses_schema_editor(self) -> bool {
        matches!(
            self,
            Self::AddColumns | Self::DropColumns | Self::AlterColumns
        )
    }

    /// Dropping data is permanent once versions are cleaned up, so the
    /// commit of a reviewed drop also needs the table name typed out.
    pub fn requires_table_name(kind: MutationKind) -> bool {
        kind == MutationKind::DropColumns
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MutationFormModel {
    pub kind: MutationFormKind,
    pub predicate: String,
    pub expected_count: String,
    pub assignments: String,
    /// The schema editor text for add, drop and alter column changes.
    pub schema_changes: String,
    pub merge: MergeDraft,
}

impl Default for MutationFormModel {
    fn default() -> Self {
        Self {
            kind: MutationFormKind::Update,
            predicate: String::new(),
            expected_count: "1".into(),
            assignments: String::new(),
            schema_changes: String::new(),
            merge: MergeDraft::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MutationFormError {
    AppendBatchRequired,
    PredicateRequired,
    ExpectedCountRequired,
    ExpectedCountInvalid,
    AssignmentsRequired,
    AssignmentColumnRequired { line: usize },
    AssignmentExpressionRequired { line: usize },
    DuplicateAssignment { column: String },
    MergeBatchRequired,
    MergeKeyRequired,
    MergeKeyDuplicate { column: String },
    MergeTooManyKeys,
    MergeChangesNothing,
    SchemaChangesRequired,
    TooManySchemaChanges,
    ColumnNameRequired { line: usize },
    DuplicateColumn { column: String },
    UnknownType { line: usize, type_name: String },
    ColumnDefinitionInvalid { line: usize },
    ExpressionRequired { line: usize },
    MixedNewColumnKinds,
    AlterChangeRequired { line: usize },
    AlterSyntax { line: usize, word: String },
    NewTableNameRequired,
    RenameIsCatalogAction,
    TableNameConfirmationRequired,
    TableNameConfirmationMismatch,
}

impl MutationFormModel {
    pub fn intent(
        &self,
        table: &str,
        append_batches: Option<&[RecordBatch]>,
    ) -> Result<MutationIntent, MutationFormError> {
        match self.kind {
            MutationFormKind::Append => {
                let batches = append_batches.unwrap_or_default();
                if batches.is_empty() {
                    return Err(MutationFormError::AppendBatchRequired);
                }
                Ok(MutationIntent::append(table, batches.to_vec()))
            }
            MutationFormKind::Delete => Ok(MutationIntent::delete(
                table,
                self.validated_predicate()?,
                self.validated_expected_count()?,
            )),
            MutationFormKind::Update => Ok(MutationIntent::update(
                table,
                self.validated_predicate()?,
                parse_assignments(&self.assignments)?,
                self.validated_expected_count()?,
            )),
            MutationFormKind::Merge => {
                let batches = append_batches.unwrap_or_default();
                if batches.is_empty() {
                    return Err(MutationFormError::MergeBatchRequired);
                }
                Ok(MutationIntent::merge(
                    table,
                    batches.to_vec(),
                    self.merge.options()?,
                ))
            }
            MutationFormKind::AddColumns => Ok(MutationIntent::add_columns(
                table,
                evolution_model::parse_new_columns(&self.schema_changes)?,
            )),
            MutationFormKind::DropColumns => Ok(MutationIntent::drop_columns(
                table,
                evolution_model::parse_drop_columns(&self.schema_changes)?,
            )),
            MutationFormKind::AlterColumns => Ok(MutationIntent::alter_columns(
                table,
                evolution_model::parse_column_changes(&self.schema_changes)?,
            )),
            MutationFormKind::RenameTable => Err(MutationFormError::RenameIsCatalogAction),
        }
    }

    fn validated_predicate(&self) -> Result<String, MutationFormError> {
        if self.predicate.trim().is_empty() || self.predicate.contains('\0') {
            return Err(MutationFormError::PredicateRequired);
        }
        Ok(self.predicate.clone())
    }

    fn validated_expected_count(&self) -> Result<u64, MutationFormError> {
        let value = self.expected_count.trim();
        if value.is_empty() {
            return Err(MutationFormError::ExpectedCountRequired);
        }
        value
            .parse::<u64>()
            .ok()
            .filter(|count| *count > 0)
            .ok_or(MutationFormError::ExpectedCountInvalid)
    }
}

pub fn parse_assignments(input: &str) -> Result<BTreeMap<String, String>, MutationFormError> {
    let mut assignments = BTreeMap::new();
    for (index, line) in input.lines().enumerate() {
        let line_number = index + 1;
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Some((column, expression)) = line.split_once('=') else {
            return Err(MutationFormError::AssignmentExpressionRequired { line: line_number });
        };
        let column = column.trim();
        let expression = expression.trim();
        if column.is_empty() || column.contains(['.', '\0']) {
            return Err(MutationFormError::AssignmentColumnRequired { line: line_number });
        }
        if expression.is_empty() || expression.contains('\0') {
            return Err(MutationFormError::AssignmentExpressionRequired { line: line_number });
        }
        if assignments
            .insert(column.to_string(), expression.to_string())
            .is_some()
        {
            return Err(MutationFormError::DuplicateAssignment {
                column: column.to_string(),
            });
        }
    }
    if assignments.is_empty() {
        return Err(MutationFormError::AssignmentsRequired);
    }
    Ok(assignments)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WritePermission {
    pub profile_write_opt_in: bool,
    pub runtime_read_only: bool,
    pub historical_checkout: Option<u64>,
}

impl WritePermission {
    pub fn from_profile(profile: &ConnectionProfile, historical_checkout: Option<u64>) -> Self {
        Self {
            profile_write_opt_in: !profile.selects_only()
                && crate::mutation_review::direct_write_refusal(profile).is_none(),
            runtime_read_only: profile.enforce_read_only,
            historical_checkout,
        }
    }

    pub fn context_allows_writes(self) -> bool {
        self.profile_write_opt_in && !self.runtime_read_only && self.historical_checkout.is_none()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviewGate {
    ProfileReadOnly,
    RuntimeReadOnly,
    HistoricalCheckout(u64),
    PanelWriteLocked,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewTicket {
    revision: u64,
    pub kind: MutationKind,
    pub target: String,
}

impl PreviewTicket {
    pub fn revision(&self) -> u64 {
        self.revision
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewedOperation {
    pub ticket: PreviewTicket,
    pub operation_hash: String,
    pub observed_head_version: u64,
    pub affected_rows: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewStatus {
    Fresh,
    CommitInFlight,
    Stale,
    Consumed,
    OutcomeUnknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewReceipt {
    pub operation_hash: String,
    pub old_version: u64,
    pub new_version: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommitRejection {
    Permission(PreviewGate),
    PreviewRequired,
    StalePreview,
    CommitAlreadyRunning,
    ConfirmationHashRequired,
    ConfirmationHashMismatch,
    OneTimeApprovalRequired,
}

/// What the reviewer typed into a write's confirmation field, against the
/// reviewed operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TypedConfirmation {
    Empty,
    Mismatch,
    Confirmed,
}

/// Whether `typed` is `count`: the affected-row confirmation for previewed
/// changes. Digit-group separators (`1,234`, `1 234`, `1.234`) are ignored.
pub fn count_confirms(typed: &str, count: u64) -> bool {
    let digits: String = typed
        .trim()
        .chars()
        .filter(|c| !matches!(c, ',' | '.' | '_' | ' ' | '\u{a0}' | '\u{202f}' | '\''))
        .collect();
    !digits.is_empty() && digits == count.to_string()
}

#[derive(Debug, Clone)]
pub struct ReviewGuard {
    permission: WritePermission,
    panel_write_enabled: bool,
    revision: u64,
    pending: Option<PreviewTicket>,
    review: Option<ReviewedOperation>,
    status: Option<ReviewStatus>,
    confirmation_hash: String,
    one_time_approved: bool,
    typed: TypedConfirmation,
}

impl ReviewGuard {
    pub fn new(permission: WritePermission) -> Self {
        Self {
            permission,
            panel_write_enabled: false,
            revision: 0,
            pending: None,
            review: None,
            status: None,
            confirmation_hash: String::new(),
            one_time_approved: false,
            typed: TypedConfirmation::Empty,
        }
    }

    pub fn permission(&self) -> WritePermission {
        self.permission
    }

    pub fn panel_write_enabled(&self) -> bool {
        self.panel_write_enabled
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn review(&self) -> Option<&ReviewedOperation> {
        self.review.as_ref()
    }

    pub fn status(&self) -> Option<ReviewStatus> {
        self.status
    }

    pub fn confirmation_hash(&self) -> &str {
        &self.confirmation_hash
    }

    pub fn one_time_approved(&self) -> bool {
        self.one_time_approved
    }

    pub fn set_permission(&mut self, permission: WritePermission) {
        if self.permission != permission {
            self.permission = permission;
            self.panel_write_enabled = false;
            self.invalidate();
        }
    }

    pub fn set_panel_write_enabled(&mut self, enabled: bool) -> bool {
        let enabled = enabled && self.permission.context_allows_writes();
        if self.panel_write_enabled == enabled {
            return self.panel_write_enabled;
        }
        self.panel_write_enabled = enabled;
        self.invalidate();
        self.panel_write_enabled
    }

    pub fn preview_gate(&self) -> Result<(), PreviewGate> {
        if !self.permission.profile_write_opt_in {
            return Err(PreviewGate::ProfileReadOnly);
        }
        if self.permission.runtime_read_only {
            return Err(PreviewGate::RuntimeReadOnly);
        }
        if let Some(version) = self.permission.historical_checkout {
            return Err(PreviewGate::HistoricalCheckout(version));
        }
        if !self.panel_write_enabled {
            return Err(PreviewGate::PanelWriteLocked);
        }
        Ok(())
    }

    pub fn begin_preview(
        &mut self,
        kind: MutationKind,
        target: impl Into<String>,
    ) -> Result<PreviewTicket, PreviewGate> {
        self.preview_gate()?;
        self.revision = self.revision.wrapping_add(1);
        self.clear_confirmation();
        self.review = None;
        self.status = None;
        let ticket = PreviewTicket {
            revision: self.revision,
            kind,
            target: target.into(),
        };
        self.pending = Some(ticket.clone());
        Ok(ticket)
    }

    pub fn complete_preview(
        &mut self,
        ticket: &PreviewTicket,
        operation_hash: String,
        observed_head_version: u64,
        affected_rows: u64,
    ) -> bool {
        if self.pending.as_ref() != Some(ticket) || ticket.revision != self.revision {
            return false;
        }
        self.pending = None;
        self.review = Some(ReviewedOperation {
            ticket: ticket.clone(),
            operation_hash,
            observed_head_version,
            affected_rows,
        });
        self.status = Some(ReviewStatus::Fresh);
        self.clear_confirmation();
        true
    }

    pub fn fail_preview(&mut self, ticket: &PreviewTicket) -> bool {
        if self.pending.as_ref() != Some(ticket) || ticket.revision != self.revision {
            return false;
        }
        self.pending = None;
        self.review = None;
        self.status = None;
        self.clear_confirmation();
        true
    }

    pub fn observe_head(&mut self, actual_head_version: u64) {
        if matches!(
            self.status,
            Some(ReviewStatus::Fresh | ReviewStatus::CommitInFlight)
        ) && self
            .review
            .as_ref()
            .is_some_and(|review| review.observed_head_version != actual_head_version)
        {
            self.mark_stale();
        }
    }

    pub fn mark_stale(&mut self) {
        if self.review.is_some() {
            self.status = Some(ReviewStatus::Stale);
            self.clear_confirmation();
        }
    }

    pub fn mark_outcome_unknown(&mut self) {
        if self.review.is_some() {
            self.status = Some(ReviewStatus::OutcomeUnknown);
            self.clear_confirmation();
        }
    }

    pub fn set_confirmation_hash(&mut self, value: String) {
        self.confirmation_hash = value;
    }

    pub fn set_one_time_approved(&mut self, approved: bool) {
        self.one_time_approved = approved;
    }

    /// Binds a typed token (a version number, a row count) to the reviewed
    /// operation. When `accepts` takes it, the guard approves exactly the
    /// reviewed operation hash, once; anything else withdraws the approval.
    /// The hash never has to be typed, and the backend still checks it
    /// against the preview it consumes, so the short token never widens what
    /// can be committed.
    pub fn confirm_typed(
        &mut self,
        typed: &str,
        accepts: impl FnOnce(&str, &ReviewedOperation) -> bool,
    ) -> TypedConfirmation {
        let typed = typed.trim();
        let confirmed = self
            .review
            .as_ref()
            .filter(|_| self.status == Some(ReviewStatus::Fresh) && !typed.is_empty())
            .filter(|review| accepts(typed, review))
            .map(|review| review.operation_hash.clone());
        self.typed = match confirmed {
            Some(hash) => {
                self.confirmation_hash = hash;
                self.one_time_approved = true;
                TypedConfirmation::Confirmed
            }
            None => {
                self.confirmation_hash.clear();
                self.one_time_approved = false;
                if typed.is_empty() {
                    TypedConfirmation::Empty
                } else {
                    TypedConfirmation::Mismatch
                }
            }
        };
        self.typed
    }

    /// Why the commit cannot run yet, or `None` when it can; a typed token
    /// that does not match reads as a mismatch rather than "type it".
    pub fn commit_block(&self) -> Option<CommitRejection> {
        match self.commit_gate() {
            Ok(()) => None,
            Err(CommitRejection::ConfirmationHashRequired)
                if self.typed == TypedConfirmation::Mismatch =>
            {
                Some(CommitRejection::ConfirmationHashMismatch)
            }
            Err(rejection) => Some(rejection),
        }
    }

    pub fn commit_gate(&self) -> Result<(), CommitRejection> {
        self.preview_gate().map_err(CommitRejection::Permission)?;
        match self.status {
            Some(ReviewStatus::CommitInFlight) => {
                return Err(CommitRejection::CommitAlreadyRunning);
            }
            Some(ReviewStatus::Stale | ReviewStatus::OutcomeUnknown) => {
                return Err(CommitRejection::StalePreview);
            }
            Some(ReviewStatus::Fresh) => {}
            _ => return Err(CommitRejection::PreviewRequired),
        }
        let review = self
            .review
            .as_ref()
            .ok_or(CommitRejection::PreviewRequired)?;
        if self.confirmation_hash.trim().is_empty() {
            return Err(CommitRejection::ConfirmationHashRequired);
        }
        if self.confirmation_hash.trim() != review.operation_hash {
            return Err(CommitRejection::ConfirmationHashMismatch);
        }
        if !self.one_time_approved {
            return Err(CommitRejection::OneTimeApprovalRequired);
        }
        Ok(())
    }

    pub fn begin_commit(&mut self) -> Result<ReviewedOperation, CommitRejection> {
        self.commit_gate()?;
        self.status = Some(ReviewStatus::CommitInFlight);
        Ok(self.review.clone().expect("commit gate requires a review"))
    }

    pub fn fail_commit(&mut self, outcome_unknown: bool) {
        if outcome_unknown {
            self.mark_outcome_unknown();
        } else {
            self.mark_stale();
        }
    }

    pub fn complete_commit(&mut self, receipt: &ReviewReceipt) -> bool {
        let matches = self.status == Some(ReviewStatus::CommitInFlight)
            && self.review.as_ref().is_some_and(|review| {
                review.operation_hash == receipt.operation_hash
                    && review.observed_head_version == receipt.old_version
                    && receipt.new_version > receipt.old_version
            });
        if !matches {
            self.mark_outcome_unknown();
            return false;
        }
        self.status = Some(ReviewStatus::Consumed);
        self.pending = None;
        self.clear_confirmation();
        true
    }

    pub fn invalidate(&mut self) -> u64 {
        self.revision = self.revision.wrapping_add(1);
        self.pending = None;
        self.review = None;
        self.status = None;
        self.clear_confirmation();
        self.revision
    }

    fn clear_confirmation(&mut self) {
        self.confirmation_hash.clear();
        self.one_time_approved = false;
        self.typed = TypedConfirmation::Empty;
    }
}

#[cfg(test)]
mod tests {
    use sqlly_core::DatabaseType;

    use super::*;

    fn permission() -> WritePermission {
        WritePermission {
            profile_write_opt_in: true,
            runtime_read_only: false,
            historical_checkout: None,
        }
    }

    fn unlocked_guard() -> ReviewGuard {
        let mut guard = ReviewGuard::new(permission());
        assert!(guard.set_panel_write_enabled(true));
        guard
    }

    fn ticket(guard: &mut ReviewGuard) -> PreviewTicket {
        guard.begin_preview(MutationKind::Update, "chunks").unwrap()
    }

    fn reviewed_guard() -> ReviewGuard {
        let mut guard = unlocked_guard();
        let ticket = ticket(&mut guard);
        assert!(guard.complete_preview(&ticket, "abc123".into(), 7, 2));
        guard
    }

    fn approve(guard: &mut ReviewGuard) {
        guard.set_confirmation_hash("abc123".into());
        guard.set_one_time_approved(true);
    }

    #[test]
    fn row_count_token_ignores_digit_grouping_only() {
        assert!(count_confirms("2", 2));
        assert!(count_confirms(" 1,234 ", 1234));
        assert!(count_confirms("1.234", 1234));
        assert!(count_confirms("1 234", 1234));
        assert!(!count_confirms("3", 2));
        assert!(!count_confirms("", 0));
        assert!(!count_confirms("2 rows", 2));
    }

    #[test]
    fn typed_token_approves_the_reviewed_hash_once() {
        let mut guard = reviewed_guard();
        let rows =
            |typed: &str, review: &ReviewedOperation| count_confirms(typed, review.affected_rows);
        assert_eq!(
            guard.commit_block(),
            Some(CommitRejection::ConfirmationHashRequired)
        );
        assert_eq!(guard.confirm_typed("5", rows), TypedConfirmation::Mismatch);
        assert_eq!(
            guard.commit_block(),
            Some(CommitRejection::ConfirmationHashMismatch)
        );
        assert_eq!(guard.confirm_typed("2", rows), TypedConfirmation::Confirmed);
        assert_eq!(guard.commit_block(), None);
        assert_eq!(guard.confirmation_hash(), "abc123");
        assert!(guard.one_time_approved());
        assert_eq!(guard.confirm_typed(" ", rows), TypedConfirmation::Empty);
        assert_eq!(
            guard.commit_block(),
            Some(CommitRejection::ConfirmationHashRequired)
        );
    }

    #[test]
    fn typed_token_is_dropped_by_a_new_preview_and_refused_when_stale() {
        let mut guard = reviewed_guard();
        let rows =
            |typed: &str, review: &ReviewedOperation| count_confirms(typed, review.affected_rows);
        guard.confirm_typed("2", rows);
        let ticket = ticket(&mut guard);
        assert!(guard.complete_preview(&ticket, "def456".into(), 7, 9));
        assert_eq!(guard.confirmation_hash(), "");
        assert_eq!(guard.confirm_typed("2", rows), TypedConfirmation::Mismatch);
        assert_eq!(guard.confirm_typed("9", rows), TypedConfirmation::Confirmed);
        assert_eq!(guard.confirmation_hash(), "def456");
        guard.mark_stale();
        assert_eq!(guard.confirm_typed("9", rows), TypedConfirmation::Mismatch);
        assert_eq!(guard.commit_block(), Some(CommitRejection::StalePreview));
    }

    #[test]
    fn profile_runtime_and_panel_locks_are_independent_gates() {
        let mut guard = ReviewGuard::new(WritePermission {
            profile_write_opt_in: false,
            ..permission()
        });
        assert!(!guard.set_panel_write_enabled(true));
        assert_eq!(guard.preview_gate(), Err(PreviewGate::ProfileReadOnly));

        let mut guard = ReviewGuard::new(WritePermission {
            runtime_read_only: true,
            ..permission()
        });
        assert!(!guard.set_panel_write_enabled(true));
        assert_eq!(guard.preview_gate(), Err(PreviewGate::RuntimeReadOnly));

        let mut guard = ReviewGuard::new(permission());
        assert_eq!(guard.preview_gate(), Err(PreviewGate::PanelWriteLocked));
        assert!(guard.set_panel_write_enabled(true));
        assert_eq!(guard.preview_gate(), Ok(()));
        assert!(!guard.set_panel_write_enabled(false));
        assert_eq!(guard.preview_gate(), Err(PreviewGate::PanelWriteLocked));
    }

    #[test]
    fn historical_checkout_blocks_preview_and_commit() {
        let mut guard = ReviewGuard::new(WritePermission {
            historical_checkout: Some(4),
            ..permission()
        });
        assert!(!guard.set_panel_write_enabled(true));
        assert_eq!(
            guard.preview_gate(),
            Err(PreviewGate::HistoricalCheckout(4))
        );

        let mut guard = reviewed_guard();
        approve(&mut guard);
        guard.set_permission(WritePermission {
            historical_checkout: Some(7),
            ..permission()
        });
        guard.set_panel_write_enabled(true);
        assert_eq!(
            guard.commit_gate(),
            Err(CommitRejection::Permission(
                PreviewGate::HistoricalCheckout(7)
            ))
        );
    }

    #[test]
    fn profile_shape_drives_the_write_opt_in() {
        let mut profile =
            ConnectionProfile::lance_local("local", "/tmp/chunks.lance", DatabaseType::Lance)
                .unwrap();
        assert!(!WritePermission::from_profile(&profile, None).profile_write_opt_in);
        profile.block_all_but_select = false;
        profile.enforce_read_only = false;
        assert!(WritePermission::from_profile(&profile, None).context_allows_writes());
        profile.enforce_read_only = true;
        assert!(!WritePermission::from_profile(&profile, None).context_allows_writes());
    }

    #[test]
    fn stale_generation_cannot_install_a_preview() {
        let mut guard = unlocked_guard();
        let stale = ticket(&mut guard);
        guard.invalidate();
        assert!(!guard.complete_preview(&stale, "abc123".into(), 7, 2));
        assert!(guard.review().is_none());
        assert!(!guard.fail_preview(&stale));
    }

    #[test]
    fn exact_hash_and_one_time_approval_are_required_once() {
        let mut guard = reviewed_guard();
        assert_eq!(
            guard.commit_gate(),
            Err(CommitRejection::ConfirmationHashRequired)
        );
        guard.set_confirmation_hash("wrong".into());
        assert_eq!(
            guard.commit_gate(),
            Err(CommitRejection::ConfirmationHashMismatch)
        );
        guard.set_confirmation_hash("abc123".into());
        assert_eq!(
            guard.commit_gate(),
            Err(CommitRejection::OneTimeApprovalRequired)
        );
        guard.set_one_time_approved(true);
        guard.begin_commit().unwrap();
        assert_eq!(
            guard.commit_gate(),
            Err(CommitRejection::CommitAlreadyRunning)
        );
        assert!(guard.complete_commit(&ReviewReceipt {
            operation_hash: "abc123".into(),
            old_version: 7,
            new_version: 8,
        }));
        assert_eq!(guard.status(), Some(ReviewStatus::Consumed));
        guard.observe_head(8);
        assert_eq!(guard.status(), Some(ReviewStatus::Consumed));
        assert_eq!(guard.commit_gate(), Err(CommitRejection::PreviewRequired));
    }

    #[test]
    fn stale_head_and_receipt_mismatch_require_a_new_preview() {
        let mut guard = reviewed_guard();
        guard.observe_head(7);
        assert_eq!(guard.status(), Some(ReviewStatus::Fresh));
        guard.observe_head(8);
        assert_eq!(guard.status(), Some(ReviewStatus::Stale));
        approve(&mut guard);
        assert_eq!(guard.commit_gate(), Err(CommitRejection::StalePreview));

        let mut guard = reviewed_guard();
        approve(&mut guard);
        guard.begin_commit().unwrap();
        assert!(!guard.complete_commit(&ReviewReceipt {
            operation_hash: "different".into(),
            old_version: 7,
            new_version: 8,
        }));
        assert_eq!(guard.status(), Some(ReviewStatus::OutcomeUnknown));
        assert_eq!(guard.commit_gate(), Err(CommitRejection::StalePreview));
    }

    #[test]
    fn form_edits_build_stable_update_and_delete_intents() {
        let form = MutationFormModel {
            kind: MutationFormKind::Update,
            predicate: "id = 42".into(),
            expected_count: "1".into(),
            assignments: "label = 'updated'\nscore = score + 1".into(),
            ..MutationFormModel::default()
        };
        let intent = form.intent("chunks", None).unwrap();
        let MutationIntent::Update {
            predicate,
            assignments,
            expected_count,
            ..
        } = intent
        else {
            panic!("expected update")
        };
        assert_eq!(predicate, "id = 42");
        assert_eq!(expected_count, 1);
        assert_eq!(assignments.len(), 2);
        assert_eq!(assignments["score"], "score + 1");

        let delete = MutationFormModel {
            kind: MutationFormKind::Delete,
            predicate: "id = 42".into(),
            expected_count: "1".into(),
            ..MutationFormModel::default()
        };
        assert!(matches!(
            delete.intent("chunks", None),
            Ok(MutationIntent::Delete { .. })
        ));
    }

    #[test]
    fn malformed_or_duplicate_assignments_and_zero_counts_are_rejected() {
        assert_eq!(
            parse_assignments("label"),
            Err(MutationFormError::AssignmentExpressionRequired { line: 1 })
        );
        assert_eq!(
            parse_assignments("= 1"),
            Err(MutationFormError::AssignmentColumnRequired { line: 1 })
        );
        assert_eq!(
            parse_assignments("label = 'one'\nlabel = 'two'"),
            Err(MutationFormError::DuplicateAssignment {
                column: "label".into()
            })
        );
        let form = MutationFormModel {
            kind: MutationFormKind::Delete,
            predicate: "id > 0".into(),
            expected_count: "0".into(),
            ..MutationFormModel::default()
        };
        assert_eq!(
            form.intent("chunks", None),
            Err(MutationFormError::ExpectedCountInvalid)
        );
    }
}
