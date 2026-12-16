//! Scoped version compares and same-search-on-two-versions runs, straight on sqlly-lance history.

use std::collections::BTreeSet;
use std::sync::Arc;

use sqlly_core::{CellValue, ConnectionProfile};
use sqlly_lance::CancellationToken;
use sqlly_lance::history::{
    HistoryChange, HistoryCompareRequest, HistoryComparison, HistoryRecord, VersionSearchRequest,
    VersionSearchRun, compare_versions, search_versions,
};

use super::scope_model::{CompareScope, PartialReason};
use crate::lance::management_backend::{
    DetectedClass, ManagementError, ManagementResult, history_error, open_read_adapter,
};
use crate::lance::time_machine_model::{
    ComparisonCompleteness, ComparisonCost, DiffCounts, RowChangeKind, SchemaChangeKind,
    SchemaDiffRow, VersionComparison, VersionRowDiff,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopedCompareRequest {
    pub table: String,
    pub base_version: u64,
    pub target_version: u64,
    pub key_column: String,
    pub scope: CompareScope,
}

/// Read-only history operations whose scope the Time Machine controls choose.
#[async_trait::async_trait]
pub trait TimeMachineCompareBackend: Send + Sync + 'static {
    async fn compare_scoped(
        &self,
        request: ScopedCompareRequest,
        cancellation: CancellationToken,
    ) -> ManagementResult<VersionComparison>;

    async fn search_versions(
        &self,
        request: VersionSearchRequest,
        cancellation: CancellationToken,
    ) -> ManagementResult<VersionSearchRun>;
}

pub type SharedCompareBackend = Arc<dyn TimeMachineCompareBackend>;

pub struct NativeCompareBackend {
    profile: ConnectionProfile,
}

impl NativeCompareBackend {
    pub fn new(profile: ConnectionProfile) -> Self {
        Self { profile }
    }
}

#[async_trait::async_trait]
impl TimeMachineCompareBackend for NativeCompareBackend {
    async fn compare_scoped(
        &self,
        request: ScopedCompareRequest,
        cancellation: CancellationToken,
    ) -> ManagementResult<VersionComparison> {
        let adapter = open_read_adapter(&self.profile, &cancellation).await?;
        let mut history = HistoryCompareRequest::new(
            request.table.clone(),
            request.base_version,
            request.target_version,
            vec![request.key_column.clone()],
        );
        history.options = request.scope.options();
        let comparison = compare_versions(&adapter, history, cancellation)
            .await
            .map_err(history_error)?;
        scoped_comparison(&request, comparison)
    }

    async fn search_versions(
        &self,
        request: VersionSearchRequest,
        cancellation: CancellationToken,
    ) -> ManagementResult<VersionSearchRun> {
        let adapter = open_read_adapter(&self.profile, &cancellation).await?;
        search_versions(&adapter, request, cancellation)
            .await
            .map_err(history_error)
    }
}

pub(super) fn row_change(change: HistoryChange) -> RowChangeKind {
    match change {
        HistoryChange::Added => RowChangeKind::Added,
        HistoryChange::Removed => RowChangeKind::Removed,
        HistoryChange::Changed => RowChangeKind::Changed,
        HistoryChange::Unchanged => RowChangeKind::Unchanged,
    }
}

pub(super) fn history_change(kind: RowChangeKind) -> HistoryChange {
    match kind {
        RowChangeKind::Added => HistoryChange::Added,
        RowChangeKind::Removed => HistoryChange::Removed,
        RowChangeKind::Changed => HistoryChange::Changed,
        RowChangeKind::Unchanged => HistoryChange::Unchanged,
    }
}

fn schema_change(change: HistoryChange) -> SchemaChangeKind {
    match change {
        HistoryChange::Added => SchemaChangeKind::Added,
        HistoryChange::Removed => SchemaChangeKind::Removed,
        HistoryChange::Changed => SchemaChangeKind::Changed,
        HistoryChange::Unchanged => SchemaChangeKind::Unchanged,
    }
}

