//! View Dependencies / Find Usages dialog for one server-explorer object.
//!
//! Two bounded, read-only sections for the object the dialog was opened on:
//! DEPENDENCIES (catalog-declared references in both directions — what the
//! target uses and what uses the target) and USAGES (a textual search for the
//! object's name across stored module source). Both are engine-dispatched:
//! SQL Server reads `sys.sql_expression_dependencies` / `sys.sql_modules`,
//! PostgreSQL reads `pg_depend` / `pg_constraint` / stored source, MySQL and
//! MariaDB combine foreign keys with visible stored definitions, and SQLite
//! combines `sqlite_schema` SQL with `PRAGMA foreign_key_list`. Results name
//! best-effort limitations and permission gaps instead of presenting textual
//! matches as exhaustive. Each section offers "Open as Query" for refinement.

use gpui::{
    Entity, EventEmitter, FocusHandle, IntoElement, ParentElement, Render, Styled, Window, div, px,
};
use gpui_component::Disableable as _;
use gpui_component::Sizable as _;
use gpui_component::button::Button;
use sqlly_datatable::SqllyDataTable;
use sqlly_lang::sqlmodel::{ConnectionKind, DatabaseType};
use sqlly_services::metadata::dependencies;

use crate::dialog::{Dialog, DialogFrame};
use crate::theme::Theme;
use crate::tool_dialog::{
    TOOL_QUERY_ROW_CAP, ToolDialogContext, ToolDialogEvent, ToolQueryOutcome,
};

fn metadata_note(db: DatabaseType) -> String {
    crate::localization::text(match db.connection_kind() {
        ConnectionKind::Tds => "explorer.object_dependencies.metadata_sql_server",
        ConnectionKind::PostgresWire => "explorer.object_dependencies.metadata_postgres",
        ConnectionKind::MySqlWire => "explorer.object_dependencies.metadata_mysql",
        ConnectionKind::SqliteFile | ConnectionKind::HranaHttp => {
            "explorer.object_dependencies.metadata_sqlite"
        }
        ConnectionKind::DuckDbFile => "explorer.object_dependencies.metadata_duckdb",
        ConnectionKind::ClickHouseHttp => "explorer.object_dependencies.metadata_clickhouse",
        ConnectionKind::OracleNet => "explorer.object_dependencies.metadata_oracle",
        _ => "explorer.object_dependencies.metadata_unsupported",
    })
}

fn permission_note(db: DatabaseType) -> String {
    crate::localization::text(match db.connection_kind() {
        ConnectionKind::Tds => "explorer.object_dependencies.permission_sql_server",
        ConnectionKind::PostgresWire => "explorer.object_dependencies.permission_postgres",
        ConnectionKind::MySqlWire => "explorer.object_dependencies.permission_mysql",
        ConnectionKind::SqliteFile | ConnectionKind::HranaHttp => {
            "explorer.object_dependencies.permission_sqlite"
        }
        ConnectionKind::DuckDbFile => "explorer.object_dependencies.permission_duckdb",
        ConnectionKind::ClickHouseHttp => "explorer.object_dependencies.permission_clickhouse",
        ConnectionKind::OracleNet => "explorer.object_dependencies.permission_oracle",
        _ => "explorer.object_dependencies.permission_unsupported",
    })
}

/// Dependencies of the object, both directions, as the dialog's grid shows
/// them. `None` when the engine has no dependency catalog wired.
pub fn dependencies_sql(db: DatabaseType, schema: &str, name: &str) -> Option<String> {
    dependencies::dependencies_sql(db, schema, name, TOOL_QUERY_ROW_CAP)
}

/// Stored source that mentions the object's name.
pub fn usages_sql(db: DatabaseType, schema: &str, name: &str) -> Option<String> {
    dependencies::usages_sql(db, schema, name, TOOL_QUERY_ROW_CAP)
}

// ---------------------------------------------------------------------------
// The view
// ---------------------------------------------------------------------------

/// Which of the two sections a shared handler acts on.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SectionKind {
    Dependencies,
    Usages,
}

/// Per-section state: the engine's SQL (`None` when unsupported), the load
/// flag, the first error as honest text, and the built grid when rows landed.
#[derive(Default)]
struct SectionState {
    sql: Option<String>,
    loading: bool,
    error: Option<String>,
    grid: Option<Entity<SqllyDataTable>>,
    row_count: usize,
}

impl SectionState {
    fn truncated(&self) -> bool {
        self.row_count >= TOOL_QUERY_ROW_CAP
    }
}

pub struct ObjectDependenciesView {
    context: ToolDialogContext,
    /// Target object name, unqualified (used in the usages empty-state).
    name: String,
    /// Kind label the explorer opened this for ("Table", "View", …).
    kind_label: String,
    /// Display-qualified name (`schema.name`, or just `name`).
    qualified: String,
    /// Capability reason when this engine has no dependency metadata.
    unsupported_reason: Option<String>,
    completeness_note: String,
    permission_note: String,
    deps: SectionState,
    usages: SectionState,
    refresh_generation: u64,
    focus_handle: FocusHandle,
    frame: DialogFrame,
}

