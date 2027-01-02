//! Generate a property graph from foreign keys: the review dialog (feature 7).
//!
//! Loads the database's tables, primary keys and foreign keys (the same bulk
//! catalog listings the relationship diagram uses) plus the server's graph
//! profile, runs `sqlly_intel::graph::fk_generate::infer_graph`, and shows
//! what became a vertex or edge table and why, any warnings, and the draft
//! script for the chosen target. Nothing runs: Open Script hands the draft to
//! a reviewed editor tab, Edit in Designer hands the graph to the designer.

// Browser build: swap tokio's channels for the reactor-free shim (same trick
// as `er_diagram`).
#[cfg(target_arch = "wasm32")]
use crate::wasm_tokio as tokio;

use gpui::{
    App, ClipboardItem, Entity, EventEmitter, FocusHandle, IntoElement, ParentElement, Render,
    Styled, Window, div, prelude::*, px,
};
use gpui_component::Disableable as _;
use gpui_component::IndexPath;
use gpui_component::Sizable as _;
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::checkbox::Checkbox;
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::select::{Select, SelectEvent, SelectState};
use sqlly_core::ConnectionProfile;
use sqlly_intel::graph::GraphTarget;
use sqlly_intel::graph::fk_generate::{
    ElementOrigin, FkColumnRow, FkForeignKeyRow, FkGenerateOptions, FkGraphDraft, FkPrimaryKeyRow,
    FkSchema, FkWarning, LabelStyle, ScriptOptions, draft_script, exact_column_type_queries,
    infer_graph,
};
use sqlly_lang::graph::{GraphDialect, GraphEngineProfile};
use sqlly_services::Services;

use crate::app::StatusLevel;
use crate::dialog::{Dialog, DialogFrame};
use crate::graph::designer::{DesignerSeed, ScriptMode};
use crate::graph::schema_tree::{
    GraphDialogEvent, OwnedCatalogResult, candidate_dialects, detect_graph_profile,
    profile_for_database, run_catalog_queries,
};
use crate::schema_tree::is_system_schema;
use crate::theme::Theme;
use crate::tool_dialog::ToolDialogContext;

// ---------------------------------------------------------------------------
// Catalog loading
// ---------------------------------------------------------------------------

/// Everything the generator and designer need from one database.
#[derive(Debug, Clone, Default)]
pub struct CatalogBundle {
    pub schema: FkSchema,
    pub graph_profile: GraphEngineProfile,
}

/// Fold the bulk catalog listings into an [`FkSchema`], keeping base tables
/// only when the table listing is available (views have no keys and would
/// only produce warnings).
pub fn schema_from_metadata(
    columns: &[sqlly_services::BulkColumnRow],
    primary_keys: &[sqlly_services::metadata::PrimaryKeyRow],
    foreign_keys: &[sqlly_services::ForeignKeyRow],
    tables: Option<&[(String, String)]>,
) -> FkSchema {
    let keep = |schema: &str, table: &str| {
        tables.is_none_or(|list| {
            list.iter()
                .any(|(s, t)| s.eq_ignore_ascii_case(schema) && t.eq_ignore_ascii_case(table))
        })
    };
    let cols: Vec<FkColumnRow> = columns
        .iter()
        .filter(|c| keep(&c.schema, &c.object))
        .map(|c| FkColumnRow {
            schema: c.schema.clone(),
            table: c.object.clone(),
            column: c.column.clone(),
            data_type: c.type_name.clone(),
            nullable: c.nullable,
        })
        .collect();
    let pks: Vec<FkPrimaryKeyRow> = primary_keys
        .iter()
        .map(|p| FkPrimaryKeyRow {
            schema: p.schema.clone(),
            table: p.table.clone(),
            column: p.column.clone(),
            ordinal: p.key_ordinal,
        })
        .collect();
    let fks: Vec<FkForeignKeyRow> = foreign_keys
        .iter()
        .map(|f| FkForeignKeyRow {
            constraint: f.constraint_name.clone(),
            from_schema: f.from_schema.clone(),
            from_table: f.from_table.clone(),
            from_column: f.from_column.clone(),
            to_schema: f.to_schema.clone(),
            to_table: f.to_table.clone(),
            to_column: f.to_column.clone(),
        })
        .collect();
    FkSchema::from_rows(&cols, &pks, &fks)
}

