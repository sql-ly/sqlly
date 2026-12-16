use std::collections::{BTreeMap, btree_map::Entry};

use sqlly_core::{CellValue, ResultColumn};
use sqlly_lance::mutation::MutationKind;

use super::management_model::{
    CommitRejection, PreviewGate, PreviewTicket, ReviewGuard, ReviewReceipt, TypedConfirmation,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchemaChangeKind {
    Added,
    Removed,
    Changed,
    Unchanged,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchemaDiffRow {
    pub column: String,
    pub base_type: Option<String>,
    pub target_type: Option<String>,
    pub base_nullable: Option<bool>,
    pub target_nullable: Option<bool>,
    pub kind: SchemaChangeKind,
}

/// The schema rows the comparison grid lists: only the columns that differ
/// unless the reviewer asked to see the unchanged ones too.
pub fn shown_schema_rows(rows: &[SchemaDiffRow], show_unchanged: bool) -> Vec<&SchemaDiffRow> {
    rows.iter()
        .filter(|row| show_unchanged || row.kind != SchemaChangeKind::Unchanged)
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowChangeKind {
    Added,
    Removed,
    Changed,
    Unchanged,
}

#[derive(Debug, Clone, PartialEq)]
pub struct VersionRow {
    pub key: String,
    pub values: Vec<CellValue>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct VersionRowDiff {
    pub key: String,
    pub kind: RowChangeKind,
    pub before: Option<Vec<Option<CellValue>>>,
    pub after: Option<Vec<Option<CellValue>>>,
    pub changed_columns: Vec<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiffError {
    DuplicateSchemaColumn {
        column: String,
    },
    DuplicateRowKey {
        side: DiffSide,
        key: String,
    },
    RowWidth {
        key: String,
        expected: usize,
        actual: usize,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffSide {
    Base,
    Target,
}

pub fn classify_schema(
    base: &[ResultColumn],
    target: &[ResultColumn],
) -> Result<Vec<SchemaDiffRow>, DiffError> {
    let base = schema_by_name(base)?;
    let target = schema_by_name(target)?;
    let mut names = base
        .keys()
        .chain(target.keys())
        .cloned()
        .collect::<Vec<_>>();
    names.sort();
    names.dedup();
    Ok(names
        .into_iter()
        .map(|column| {
            let base = base.get(&column);
            let target = target.get(&column);
            let kind = match (base, target) {
                (None, Some(_)) => SchemaChangeKind::Added,
                (Some(_), None) => SchemaChangeKind::Removed,
                (Some(base), Some(target))
                    if base.data_type != target.data_type || base.nullable != target.nullable =>
                {
                    SchemaChangeKind::Changed
                }
                (Some(_), Some(_)) => SchemaChangeKind::Unchanged,
                (None, None) => unreachable!("name came from at least one schema"),
            };
            SchemaDiffRow {
                column,
                base_type: base.map(|column| column.data_type.clone()),
                target_type: target.map(|column| column.data_type.clone()),
                base_nullable: base.map(|column| column.nullable),
                target_nullable: target.map(|column| column.nullable),
                kind,
            }
        })
        .collect())
}

fn schema_by_name(columns: &[ResultColumn]) -> Result<BTreeMap<String, &ResultColumn>, DiffError> {
    let mut by_name = BTreeMap::new();
    for column in columns {
        if by_name.insert(column.name.clone(), column).is_some() {
            return Err(DiffError::DuplicateSchemaColumn {
                column: column.name.clone(),
            });
        }
    }
    Ok(by_name)
}

pub fn classify_rows(
    base: &[VersionRow],
    target: &[VersionRow],
) -> Result<Vec<VersionRowDiff>, DiffError> {
    let base = rows_by_key(base, DiffSide::Base)?;
    let target = rows_by_key(target, DiffSide::Target)?;
    let mut keys = base
        .keys()
        .chain(target.keys())
        .cloned()
        .collect::<Vec<_>>();
    keys.sort();
    keys.dedup();
    keys.into_iter()
        .map(|key| {
            let base = base.get(&key);
            let target = target.get(&key);
            match (base, target) {
                (None, Some(target)) => Ok(VersionRowDiff {
                    key,
                    kind: RowChangeKind::Added,
                    before: None,
                    after: Some(target.values.iter().cloned().map(Some).collect()),
                    changed_columns: Vec::new(),
                }),
                (Some(base), None) => Ok(VersionRowDiff {
                    key,
                    kind: RowChangeKind::Removed,
                    before: Some(base.values.iter().cloned().map(Some).collect()),
                    after: None,
                    changed_columns: Vec::new(),
                }),
                (Some(base), Some(target)) => {
                    if base.values.len() != target.values.len() {
                        return Err(DiffError::RowWidth {
                            key,
                            expected: base.values.len(),
                            actual: target.values.len(),
                        });
                    }
                    let changed_columns = base
                        .values
                        .iter()
                        .zip(&target.values)
                        .enumerate()
                        .filter_map(|(index, (base, target))| (base != target).then_some(index))
                        .collect::<Vec<_>>();
                    Ok(VersionRowDiff {
                        key,
                        kind: if changed_columns.is_empty() {
                            RowChangeKind::Unchanged
                        } else {
                            RowChangeKind::Changed
                        },
                        before: Some(base.values.iter().cloned().map(Some).collect()),
                        after: Some(target.values.iter().cloned().map(Some).collect()),
                        changed_columns,
                    })
                }
                (None, None) => unreachable!("key came from at least one row set"),
            }
        })
        .collect()
}

fn rows_by_key(
    rows: &[VersionRow],
    side: DiffSide,
) -> Result<BTreeMap<String, &VersionRow>, DiffError> {
    let mut by_key = BTreeMap::new();
    for row in rows {
        if let Entry::Vacant(entry) = by_key.entry(row.key.clone()) {
            entry.insert(row);
        } else {
            return Err(DiffError::DuplicateRowKey {
                side,
                key: row.key.clone(),
            });
        }
    }
    Ok(by_key)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DiffCounts {
    pub added: u64,
    pub removed: u64,
    pub changed: u64,
    pub unchanged: u64,
}

impl DiffCounts {
    pub fn from_rows(rows: &[VersionRowDiff]) -> Self {
        let mut counts = Self::default();
        for row in rows {
            let count = match row.kind {
                RowChangeKind::Added => &mut counts.added,
                RowChangeKind::Removed => &mut counts.removed,
                RowChangeKind::Changed => &mut counts.changed,
                RowChangeKind::Unchanged => &mut counts.unchanged,
            };
            *count = count.saturating_add(1);
        }
        counts
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ComparisonCompleteness {
    Complete,
    Partial { scanned_rows: u64, reason: String },
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ComparisonCost {
    pub rows_examined: u64,
    pub cells_examined: u64,
    pub display_rows_truncated: bool,
}

#[derive(Debug, Clone)]
pub struct VersionComparison {
    pub base_version: u64,
    pub target_version: u64,
    pub key_column: String,
    pub columns: Vec<String>,
    pub schema: Vec<SchemaDiffRow>,
    pub rows: Vec<VersionRowDiff>,
    pub counts: DiffCounts,
    pub completeness: ComparisonCompleteness,
    pub cost: ComparisonCost,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComparisonTicket {
    revision: u64,
    pub base_version: u64,
    pub target_version: u64,
    pub key_column: String,
}

impl ComparisonTicket {
    pub fn revision(&self) -> u64 {
        self.revision
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompareGate {
    VersionsRequired,
    SameVersion,
    KeyRequired,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RestoreGate {
    ComparisonRequired,
    HeadChanged { expected: u64, actual: u64 },
    CompleteComparisonRequired,
    Permission(PreviewGate),
}

/// Whether `typed` is `target_version` (optionally written `v12`): the one
/// token that confirms a restore. The operation hash is never typed; it stays
/// bound inside the review and shows only in the receipt.
pub fn restore_version_confirms(typed: &str, target_version: u64) -> bool {
    let typed = typed.trim();
    let version = typed.strip_prefix(['v', 'V']).unwrap_or(typed);
    !version.is_empty() && version == target_version.to_string()
}

#[derive(Debug, Clone)]
pub struct TimeMachineViewModel {
    versions: Vec<u64>,
    pub base_version: Option<u64>,
    pub target_version: Option<u64>,
    pub key_column: Option<String>,
    comparison: Option<VersionComparison>,
    comparison_revision: u64,
    pending_comparison: Option<ComparisonTicket>,
    observed_head: Option<u64>,
    /// A from/to pair asked for before the version list loaded (Compare
    /// versions… from Browse or the explorer); applied once it arrives.
    requested_pair: Option<RequestedPair>,
    pub restore: ReviewGuard,
}

/// The versions an outside entry point preselects. `from: None` means the
/// table's current version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RequestedPair {
    pub from: Option<u64>,
    pub to: u64,
}

impl TimeMachineViewModel {
    pub fn new(restore: ReviewGuard) -> Self {
        Self {
            versions: Vec::new(),
            base_version: None,
            target_version: None,
            key_column: None,
            comparison: None,
            comparison_revision: 0,
            pending_comparison: None,
            observed_head: None,
            requested_pair: None,
            restore,
        }
    }

    pub fn versions(&self) -> &[u64] {
        &self.versions
    }

    pub fn comparison(&self) -> Option<&VersionComparison> {
        self.comparison.as_ref()
    }

    pub fn set_versions(&mut self, mut versions: Vec<u64>, resolved_head: u64) {
        versions.push(resolved_head);
        versions.sort_unstable();
        versions.dedup();
        self.versions = versions;
        self.observed_head = Some(resolved_head);
        self.base_version = Some(resolved_head);
        self.target_version = self
            .versions
            .iter()
            .copied()
            .rfind(|version| *version < resolved_head)
            .or(Some(resolved_head));
        if let Some(pair) = self.requested_pair.take() {
            self.apply_pair(pair);
        }
        self.invalidate_comparison();
        self.restore.invalidate();
    }

    /// Preselect From and To. Before the version list loads the pair waits
    /// and is applied by `set_versions`; afterwards it applies at once.
    /// Versions the table no longer retains keep the default selection.
    /// Returns whether the selection changed now.
    pub fn request_pair(&mut self, pair: RequestedPair) -> bool {
        if self.versions.is_empty() {
            self.requested_pair = Some(pair);
            return false;
        }
        let before = (self.base_version, self.target_version);
        self.apply_pair(pair);
        if (self.base_version, self.target_version) == before {
            return false;
        }
        self.invalidate_comparison();
        self.restore.invalidate();
        true
    }

    fn apply_pair(&mut self, pair: RequestedPair) {
        let from = pair.from.or(self.observed_head);
        if let Some(from) = from.filter(|version| self.versions.contains(version)) {
            self.base_version = Some(from);
        }
        if self.versions.contains(&pair.to) {
            self.target_version = Some(pair.to);
        }
    }

    pub fn select_base_version(&mut self, version: u64) -> bool {
        if !self.versions.contains(&version) || self.base_version == Some(version) {
            return false;
        }
        self.base_version = Some(version);
        self.invalidate_comparison();
        self.restore.invalidate();
        true
    }

    pub fn select_target_version(&mut self, version: u64) -> bool {
        if !self.versions.contains(&version) || self.target_version == Some(version) {
            return false;
        }
        self.target_version = Some(version);
        self.invalidate_comparison();
        self.restore.invalidate();
        true
    }

    pub fn select_key_column(&mut self, column: String) -> bool {
        if self.key_column.as_ref() == Some(&column) {
            return false;
        }
        self.key_column = Some(column);
        self.invalidate_comparison();
        self.restore.invalidate();
        true
    }

    pub fn begin_comparison(&mut self) -> Result<ComparisonTicket, CompareGate> {
        let (Some(base_version), Some(target_version)) = (self.base_version, self.target_version)
        else {
            return Err(CompareGate::VersionsRequired);
        };
        if base_version == target_version {
            return Err(CompareGate::SameVersion);
        }
        let key_column = self
            .key_column
            .clone()
            .filter(|column| !column.trim().is_empty())
            .ok_or(CompareGate::KeyRequired)?;
        self.comparison_revision = self.comparison_revision.wrapping_add(1);
        self.comparison = None;
        self.restore.invalidate();
        let ticket = ComparisonTicket {
            revision: self.comparison_revision,
            base_version,
            target_version,
            key_column,
        };
        self.pending_comparison = Some(ticket.clone());
        Ok(ticket)
    }

    pub fn complete_comparison(
        &mut self,
        ticket: &ComparisonTicket,
        comparison: VersionComparison,
    ) -> bool {
        if self.pending_comparison.as_ref() != Some(ticket)
            || ticket.revision != self.comparison_revision
            || comparison.base_version != ticket.base_version
            || comparison.target_version != ticket.target_version
            || comparison.key_column != ticket.key_column
        {
            return false;
        }
        self.pending_comparison = None;
        self.comparison = Some(comparison);
        true
    }

    pub fn fail_comparison(&mut self, ticket: &ComparisonTicket) -> bool {
        if self.pending_comparison.as_ref() != Some(ticket)
            || ticket.revision != self.comparison_revision
        {
            return false;
        }
        self.pending_comparison = None;
        true
    }

    pub fn observe_head(&mut self, actual: u64) {
        self.observed_head = Some(actual);
        self.restore.observe_head(actual);
    }

    /// The table's current version as last read or written. A restore always
    /// starts from here, whichever versions the From and To pickers hold.
    pub fn head_version(&self) -> Option<u64> {
        self.observed_head
    }

    /// The version a restore brings back: the picked version that is not
    /// the current one (To, or From when To is the current version).
    pub fn restore_target(&self) -> Option<u64> {
        let head = self.observed_head?;
        match (self.base_version, self.target_version) {
            (_, Some(to)) if to != head => Some(to),
            (Some(from), _) if from != head => Some(from),
            _ => None,
        }
    }

    pub fn begin_restore(&mut self, table: &str) -> Result<PreviewTicket, RestoreGate> {
        let (Some(base_version), Some(target_version)) = (self.base_version, self.target_version)
        else {
            return Err(RestoreGate::ComparisonRequired);
        };
        let Some(comparison) = self.comparison.as_ref() else {
            return Err(RestoreGate::ComparisonRequired);
        };
        if comparison.base_version != base_version || comparison.target_version != target_version {
            return Err(RestoreGate::ComparisonRequired);
        }
        // The head moved past the version list this panel loaded (another
        // writer committed): reload before restoring from it.
        let listed_head = self.versions.last().copied();
        if let (Some(actual), Some(expected)) = (self.observed_head, listed_head)
            && actual != expected
            && !self.versions.contains(&actual)
        {
            self.restore.mark_stale();
            return Err(RestoreGate::HeadChanged { expected, actual });
        }
        if self.restore_target().is_none() {
            return Err(RestoreGate::ComparisonRequired);
        }
        if matches!(
            &comparison.completeness,
            ComparisonCompleteness::Partial { .. }
        ) {
            return Err(RestoreGate::CompleteComparisonRequired);
        }
        self.restore
            .begin_preview(MutationKind::Restore, table)
            .map_err(RestoreGate::Permission)
    }

    /// Binds the typed version number to the reviewed restore; see
    /// [`ReviewGuard::confirm_typed`].
    pub fn confirm_restore(&mut self, typed: &str) -> TypedConfirmation {
        let target = self.restore_target();
        self.restore.confirm_typed(typed, |typed, _review| {
            target.is_some_and(|target| restore_version_confirms(typed, target))
        })
    }

    /// Why "Restore once" cannot run yet, or `None` when it can.
    pub fn restore_commit_block(&self) -> Option<CommitRejection> {
        self.restore.commit_block()
    }

    pub fn complete_restore(&mut self, receipt: &ReviewReceipt) -> bool {
        if !self.restore.complete_commit(receipt) {
            return false;
        }
        self.base_version = Some(receipt.new_version);
        self.versions.push(receipt.new_version);
        self.versions.sort_unstable();
        self.versions.dedup();
        self.observed_head = Some(receipt.new_version);
        self.invalidate_comparison();
        true
    }

    fn invalidate_comparison(&mut self) {
        self.comparison_revision = self.comparison_revision.wrapping_add(1);
        self.pending_comparison = None;
        self.comparison = None;
    }
}

#[cfg(test)]
mod tests {
    use super::super::management_model::WritePermission;
    use super::*;

    fn column(name: &str, data_type: &str, nullable: bool) -> ResultColumn {
        ResultColumn {
            name: name.into(),
            data_type: data_type.into(),
            nullable,
        }
    }

    fn row(key: &str, values: &[i64]) -> VersionRow {
        VersionRow {
            key: key.into(),
            values: values.iter().copied().map(CellValue::I64).collect(),
        }
    }

    fn model() -> TimeMachineViewModel {
        let mut model = TimeMachineViewModel::new(ReviewGuard::new(WritePermission {
            profile_write_opt_in: true,
            runtime_read_only: false,
            historical_checkout: None,
        }));
        model.set_versions(vec![1, 2, 3], 3);
        model.select_key_column("id".into());
        model.restore.set_panel_write_enabled(true);
        model
    }

    fn comparison(
        ticket: &ComparisonTicket,
        completeness: ComparisonCompleteness,
    ) -> VersionComparison {
        VersionComparison {
            base_version: ticket.base_version,
            target_version: ticket.target_version,
            key_column: ticket.key_column.clone(),
            columns: Vec::new(),
            schema: Vec::new(),
            rows: Vec::new(),
            counts: DiffCounts::default(),
            completeness,
            cost: ComparisonCost::default(),
        }
    }

    #[test]
    fn schema_diff_classifies_added_removed_changed_and_unchanged() {
        let diff = classify_schema(
            &[
                column("removed", "Utf8", true),
                column("changed", "Int64", false),
                column("same", "Utf8", true),
            ],
            &[
                column("added", "Float32", false),
                column("changed", "Int64", true),
                column("same", "Utf8", true),
            ],
        )
        .unwrap();
        let kinds = diff
            .iter()
            .map(|row| (row.column.as_str(), row.kind))
            .collect::<BTreeMap<_, _>>();
        assert_eq!(kinds["added"], SchemaChangeKind::Added);
        assert_eq!(kinds["removed"], SchemaChangeKind::Removed);
        assert_eq!(kinds["changed"], SchemaChangeKind::Changed);
        assert_eq!(kinds["same"], SchemaChangeKind::Unchanged);
        assert_eq!(
            diff.iter()
                .find(|row| row.column == "changed")
                .unwrap()
                .target_nullable,
            Some(true)
        );
    }

    #[test]
    fn row_diff_classifies_all_states_and_changed_columns() {
        let diff = classify_rows(
            &[
                row("removed", &[1]),
                row("changed", &[2, 3]),
                row("same", &[4]),
            ],
            &[
                row("added", &[5]),
                row("changed", &[2, 9]),
                row("same", &[4]),
            ],
        )
        .unwrap();
        let kinds = diff
            .iter()
            .map(|row| (row.key.as_str(), row.kind))
            .collect::<BTreeMap<_, _>>();
        assert_eq!(kinds["added"], RowChangeKind::Added);
        assert_eq!(kinds["removed"], RowChangeKind::Removed);
        assert_eq!(kinds["changed"], RowChangeKind::Changed);
        assert_eq!(kinds["same"], RowChangeKind::Unchanged);
        assert_eq!(
            diff.iter()
                .find(|row| row.key == "changed")
                .unwrap()
                .changed_columns,
            vec![1]
        );
        assert_eq!(
            DiffCounts::from_rows(&diff),
            DiffCounts {
                added: 1,
                removed: 1,
                changed: 1,
                unchanged: 1
            }
        );
    }

    #[test]
    fn duplicate_keys_and_row_width_changes_are_errors_not_fake_diffs() {
        assert_eq!(
            classify_rows(&[row("id", &[1]), row("id", &[2])], &[]),
            Err(DiffError::DuplicateRowKey {
                side: DiffSide::Base,
                key: "id".into()
            })
        );
        assert_eq!(
            classify_rows(&[row("id", &[1, 2])], &[row("id", &[1])]),
            Err(DiffError::RowWidth {
                key: "id".into(),
                expected: 2,
                actual: 1,
            })
        );
    }

    #[test]
    fn selector_and_key_changes_reject_stale_comparisons() {
        let mut model = model();
        let ticket = model.begin_comparison().unwrap();
        assert!(model.select_target_version(1));
        assert!(!model.complete_comparison(
            &ticket,
            comparison(&ticket, ComparisonCompleteness::Complete)
        ));
        assert!(model.comparison().is_none());

        let ticket = model.begin_comparison().unwrap();
        model.select_key_column("other_id".into());
        assert!(!model.complete_comparison(
            &ticket,
            comparison(&ticket, ComparisonCompleteness::Complete)
        ));
    }

    #[test]
    fn stale_head_blocks_restore_rehearsal() {
        let mut model = model();
        let ticket = model.begin_comparison().unwrap();
        assert!(model.complete_comparison(
            &ticket,
            comparison(&ticket, ComparisonCompleteness::Complete)
        ));
        model.observe_head(4);
        assert_eq!(
            model.begin_restore("chunks"),
            Err(RestoreGate::HeadChanged {
                expected: 3,
                actual: 4
            })
        );
    }

    #[test]
    fn restore_starts_from_the_real_head_not_the_from_picker() {
        // Head is 3. Comparing 1 -> 2 (neither is the head) restores To.
        let mut model = model();
        assert!(model.select_base_version(1));
        assert_eq!(model.target_version, Some(2));
        assert_eq!(model.head_version(), Some(3));
        assert_eq!(model.restore_target(), Some(2));
        let ticket = model.begin_comparison().unwrap();
        model.complete_comparison(
            &ticket,
            comparison(&ticket, ComparisonCompleteness::Complete),
        );
        let restore_ticket = model.begin_restore("chunks").unwrap();
        // The rehearsal observed head 3, not the From picker's 1.
        assert!(
            model
                .restore
                .complete_preview(&restore_ticket, "hash".into(), 3, 10)
        );
        assert_eq!(model.confirm_restore("1"), TypedConfirmation::Mismatch);
        assert_eq!(model.confirm_restore("2"), TypedConfirmation::Confirmed);

        // From = 2, To = head: the version to restore is From, not the head.
        let mut reversed = super::tests::model();
        assert!(reversed.select_base_version(2));
        assert!(reversed.select_target_version(3));
        assert_eq!(reversed.restore_target(), Some(2));
        assert_eq!(reversed.head_version(), Some(3));
    }

    #[test]
    fn historical_checkout_blocks_restore_even_after_explicit_unlock_attempt() {
        let mut model = TimeMachineViewModel::new(ReviewGuard::new(WritePermission {
            profile_write_opt_in: true,
            runtime_read_only: false,
            historical_checkout: Some(2),
        }));
        model.set_versions(vec![1, 2, 3], 3);
        model.select_key_column("id".into());
        assert!(!model.restore.set_panel_write_enabled(true));
        let ticket = model.begin_comparison().unwrap();
        model.complete_comparison(
            &ticket,
            comparison(&ticket, ComparisonCompleteness::Complete),
        );
        assert_eq!(
            model.begin_restore("chunks"),
            Err(RestoreGate::Permission(PreviewGate::HistoricalCheckout(2)))
        );
    }

    #[test]
    fn partial_diff_cannot_authorize_restore_and_complete_diff_creates_new_head() {
        let mut model = model();
        let ticket = model.begin_comparison().unwrap();
        model.complete_comparison(
            &ticket,
            comparison(
                &ticket,
                ComparisonCompleteness::Partial {
                    scanned_rows: 1_000,
                    reason: "row cap".into(),
                },
            ),
        );
        assert_eq!(
            model.begin_restore("chunks"),
            Err(RestoreGate::CompleteComparisonRequired)
        );

        let ticket = model.begin_comparison().unwrap();
        model.complete_comparison(
            &ticket,
            comparison(&ticket, ComparisonCompleteness::Complete),
        );
        let restore_ticket = model.begin_restore("chunks").unwrap();
        assert!(
            model
                .restore
                .complete_preview(&restore_ticket, "restore-hash".into(), 3, 10)
        );
        model.restore.set_confirmation_hash("restore-hash".into());
        model.restore.set_one_time_approved(true);
        model.restore.begin_commit().unwrap();
        assert!(model.complete_restore(&ReviewReceipt {
            operation_hash: "restore-hash".into(),
            old_version: 3,
            new_version: 4,
        }));
        assert_eq!(model.base_version, Some(4));
        assert!(model.versions().contains(&4));
        assert!(model.comparison().is_none());
    }

    fn rehearsed() -> TimeMachineViewModel {
        let mut model = model();
        let ticket = model.begin_comparison().unwrap();
        model.complete_comparison(
            &ticket,
            comparison(&ticket, ComparisonCompleteness::Complete),
        );
        let restore_ticket = model.begin_restore("chunks").unwrap();
        assert!(
            model
                .restore
                .complete_preview(&restore_ticket, "ab12cd34ef56".into(), 3, 10)
        );
        model
    }

    #[test]
    fn restore_is_confirmed_by_the_version_number_only() {
        assert!(restore_version_confirms("2", 2));
        assert!(restore_version_confirms(" v2 ", 2));
        assert!(!restore_version_confirms("3", 2));
        assert!(!restore_version_confirms("", 2));
        assert!(!restore_version_confirms("v", 2));
        // The hash, or its start, is not a confirmation any more.
        assert!(!restore_version_confirms("ab12cd34", 2));
    }

    #[test]
    fn typed_confirmation_binds_the_reviewed_hash_and_gates_restore_once() {
        let mut model = rehearsed();
        assert_eq!(
            model.restore_commit_block(),
            Some(CommitRejection::ConfirmationHashRequired)
        );
        assert_eq!(model.confirm_restore("9"), TypedConfirmation::Mismatch);
        assert_eq!(
            model.restore_commit_block(),
            Some(CommitRejection::ConfirmationHashMismatch)
        );
        assert_eq!(model.confirm_restore("2"), TypedConfirmation::Confirmed);
        assert_eq!(model.restore_commit_block(), None);
        // The approval carries the full reviewed hash, not what was typed.
        assert_eq!(model.restore.confirmation_hash(), "ab12cd34ef56");
        assert!(model.restore.one_time_approved());
        // Editing the phrase away withdraws the approval again.
        assert_eq!(model.confirm_restore(""), TypedConfirmation::Empty);
        assert_eq!(model.restore.confirmation_hash(), "");
        assert!(!model.restore.one_time_approved());
    }

    #[test]
    fn confirmation_does_not_survive_a_new_rehearsal_or_a_stale_review() {
        let mut model = rehearsed();
        model.confirm_restore("2");
        model.restore.mark_stale();
        assert_eq!(model.confirm_restore("2"), TypedConfirmation::Mismatch);
        assert_eq!(
            model.restore_commit_block(),
            Some(CommitRejection::StalePreview)
        );

        let mut model = rehearsed();
        model.confirm_restore("2");
        let ticket = model.begin_restore("chunks").unwrap();
        assert!(
            model
                .restore
                .complete_preview(&ticket, "ffff0000aaaa".into(), 3, 10)
        );
        assert_eq!(model.restore.confirmation_hash(), "");
        assert_eq!(model.confirm_restore("9"), TypedConfirmation::Mismatch);
        assert_eq!(model.confirm_restore("2"), TypedConfirmation::Confirmed);
        assert_eq!(model.restore.confirmation_hash(), "ffff0000aaaa");
        assert!(model.restore.begin_commit().is_ok());
    }

    #[test]
    fn schema_grid_lists_changes_unless_unchanged_are_asked_for() {
        let rows = classify_schema(
            &[column("id", "Int64", false), column("a", "Utf8", true)],
            &[column("id", "Int64", false), column("b", "Utf8", true)],
        )
        .unwrap();
        let changes = shown_schema_rows(&rows, false);
        assert!(
            changes
                .iter()
                .all(|row| row.kind != SchemaChangeKind::Unchanged)
        );
        assert_eq!(changes.len(), rows.len() - 1);
        assert_eq!(shown_schema_rows(&rows, true).len(), rows.len());
    }

    #[test]
    fn a_requested_pair_waits_for_the_version_list_then_preselects() {
        let permission = WritePermission {
            profile_write_opt_in: false,
            runtime_read_only: false,
            historical_checkout: None,
        };
        let mut model = TimeMachineViewModel::new(ReviewGuard::new(permission));
        assert!(!model.request_pair(RequestedPair {
            from: Some(2),
            to: 1
        }));
        model.set_versions(vec![1, 2, 3, 4], 4);
        assert_eq!(
            (model.base_version, model.target_version),
            (Some(2), Some(1))
        );

        // After loading it applies at once; `None` means the current version.
        assert!(model.request_pair(RequestedPair { from: None, to: 2 }));
        assert_eq!(
            (model.base_version, model.target_version),
            (Some(4), Some(2))
        );
        // A version the table no longer retains keeps the current choice.
        assert!(!model.request_pair(RequestedPair {
            from: Some(9),
            to: 99
        }));
        assert_eq!(
            (model.base_version, model.target_version),
            (Some(4), Some(2))
        );

        // Without a request the default is current vs the version before it.
        let mut fresh = TimeMachineViewModel::new(ReviewGuard::new(permission));
        fresh.set_versions(vec![1, 2, 3], 3);
        assert_eq!(
            (fresh.base_version, fresh.target_version),
            (Some(3), Some(2))
        );
    }
}
