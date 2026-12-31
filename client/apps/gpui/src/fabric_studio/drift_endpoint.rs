//! Live Schema drift's SQL side: the columns the lakehouse's SQL analytics
//! endpoint reports, read on request.
//!
//! The Delta side comes from the OneLake Delta log ([`super::table_health`]).
//! The SQL side needs a query on the endpoint, so it is read only when the
//! user clicks **Read SQL endpoint**: the view resolves the lakehouse's
//! endpoint connection ([`FabricStudioView::resolve_endpoint_connection`]),
//! the app runs [`sqlly_fabric::drift::sql_columns_query`] once per table on
//! it, and the rows come back through
//! [`FabricStudioView::apply_endpoint_columns`]. The connection is used for
//! this read only and is not saved. Nothing polls.
//!
//! **Refresh endpoint metadata** is Fabric Studio's one write: it asks
//! Fabric to sync the endpoint with the lakehouse's Delta tables now
//! ([`sqlly_fabric::refresh`]), waits for the result, then reads the
//! endpoint columns again so the comparison shows what changed.

use std::collections::HashMap;

use gpui::{AnyElement, Context, IntoElement, ParentElement, Styled, div, prelude::*};
use gpui_component::button::Button;
use gpui_component::{Disableable as _, Sizable as _};
use sqlly_core::CellValue;
use sqlly_fabric::ResourceKey;

use super::state::{DriftTarget, Failure, Load, Mode};
use super::{FabricStudioEvent, FabricStudioView, s};
use crate::localization::{format as tf, text as t};
use crate::theme::Theme;
use sqlly_fabric::devops::may_have_been_applied;
use sqlly_fabric::endpoint::EndpointLookup;
use sqlly_fabric::refresh::{RefreshOutcome, SyncStatus};
use sqlly_fabric::rest::ApiError;

/// The endpoint read for one lakehouse while it runs or after it failed. A
/// finished read lives in the drift reports themselves.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EndpointColumnsRead {
    /// Running in this load generation. One left by an earlier load (the
    /// account or mode changed while it ran) is not a read in progress:
    /// its answer is dropped, so it must not hold the button.
    Reading(u64),
    Failed(String),
}

/// Endpoint reads by lakehouse.
pub type EndpointReads = HashMap<ResourceKey, EndpointColumnsRead>;

/// A metadata refresh for one lakehouse's endpoint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EndpointRefresh {
    /// Running in this load generation (a refresh from an earlier load
    /// that never answered does not block the button).
    Running(u64),
    Done(RefreshOutcome),
    Failed(String),
}

/// Metadata refreshes by lakehouse.
pub type EndpointRefreshes = HashMap<ResourceKey, EndpointRefresh>;

/// A finished refresh in one or two sentences: the counts, then each failed
/// table with Fabric's reason.
pub fn refresh_summary(outcome: &RefreshOutcome) -> String {
    let Some((ok, failed, not_run)) = outcome.counts() else {
        return t("fabric_studio.drift_refresh.done_no_tables");
    };
    let mut text = tf(
        "fabric_studio.drift_refresh.done",
        &[
            ("synced", &ok.to_string()),
            ("failed", &failed.to_string()),
            ("not_run", &not_run.to_string()),
        ],
    );
    for table in outcome.tables.iter().flatten() {
        if table.status == SyncStatus::Failure {
            let reason = table
                .error
                .clone()
                .unwrap_or_else(|| t("fabric_studio.drift_refresh.no_reason"));
            text.push(' ');
            text.push_str(&tf(
                "fabric_studio.drift_refresh.table_failed",
                &[
                    ("table", table.table.as_str()),
                    ("message", reason.as_str()),
                ],
            ));
        }
    }
    text
}

/// Why a refresh failed, in one sentence.
fn refresh_failure_text(f: &Failure) -> String {
    match f {
        Failure::Api(ApiError::Forbidden { .. }) => t("fabric_studio.drift_refresh.forbidden"),
        Failure::Api(ApiError::OperationPending { .. }) => t("fabric_studio.drift_refresh.pending"),
        Failure::Api(ApiError::OperationFailed { message }) => tf(
            "fabric_studio.drift_refresh.failed",
            &[("message", message.as_str())],
        ),
        Failure::Api(e) if e.code().is_some_and(|c| c.contains("LockConflict")) => {
            t("fabric_studio.drift_refresh.busy")
        }
        Failure::Api(e) if may_have_been_applied(e) => tf(
            "fabric_studio.drift_refresh.unclear",
            &[("message", super::api_error_line(e).as_str())],
        ),
        other => super::endpoint::failure_text(other, sqlly_fabric::endpoint::EndpointKind::Sql),
    }
}