/// The engine's own catalogs are never part of a user's graph (PostgreSQL
/// 19's pg_catalog tables have primary keys and turned into vertex tables).
fn drop_engine_schemas(
    db: sqlly_lang::sqlmodel::DatabaseType,
    columns: &mut Vec<sqlly_services::BulkColumnRow>,
    pks: &mut Vec<sqlly_services::metadata::PrimaryKeyRow>,
    fks: &mut Vec<sqlly_services::ForeignKeyRow>,
) {
    columns.retain(|c| !is_system_schema(&c.schema, db));
    pks.retain(|p| !is_system_schema(&p.schema, db));
    fks.retain(|f| !is_system_schema(&f.from_schema, db) && !is_system_schema(&f.to_schema, db));
}

pub async fn load_catalog(
    services: Services,
    profile: ConnectionProfile,
    database: String,
) -> Result<CatalogBundle, String> {
    let md = &services.metadata;
    let db = profile.database_type;
    let mut columns = md
        .list_all_columns(&profile, &database)
        .await
        .map_err(|e| e.to_string())?;
    // Keys are best-effort on engines without the bulk listing: no keys just
    // means no vertex tables, which the dialog reports.
    let mut pks = md
        .list_primary_keys(&profile, &database)
        .await
        .unwrap_or_default();
    let mut fks = md
        .list_foreign_keys(&profile, &database)
        .await
        .unwrap_or_default();
    drop_engine_schemas(db, &mut columns, &mut pks, &mut fks);
    let tables: Option<Vec<(String, String)>> = md
        .list_tables(&profile, &database, None)
        .await
        .ok()
        .map(|nodes| {
            nodes
                .into_iter()
                .map(|n| (n.schema.unwrap_or_default(), n.name))
                .collect()
        });
    let graph_profile = detect_graph_profile(&services, &profile, &database).await;
    let mut schema = schema_from_metadata(&columns, &pks, &fks, tables.as_deref());
    // The bulk listing drops lengths (`character varying` for every
    // varchar(n)); SQL/PGQ needs them to spot same-named properties whose
    // types differ. Best-effort: without them the draft keeps the bare types.
    let exact = exact_column_type_queries(db);
    if !exact.is_empty()
        && let Ok(owned) = run_catalog_queries(
            &services,
            &profile_for_database(&profile, &database),
            &exact,
        )
        .await
    {
        let results: Vec<_> = owned.iter().map(OwnedCatalogResult::as_result).collect();
        schema.apply_exact_types(&results);
    }
    Ok(CatalogBundle {
        schema,
        graph_profile,
    })
}

/// The targets offered for a database type, the detected ones first.
pub fn target_choices(
    db: sqlly_lang::sqlmodel::DatabaseType,
    detected: &GraphEngineProfile,
) -> Vec<(GraphDialect, bool)> {
    let mut out: Vec<(GraphDialect, bool)> = detected.dialects.iter().map(|d| (*d, true)).collect();
    for d in candidate_dialects(db) {
        if !out.iter().any(|(x, _)| *x == d) {
            out.push((d, false));
        }
    }
    out
}

fn warning_text(w: &FkWarning) -> String {
    match w {
        FkWarning::NoPrimaryKey { table } => crate::localization::format(
            "graph.fk_generate.warning.no_primary_key",
            &[("table", &table.display())],
        ),
        FkWarning::ReferencedTableNotVertex {
            table,
            constraint,
            references,
        } => crate::localization::format(
            "graph.fk_generate.warning.referenced_table_not_vertex",
            &[
                ("table", &table.display()),
                ("constraint", constraint),
                ("references", &references.display()),
            ],
        ),
        FkWarning::JunctionWithoutKey { table } => crate::localization::format(
            "graph.fk_generate.warning.junction_without_key",
            &[("table", &table.display())],
        ),
        FkWarning::JunctionDemoted { table } => crate::localization::format(
            "graph.fk_generate.warning.junction_demoted",
            &[("table", &table.display())],
        ),
        FkWarning::CannotBeEdge { table } => crate::localization::format(
            "graph.fk_generate.warning.cannot_be_edge",
            &[("table", &table.display())],
        ),
    }
}

