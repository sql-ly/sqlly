//! Whether the expected record passes a metadata filter, checked with
//! bounded, read-only SQL at the case's pinned version. The Detective uses it
//! to compare the original filter with a user-edited one (for example
//! `region = 'US'` against `region IN ('US','CA')`). Both lookups are
//! reconstructions, labeled counterfactual; they do not read engine-internal
//! candidate lists.

use super::*;

/// One filter checked against the expected record.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct FilterAcceptanceRow {
    pub expression: String,
    /// The exact SQL that was executed, for the evidence panel.
    pub sql: String,
    /// Matching target rows that pass the filter (bounded).
    pub accepted_rows: usize,
    /// Every matching target row passes the filter.
    pub accepted: bool,
    /// Both the unfiltered and filtered lookups stayed inside the bound, so
    /// `accepted` is exact rather than a lower bound.
    pub complete: bool,
}

/// The target lookup without a filter, then each filter on top of it.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct TargetFilterAcceptance {
    pub dataset_version: u64,
    pub target_rows: usize,
    pub target_truncated: bool,
    pub filters: Vec<FilterAcceptanceRow>,
}

impl TargetFilterAcceptance {
    pub fn target_exists(&self) -> bool {
        self.target_rows > 0
    }
}

impl RetrievalDetective<'_> {
    pub async fn target_filter_acceptance(
        &self,
        case: &DetectiveCase,
        filters: &[String],
        cancellation: &CancellationToken,
    ) -> std::result::Result<TargetFilterAcceptance, String> {
        let max = case.limits().max_target_matches;
        let id_type = self
            .adapter
            .schema(
                &case.original_run().config().dataset.table,
                Some(case.original_run().resolved_dataset().version),
                cancellation,
            )
            .await
            .ok()
            .and_then(|schema| {
                schema
                    .arrow_schema
                    .field_with_name(&case.target().id_column)
                    .ok()
                    .map(|field| field.data_type().clone())
            });
        let base_sql = target_lookup_sql(case, 0, false, None, id_type.as_ref());
        let base = self
            .lookup_target(case, base_sql, 0, false, max, cancellation)
            .await?;
        let mut rows = Vec::with_capacity(filters.len());
        for expression in filters {
            if expression.trim().is_empty() {
                return Err("a filter expression is empty".into());
            }
            let sql = target_lookup_sql(case, 0, false, Some(expression), id_type.as_ref());
            let filtered = self
                .lookup_target(case, sql.clone(), 0, false, max, cancellation)
                .await?;
            let complete = !filtered.truncated && !base.truncated;
            rows.push(FilterAcceptanceRow {
                expression: expression.clone(),
                sql,
                accepted_rows: filtered.rows.len(),
                accepted: !base.rows.is_empty()
                    && complete
                    && filtered.rows.len() == base.rows.len(),
                complete,
            });
        }
        Ok(TargetFilterAcceptance {
            dataset_version: case.original_run().resolved_dataset().version,
            target_rows: base.rows.len(),
            target_truncated: base.truncated,
            filters: rows,
        })
    }
}

/// Check the expected record against each filter at the case's pinned version.
pub async fn target_filter_acceptance(
    adapter: &LanceAdapter,
    case: &DetectiveCase,
    filters: &[String],
    cancellation: CancellationToken,
) -> std::result::Result<TargetFilterAcceptance, String> {
    RetrievalDetective::new(adapter)
        .target_filter_acceptance(case, filters, &cancellation)
        .await
}