impl EventEmitter<ToolDialogEvent> for ObjectDependenciesView {}

impl ObjectDependenciesView {
    pub fn new(
        context: ToolDialogContext,
        schema: String,
        name: String,
        kind_label: &str,
        cx: &mut gpui::Context<Self>,
    ) -> Self {
        let db = context.profile.database_type;
        let qualified = if schema.is_empty() {
            name.clone()
        } else {
            format!("{schema}.{name}")
        };
        let mut this = Self {
            context,
            name,
            kind_label: kind_label.to_string(),
            qualified,
            unsupported_reason: crate::capabilities::dependencies(db).reason(),
            completeness_note: metadata_note(db),
            permission_note: permission_note(db),
            deps: SectionState::default(),
            usages: SectionState::default(),
            refresh_generation: 0,
            focus_handle: cx.focus_handle(),
            // Fixed frame: the two section grids manage their own scrolling.
            frame: DialogFrame::new(Theme::scaled(860.0), Theme::scaled(560.0)),
        };
        this.deps.sql = dependencies_sql(db, &schema, &this.name);
        this.usages.sql = usages_sql(db, &schema, &this.name);
        this.refresh(cx);
        this
    }

    /// Re-run both section queries. Outcomes from a superseded refresh are
    /// dropped by the generation check in the apply methods.
    fn refresh(&mut self, cx: &mut gpui::Context<Self>) {
        self.refresh_generation += 1;
        let generation = self.refresh_generation;
        if let Some(sql) = self.deps.sql.clone() {
            self.deps.loading = true;
            self.deps.error = None;
            crate::tool_dialog::run_query(&self.context, sql, cx, move |this, outcome, cx| {
                this.apply_dependencies_outcome(generation, outcome, cx);
            });
        }
        if let Some(sql) = self.usages.sql.clone() {
            self.usages.loading = true;
            self.usages.error = None;
            crate::tool_dialog::run_query(&self.context, sql, cx, move |this, outcome, cx| {
                this.apply_usages_outcome(generation, outcome, cx);
            });
        }
        cx.notify();
    }

    fn apply_dependencies_outcome(
        &mut self,
        generation: u64,
        outcome: ToolQueryOutcome,
        cx: &mut gpui::Context<Self>,
    ) {
        if self.refresh_generation != generation {
            return;
        }
        Self::apply_outcome(&mut self.deps, outcome, cx);
        cx.notify();
    }

    fn apply_usages_outcome(
        &mut self,
        generation: u64,
        outcome: ToolQueryOutcome,
        cx: &mut gpui::Context<Self>,
    ) {
        if self.refresh_generation != generation {
            return;
        }
        Self::apply_outcome(&mut self.usages, outcome, cx);
        cx.notify();
    }

    fn apply_outcome(section: &mut SectionState, outcome: ToolQueryOutcome, cx: &mut gpui::App) {
        section.loading = false;
        if let Some(err) = outcome.error {
            section.error = Some(err);
            section.grid = None;
            section.row_count = 0;
            return;
        }
        let set = outcome.sets.into_iter().next().unwrap_or_default();
        section.error = None;
        section.row_count = set.rows.len();
        section.grid = if set.rows.is_empty() {
            None
        } else {
            crate::tool_dialog::build_result_grid(&set, cx)
        };
    }

    /// Script the section's SQL into an editor tab for the user to run or
    /// refine, then dismiss (mirrors Query Store's open-selected flow).
    fn open_section(&mut self, kind: SectionKind, cx: &mut gpui::Context<Self>) {
        let sql = match kind {
            SectionKind::Dependencies => self.deps.sql.clone(),
            SectionKind::Usages => self.usages.sql.clone(),
        };
        match sql {
            Some(sql) => {
                cx.emit(ToolDialogEvent::ScriptToEditor { sql });
                cx.emit(ToolDialogEvent::Close);
            }
            None => cx.emit(ToolDialogEvent::Status {
                level: crate::app::StatusLevel::Info,
                message: crate::localization::text("explorer.object_dependencies.no_section_sql"),
            }),
        }
    }

    fn close(&mut self, cx: &mut gpui::Context<Self>) {
        cx.emit(ToolDialogEvent::Close);
    }