fn origin_text(o: &ElementOrigin) -> String {
    match o {
        ElementOrigin::Vertex { table, .. } => crate::localization::format(
            "graph.fk_generate.origin.vertex",
            &[("table", &table.display())],
        ),
        ElementOrigin::JunctionEdge { table, .. } => crate::localization::format(
            "graph.fk_generate.origin.junction",
            &[("table", &table.display())],
        ),
        ElementOrigin::ForeignKeyEdge {
            table, constraint, ..
        } => crate::localization::format(
            "graph.fk_generate.origin.foreign_key",
            &[("table", &table.display()), ("constraint", constraint)],
        ),
    }
}

// ---------------------------------------------------------------------------
// View
// ---------------------------------------------------------------------------

/// Graph name, target, junctions, table-name labels, copy data.
type FkChoices = (String, usize, bool, bool, bool);

pub struct FkGenerateDialog {
    context: ToolDialogContext,
    database: String,
    frame: DialogFrame,
    loading: bool,
    error: Option<String>,
    bundle: Option<CatalogBundle>,
    targets: Vec<(GraphDialect, bool)>,
    target_select: Entity<SelectState<Vec<String>>>,
    target_ix: usize,
    name_input: Entity<InputState>,
    detect_junctions: bool,
    table_name_labels: bool,
    copy_data: bool,
    /// The choices as opened or last sent to the editor.
    saved: FkChoices,
    draft: Option<FkGraphDraft>,
    focus_handle: FocusHandle,
    _subscriptions: Vec<gpui::Subscription>,
}

impl EventEmitter<GraphDialogEvent> for FkGenerateDialog {}

impl FkGenerateDialog {
    pub fn new(
        context: ToolDialogContext,
        database: String,
        window: &mut Window,
        cx: &mut gpui::Context<Self>,
    ) -> Self {
        let default_name = if database.is_empty() {
            "graph".to_string()
        } else {
            format!(
                "{}_graph",
                database.to_lowercase().replace([' ', '-', '.'], "_")
            )
        };
        let name_input =
            cx.new(|cx| InputState::new(window, cx).default_value(default_name.clone()));
        let target_select = cx.new(|cx| SelectState::new(Vec::<String>::new(), None, window, cx));
        let name_sub = cx.subscribe_in(
            &name_input,
            window,
            |this: &mut Self, _, event: &InputEvent, _window, cx| {
                if matches!(event, InputEvent::Change) {
                    this.regenerate();
                    cx.notify();
                }
            },
        );
        let target_sub = cx.subscribe_in(
            &target_select,
            window,
            |this: &mut Self, select, event: &SelectEvent<Vec<String>>, _window, cx| {
                let SelectEvent::Confirm(_) = event;
                if let Some(ix) = select.read(cx).selected_index(cx) {
                    this.target_ix = ix.row;
                    cx.notify();
                }
            },
        );
        let mut this = Self {
            context,
            database,
            frame: DialogFrame::new(Theme::scaled(900.0), Theme::scaled(680.0)),
            loading: true,
            error: None,
            bundle: None,
            targets: Vec::new(),
            target_select,
            target_ix: 0,
            name_input,
            detect_junctions: true,
            table_name_labels: false,
            copy_data: true,
            saved: (default_name, 0, true, false, true),
            draft: None,
            focus_handle: cx.focus_handle(),
            _subscriptions: vec![name_sub, target_sub],
        };
        this.load(window, cx);
        this
    }

    fn load(&mut self, window: &mut Window, cx: &mut gpui::Context<Self>) {
        self.loading = true;
        self.error = None;
        let services = self.context.services.clone();
        let profile = self.context.profile.clone();
        let database = self.database.clone();
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        cx.background_spawn(async move {
            crate::tokio_handle()
                .spawn(async move {
                    let _ = tx
                        .send(load_catalog(services, profile, database).await)
                        .await;
                })
                .await
                .ok();
        })
        .detach();
        let weak = cx.weak_entity();
        let window_handle = window.window_handle();
        let async_cx = cx.to_async();
        cx.spawn(async move |_this, _cx| {
            if let Some(outcome) = rx.recv().await {
                let mut cx = async_cx.clone();
                let _ = window_handle.update(&mut cx, |_, window, cx| {
                    weak.update(cx, |this, cx| this.apply_load(outcome, window, cx))
                });
            }
        })
        .detach();
    }