/// One table the endpoint was asked about: the drift report's table name,
/// the schema and table the query used, the `(column, type)` rows it
/// returned, and when the endpoint last changed the table. No rows means
/// the endpoint does not show the table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EndpointColumns {
    pub table: String,
    pub schema: String,
    pub name: String,
    pub rows: Vec<(String, String)>,
    pub table_modified_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// A table to read: the drift report's name, then the schema and table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EndpointTable {
    pub table: String,
    pub schema: String,
    pub name: String,
}

/// The `(column_name, data_type)` pairs of a [`sqlly_fabric::drift::sql_columns_query`]
/// result set. Rows whose first two cells are not text are skipped.
pub fn column_rows(rows: &[Vec<CellValue>]) -> Vec<(String, String)> {
    rows.iter()
        .filter_map(|r| match (r.first(), r.get(1)) {
            (Some(CellValue::String(name)), Some(CellValue::String(ty))) => {
                Some((name.clone(), ty.clone()))
            }
            _ => None,
        })
        .collect()
}

/// Tables one [`lakehouse_columns_query`] asks about. Keeps the statement
/// and its result well inside what one batch carries.
pub const TABLES_PER_QUERY: usize = 100;

/// Rows one [`lakehouse_columns_query`] may return. A result this long may
/// have been cut short, and is then read table by table instead.
pub const COLUMN_ROWS_CAP: usize = 100_000;

const COLUMNS_FROM: &str = "FROM INFORMATION_SCHEMA.COLUMNS AS c";

/// One query for the columns of every table in `tables`: the
/// [`sqlly_fabric::drift::sql_columns_query`] columns (same type folding,
/// taken from that query) behind `table_schema, table_name`, ordered by
/// table then ordinal position. Identifiers are N'' literals with `'`
/// doubled. `None` for no tables.
pub fn lakehouse_columns_query(tables: &[EndpointTable]) -> Option<String> {
    if tables.is_empty() {
        return None;
    }
    let one = sqlly_fabric::drift::sql_columns_query("", "");
    let columns = one
        .split_once(COLUMNS_FROM)?
        .0
        .trim_end()
        .strip_prefix("SELECT ")?;
    let lit = |s: &str| format!("N'{}'", s.replace('\'', "''"));
    let wanted: Vec<String> = tables
        .iter()
        .map(|t| {
            format!(
                "(c.TABLE_SCHEMA = {} AND c.TABLE_NAME = {})",
                lit(&t.schema),
                lit(&t.name)
            )
        })
        .collect();
    Some(format!(
        "SELECT c.TABLE_SCHEMA AS table_schema, c.TABLE_NAME AS table_name,\n       {columns}\n\
         {COLUMNS_FROM}\n\
         WHERE {}\n\
         ORDER BY c.TABLE_SCHEMA, c.TABLE_NAME, c.ORDINAL_POSITION;",
        wanted.join("\n   OR ")
    ))
}

/// Splits a [`lakehouse_columns_query`] result by table, in the order of
/// `tables`. A table with no rows is one the endpoint does not show. Names
/// are matched exactly, then without regard to case (an endpoint with a
/// case-insensitive collation answers in its own spelling).
pub fn columns_by_table(
    tables: Vec<EndpointTable>,
    rows: &[Vec<CellValue>],
) -> Vec<EndpointColumns> {
    fn text(cell: Option<&CellValue>) -> Option<&str> {
        match cell {
            Some(CellValue::String(text)) => Some(text.as_str()),
            _ => None,
        }
    }
    let mut exact: HashMap<(&str, &str), Vec<&[CellValue]>> = HashMap::new();
    for row in rows {
        if let (Some(schema), Some(name)) = (text(row.first()), text(row.get(1))) {
            exact
                .entry((schema, name))
                .or_default()
                .push(row.get(2..).unwrap_or_default());
        }
    }
    let folded: HashMap<(String, String), (&str, &str)> = exact
        .keys()
        .map(|&(schema, name)| ((schema.to_lowercase(), name.to_lowercase()), (schema, name)))
        .collect();
    tables
        .into_iter()
        .map(|table| {
            let found = exact
                .get(&(table.schema.as_str(), table.name.as_str()))
                .or_else(|| {
                    folded
                        .get(&(table.schema.to_lowercase(), table.name.to_lowercase()))
                        .and_then(|key| exact.get(key))
                });
            let own: Vec<Vec<CellValue>> = found
                .map(|rows| rows.iter().map(|r| r.to_vec()).collect())
                .unwrap_or_default();
            EndpointColumns {
                rows: column_rows(&own),
                table_modified_at: table_modified_at(&own),
                table: table.table,
                schema: table.schema,
                name: table.name,
            }
        })
        .collect()
}