    fn render_section(&self, kind: SectionKind, cx: &mut gpui::Context<Self>) -> gpui::AnyElement {
        let s = Theme::scaled;
        let (section, label, open_id) = match kind {
            SectionKind::Dependencies => (
                &self.deps,
                "explorer.object_dependencies.dependencies_section",
                "od-deps-open",
            ),
            SectionKind::Usages => (
                &self.usages,
                "explorer.object_dependencies.usages_section",
                "od-usages-open",
            ),
        };
        let empty_text = match kind {
            SectionKind::Dependencies => crate::localization::format(
                "explorer.object_dependencies.dependencies_empty",
                &[("object", &self.qualified)],
            ),
            SectionKind::Usages => crate::localization::format(
                "explorer.object_dependencies.usages_empty",
                &[("object", &self.name)],
            ),
        };

        let content: gpui::AnyElement = if section.sql.is_none() {
            div()
                .p(px(s(12.0)))
                .text_color(Theme::text_dim())
                .text_size(px(Theme::font_size_ratio(0.87)))
                .whitespace_normal()
                .child(self.unsupported_reason.clone().unwrap_or_else(|| {
                    crate::localization::text("explorer.object_dependencies.unsupported")
                }))
                .into_any_element()
        } else if section.loading {
            div()
                .p(px(s(12.0)))
                .text_color(Theme::text_dim())
                .child(crate::localization::text(
                    if kind == SectionKind::Dependencies {
                        "explorer.object_dependencies.dependencies_loading"
                    } else {
                        "explorer.object_dependencies.usages_loading"
                    },
                ))
                .into_any_element()
        } else if let Some(error) = &section.error {
            div()
                .p(px(s(12.0)))
                .text_color(Theme::error())
                .text_size(px(Theme::font_size_ratio(0.87)))
                .whitespace_normal()
                .child(crate::localization::format(
                    "explorer.object_dependencies.query_failed",
                    &[
                        ("section", &crate::localization::text(label)),
                        ("error", error),
                        ("permission", &self.permission_note),
                    ],
                ))
                .into_any_element()
        } else if let Some(grid) = &section.grid {
            div().size_full().child(grid.clone()).into_any_element()
        } else {
            div()
                .p(px(s(12.0)))
                .text_color(Theme::text_dim())
                .child(empty_text)
                .into_any_element()
        };

        let mut header = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(s(8.0)))
            .child(
                div()
                    .text_size(px(Theme::font_size_ratio(0.93)))
                    .text_color(Theme::text())
                    .child(crate::localization::text(label)),
            );
        if section.truncated() {
            header = header.child(
                div()
                    .text_size(px(Theme::font_size_ratio(0.74)))
                    .text_color(Theme::text_dim())
                    .child(crate::localization::format(
                        "explorer.object_dependencies.truncated",
                        &[("count", &TOOL_QUERY_ROW_CAP.to_string())],
                    )),
            );
        }
        header = header.child(div().flex_1()).child(
            Button::new(open_id)
                .small()
                .label(crate::localization::text(
                    "explorer.object_dependencies.open_query_button",
                ))
                .disabled(section.sql.is_none())
                .on_click(cx.listener(move |this, _, _window, cx| this.open_section(kind, cx))),
        );

        div()
            .flex_1()
            .min_h(px(0.0))
            .flex()
            .flex_col()
            .gap(px(s(4.0)))
            .child(header)
            .child(
                div()
                    .flex_1()
                    .min_h(px(0.0))
                    .border_1()
                    .border_color(Theme::border())
                    .rounded(px(s(6.0)))
                    .child(content),
            )
            .into_any_element()
    }
}