    fn apply_load(
        &mut self,
        outcome: Result<CatalogBundle, String>,
        window: &mut Window,
        cx: &mut gpui::Context<Self>,
    ) {
        self.loading = false;
        match outcome {
            Ok(bundle) => {
                self.targets =
                    target_choices(self.context.profile.database_type, &bundle.graph_profile);
                let labels: Vec<String> = self
                    .targets
                    .iter()
                    .map(|(d, detected)| {
                        if *detected {
                            d.display_name().to_string()
                        } else {
                            crate::localization::format(
                                "graph.fk_generate.target_not_detected",
                                &[("target", d.display_name())],
                            )
                        }
                    })
                    .collect();
                self.target_ix = 0;
                self.target_select.update(cx, |s, cx| {
                    s.set_items(labels, window, cx);
                    s.set_selected_index(Some(IndexPath::new(0)), window, cx);
                });
                self.bundle = Some(bundle);
                self.regenerate();
            }
            Err(e) => self.error = Some(e),
        }
        cx.notify();
    }

    /// The route the dialog was opened on (the designer it hands over to
    /// keeps it).
    pub fn context(&self) -> Option<ToolDialogContext> {
        Some(self.context.clone())
    }

    fn options(&self, name: String) -> FkGenerateOptions {
        FkGenerateOptions {
            graph_name: if name.trim().is_empty() {
                "graph".to_string()
            } else {
                name.trim().to_string()
            },
            detect_junctions: self.detect_junctions,
            label_style: if self.table_name_labels {
                LabelStyle::TableName
            } else {
                LabelStyle::Singular
            },
            ..FkGenerateOptions::default()
        }
    }

    fn regenerate(&mut self) {
        // The name is read at render/commit time; regenerate keeps the draft's
        // structure current for option toggles.
        self.draft = None;
    }

    fn current_draft(&mut self, cx: &App) -> Option<&FkGraphDraft> {
        if self.draft.is_none() {
            let bundle = self.bundle.as_ref()?;
            let name = self.name_input.read(cx).value().to_string();
            self.draft = Some(infer_graph(&bundle.schema, &self.options(name)));
        }
        self.draft.as_ref()
    }

    fn target(&self) -> Option<GraphTarget> {
        self.targets
            .get(self.target_ix)
            .map(|(d, _)| GraphTarget::Native(*d))
    }

    fn script(&mut self, cx: &App) -> Result<String, String> {
        let target = self
            .target()
            .ok_or_else(|| crate::localization::text("graph.capability.reason_not_detected"))?;
        let copy_data = self.copy_data;
        let draft = self
            .current_draft(cx)
            .ok_or_else(|| crate::localization::text("graph.fk_generate.loading"))?;
        if draft.graph.vertex_tables.is_empty() {
            return Err(crate::localization::text("graph.fk_generate.nothing"));
        }
        draft_script(
            target,
            &draft.graph,
            &ScriptOptions {
                copy_data,
                ..ScriptOptions::default()
            },
        )
        .map_err(|e| e.to_string())
    }

    fn choices(&self, cx: &gpui::App) -> FkChoices {
        (
            self.name_input.read(cx).value().to_string(),
            self.target_ix,
            self.detect_junctions,
            self.table_name_labels,
            self.copy_data,
        )
    }

    fn open_script(&mut self, cx: &mut gpui::Context<Self>) {
        match self.script(cx) {
            Ok(sql) => {
                self.saved = self.choices(cx);
                cx.notify();
                let mut profile = self.context.profile.clone();
                if !self.database.is_empty() {
                    profile.database = Some(self.database.clone());
                }
                cx.emit(GraphDialogEvent::ScriptToEditor {
                    sql,
                    profile: Box::new(profile),
                });
            }
            Err(message) => cx.emit(GraphDialogEvent::Status {
                level: StatusLevel::Error,
                message,
            }),
        }
    }

    fn copy_script(&mut self, cx: &mut gpui::Context<Self>) {
        if let Ok(sql) = self.script(cx) {
            cx.write_to_clipboard(ClipboardItem::new_string(sql));
            cx.emit(GraphDialogEvent::Status {
                level: StatusLevel::Success,
                message: crate::localization::text("graph.designer.copied"),
            });
        }
    }

