//! The ledger as notes and grid rows.

use sqlly_core::{CellValue, ResultColumn};
use sqlly_services::spend::ledger::{Ledger, Source};
use sqlly_services::spend::report::{self, By, Total};
use sqlly_services::spend::{Decimal, Warehouse};
use sqlly_services::tool_read::{ReadError, ToolTable};

use crate::app::spend_gate::{money_text, price_text};
use crate::localization;

pub(super) fn by_label(by: By) -> &'static str {
    match by {
        By::Query => "workbench.spend.ledger.by_query",
        By::Tab => "workbench.spend.ledger.by_tab",
        By::User => "workbench.spend.ledger.by_user",
        By::Warehouse => "workbench.spend.ledger.by_warehouse",
        By::Day => "workbench.spend.ledger.by_day",
    }
}

pub(super) fn cost_text(total: &Total) -> String {
    match &total.cost {
        Some(cost) => money_text(cost),
        None => localization::text("workbench.spend.ledger.no_amount"),
    }
}

/// Everything a reader needs to know before trusting the figures.
pub(super) fn notes(ledger: &Ledger, total: &Total, by: By) -> Vec<String> {
    let mut notes = vec![match &ledger.price {
        Some(price) => price_text(price),
        None if ledger.warehouse == Warehouse::Databricks && total.cost.is_some() => {
            localization::text("workbench.spend.ledger.several_prices")
        }
        None => localization::text("workbench.spend.form.no_price"),
    }];
    for source in &ledger.sources {
        notes.push(lag_text(*source));
    }
    for (source, error) in &ledger.problems {
        let error = match error {
            ReadError::Failed(why) | ReadError::NotARead(why) => why.clone(),
            ReadError::EndedEarly => localization::text("workbench.shared.ended_early"),
            ReadError::Cancelled => localization::text("workbench.shared.cancelled"),
        };
        notes.push(localization::format(
            "workbench.spend.ledger.source_failed",
            &[("source", source.view()), ("error", error.as_str())],
        ));
    }
    if ledger.truncated() {
        notes.push(localization::format(
            "workbench.spend.ledger.truncated",
            &[
                ("shown", localization::count(ledger.queries.len())),
                ("all", localization::count(ledger.all_queries)),
            ],
        ));
    }
    if ledger.warehouses_cut {
        notes.push(localization::text("workbench.spend.ledger.warehouses_cut"));
    }
    if ledger.sources.contains(&Source::SnowflakeWarehouses) {
        notes.push(localization::text(
            "workbench.spend.ledger.cloud_services_note",
        ));
    }
    if ledger.shares_are_ours() && !matches!(by, By::Warehouse | By::Day) {
        notes.push(localization::text("workbench.spend.ledger.shares"));
    }
    if by == By::Tab {
        notes.push(localization::text("workbench.spend.ledger.tabs_note"));
    }
    if total.unpriced > 0 {
        notes.push(localization::format(
            "workbench.spend.ledger.unpriced",
            &[("count", localization::count(total.unpriced))],
        ));
    }
    if total.on_slots > 0 {
        notes.push(localization::format(
            "workbench.spend.ledger.on_slots",
            &[("count", localization::count(total.on_slots))],
        ));
    }
    notes
}

fn lag_text(source: Source) -> String {
    match source.lag_hours() {
        0 => localization::format(
            "workbench.spend.ledger.lag_none",
            &[("source", source.view())],
        ),
        hours => localization::format(
            "workbench.spend.ledger.lag_hours",
            &[
                ("source", source.view()),
                ("hours", hours.to_string().as_str()),
            ],
        ),
    }
}

/// The rows for the grid. Amounts stay exact: they are decimal text.
pub(super) fn table(ledger: &Ledger, by: By) -> ToolTable {
    let rows = report::group(ledger, by);
    let idle = rows.iter().any(|row| row.total.idle.is_some());
    let column = |name: String, kind: &str| ResultColumn {
        name,
        data_type: kind.into(),
        nullable: true,
    };
    let mut columns = vec![
        column(localization::text(by_label(by)), "text"),
        column(
            localization::text("workbench.spend.ledger.runs_column"),
            "bigint",
        ),
        column(ledger.warehouse.unit().name().to_string(), "decimal(38,9)"),
    ];
    if idle {
        columns.push(column(
            localization::text("workbench.spend.ledger.idle_column"),
            "decimal(38,9)",
        ));
    }
    columns.push(column(
        localization::text("workbench.spend.ledger.amount_column"),
        "decimal(38,9)",
    ));
    columns.push(column(
        localization::text("workbench.spend.ledger.currency_column"),
        "text",
    ));
    columns.push(column(
        localization::text("workbench.spend.ledger.unpriced_column"),
        "bigint",
    ));
    let whole = |n: u64| CellValue::I64(i64::try_from(n).unwrap_or(i64::MAX));
    let exact =
        |d: Option<Decimal>| d.map_or(CellValue::Null, |d| CellValue::String(d.to_string()));
    let rows = rows
        .into_iter()
        .map(|row| {
            let name = row
                .name
                .unwrap_or_else(|| localization::text("workbench.spend.ledger.not_named"));
            let mut cells = vec![
                CellValue::String(name),
                whole(row.total.runs),
                exact(Some(row.total.quantity)),
            ];
            if idle {
                cells.push(exact(row.total.idle));
            }
            cells.push(exact(row.total.cost.as_ref().map(|c| c.amount)));
            cells.push(
                row.total
                    .cost
                    .map_or(CellValue::Null, |c| CellValue::String(c.currency)),
            );
            cells.push(whole(row.total.unpriced + row.total.on_slots));
            cells
        })
        .collect();
    ToolTable {
        columns,
        rows,
        truncated: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_services::spend::ledger;

    #[test]
    fn a_query_without_an_amount_is_an_empty_cell_not_zero() {
        let ledger = Ledger {
            warehouse: Warehouse::BigQuery,
            read_at: chrono::DateTime::UNIX_EPOCH,
            days: 7,
            queries: vec![ledger::LedgerQuery {
                id: "a".into(),
                user: None,
                warehouse: None,
                tag: None,
                started: None,
                text: None,
                fingerprint: None,
                quantity: Some(Decimal::ONE),
                cost: Err(ledger::NoAmount::NoPrice),
                tab: None,
            }],
            all_queries: 1,
            warehouses: Vec::new(),
            warehouses_cut: false,
            price: None,
            problems: Vec::new(),
            sources: Vec::new(),
        };
        let table = table(&ledger, By::User);
        assert_eq!(table.columns.len(), table.rows[0].len());
        assert_eq!(table.rows[0][3], CellValue::Null);
        assert_eq!(table.rows[0][5], CellValue::I64(1));
    }
}