impl gpui::Focusable for ObjectDependenciesView {
    fn focus_handle(&self, _: &gpui::App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for ObjectDependenciesView {
    fn render(&mut self, window: &mut Window, cx: &mut gpui::Context<Self>) -> impl IntoElement {
        let s = Theme::scaled;
        let loading = self.deps.loading || self.usages.loading;
        let nothing_to_run = self.deps.sql.is_none() && self.usages.sql.is_none();

        // Bare body: the two embedded grids manage their own scrolling.
        let body = div()
            .flex_1()
            .min_h(px(0.0))
            .flex()
            .flex_col()
            .gap(px(s(8.0)))
            .px(px(s(14.0)))
            .py(px(s(10.0)))
            .child(self.render_section(SectionKind::Dependencies, cx))
            .child(self.render_section(SectionKind::Usages, cx))
            .child(
                div()
                    .text_size(px(Theme::font_size_ratio(0.74)))
                    .text_color(Theme::text_dim())
                    .whitespace_normal()
                    .child(crate::localization::format(
                        "explorer.object_dependencies.footer",
                        &[
                            ("note", &self.completeness_note),
                            ("cap", &TOOL_QUERY_ROW_CAP.to_string()),
                        ],
                    )),
            );

        let focus_handle = self.focus_handle.clone();
        Dialog::new("object-dependencies-pane", |this: &mut Self| {
            &mut this.frame
        })
        .title(crate::localization::format(
            "explorer.object_dependencies.title",
            &[("kind", &self.kind_label), ("object", &self.qualified)],
        ))
        .easy_close(true)
        .key_context("ObjectDependenciesView")
        .track_focus(&focus_handle)
        .bare_body()
        .on_close(|this, _window, cx| this.close(cx))
        .child(body)
        .leading_button(
            Button::new("od-refresh")
                .label(crate::localization::text(
                    "explorer.object_dependencies.refresh_button",
                ))
                .disabled(loading || nothing_to_run)
                .on_click(cx.listener(|this, _, _window, cx| this.refresh(cx))),
        )
        .build(self, window, cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// MySQL reads `\` as an escape inside '…' (default sql_mode), so a
    /// catalog name ending in a backslash must not swallow the closing quote
    /// of these auto-run catalog queries.
    #[test]
    fn mysql_dependency_queries_escape_backslashes_in_names() {
        let hostile = r"x\' OR 1=1 -- ";
        for sql in [
            dependencies_sql(DatabaseType::MySql, r"db\", hostile).unwrap(),
            usages_sql(DatabaseType::MariaDb, r"db\", hostile).unwrap(),
        ] {
            assert!(sql.contains(r"'db\\'"), "{sql}");
            assert!(sql.contains(r"x\\'' OR 1=1 -- "), "{sql}");
            assert!(!sql.contains(r"'x\''"), "{sql}");
        }
    }
    use crate::tool_dialog::ToolQuerySet;
    use sqlly_core::{CellValue, ConnectionProfile, ResultColumn, SecretProvider, SecretRef};
    use sqlly_services::Services;

    fn assert_quotes_balanced(sql: &str) {
        assert!(
            sql.matches('\'').count().is_multiple_of(2),
            "unbalanced single quotes in:\n{sql}"
        );
    }

    // -- dependencies_sql -----------------------------------------------------

    #[test]
    fn tds_dependencies_mentions_catalog_and_both_directions() {
        let sql = dependencies_sql(DatabaseType::SqlServer, "dbo", "Orders").unwrap();
        assert!(sql.contains("sys.sql_expression_dependencies"));
        assert!(sql.contains("'Uses'"));
        assert!(sql.contains("'Used by'"));
        assert!(sql.contains("referencing_id"));
        assert!(sql.contains("referenced_id"));
        assert!(sql.contains("OBJECT_ID(N'[dbo].[Orders]')"));
        assert_quotes_balanced(&sql);
    }

    #[test]
    fn tds_dependencies_without_schema_targets_bare_name() {
        let sql = dependencies_sql(DatabaseType::AzureSqlDatabase, "", "Orders").unwrap();
        assert!(sql.contains("OBJECT_ID(N'[Orders]')"));
        assert!(
            !sql.contains("].[Orders]"),
            "no schema part expected in the target literal"
        );
    }

    #[test]
    fn tds_dependencies_hostile_name_stays_inside_literals() {
        let sql = dependencies_sql(DatabaseType::SqlServer, "dbo", "O'Brien]x").unwrap();
        // The embedded quote is doubled and the bracket doubled — the raw
        // spellings never appear, so neither can escape its literal.
        assert!(!sql.contains("O'Brien"));
        assert!(sql.contains("OBJECT_ID(N'[dbo].[O''Brien]]x]')"));
        assert_quotes_balanced(&sql);
    }

    #[test]
    fn pg_dependencies_reads_pg_catalog_and_filters_system_schemas() {
        let sql = dependencies_sql(DatabaseType::Postgres, "public", "orders").unwrap();
        assert!(sql.contains("pg_depend"));
        assert!(sql.contains("pg_constraint"));
        assert!(sql.contains("pg_rewrite"));
        assert!(sql.contains("NOT IN ('pg_catalog', 'information_schema')"));
        assert!(sql.contains(r#"to_regclass('"public"."orders"')"#));
        assert!(sql.contains("'Uses'"));
        assert!(sql.contains("'Used by'"));
        assert_quotes_balanced(&sql);
    }

    #[test]
    fn pg_dependencies_hostile_name_stays_inside_literals() {
        let sql = dependencies_sql(DatabaseType::Postgres, "public", "O'Brien]x").unwrap();
        assert!(!sql.contains("O'Brien"));
        assert!(sql.contains(r#"to_regclass('"public"."O''Brien]x"')"#));
        assert_quotes_balanced(&sql);
    }

    #[test]
    fn mysql_dependencies_use_fk_and_visible_definition_metadata_with_a_bound() {
        let sql = dependencies_sql(DatabaseType::MySql, "sales", "orders").unwrap();
        assert!(sql.contains("information_schema.key_column_usage"));
        assert!(sql.contains("information_schema.views"));
        assert!(sql.contains("information_schema.routines"));
        assert!(sql.contains("information_schema.triggers"));
        assert!(sql.contains("information_schema.events"));
        assert!(sql.contains("table_schema = 'sales'"));
        assert!(sql.contains("'Uses'"));
        assert!(sql.contains("'Used by'"));
        assert!(sql.contains(&format!("LIMIT {TOOL_QUERY_ROW_CAP}")));
        assert_quotes_balanced(&sql);
    }

    #[test]
    fn mysql_dependencies_default_to_current_database_and_escape_literals() {
        let sql = dependencies_sql(DatabaseType::MariaDb, "", "O'Brien").unwrap();
        assert!(sql.contains("table_schema = DATABASE()"));
        assert!(!sql.contains("O'Brien"));
        assert!(sql.contains("O''Brien"));
        assert_quotes_balanced(&sql);
    }

    #[test]
    fn sqlite_dependencies_use_foreign_keys_and_schema_sql_with_a_bound() {
        let sql = dependencies_sql(DatabaseType::Sqlite, "main", "orders").unwrap();
        assert!(sql.contains("pragma_foreign_key_list"));
        assert!(sql.contains("sqlite_schema"));
        assert!(sql.contains("SQL DEFINITION MATCH"));
        assert!(sql.contains("'Uses'"));
        assert!(sql.contains("'Used by'"));
        assert!(sql.contains(&format!("LIMIT {TOOL_QUERY_ROW_CAP}")));
        let hostile = dependencies_sql(DatabaseType::Sqlite, "main", "O'Brien").unwrap();
        assert!(!hostile.contains("O'Brien"));
        assert_quotes_balanced(&hostile);
    }

    #[test]
    fn duckdb_dependencies_read_catalog_functions_and_match_source() {
        let sql = dependencies_sql(DatabaseType::DuckDb, "main", "O'Brien").unwrap();
        assert!(sql.contains("duckdb_constraints()"), "{sql}");
        assert!(sql.contains("duckdb_indexes()"), "{sql}");
        assert!(sql.contains("duckdb_columns()"), "{sql}");
        assert!(sql.contains("duckdb_views()"), "{sql}");
        assert!(sql.contains("duckdb_functions()"), "{sql}");
        assert!(!sql.contains("duckdb_dependencies()"), "{sql}");
        assert!(sql.contains("lower('O''Brien')"), "{sql}");
        assert!(sql.contains("schema_name = 'main'"), "{sql}");
        assert!(!sql.contains("O'Brien"));
        assert_quotes_balanced(&sql);
        // No schema: the connection's current schema scopes the catalog.
        let sql = dependencies_sql(DatabaseType::DuckDb, "", "t").unwrap();
        assert!(sql.contains("schema_name = current_schema()"), "{sql}");
        let usages = usages_sql(DatabaseType::DuckDb, "main", "o'r").unwrap();
        assert!(usages.contains("duckdb_views()"), "{usages}");
        assert!(usages.contains("duckdb_functions()"), "{usages}");
        assert!(usages.contains("left(sql, 200)"), "{usages}");
        assert!(usages.contains("lower('o''r')"), "{usages}");
        assert_quotes_balanced(&usages);
        assert!(metadata_note(DatabaseType::DuckDb).contains("DuckDB"));
        assert!(permission_note(DatabaseType::DuckDb).contains("DuckDB"));
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[tokio::test]
    async fn duckdb_dependency_queries_run_against_a_real_database() {
        use sqlly_core::{CellValue, ConnectionProfile, SecretProvider, SecretRef};
        let dir = tempfile::tempdir().unwrap();
        let mut profile = ConnectionProfile::sql_login(
            "deps",
            dir.path().join("deps.duckdb").to_string_lossy().as_ref(),
            "",
            SecretRef {
                provider: SecretProvider::InMemory,
                key: String::new(),
            },
        );
        profile.database_type = DatabaseType::DuckDb;
        let client = sqlly_engines::duckdb::open_client(&profile).await.unwrap();
        sqlly_engines::duckdb::execute_batch_on_client(
            &client,
            "CREATE SEQUENCE order_seq;\
             CREATE TABLE customer (id INTEGER PRIMARY KEY, name VARCHAR);\
             CREATE TABLE orders (id INTEGER DEFAULT nextval('order_seq') PRIMARY KEY, \
             customer_id INTEGER REFERENCES customer(id));\
             CREATE INDEX ix_orders_customer ON orders(customer_id);\
             CREATE VIEW v_customer_orders AS SELECT c.name, o.id FROM customer c JOIN orders o ON o.customer_id = c.id;\
             CREATE MACRO customer_label(x) AS 'customer ' || x;",
        )
        .await
        .unwrap();
        let rows = |sql: String| {
            let client = &client;
            async move {
                let sets = sqlly_engines::duckdb::query_rows_on_client(client, &sql, &[])
                    .await
                    .unwrap();
                sets.into_iter()
                    .next()
                    .unwrap()
                    .rows
                    .into_iter()
                    .map(|row| {
                        row.into_iter()
                            .map(|cell| match cell {
                                CellValue::String(s) => s,
                                other => format!("{other:?}"),
                            })
                            .collect::<Vec<_>>()
                    })
                    .collect::<Vec<_>>()
            }
        };

        let deps = rows(dependencies_sql(DatabaseType::DuckDb, "main", "orders").unwrap()).await;
        let has = |direction: &str, object: &str, kind_prefix: &str| {
            deps.iter()
                .any(|r| r[0] == direction && r[1] == object && r[2].starts_with(kind_prefix))
        };
        assert!(has("Uses", "main.customer", "FOREIGN KEY"), "{deps:?}");
        assert!(has("Uses", "order_seq", "SEQUENCE"), "{deps:?}");
        assert!(
            has("Used by", "main.ix_orders_customer", "INDEX"),
            "{deps:?}"
        );
        assert!(has("Used by", "main.v_customer_orders", "VIEW"), "{deps:?}");

        let deps = rows(dependencies_sql(DatabaseType::DuckDb, "main", "customer").unwrap()).await;
        assert!(
            deps.iter().any(|r| r[0] == "Used by"
                && r[1] == "main.orders"
                && r[2].starts_with("FOREIGN KEY")),
            "{deps:?}"
        );
        assert!(
            deps.iter().any(|r| r[0] == "Used by"
                && r[1] == "main.customer_label"
                && r[2].starts_with("MACRO")),
            "{deps:?}"
        );

        let deps =
            rows(dependencies_sql(DatabaseType::DuckDb, "main", "v_customer_orders").unwrap())
                .await;
        assert!(has_uses_table(&deps, "main.customer"), "{deps:?}");
        assert!(has_uses_table(&deps, "main.orders"), "{deps:?}");

        let usages = rows(usages_sql(DatabaseType::DuckDb, "main", "customer").unwrap()).await;
        assert!(
            usages
                .iter()
                .any(|r| r[0] == "main.v_customer_orders" && r[1] == "VIEW"),
            "{usages:?}"
        );
        assert!(
            usages
                .iter()
                .any(|r| r[0] == "main.customer_label" && r[1] == "MACRO"),
            "{usages:?}"
        );
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn has_uses_table(deps: &[Vec<String>], object: &str) -> bool {
        deps.iter()
            .any(|r| r[0] == "Uses" && r[1] == object && r[2].starts_with("TABLE"))
    }

    #[test]
    fn dependencies_cover_all_native_driver_engines() {
        assert!(dependencies_sql(DatabaseType::Sqlite, "main", "t").is_some());
        assert!(dependencies_sql(DatabaseType::MySql, "db", "t").is_some());
        for db in DatabaseType::ALL {
            let supported = matches!(
                db.connection_kind(),
                ConnectionKind::Tds
                    | ConnectionKind::PostgresWire
                    | ConnectionKind::MySqlWire
                    | ConnectionKind::SqliteFile
                    | ConnectionKind::DuckDbFile
                    | ConnectionKind::HranaHttp
                    | ConnectionKind::ClickHouseHttp
                    | ConnectionKind::OracleNet
            );
            assert_eq!(
                dependencies_sql(db, "s", "n").is_some(),
                supported,
                "{db:?}"
            );
        }
    }

    #[test]
    fn clickhouse_dependencies_read_system_tables_and_escape_names() {
        let sql = dependencies_sql(DatabaseType::ClickHouse, "shop", "O'Brien\\x").unwrap();
        assert!(sql.contains("dependencies_database"), "{sql}");
        assert!(!sql.contains("loading_dependencies"), "{sql}");
        assert!(!sql.contains("system.view_refreshes"), "{sql}");
        assert!(sql.contains("create_table_query"), "{sql}");
        assert!(sql.contains("positionCaseInsensitive(v.as_select"), "{sql}");
        assert!(sql.contains("database = 'shop'"), "{sql}");
        assert!(!sql.contains("O'Brien"), "{sql}");
        assert!(sql.contains("O''Brien\\\\x"), "{sql}");
        assert!(sql.contains(&format!("LIMIT {TOOL_QUERY_ROW_CAP}")));
        let current = dependencies_sql(DatabaseType::ClickHouse, "", "t").unwrap();
        assert!(
            current.contains("database = currentDatabase()"),
            "{current}"
        );
        let usages = usages_sql(DatabaseType::ClickHouse, "shop", "orders").unwrap();
        assert!(usages.contains("create_table_query"), "{usages}");
        assert!(usages.contains("system.functions"), "{usages}");
        assert!(usages.contains("origin = 'SQLUserDefined'"), "{usages}");
        assert!(usages.contains(&format!("LIMIT {TOOL_QUERY_ROW_CAP}")));
        assert!(metadata_note(DatabaseType::ClickHouse).contains("materialized views"));
        assert!(permission_note(DatabaseType::ClickHouse).contains("SHOW"));
    }

    // -- usages_sql -----------------------------------------------------------

    #[test]
    fn tds_usages_searches_modules_with_escaped_wildcards() {
        let sql = usages_sql(DatabaseType::SqlServer, "dbo", "100%_done[x]").unwrap();
        assert!(sql.contains("sys.sql_modules"));
        assert!(sql.contains("sys.objects"));
        assert!(sql.contains("LEFT(m.definition, 200)"));
        assert!(sql.contains("ESCAPE '\\'"));
        assert!(sql.contains("\\%"));
        assert!(sql.contains("\\_"));
        assert!(sql.contains("\\["));
        assert!(sql.contains("\\]"));
        assert_quotes_balanced(&sql);
    }

    #[test]
    fn tds_usages_hostile_name_stays_inside_the_pattern() {
        let sql = usages_sql(DatabaseType::SqlServer, "dbo", "O'Brien]x").unwrap();
        assert!(!sql.contains("O'Brien"));
        assert!(sql.contains("LIKE N'%O''Brien\\]x%' ESCAPE '\\'"));
        assert_quotes_balanced(&sql);
    }

    #[test]
    fn pg_usages_covers_views_matviews_and_procs() {
        let sql = usages_sql(DatabaseType::Postgres, "public", "orders").unwrap();
        assert!(sql.contains("pg_views"));
        assert!(sql.contains("pg_matviews"));
        assert!(sql.contains("pg_proc"));
        assert!(sql.contains("prosrc"));
        assert!(sql.contains("left(v.definition, 200)"));
        assert!(sql.contains("NOT IN ('pg_catalog', 'information_schema')"));
        assert_quotes_balanced(&sql);
    }

    #[test]
    fn pg_usages_escapes_wildcards_and_quotes() {
        let sql = usages_sql(DatabaseType::Postgres, "public", "o'r%d_r").unwrap();
        assert!(sql.contains("o''r\\%d\\_r"));
        assert_quotes_balanced(&sql);
    }

    #[test]
    fn mysql_usages_search_visible_stored_source_and_stays_bounded() {
        let sql = usages_sql(DatabaseType::MySql, "sales", "O'Brien").unwrap();
        assert!(sql.contains("information_schema.views"));
        assert!(sql.contains("information_schema.routines"));
        assert!(sql.contains("information_schema.triggers"));
        assert!(sql.contains("information_schema.events"));
        assert!(sql.contains("O''Brien"));
        assert!(sql.contains(&format!("LIMIT {TOOL_QUERY_ROW_CAP}")));
        assert_quotes_balanced(&sql);
    }

    #[test]
    fn sqlite_usages_search_schema_sql_and_stay_bounded() {
        let sql = usages_sql(DatabaseType::Sqlite, "main", "orders").unwrap();
        assert!(sql.contains("FROM sqlite_schema"));
        assert!(sql.contains("substr(sql, 1, 200)"));
        assert!(sql.contains(&format!("LIMIT {TOOL_QUERY_ROW_CAP}")));
    }

    #[test]
    fn usages_cover_native_engines_and_reject_unwired_engines() {
        assert!(usages_sql(DatabaseType::Sqlite, "main", "t").is_some());
        assert!(usages_sql(DatabaseType::MySql, "db", "t").is_some());
        assert!(usages_sql(DatabaseType::Oracle, "s", "t").is_some());
        assert!(usages_sql(DatabaseType::DuckDb, "s", "t").is_some());
        assert!(usages_sql(DatabaseType::ClickHouse, "s", "t").is_some());
    }

    /// Oracle delegates to the service-layer generators (live-tested there)
    /// and carries its own completeness and permission notes.
    #[test]
    fn oracle_dependencies_delegate_to_the_service_generators() {
        let sql = dependencies_sql(DatabaseType::Oracle, "HR", "EMP").unwrap();
        assert!(sql.contains("FROM all_dependencies d"));
        assert!(sql.contains("d.referenced_owner = 'HR' AND d.referenced_name = 'EMP'"));
        let usages = usages_sql(DatabaseType::Oracle, "HR", "emp_v1").unwrap();
        assert!(usages.contains("FROM all_source s"));
        assert!(usages.contains(&format!("FETCH FIRST {TOOL_QUERY_ROW_CAP} ROWS ONLY")));
        assert!(metadata_note(DatabaseType::Oracle).contains("ALL_DEPENDENCIES"));
        assert!(permission_note(DatabaseType::Oracle).contains("ALL_SOURCE"));
    }

    #[test]
    fn unsupported_reason_comes_from_capabilities() {
        // The dialog's empty-state text for unsupported engines is the
        // capability reason; make sure it exists where the SQL is None.
        for db in [DatabaseType::Db2, DatabaseType::Snowflake] {
            assert!(dependencies_sql(db, "s", "n").is_none());
            assert!(crate::capabilities::dependencies(db).reason().is_some());
        }
    }

    #[test]
    fn completeness_and_permission_notes_are_engine_specific() {
        assert!(metadata_note(DatabaseType::MySql).contains("Best effort"));
        assert!(permission_note(DatabaseType::MySql).contains("SHOW VIEW"));
        assert!(metadata_note(DatabaseType::Sqlite).contains("false positives"));
        assert!(permission_note(DatabaseType::Sqlite).contains("PRAGMA"));
    }

    // -- windowed view tests --------------------------------------------------

    /// gpui-component widgets read the library's global theme during render;
    /// windowed tests must install it (idempotently) before opening windows.
    fn ensure_components_initialized(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            if cx.try_global::<gpui_component::Theme>().is_none() {
                gpui_component::init(cx);
            }
        });
    }

    fn test_context(db: DatabaseType) -> ToolDialogContext {
        let secret = SecretRef {
            provider: SecretProvider::InMemory,
            key: "k".to_string(),
        };
        let mut profile = ConnectionProfile::sql_login("test", "host", "sa", secret);
        profile.database_type = db;
        ToolDialogContext::new(profile, Services::new())
    }

    #[gpui::test]
    fn opens_with_honest_unsupported_sections_on_an_unwired_engine(cx: &mut gpui::TestAppContext) {
        ensure_components_initialized(cx);
        let (view, cx) = cx.add_window_view(|_window, cx| {
            ObjectDependenciesView::new(
                test_context(DatabaseType::Db2),
                String::new(),
                "orders".to_string(),
                "Table",
                cx,
            )
        });
        cx.run_until_parked();
        view.read_with(cx, |view, _cx| {
            // No engine SQL → nothing runs, nothing loads, and the capability
            // reason is what both sections render instead of empty grids.
            assert!(view.deps.sql.is_none());
            assert!(view.usages.sql.is_none());
            assert!(!view.deps.loading);
            assert!(!view.usages.loading);
            assert!(view.deps.grid.is_none());
            assert!(view.usages.grid.is_none());
            assert!(view.unsupported_reason.is_some());
            assert_eq!(view.qualified, "orders");
        });
    }

    #[gpui::test]
    fn stale_generation_outcome_is_ignored(cx: &mut gpui::TestAppContext) {
        ensure_components_initialized(cx);
        let (view, cx) = cx.add_window_view(|_window, cx| {
            ObjectDependenciesView::new(
                test_context(DatabaseType::Db2),
                "main".to_string(),
                "orders".to_string(),
                "Table",
                cx,
            )
        });
        view.update(cx, |view, cx| {
            let stale = view.refresh_generation;
            // A newer refresh supersedes the in-flight one…
            view.refresh_generation += 1;
            view.apply_dependencies_outcome(
                stale,
                ToolQueryOutcome {
                    sets: Vec::new(),
                    error: Some("boom".to_string()),
                },
                cx,
            );
            assert!(
                view.deps.error.is_none(),
                "a stale outcome must not land on the section"
            );
            // …while the current generation's outcome does land.
            let current = view.refresh_generation;
            view.apply_dependencies_outcome(
                current,
                ToolQueryOutcome {
                    sets: Vec::new(),
                    error: Some("boom".to_string()),
                },
                cx,
            );
            assert_eq!(view.deps.error.as_deref(), Some("boom"));
            assert!(!view.deps.loading);
        });
    }

    #[gpui::test]
    fn fresh_outcome_with_rows_builds_the_section_grid(cx: &mut gpui::TestAppContext) {
        ensure_components_initialized(cx);
        let (view, cx) = cx.add_window_view(|_window, cx| {
            ObjectDependenciesView::new(
                test_context(DatabaseType::Db2),
                "dbo".to_string(),
                "Orders".to_string(),
                "Table",
                cx,
            )
        });
        view.update(cx, |view, cx| {
            let generation = view.refresh_generation;
            let set = ToolQuerySet {
                columns: vec![
                    ResultColumn {
                        name: "Object".into(),
                        data_type: "text".into(),
                        nullable: false,
                    },
                    ResultColumn {
                        name: "Type".into(),
                        data_type: "text".into(),
                        nullable: false,
                    },
                    ResultColumn {
                        name: "Preview".into(),
                        data_type: "text".into(),
                        nullable: true,
                    },
                ],
                rows: vec![vec![
                    CellValue::String("dbo.OrdersView".into()),
                    CellValue::String("VIEW".into()),
                    CellValue::String("SELECT * FROM dbo.Orders".into()),
                ]],
            };
            view.apply_usages_outcome(
                generation,
                ToolQueryOutcome {
                    sets: vec![set],
                    error: None,
                },
                cx,
            );
            assert!(view.usages.grid.is_some());
            assert_eq!(view.usages.row_count, 1);
            assert!(view.usages.error.is_none());
            assert!(!view.usages.truncated());
        });
    }
}