    fn edit_in_designer(&mut self, cx: &mut gpui::Context<Self>) {
        let target = self.target();
        let catalog = self.bundle.as_ref().map(|b| b.schema.clone());
        let Some(draft) = self.current_draft(cx).cloned() else {
            return;
        };
        let mut graph = draft.graph;
        graph.dialect = target.and_then(GraphTarget::native);
        cx.emit(GraphDialogEvent::OpenDesigner(Box::new(DesignerSeed {
            graph,
            target,
            catalog,
            mode: ScriptMode::Migration,
            database: self.database.clone(),
        })));
    }

    #[cfg(test)]
    pub(crate) fn apply_bundle_for_test(
        &mut self,
        bundle: CatalogBundle,
        window: &mut Window,
        cx: &mut gpui::Context<Self>,
    ) {
        self.apply_load(Ok(bundle), window, cx);
    }

    #[cfg(test)]
    pub(crate) fn script_for_test(&mut self, cx: &App) -> Result<String, String> {
        self.script(cx)
    }

    fn render_summary(&mut self, cx: &mut gpui::Context<Self>) -> gpui::AnyElement {
        let s = Theme::scaled;
        let Some(draft) = self.current_draft(cx).cloned() else {
            return div().into_any_element();
        };
        let summary = crate::localization::format(
            "graph.fk_generate.summary",
            &[
                ("vertices", &draft.graph.vertex_tables.len().to_string()),
                ("edges", &draft.graph.edge_tables.len().to_string()),
            ],
        );
        let rows = draft.origins.iter().map(|o| {
            let (alias, label, is_edge) = match o {
                ElementOrigin::Vertex { alias, .. } => (
                    alias.clone(),
                    draft
                        .graph
                        .vertex(alias)
                        .and_then(|v| v.labels.first())
                        .map(|l| l.name.clone())
                        .unwrap_or_default(),
                    false,
                ),
                ElementOrigin::JunctionEdge { alias, .. }
                | ElementOrigin::ForeignKeyEdge { alias, .. } => (
                    alias.clone(),
                    draft
                        .graph
                        .edge(alias)
                        .map(|e| {
                            format!(
                                "{}: {}",
                                e.labels.first().map(|l| l.name.as_str()).unwrap_or(""),
                                crate::graph::schema_tree::connection_text(e)
                            )
                        })
                        .unwrap_or_default(),
                    true,
                ),
            };
            div()
                .flex()
                .flex_row()
                .gap(px(s(10.0)))
                .child(
                    div()
                        .w(px(s(90.0)))
                        .flex_shrink_0()
                        .text_color(if is_edge {
                            Theme::accent()
                        } else {
                            Theme::text()
                        })
                        .child(crate::localization::text(if is_edge {
                            "graph.fk_generate.role_edge"
                        } else {
                            "graph.fk_generate.role_vertex"
                        })),
                )
                .child(div().w(px(s(200.0))).flex_shrink_0().child(alias))
                .child(div().w(px(s(240.0))).flex_shrink_0().child(label))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .text_color(Theme::text_dim())
                        .child(origin_text(o)),
                )
        });
        let warnings = draft
            .warnings
            .iter()
            .map(|w| div().text_color(Theme::warning()).child(warning_text(w)));
        div()
            .flex()
            .flex_col()
            .gap(px(s(4.0)))
            .child(div().text_color(Theme::text()).child(summary))
            .children(rows)
            .children(warnings)
            .into_any_element()
    }
}