/// The `table_modified_at` cell of a [`sqlly_fabric::drift::sql_columns_query`]
/// result set (third column, the same on every row). `None` when absent or
/// unreadable.
pub fn table_modified_at(rows: &[Vec<CellValue>]) -> Option<chrono::DateTime<chrono::Utc>> {
    rows.iter().find_map(|r| match r.get(2) {
        Some(CellValue::String(text)) => sqlly_fabric::drift::parse_table_modified_at(text),
        _ => None,
    })
}

/// The read of `lakehouse` as load `generation` sees it: one still marked
/// as running from an earlier load is absent.
pub fn current_read<'a>(
    reads: &'a EndpointReads,
    lakehouse: &ResourceKey,
    generation: u64,
) -> Option<&'a EndpointColumnsRead> {
    reads
        .get(lakehouse)
        .filter(|read| !matches!(read, EndpointColumnsRead::Reading(asked) if *asked != generation))
}

impl FabricStudioView {
    /// "Read SQL endpoint": reads the endpoint columns of every drift table
    /// of `lakehouse`.
    pub(super) fn read_drift_endpoint(&mut self, lakehouse: ResourceKey, cx: &mut Context<Self>) {
        let tables: Vec<EndpointTable> = self
            .state
            .drift
            .ready()
            .map(|targets| {
                targets
                    .iter()
                    .filter(|t| t.lakehouse == lakehouse)
                    .map(|t| {
                        let (schema, name) = super::split_table_name(&t.report.table);
                        EndpointTable {
                            table: t.report.table.clone(),
                            schema,
                            name,
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
        if tables.is_empty() {
            return;
        }
        let generation = self.generation;
        self.drift_endpoint
            .insert(lakehouse.clone(), EndpointColumnsRead::Reading(generation));
        cx.notify();
        let key = lakehouse.clone();
        self.resolve_endpoint_connection(lakehouse, cx, move |this, result, cx| match result {
            Ok(conn) => cx.emit(FabricStudioEvent::ReadEndpointColumns {
                lakehouse: key,
                generation,
                conn,
                tables,
            }),
            Err(load) => {
                this.drift_endpoint.insert(
                    key,
                    EndpointColumnsRead::Failed(super::endpoint::unavailable_text(&load)),
                );
                cx.notify();
            }
        });
    }

    /// The endpoint read of `lakehouse`, if it is running now or failed. A
    /// read left running by an earlier load counts as none.
    fn endpoint_read(&self, lakehouse: &ResourceKey) -> Option<&EndpointColumnsRead> {
        current_read(&self.drift_endpoint, lakehouse, self.generation)
    }

    fn refresh_running(&self, lakehouse: &ResourceKey) -> bool {
        matches!(
            self.drift_refresh.get(lakehouse),
            Some(EndpointRefresh::Running(g)) if *g == self.generation
        )
    }

    /// "Refresh endpoint metadata": asks Fabric to sync `lakehouse`'s SQL
    /// analytics endpoint, waits for it, then reads the endpoint columns
    /// again.
    pub(super) fn refresh_drift_endpoint(
        &mut self,
        lakehouse: ResourceKey,
        cx: &mut Context<Self>,
    ) {
        if self.refresh_running(&lakehouse) {
            return;
        }
        self.drift_refresh
            .insert(lakehouse.clone(), EndpointRefresh::Running(self.generation));
        cx.notify();
        let key = lakehouse.clone();
        self.resolve_endpoint(lakehouse, cx, move |this, cx| {
            let endpoint_id = match this.endpoint_state(&key) {
                Some(Load::Ready(EndpointLookup::Sql(ep))) => match ep.endpoint_id {
                    Some(id) => id,
                    None => {
                        this.drift_refresh.insert(
                            key,
                            EndpointRefresh::Failed(t(
                                "fabric_studio.drift_refresh.no_endpoint_id",
                            )),
                        );
                        return;
                    }
                },
                state => {
                    let text = super::endpoint::unavailable_text(
                        &state.unwrap_or(Load::Ready(EndpointLookup::Missing)),
                    );
                    this.drift_refresh
                        .insert(key, EndpointRefresh::Failed(text));
                    return;
                }
            };
            this.start_endpoint_refresh(key, endpoint_id, cx);
        });
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn start_endpoint_refresh(
        &mut self,
        lakehouse: ResourceKey,
        endpoint_id: String,
        cx: &mut Context<Self>,
    ) {
        let workspace_id = lakehouse.workspace_id.clone();
        let change = self.sent_change(Some(&workspace_id), self.item_name(&lakehouse));
        self.send_change(
            sqlly_fabric::rest::FABRIC_SCOPE,
            super::Op::Plain,
            change,
            cx,
            async move |live, _progress| {
                let client = live.client();
                // No table list: the whole endpoint syncs, as the portal's
                // refresh does, so table names never need a schema guess.
                client
                    .refresh_sql_endpoint_metadata(&workspace_id, &endpoint_id, &[])
                    .await
            },
            |result| match result {
                Ok(Ok(outcome)) => {
                    let failed = outcome.counts().is_some_and(|(_, failed, _)| failed > 0);
                    let tone = if failed {
                        super::Severity::Warning
                    } else {
                        super::Severity::Info
                    };
                    (tone, refresh_summary(outcome))
                }
                Ok(Err(e)) => (
                    super::Severity::Error,
                    refresh_failure_text(&Failure::Api(e.clone())),
                ),
                Err(f) => (super::Severity::Error, refresh_failure_text(f)),
            },
            move |this, result, cx| {
                let result = match result {
                    Ok(Ok(outcome)) => Ok(outcome),
                    Ok(Err(e)) => Err(Failure::Api(e)),
                    Err(f) => Err(f),
                };
                match result {
                    Ok(outcome) => {
                        this.drift_refresh
                            .insert(lakehouse.clone(), EndpointRefresh::Done(outcome));
                        // Show what the sync changed.
                        this.read_drift_endpoint(lakehouse, cx);
                    }
                    Err(f) => {
                        this.drift_refresh
                            .insert(lakehouse, EndpointRefresh::Failed(refresh_failure_text(&f)));
                    }
                }
            },
        );
    }

    #[cfg(target_arch = "wasm32")]
    fn start_endpoint_refresh(
        &mut self,
        lakehouse: ResourceKey,
        _endpoint_id: String,
        _cx: &mut Context<Self>,
    ) {
        self.drift_refresh.remove(&lakehouse);
    }

    /// The app's answer to [`FabricStudioEvent::ReadEndpointColumns`]: the
    /// columns per table, or the error that stopped the read. `identity` is
    /// the account the query ran as, for the Evidence block. `generation` is
    /// the load the read was asked in: an answer for an earlier load (the
    /// account or mode changed meanwhile) is dropped, so one account's
    /// columns never land in another's drift report.
    pub fn apply_endpoint_columns(
        &mut self,
        lakehouse: ResourceKey,
        generation: u64,
        result: Result<Vec<EndpointColumns>, String>,
        identity: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if generation != self.generation {
            if self.drift_endpoint.get(&lakehouse)
                == Some(&EndpointColumnsRead::Reading(generation))
            {
                self.drift_endpoint.remove(&lakehouse);
            }
            return;
        }
        match result {
            Err(message) => {
                self.drift_endpoint
                    .insert(lakehouse, EndpointColumnsRead::Failed(message));
            }
            Ok(tables) => {
                self.drift_endpoint.remove(&lakehouse);
                let observed_at = chrono::Utc::now();
                for tc in tables {
                    let sql = (!tc.rows.is_empty()).then(|| {
                        sqlly_fabric::drift::sql_schema_from_rows(
                            &tc.schema,
                            &tc.name,
                            observed_at,
                            tc.table_modified_at,
                            identity.clone(),
                            tc.rows,
                        )
                    });
                    super::table_health::set_endpoint_columns(
                        &mut self.state,
                        &lakehouse,
                        &tc.table,
                        sql,
                    );
                }
            }
        }
        cx.notify();
    }

    /// The line above a live drift comparison: Read SQL endpoint (or Read
    /// again once read, to compare after the endpoint's metadata sync),
    /// Refresh endpoint metadata, and what each is doing or how it ended. `None` with sample data,
    /// whose endpoint side is built in.
    pub(super) fn drift_endpoint_bar(
        &self,
        target: &DriftTarget,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if !matches!(self.state.mode, Mode::Live { .. }) {
            return None;
        }
        let state = self.endpoint_read(&target.lakehouse);
        let not_read = target.report.endpoint_not_read();
        let reading = matches!(state, Some(EndpointColumnsRead::Reading(_)));
        let text = match state {
            Some(EndpointColumnsRead::Reading(_)) => {
                Some(t("fabric_studio.drift_endpoint.reading"))
            }
            Some(EndpointColumnsRead::Failed(message)) => Some(tf(
                "fabric_studio.drift_endpoint.failed",
                &[("message", message.as_str())],
            )),
            None if not_read => Some(t("fabric_studio.drift_endpoint.intro")),
            None => None,
        };
        let label = if not_read {
            t("fabric_studio.drift_endpoint.read")
        } else {
            t("fabric_studio.drift_endpoint.read_again")
        };
        let refreshing = self.refresh_running(&target.lakehouse);
        let refresh_text = match self.drift_refresh.get(&target.lakehouse) {
            Some(EndpointRefresh::Running(_)) if refreshing => {
                Some(t("fabric_studio.drift_refresh.running"))
            }
            Some(EndpointRefresh::Done(outcome)) => Some(refresh_summary(outcome)),
            Some(EndpointRefresh::Failed(message)) => Some(message.clone()),
            _ => None,
        };
        let lakehouse = target.lakehouse.clone();
        let refresh_lakehouse = target.lakehouse.clone();
        Some(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(s(8.0))
                .min_w_0()
                .text_color(Theme::text_dim())
                .child(
                    Button::new("fabric-drift-read-endpoint")
                        .small()
                        .outline()
                        .disabled(reading)
                        .label(label)
                        .tooltip(t("fabric_studio.drift_endpoint.read_tooltip"))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.read_drift_endpoint(lakehouse.clone(), cx)
                        })),
                )
                .child(
                    Button::new("fabric-drift-refresh-endpoint")
                        .small()
                        .outline()
                        .disabled(refreshing || reading)
                        .label(t("fabric_studio.drift_refresh.button"))
                        .tooltip(t("fabric_studio.drift_refresh.tooltip"))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.refresh_drift_endpoint(refresh_lakehouse.clone(), cx)
                        })),
                )
                .when_some(text, |d, text| {
                    d.child(div().flex_1().min_w_0().whitespace_normal().child(text))
                })
                .when_some(refresh_text, |d, text| {
                    d.child(div().w_full().min_w_0().whitespace_normal().child(text))
                })
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn column_rows_keep_name_and_type_pairs_in_order() {
        let rows = vec![
            vec![
                CellValue::String("OrderId".into()),
                CellValue::String("bigint".into()),
            ],
            vec![CellValue::Null, CellValue::String("int".into())],
            vec![
                CellValue::String("Region".into()),
                CellValue::String("varchar(8000)".into()),
            ],
        ];
        assert_eq!(
            column_rows(&rows),
            vec![
                ("OrderId".to_string(), "bigint".to_string()),
                ("Region".to_string(), "varchar(8000)".to_string()),
            ]
        );
    }

    fn table(schema: &str, name: &str) -> EndpointTable {
        EndpointTable {
            table: format!("{schema}.{name}"),
            schema: schema.into(),
            name: name.into(),
        }
    }

    fn row(cells: &[&str]) -> Vec<CellValue> {
        cells
            .iter()
            .map(|c| CellValue::String((*c).into()))
            .collect()
    }

    #[test]
    fn a_read_left_running_by_an_earlier_load_is_no_read() {
        let lakehouse = ResourceKey {
            workspace_id: "w".into(),
            item_id: "lh".into(),
        };
        let mut reads = EndpointReads::new();
        reads.insert(lakehouse.clone(), EndpointColumnsRead::Reading(4));
        assert_eq!(
            current_read(&reads, &lakehouse, 4),
            Some(&EndpointColumnsRead::Reading(4))
        );
        assert_eq!(current_read(&reads, &lakehouse, 5), None);
        // A failure stays on show until the next read.
        reads.insert(lakehouse.clone(), EndpointColumnsRead::Failed("no".into()));
        assert!(current_read(&reads, &lakehouse, 5).is_some());
    }

    #[test]
    fn one_query_asks_for_every_table_of_the_lakehouse() {
        let sql = lakehouse_columns_query(&[table("dbo", "orders"), table("sales", "o'brien")])
            .expect("a query");
        assert_eq!(sql.matches("INFORMATION_SCHEMA.COLUMNS").count(), 1);
        assert!(
            sql.starts_with("SELECT c.TABLE_SCHEMA AS table_schema, c.TABLE_NAME AS table_name,")
        );
        assert!(sql.contains("(c.TABLE_SCHEMA = N'dbo' AND c.TABLE_NAME = N'orders')"));
        assert!(sql.contains("OR (c.TABLE_SCHEMA = N'sales' AND c.TABLE_NAME = N'o''brien')"));
        // The same type folding and modify date as the one-table query.
        assert!(sql.contains("AS column_name") && sql.contains("END AS data_type"));
        assert!(sql.contains("AS table_modified_at"));
        assert!(sql.ends_with("ORDER BY c.TABLE_SCHEMA, c.TABLE_NAME, c.ORDINAL_POSITION;"));
        assert_eq!(sql.matches("WHERE c.TABLE_SCHEMA").count(), 0, "{sql}");
        assert_eq!(lakehouse_columns_query(&[]), None);
    }

    #[test]
    fn the_rows_of_one_query_are_split_by_table() {
        let rows = vec![
            row(&[
                "dbo",
                "orders",
                "OrderId",
                "bigint",
                "2026-12-09T08:00:00.000",
            ]),
            row(&[
                "dbo",
                "orders",
                "Region",
                "varchar(8000)",
                "2026-12-09T08:00:00.000",
            ]),
            row(&["Sales", "Customers", "Id", "int", "2026-12-08T07:30:00.000"]),
        ];
        let out = columns_by_table(
            vec![
                table("sales", "customers"),
                table("dbo", "missing"),
                table("dbo", "orders"),
            ],
            &rows,
        );
        assert_eq!(out.len(), 3, "one answer per table asked, in that order");
        assert_eq!(out[0].table, "sales.customers");
        assert_eq!(out[0].rows, vec![("Id".to_string(), "int".to_string())]);
        assert!(out[0].table_modified_at.is_some());
        assert!(out[1].rows.is_empty(), "the endpoint does not show it");
        assert_eq!(out[1].table_modified_at, None);
        assert_eq!(
            out[2].rows,
            vec![
                ("OrderId".to_string(), "bigint".to_string()),
                ("Region".to_string(), "varchar(8000)".to_string()),
            ]
        );
    }

    #[test]
    fn refresh_summary_counts_and_names_failed_tables() {
        use sqlly_fabric::refresh::TableSyncStatus;
        let table = |name: &str, status: SyncStatus, error: Option<&str>| TableSyncStatus {
            table: name.into(),
            status,
            start: None,
            end: None,
            last_successful_sync: None,
            error: error.map(str::to_string),
        };
        let outcome = RefreshOutcome {
            tables: Some(vec![
                table("dbo.orders", SyncStatus::Success, None),
                table(
                    "dbo.events",
                    SyncStatus::Failure,
                    Some("Delta table not found."),
                ),
                table("dbo.raw", SyncStatus::NotRun, None),
            ]),
        };
        let text = refresh_summary(&outcome);
        assert!(text.contains("dbo.events"), "{text}");
        assert!(text.contains("Delta table not found."), "{text}");
        assert!(!text.contains("dbo.orders"), "{text}");
        assert_ne!(refresh_summary(&RefreshOutcome { tables: None }), text);
    }

    #[test]
    fn column_rows_of_an_empty_result_mean_the_table_is_not_shown() {
        assert!(column_rows(&[]).is_empty());
    }
}