/// Converts a sqlly-lance comparison into the panel's grid model, labelling scope coverage.
pub(super) fn scoped_comparison(
    request: &ScopedCompareRequest,
    comparison: HistoryComparison,
) -> ManagementResult<VersionComparison> {
    if comparison.table != request.table
        || comparison.before_version != request.base_version
        || comparison.after_version != request.target_version
        || comparison.key_columns != [request.key_column.clone()]
    {
        return Err(ManagementError::detected(
            DetectedClass::InvalidInput,
            "lance.time_machine.error_comparison_request_mismatch",
        ));
    }
    let schema = comparison
        .schema
        .fields
        .iter()
        .map(|field| SchemaDiffRow {
            column: field.path.clone(),
            base_type: field.before.as_ref().map(|f| f.data_type.to_string()),
            target_type: field.after.as_ref().map(|f| f.data_type.to_string()),
            base_nullable: field.before.as_ref().map(|f| f.nullable),
            target_nullable: field.after.as_ref().map(|f| f.nullable),
            kind: schema_change(field.change),
        })
        .collect();
    let columns = comparison
        .schema
        .fields
        .iter()
        .filter(|field| !field.path.contains('.'))
        .map(|field| field.path.clone())
        .chain(comparison.records.iter().flat_map(|record| {
            record
                .before
                .iter()
                .chain(record.after.iter())
                .flat_map(|record| record.values.keys().cloned())
        }))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    let mut rows = Vec::with_capacity(comparison.records.len());
    for record in &comparison.records {
        let changed_columns = changed_column_indices(&record.fields, &columns)?;
        rows.push(VersionRowDiff {
            key: record.key.to_string(),
            kind: row_change(record.change),
            before: record.before.as_ref().map(|r| record_values(r, &columns)),
            after: record.after.as_ref().map(|r| record_values(r, &columns)),
            changed_columns,
        });
    }
    let scanned_rows = comparison.before_rows + comparison.after_rows;
    let budget_exceeded = comparison.before_budget_exceeded || comparison.after_budget_exceeded;
    let completeness = match PartialReason::for_result(&request.scope, budget_exceeded) {
        None => ComparisonCompleteness::Complete,
        Some(reason) => ComparisonCompleteness::Partial {
            scanned_rows,
            reason: reason.code().to_owned(),
        },
    };
    Ok(VersionComparison {
        base_version: comparison.before_version,
        target_version: comparison.after_version,
        key_column: request.key_column.clone(),
        columns,
        schema,
        counts: DiffCounts {
            added: comparison.counts.added,
            removed: comparison.counts.removed,
            changed: comparison.counts.changed,
            unchanged: comparison.counts.unchanged,
        },
        rows,
        completeness,
        cost: ComparisonCost {
            rows_examined: scanned_rows,
            cells_examined: cells_examined(&comparison),
            display_rows_truncated: comparison.records_truncated,
        },
    })
}

/// Cells both scans read: each side's rows times that side's top-level columns.
fn cells_examined(comparison: &HistoryComparison) -> u64 {
    let top_level = comparison
        .schema
        .fields
        .iter()
        .filter(|field| !field.path.contains('.'));
    let before_columns = top_level
        .clone()
        .filter(|field| field.before.is_some())
        .count();
    let after_columns = top_level.filter(|field| field.after.is_some()).count();
    comparison
        .before_rows
        .saturating_mul(before_columns as u64)
        .saturating_add(comparison.after_rows.saturating_mul(after_columns as u64))
}

/// Positions in `columns` of the fields a record changed, matched by name
/// (field order in the record is not the layout order).
fn changed_column_indices(
    fields: &[sqlly_lance::history::HistoryFieldChange],
    columns: &[String],
) -> ManagementResult<Vec<usize>> {
    fields
        .iter()
        .filter(|field| field.change != HistoryChange::Unchanged)
        .map(|field| {
            columns
                .iter()
                .position(|column| column == &field.column)
                .ok_or_else(|| {
                    ManagementError::detected_message(
                        DetectedClass::InvalidInput,
                        crate::localization::deferred(
                            "lance.time_machine.error_changed_column_missing",
                            &[("column", field.column.as_str())],
                        ),
                    )
                })
        })
        .collect()
}

fn record_values(record: &HistoryRecord, columns: &[String]) -> Vec<Option<CellValue>> {
    columns
        .iter()
        .map(|column| {
            record
                .values
                .get(column)
                .map(|value| CellValue::String(value.to_string()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use sqlly_lance::history::HistoryFieldChange;

    use super::*;

    fn field(column: &str, change: HistoryChange) -> HistoryFieldChange {
        HistoryFieldChange {
            column: column.into(),
            change,
            before: None,
            after: None,
        }
    }

    #[test]
    fn changed_columns_use_field_names_instead_of_field_positions() {
        let columns = vec!["alpha".to_string(), "extra".to_string(), "zeta".to_string()];
        let fields = vec![
            field("extra", HistoryChange::Added),
            field("alpha", HistoryChange::Changed),
            field("zeta", HistoryChange::Unchanged),
        ];
        assert_eq!(changed_column_indices(&fields, &columns).unwrap(), [1, 0]);
        let unknown = [field("missing", HistoryChange::Changed)];
        assert!(changed_column_indices(&unknown, &columns).is_err());
    }
}