impl gpui::Focusable for FkGenerateDialog {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for FkGenerateDialog {
    fn render(&mut self, window: &mut Window, cx: &mut gpui::Context<Self>) -> impl IntoElement {
        let s = Theme::scaled;
        let script = if self.loading || self.error.is_some() {
            Err(String::new())
        } else {
            self.script(cx)
        };
        let script_ok = script.is_ok();
        let ready = !self.loading && self.error.is_none() && self.bundle.is_some();
        let copy_applies = matches!(
            self.target(),
            Some(GraphTarget::Native(
                GraphDialect::SqlServer | GraphDialect::PgAge
            ))
        );
        let body: gpui::AnyElement = if self.loading {
            div()
                .text_color(Theme::text_dim())
                .child(crate::localization::text("graph.fk_generate.loading"))
                .into_any_element()
        } else if let Some(e) = &self.error {
            div()
                .text_color(Theme::error())
                .child(crate::graph::designer::catalog_failed_text(e))
                .into_any_element()
        } else {
            let field_label = |text: String| {
                div()
                    .text_size(px(Theme::font_size_ratio(0.85)))
                    .text_color(Theme::text_dim())
                    .child(text)
            };
            let preview = match &script {
                Ok(sql) => div()
                    .font_family(Theme::editor_font_family())
                    .text_size(px(Theme::font_size_ratio(0.85)))
                    .children(sql.lines().map(|l| div().child(l.to_string())))
                    .into_any_element(),
                Err(m) => div()
                    .text_color(Theme::text_dim())
                    .child(m.clone())
                    .into_any_element(),
            };
            div()
                .flex()
                .flex_col()
                .gap(px(s(10.0)))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap(px(s(12.0)))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(s(2.0)))
                                .w(px(s(260.0)))
                                .child(field_label(crate::graph::designer::graph_name_label()))
                                .child(Input::new(&self.name_input).small()),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(s(2.0)))
                                .w(px(s(300.0)))
                                .child(field_label(crate::localization::text(
                                    "graph.fk_generate.target_label",
                                )))
                                .child(Select::new(&self.target_select).small()),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap(px(s(16.0)))
                        .child(
                            Checkbox::new("graph-fk-junctions")
                                .label(crate::localization::text(
                                    "graph.fk_generate.detect_link_tables",
                                ))
                                .checked(self.detect_junctions)
                                .on_click(cx.listener(|this, _: &bool, _window, cx| {
                                    this.detect_junctions = !this.detect_junctions;
                                    this.regenerate();
                                    cx.notify();
                                })),
                        )
                        .child(
                            Checkbox::new("graph-fk-table-labels")
                                .label(crate::localization::text(
                                    "graph.fk_generate.table_name_labels",
                                ))
                                .checked(self.table_name_labels)
                                .on_click(cx.listener(|this, _: &bool, _window, cx| {
                                    this.table_name_labels = !this.table_name_labels;
                                    this.regenerate();
                                    cx.notify();
                                })),
                        )
                        .child(
                            Checkbox::new("graph-fk-copy")
                                .label(crate::localization::text("graph.fk_generate.copy_rows"))
                                .checked(self.copy_data)
                                .disabled(!copy_applies)
                                .on_click(cx.listener(|this, _: &bool, _window, cx| {
                                    this.copy_data = !this.copy_data;
                                    cx.notify();
                                })),
                        ),
                )
                .child(self.render_summary(cx))
                .child(
                    div()
                        .id("graph-fk-script")
                        .h(px(s(200.0)))
                        .flex_shrink_0()
                        .overflow_y_scroll()
                        .border_1()
                        .border_color(Theme::border())
                        .rounded(px(s(6.0)))
                        .p(px(s(8.0)))
                        .bg(Theme::panel_bg())
                        .child(preview),
                )
                .into_any_element()
        };
        let dirty = self.choices(cx) != self.saved;
        self.frame.set_dirty(dirty);
        Dialog::new("graph-fk-generate", |this: &mut Self| &mut this.frame)
            .title(crate::localization::text("graph.fk_generate.title"))
            .easy_close(true)
            .on_close(|_this, _window, cx| cx.emit(GraphDialogEvent::Close))
            .child(
                div()
                    .id("graph-fk-generate-body")
                    .track_focus(&self.focus_handle)
                    .child(body),
            )
            .button(
                Button::new("graph-fk-designer")
                    .label(crate::localization::text(
                        "graph.schema_tree.menu.edit_in_designer",
                    ))
                    .disabled(!ready)
                    .on_click(cx.listener(|this, _, _window, cx| this.edit_in_designer(cx))),
            )
            .button(
                Button::new("graph-fk-copy-script")
                    .label(crate::graph::designer::copy_script_label())
                    .disabled(!script_ok)
                    .on_click(cx.listener(|this, _, _window, cx| this.copy_script(cx))),
            )
            .button(
                Button::new("graph-fk-open")
                    .primary()
                    .label(crate::graph::designer::open_script_label())
                    .disabled(!script_ok)
                    .on_click(cx.listener(|this, _, _window, cx| this.open_script(cx))),
            )
            .build(self, window, cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_lang::graph::TableRef;

    fn catalog_tables(schema: &FkSchema) -> Vec<TableRef> {
        schema.tables.iter().map(|t| t.table.clone()).collect()
    }
    use sqlly_lang::sqlmodel::DatabaseType;
    use sqlly_services::metadata::PrimaryKeyRow;
    use sqlly_services::{BulkColumnRow, ForeignKeyRow};

    fn col(table: &str, column: &str) -> BulkColumnRow {
        BulkColumnRow {
            schema: "dbo".into(),
            object: table.into(),
            column: column.into(),
            type_name: Some("int".into()),
            nullable: Some(false),
            is_identity: false,
        }
    }

    #[test]
    fn metadata_rows_fold_and_views_drop_out() {
        let columns = vec![
            col("Customers", "Id"),
            col("Orders", "Id"),
            col("Orders", "CustomerId"),
            col("vOrders", "Id"),
        ];
        let pks = vec![
            PrimaryKeyRow {
                schema: "dbo".into(),
                table: "Customers".into(),
                column: "Id".into(),
                key_ordinal: 1,
            },
            PrimaryKeyRow {
                schema: "dbo".into(),
                table: "Orders".into(),
                column: "Id".into(),
                key_ordinal: 1,
            },
        ];
        let fks = vec![ForeignKeyRow {
            constraint_name: "FK_Orders_Customers".into(),
            from_schema: "dbo".into(),
            from_table: "Orders".into(),
            from_column: "CustomerId".into(),
            to_schema: "dbo".into(),
            to_table: "Customers".into(),
            to_column: "Id".into(),
        }];
        let tables = vec![
            ("dbo".to_string(), "Customers".to_string()),
            ("dbo".to_string(), "Orders".to_string()),
        ];
        let schema = schema_from_metadata(&columns, &pks, &fks, Some(&tables));
        let names: Vec<String> = catalog_tables(&schema)
            .iter()
            .map(|t| t.display())
            .collect();
        assert_eq!(names, vec!["dbo.Customers", "dbo.Orders"]);
        let draft = infer_graph(&schema, &FkGenerateOptions::default());
        assert_eq!(draft.graph.vertex_tables.len(), 2);
        let e = draft.graph.edge("Orders_customer").unwrap();
        assert_eq!(e.labels[0].name, "HasCustomer");
        assert!(draft.warnings.is_empty());

        // Without the table listing every column row is kept.
        let schema = schema_from_metadata(&columns, &pks, &fks, None);
        assert_eq!(schema.tables.len(), 3);
    }

    #[test]
    fn engine_catalog_tables_never_become_vertices() {
        let row = |schema: &str, table: &str| PrimaryKeyRow {
            schema: schema.into(),
            table: table.into(),
            column: "oid".into(),
            key_ordinal: 1,
        };
        let mut pks = vec![
            row("pg_catalog", "pg_aggregate"),
            row("information_schema", "sql_parts"),
            row("chinook", "album"),
        ];
        let mut fks = vec![ForeignKeyRow {
            constraint_name: "fk".into(),
            from_schema: "chinook".into(),
            from_table: "album".into(),
            from_column: "artist_id".into(),
            to_schema: "pg_catalog".into(),
            to_table: "pg_class".into(),
            to_column: "oid".into(),
        }];
        let mut columns = Vec::new();
        drop_engine_schemas(
            sqlly_lang::sqlmodel::DatabaseType::Postgres,
            &mut columns,
            &mut pks,
            &mut fks,
        );
        assert_eq!(pks.len(), 1);
        assert_eq!(pks[0].schema, "chinook");
        assert!(fks.is_empty());
    }

    fn test_context() -> ToolDialogContext {
        let secret = sqlly_core::SecretRef {
            provider: sqlly_core::SecretProvider::InMemory,
            key: "k".to_string(),
        };
        let profile = ConnectionProfile::sql_login("test", "host", "sa", secret);
        ToolDialogContext::new(profile, Services::new())
    }

    /// The stub services have no catalog, so the load fails honestly; a
    /// bundle applied afterwards drives the review and its script.
    #[gpui::test]
    fn review_reports_load_failures_and_scripts_a_bundle(cx: &mut gpui::TestAppContext) {
        crate::ensure_test_tokio_runtime();
        cx.update(|cx| {
            if cx.try_global::<gpui_component::Theme>().is_none() {
                gpui_component::init(cx);
            }
        });
        cx.dispatcher.allow_parking();
        let (view, cx) = cx.add_window_view(|window, cx| {
            FkGenerateDialog::new(test_context(), "Shop DB".into(), window, cx)
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while std::time::Instant::now() < deadline {
            cx.run_until_parked();
            if view.read_with(cx, |v, _| !v.loading) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        view.read_with(cx, |v, _| {
            assert!(!v.loading, "load never finished");
            assert!(v.error.is_some());
        });
        let columns = vec![
            col("Customers", "Id"),
            col("Orders", "Id"),
            col("Orders", "CustomerId"),
        ];
        let pks = vec![
            PrimaryKeyRow {
                schema: "dbo".into(),
                table: "Customers".into(),
                column: "Id".into(),
                key_ordinal: 1,
            },
            PrimaryKeyRow {
                schema: "dbo".into(),
                table: "Orders".into(),
                column: "Id".into(),
                key_ordinal: 1,
            },
        ];
        let fks = vec![ForeignKeyRow {
            constraint_name: "FK_Orders_Customers".into(),
            from_schema: "dbo".into(),
            from_table: "Orders".into(),
            from_column: "CustomerId".into(),
            to_schema: "dbo".into(),
            to_table: "Customers".into(),
            to_column: "Id".into(),
        }];
        let bundle = CatalogBundle {
            schema: schema_from_metadata(&columns, &pks, &fks, None),
            graph_profile: GraphEngineProfile {
                dialects: vec![GraphDialect::SqlServer],
                ..GraphEngineProfile::default()
            },
        };
        view.update_in(cx, |v, window, cx| {
            v.error = None;
            v.apply_bundle_for_test(bundle, window, cx);
            assert_eq!(v.targets, vec![(GraphDialect::SqlServer, true)]);
            let sql = v.script_for_test(cx).unwrap();
            assert!(sql.contains("CREATE TABLE graph.Customers"), "{sql}");
            assert!(
                sql.contains("INSERT INTO graph.Orders_customer ($from_id, $to_id)"),
                "{sql}"
            );
            // The default name comes from the database name.
            assert!(v.current_draft(cx).unwrap().graph.name == "shop_db_graph");
        });
    }

    #[test]
    fn detected_targets_lead_and_candidates_follow() {
        let profile = GraphEngineProfile {
            dialects: vec![GraphDialect::PgAge],
            ..GraphEngineProfile::default()
        };
        assert_eq!(
            target_choices(DatabaseType::Postgres, &profile),
            vec![(GraphDialect::PgAge, true), (GraphDialect::PgPgq, false)]
        );
        assert_eq!(
            target_choices(DatabaseType::SqlServer, &GraphEngineProfile::default()),
            vec![(GraphDialect::SqlServer, false)]
        );
    }

    #[test]
    fn every_warning_and_origin_has_text() {
        let t = TableRef::new(Some("dbo"), "T");
        for w in [
            FkWarning::NoPrimaryKey { table: t.clone() },
            FkWarning::ReferencedTableNotVertex {
                table: t.clone(),
                constraint: "c".into(),
                references: t.clone(),
            },
            FkWarning::JunctionWithoutKey { table: t.clone() },
            FkWarning::JunctionDemoted { table: t.clone() },
            FkWarning::CannotBeEdge { table: t.clone() },
        ] {
            let text = warning_text(&w);
            assert!(text.contains("dbo.T"), "{text}");
        }
        for o in [
            ElementOrigin::Vertex {
                alias: "a".into(),
                table: t.clone(),
            },
            ElementOrigin::JunctionEdge {
                alias: "a".into(),
                table: t.clone(),
                source_constraint: "x".into(),
                destination_constraint: "y".into(),
            },
            ElementOrigin::ForeignKeyEdge {
                alias: "a".into(),
                table: t.clone(),
                constraint: "c".into(),
            },
        ] {
            assert!(origin_text(&o).contains("dbo.T"));
        }
    }
}
