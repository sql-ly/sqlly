//! The Schema section: every object of the database with its definition, the
//! whole schema as a script, a comparison with another database or script
//! files, and a drawing of what depends on what.
//!
//! The studio's own database is always the one a script changes. Nothing
//! here runs a change: scripts open in a query tab.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use gpui::prelude::*;
use gpui::{AnyElement, AnyView, App, Context, Entity, Render, Subscription, Window, div, px};
use gpui_component::Sizable as _;
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::select::{SearchableVec, Select, SelectEvent, SelectState};
use sqlly_core::{CellValue, ResultColumn};
use sqlly_datatable::SqllyDataTable;
use sqlly_kusto::RawTable;
use sqlly_kusto::entity_graph::{self, EdgeKind, Graph, NodeKind};
use sqlly_kusto::schema_diff::{self, Change, DeployPlan, Detail, Diff};
use sqlly_kusto::schema_script::{
    self, DatabaseReads, Definition, ObjectKey, ObjectKind, Schema, Unread, UnreadReason, commands,
};
use tokio_util::sync::CancellationToken;

use super::StudioContext;
use super::kit::{self, CancelOnDrop, Load};
use crate::er_diagram::{
    ErColumn, ErDiagramEvent, ErDiagramView, ErEdge, ErEmbedded, ErGraph, ErNode,
};
use crate::localization;
use crate::schema_tree::kusto::{
    KustoStudioPage, PendingStudioTarget, read_whole, take_studio_target,
};
use crate::segmented::segmented_control;
use crate::theme::Theme;
use crate::tool_dialog::ToolDialogContext;

/// More boxes than this are not readable, and slow to lay out.
const GRAPH_CAP: usize = 200;
/// Column rows drawn in one table's box.
const GRAPH_COLUMNS: usize = 12;
/// Lines shown of one definition; the script button has them all.
const DEFINITION_LINES: usize = 400;
/// Unread parts listed by name.
const UNREAD_LISTED: usize = 12;
const MAX_FILES: usize = 2_000;
const MAX_FILE_BYTES: u64 = 10 * 1024 * 1024;

pub fn build(ctx: StudioContext, window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| SchemaView::new(ctx, window, cx)).into()
}

/// Stops the reads it was returned for when dropped.
struct StopOnDrop(CancellationToken);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

/// Read a database's whole schema. A read that fails leaves the schema
/// incomplete rather than failing the rest.
#[must_use]
fn read_schema<V: 'static>(
    ctx: &StudioContext,
    database: String,
    cx: &mut Context<V>,
    done: impl FnOnce(&mut V, Schema, &mut Context<V>) + 'static,
) -> StopOnDrop {
    let cancel = CancellationToken::new();
    let guard = StopOnDrop(cancel.clone());
    let stop = cancel.clone();
    let executor = ctx.executor.clone();
    let mut profile = ctx.profile.clone();
    profile.database = Some(database.clone());
    let label = database.clone();
    let task = crate::tokio_handle().spawn(async move {
        let script = commands::script(&database);
        let mappings = commands::mappings(&database);
        let read = |command: &str| {
            let executor = executor.clone();
            let profile = profile.clone();
            let command = command.to_string();
            async move { read_whole(executor.as_ref(), &profile, &command).await }
        };
        let all = async {
            let (script, tables, mappings, functions, views, external_tables, exports) = tokio::join!(
                read(&script),
                read(commands::TABLES),
                read(&mappings),
                read(commands::FUNCTIONS),
                read(commands::VIEWS),
                read(commands::EXTERNAL_TABLES),
                read(commands::EXPORTS),
            );
            DatabaseReads {
                script,
                tables,
                mappings,
                functions,
                views,
                external_tables,
                exports,
            }
        };
        tokio::select! {
            biased;
            _ = stop.cancelled() => None,
            reads = all => Some(schema_script::from_database(&database, &reads)),
        }
    });
    cx.spawn(async move |this, cx| {
        let schema = match task.await {
            Ok(Some(schema)) => schema,
            Ok(None) => return,
            Err(error) => Schema {
                label,
                unread: vec![Unread {
                    kind: None,
                    name: None,
                    reason: UnreadReason::Failed(error.to_string()),
                }],
                ..Schema::default()
            },
        };
        if cancel.is_cancelled() {
            return;
        }
        let _ = this.update(cx, |this, cx| {
            done(this, schema, cx);
            cx.notify();
        });
    })
    .detach();
    guard
}

/// Whether the definitions could not be read at all. Such a schema is not
/// compared, and gives no script.
fn read_failed(schema: &Schema) -> bool {
    schema.unread.iter().any(|unread| {
        unread.kind.is_none()
            && unread.name.is_none()
            && matches!(unread.reason, UnreadReason::Failed(_))
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Objects,
    Compare,
    Graph,
}

/// What the database is compared with.
struct Source {
    /// Set when the source is a database, whose rows can be copied.
    database: Option<String>,
    schema: Load<Rc<Schema>>,
    /// Why files gave no schema.
    problem: Option<String>,
}

struct Comparison {
    diff: Diff,
    plan: DeployPlan,
    grid: Option<Entity<SqllyDataTable>>,
}

struct SchemaView {
    ctx: StudioContext,
    page: Page,
    schema: Load<Rc<Schema>>,
    objects_grid: Option<Entity<SqllyDataTable>>,
    /// Picker label to object.
    objects: BTreeMap<String, ObjectKey>,
    selected: Option<ObjectKey>,
    /// Asked for from the explorer before the schema was there.
    wanted: Option<(ObjectKind, String)>,
    object_select: Entity<SelectState<SearchableVec<String>>>,
    /// The picker's items and selection are set in the next frame, which has
    /// the window that takes.
    sync_objects: bool,
    databases: Load<Vec<String>>,
    database_select: Entity<SelectState<SearchableVec<String>>>,
    sync_databases: bool,
    source: Option<Source>,
    /// Counts the sources picked, so that files read for an earlier pick are
    /// not used.
    picks: u64,
    /// When the read of the open database behind `schema` began.
    read_at: chrono::DateTime<chrono::Utc>,
    comparison: Option<Comparison>,
    graph: Option<Graph>,
    /// The part of `graph` on the canvas.
    drawn: Graph,
    canvas: Option<Entity<ErDiagramView>>,
    redraw: bool,
    reading: Option<StopOnDrop>,
    reading_source: Option<StopOnDrop>,
    reading_databases: Option<CancelOnDrop>,
    _subscriptions: Vec<Subscription>,
}

impl SchemaView {
    fn new(ctx: StudioContext, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let empty = || SearchableVec::new(Vec::<String>::new());
        let object_select =
            cx.new(|cx| SelectState::new(empty(), None, window, cx).searchable(true));
        let database_select =
            cx.new(|cx| SelectState::new(empty(), None, window, cx).searchable(true));
        let subscriptions = vec![
            cx.subscribe(
                &object_select,
                |this: &mut Self, _, event: &SelectEvent<SearchableVec<String>>, cx| {
                    let SelectEvent::Confirm(label) = event;
                    let key = label
                        .as_ref()
                        .and_then(|label| this.objects.get(label))
                        .cloned();
                    this.select(key, cx);
                },
            ),
            cx.subscribe(
                &database_select,
                |this: &mut Self, _, event: &SelectEvent<SearchableVec<String>>, cx| {
                    let SelectEvent::Confirm(name) = event;
                    if let Some(name) = name.clone() {
                        this.compare_with_database(name, cx);
                    }
                },
            ),
            cx.observe_global::<PendingStudioTarget>(|this: &mut Self, cx| this.take_target(cx)),
        ];
        let mut view = Self {
            ctx,
            page: Page::Objects,
            schema: Load::Idle,
            objects_grid: None,
            objects: BTreeMap::new(),
            selected: None,
            wanted: None,
            object_select,
            sync_objects: false,
            databases: Load::Idle,
            database_select,
            sync_databases: false,
            source: None,
            picks: 0,
            read_at: chrono::Utc::now(),
            comparison: None,
            graph: None,
            drawn: Graph::default(),
            canvas: None,
            redraw: false,
            reading: None,
            reading_source: None,
            reading_databases: None,
            _subscriptions: subscriptions,
        };
        view.take_target(cx);
        view.refresh(cx);
        view
    }

    /// Shows the object the explorer asked for.
    fn take_target(&mut self, cx: &mut Context<Self>) {
        let Some(target) = take_studio_target(&self.ctx.profile, KustoStudioPage::Object, cx)
        else {
            return;
        };
        self.page = Page::Objects;
        self.wanted = Some((target.kind, target.name));
        self.show_wanted(cx);
        cx.notify();
    }

    fn show_wanted(&mut self, cx: &mut Context<Self>) {
        if self.schema.ready().is_none() {
            return;
        }
        if let Some((kind, name)) = self.wanted.take() {
            self.select(Some(ObjectKey::new(kind, name)), cx);
        }
    }

    /// Reads the open database again and, with it, the one it is compared
    /// with: a script made from an old state can undo a newer change.
    fn refresh(&mut self, cx: &mut Context<Self>) {
        match self.source.as_ref().and_then(|s| s.database.clone()) {
            Some(database) => self.compare_with_database(database, cx),
            None => self.read_open_database(cx),
        }
    }

    fn read_open_database(&mut self, cx: &mut Context<Self>) {
        self.schema = Load::Loading;
        self.read_at = chrono::Utc::now();
        self.comparison = None;
        let ctx = self.ctx.clone();
        self.reading = Some(read_schema(
            &ctx,
            ctx.database(),
            cx,
            |this: &mut Self, schema, cx| {
                this.reading = None;
                this.adopt(schema, cx);
            },
        ));
        cx.notify();
    }

    fn adopt(&mut self, schema: Schema, cx: &mut Context<Self>) {
        self.objects = schema
            .objects
            .keys()
            .filter(|key| !matches!(key.kind, ObjectKind::Policy | ObjectKind::Mapping))
            .map(|key| (object_label(key), key.clone()))
            .collect();
        self.objects_grid = kit::grid(&objects_table(&schema), cx);
        self.graph = Some(entity_graph::graph(&schema));
        self.schema = Load::Ready(Rc::new(schema));
        self.sync_objects = true;
        self.redraw = true;
        self.show_wanted(cx);
        self.compare(cx);
    }

    fn select(&mut self, key: Option<ObjectKey>, cx: &mut Context<Self>) {
        self.selected = key;
        self.sync_objects = true;
        self.redraw = true;
        cx.notify();
    }

    // ---- comparing -----------------------------------------------------------

    fn load_databases(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.databases, Load::Idle) {
            return;
        }
        self.databases = Load::Loading;
        let ctx = self.ctx.clone();
        self.reading_databases = Some(kit::run_read(
            &ctx,
            ".show databases",
            cx,
            |this: &mut Self, result, _| {
                this.reading_databases = None;
                let own = this.ctx.database();
                this.databases = match result {
                    Ok(table) => Load::Ready(
                        (0..table.rows.len())
                            .filter_map(|row| table.text(row, &["DatabaseName"]))
                            .filter(|name| !name.eq_ignore_ascii_case(&own))
                            .collect(),
                    ),
                    Err(error) => Load::Error(error),
                };
                this.sync_databases = true;
            },
        ));
    }

    fn compare_with_database(&mut self, database: String, cx: &mut Context<Self>) {
        self.picks += 1;
        self.read_open_database(cx);
        self.source = Some(Source {
            database: Some(database.clone()),
            schema: Load::Loading,
            problem: None,
        });
        self.comparison = None;
        let ctx = self.ctx.clone();
        self.reading_source = Some(read_schema(
            &ctx,
            database,
            cx,
            |this: &mut Self, schema, cx| {
                this.reading_source = None;
                if let Some(source) = &mut this.source {
                    source.schema = Load::Ready(Rc::new(schema));
                }
                this.compare(cx);
            },
        ));
        cx.notify();
    }

    fn compare_with_files(&mut self, folder: bool, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: !folder,
            directories: folder,
            multiple: !folder,
            prompt: None,
        });
        cx.spawn(async move |weak, cx| {
            let Ok(Ok(Some(paths))) = picked.await else {
                return;
            };
            let label = paths
                .iter()
                .map(|path| file_name(path))
                .collect::<Vec<_>>()
                .join(", ");
            let Ok(pick) = weak.update(cx, |this, cx| {
                this.picks += 1;
                this.reading_source = None;
                this.source = Some(Source {
                    database: None,
                    schema: Load::Loading,
                    problem: None,
                });
                this.read_open_database(cx);
                this.picks
            }) else {
                return;
            };
            let schema = cx
                .background_spawn(async move {
                    let files = read_files(&paths);
                    Schema::from_files(label, &files)
                })
                .await;
            weak.update(cx, |this, cx| {
                if this.picks != pick {
                    return;
                }
                // Nothing found must not read as "everything was removed".
                let empty = schema.objects.is_empty() && schema.is_complete();
                this.source = Some(Source {
                    database: None,
                    schema: if empty {
                        Load::Idle
                    } else {
                        Load::Ready(Rc::new(schema))
                    },
                    problem: empty
                        .then(|| localization::text("kusto_studio.schema.files_without_schema")),
                });
                this.compare(cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn compare(&mut self, cx: &mut Context<Self>) {
        self.comparison = None;
        let (Some(target), Some(source)) = (
            self.schema.ready(),
            self.source.as_ref().and_then(|s| s.schema.ready()),
        ) else {
            return;
        };
        if read_failed(source) || read_failed(target) {
            return;
        }
        let diff = schema_diff::compare(source, target);
        let plan = schema_diff::plan(&diff, source, target, &self.ctx.database());
        let grid = kit::grid(&diff_table(&diff), cx);
        self.comparison = Some(Comparison { diff, plan, grid });
    }

    // ---- scripts -------------------------------------------------------------

    fn open_script(&mut self, cx: &mut Context<Self>) {
        let Some(schema) = self.schema.ready() else {
            return;
        };
        let text = schema_script::full_script(schema, &self.ctx.database());
        self.ctx.open_kql(
            localization::text("kusto_studio.schema.script_tab_title"),
            text,
            cx,
        );
    }

    fn open_definition(&mut self, cx: &mut Context<Self>) {
        let (Some(schema), Some(key)) = (self.schema.ready(), &self.selected) else {
            return;
        };
        let text = definition_text(schema, key, &self.ctx.database());
        self.ctx.open_kql(key.name.clone(), text, cx);
    }

    /// A script's first line: when the state it was made from was read.
    fn read_note(&self) -> String {
        schema_diff::read_note(
            &self.ctx.database(),
            &self.read_at.format("%Y-%m-%d %H:%M UTC").to_string(),
        )
    }

    fn open_deploy_script(&mut self, cx: &mut Context<Self>) {
        let (Some(target), Some(source), Some(comparison)) = (
            self.schema.ready(),
            self.source.as_ref().and_then(|s| s.schema.ready()),
            &self.comparison,
        ) else {
            return;
        };
        let text = schema_diff::deploy_script(
            &comparison.plan,
            &comparison.diff,
            source,
            target,
            &self.ctx.database(),
        );
        self.ctx.open_kql(
            localization::text("kusto_studio.schema.deploy_tab_title"),
            self.read_note() + &text,
            cx,
        );
    }

    fn open_copy_script(&mut self, cx: &mut Context<Self>) {
        let (Some(target), Some(source)) = (self.schema.ready(), &self.source) else {
            return;
        };
        let (Some(from), Some(schema), Some(_)) =
            (&source.database, source.schema.ready(), &self.comparison)
        else {
            return;
        };
        let text = schema_diff::data_copy_script(schema, target, from, &self.ctx.database());
        self.ctx.open_kql(
            localization::text("kusto_studio.schema.copy_tab_title"),
            self.read_note() + &text,
            cx,
        );
    }

    // ---- what needs the window -----------------------------------------------

    fn sync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if std::mem::take(&mut self.sync_objects) {
            let labels: Vec<String> = self.objects.keys().cloned().collect();
            let selected = self.selected.as_ref().map(object_label);
            let known = selected.filter(|label| self.objects.contains_key(label));
            self.object_select.update(cx, |state, cx| {
                state.set_items(SearchableVec::new(labels), window, cx);
                match &known {
                    Some(label) => state.set_selected_value(label, window, cx),
                    None => state.set_selected_index(None, window, cx),
                }
            });
        }
        if std::mem::take(&mut self.sync_databases) {
            let names = self.databases.ready().cloned().unwrap_or_default();
            self.database_select.update(cx, |state, cx| {
                state.set_items(SearchableVec::new(names), window, cx);
            });
        }
        if self.page == Page::Graph && std::mem::take(&mut self.redraw) {
            self.draw(window, cx);
        }
    }

    fn draw(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(graph), Some(schema)) = (&self.graph, self.schema.ready()) else {
            return;
        };
        self.drawn = match &self.selected {
            Some(key) => graph_kind(key.kind)
                .map(|kind| graph.around(kind, &key.name))
                .unwrap_or_default(),
            None => connected_part(graph),
        };
        if self.drawn.nodes.len() > GRAPH_CAP {
            return;
        }
        let drawing = er_graph(&self.drawn, schema);
        if let Some(canvas) = &self.canvas {
            canvas.update(cx, |canvas, cx| canvas.set_embedded_graph(drawing, cx));
            return;
        }
        let context = ToolDialogContext::new(
            self.ctx.profile.clone(),
            sqlly_services::Services {
                queries: self.ctx.executor.clone(),
                ..sqlly_services::Services::default()
            },
        );
        let embedded = ErEmbedded {
            title: localization::text("kusto_studio.schema.graph_title"),
            legend: localization::text("kusto_studio.schema.graph_legend"),
            empty_text: localization::text("kusto_studio.schema.graph_empty"),
            objects: true,
        };
        let canvas =
            cx.new(|cx| ErDiagramView::new_embedded(context, embedded, drawing, window, cx));
        self._subscriptions.push(cx.subscribe(
            &canvas,
            |this: &mut Self, _, event: &ErDiagramEvent, cx| {
                if let ErDiagramEvent::RevealObject { name, .. } = event {
                    let key = this
                        .drawn
                        .nodes
                        .iter()
                        .find(|node| node.name == *name)
                        .and_then(entity_graph::object_key);
                    if key.is_some() {
                        this.page = Page::Objects;
                        this.select(key, cx);
                    }
                }
            },
        ));
        self.canvas = Some(canvas);
    }

    // ---- pages ---------------------------------------------------------------

    fn objects_page(&self, schema: &Schema, cx: &mut Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        let cards = ObjectKind::ALL.into_iter().map(|kind| {
            let count = schema.objects.keys().filter(|k| k.kind == kind).count();
            kit::card(kinds_label(kind), localization::count(count), None, None)
        });
        let definition = self.selected.as_ref().map(|key| {
            let found = schema.objects.contains_key(key);
            let body = if found {
                code_block(&definition_text(schema, key, &self.ctx.database()))
            } else {
                note(localization::text("kusto_studio.schema.object_not_read"))
            };
            div()
                .flex()
                .flex_col()
                .gap(px(s(6.0)))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(s(8.0)))
                        .child(
                            div()
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .child(object_label(key)),
                        )
                        .when(found, |d| {
                            d.child(
                                Button::new("kusto-schema-open-definition")
                                    .small()
                                    .outline()
                                    .label(localization::text(
                                        "kusto_studio.schema.open_definition_button",
                                    ))
                                    .on_click(
                                        cx.listener(|this, _, _, cx| this.open_definition(cx)),
                                    ),
                            )
                            .child(
                                Button::new("kusto-schema-show-graph")
                                    .small()
                                    .outline()
                                    .label(localization::text(
                                        "kusto_studio.schema.show_dependencies_button",
                                    ))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.page = Page::Graph;
                                        this.redraw = true;
                                        cx.notify();
                                    })),
                            )
                        }),
                )
                .child(body)
        });
        div()
            .flex()
            .flex_col()
            .gap(px(s(12.0)))
            .child(kit::card_row().children(cards))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .gap(px(s(8.0)))
                    .child(
                        Button::new("kusto-schema-script")
                            .small()
                            .primary()
                            .label(localization::text("kusto_studio.schema.open_script_button"))
                            .on_click(cx.listener(|this, _, _, cx| this.open_script(cx))),
                    )
                    .child(
                        Button::new("kusto-schema-refresh")
                            .small()
                            .outline()
                            .label(localization::text("kusto_studio.schema.refresh_button"))
                            .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
                    ),
            )
            .child(self.object_picker())
            .children(definition)
            .children(
                self.objects_grid
                    .clone()
                    .map(|grid| div().h(px(s(320.0))).child(grid)),
            )
            .into_any_element()
    }

    fn object_picker(&self) -> AnyElement {
        div()
            .w(px(Theme::scaled(420.0)))
            .child(
                Select::new(&self.object_select)
                    .small()
                    .placeholder(localization::text(
                        "kusto_studio.schema.pick_object_placeholder",
                    )),
            )
            .into_any_element()
    }

    fn compare_page(&self, target: Option<&Schema>, cx: &mut Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        let picker = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(s(8.0)))
            .child(
                div().w(px(s(300.0))).child(
                    Select::new(&self.database_select)
                        .small()
                        .placeholder(localization::text(
                            "kusto_studio.schema.pick_database_placeholder",
                        )),
                ),
            )
            .child(
                Button::new("kusto-schema-files")
                    .small()
                    .outline()
                    .label(localization::text(
                        "kusto_studio.schema.compare_files_button",
                    ))
                    .on_click(cx.listener(|this, _, _, cx| this.compare_with_files(false, cx))),
            )
            .child(
                Button::new("kusto-schema-folder")
                    .small()
                    .outline()
                    .label(localization::text(
                        "kusto_studio.schema.compare_folder_button",
                    ))
                    .on_click(cx.listener(|this, _, _, cx| this.compare_with_files(true, cx))),
            );
        let mut page = div()
            .flex()
            .flex_col()
            .gap(px(s(12.0)))
            .child(note(localization::format(
                "kusto_studio.schema.compare_direction",
                &[("database", self.ctx.database())],
            )))
            .child(picker);
        if let Load::Error(error) = &self.databases {
            page = page.child(kit::error_block(error));
        }
        let Some(source) = &self.source else {
            return page.into_any_element();
        };
        if let Some(problem) = &source.problem {
            return page.child(warning(problem.clone())).into_any_element();
        }
        let (Some(schema), Some(target)) = (source.schema.ready(), target) else {
            return page.child(kit::loading()).into_any_element();
        };
        let Some(comparison) = &self.comparison else {
            return page
                .children(incomplete_block(schema))
                .children(incomplete_block(target))
                .into_any_element();
        };
        let Comparison { diff, plan, grid } = comparison;
        let card = |label: String, change: Change| {
            kit::card(label, localization::count(diff.count(change)), None, None)
        };
        page = page
            .child(
                div()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child(localization::format(
                        "kusto_studio.schema.compared_with",
                        &[("source", schema.label.as_str())],
                    )),
            )
            .children(incomplete_block(schema))
            .children(incomplete_block(target))
            .child(
                kit::card_row()
                    .child(card(
                        localization::text("kusto_studio.schema.added_card"),
                        Change::Added,
                    ))
                    .child(card(
                        localization::text("kusto_studio.schema.changed_card"),
                        Change::Changed,
                    ))
                    .child(card(
                        localization::text("kusto_studio.schema.removed_card"),
                        Change::Removed,
                    ))
                    .child(card(
                        localization::text("kusto_studio.schema.unknown_card"),
                        Change::Unknown,
                    ))
                    .child(kit::card(
                        localization::text("kusto_studio.schema.same_card"),
                        localization::count(diff.same),
                        None,
                        None,
                    )),
            );
        if diff.differences.is_empty() {
            page = page.child(note(if diff.is_complete() {
                localization::text("kusto_studio.schema.no_differences")
            } else {
                localization::text("kusto_studio.schema.no_differences_in_part")
            }));
        } else {
            page = page
                .child(note(localization::format(
                    "kusto_studio.schema.plan_summary",
                    &[
                        ("commands", localization::count(plan.commands.len())),
                        ("held", localization::count(plan.held.len())),
                    ],
                )))
                .children(grid.clone().map(|grid| div().h(px(s(320.0))).child(grid)));
        }
        page.child(
            div()
                .flex()
                .flex_row()
                .gap(px(s(8.0)))
                .when(!diff.differences.is_empty(), |d| {
                    d.child(
                        Button::new("kusto-schema-deploy")
                            .small()
                            .primary()
                            .label(localization::text("kusto_studio.schema.open_deploy_button"))
                            .on_click(cx.listener(|this, _, _, cx| this.open_deploy_script(cx))),
                    )
                })
                .when(source.database.is_some(), |d| {
                    d.child(
                        Button::new("kusto-schema-copy-data")
                            .small()
                            .outline()
                            .label(localization::text("kusto_studio.schema.open_copy_button"))
                            .on_click(cx.listener(|this, _, _, cx| this.open_copy_script(cx))),
                    )
                }),
        )
        .into_any_element()
    }

    fn graph_page(&self, cx: &mut Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        let unread = self
            .graph
            .as_ref()
            .map(|graph| graph.unread_policies.join(", "))
            .filter(|names| !names.is_empty());
        let body = if self.drawn.nodes.len() > GRAPH_CAP {
            warning(localization::format(
                "kusto_studio.schema.graph_too_large",
                &[("count", localization::count(self.drawn.nodes.len()))],
            ))
        } else {
            div()
                .h(px(s(560.0)))
                .children(self.canvas.clone())
                .into_any_element()
        };
        div()
            .flex()
            .flex_col()
            .gap(px(s(12.0)))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(s(8.0)))
                    .child(self.object_picker())
                    .when(self.selected.is_some(), |d| {
                        d.child(
                            Button::new("kusto-schema-graph-all")
                                .small()
                                .outline()
                                .label(localization::text("kusto_studio.schema.show_all_button"))
                                .on_click(cx.listener(|this, _, _, cx| this.select(None, cx))),
                        )
                    }),
            )
            .children(unread.map(|names| {
                warning(localization::format(
                    "kusto_studio.schema.graph_unread_policies",
                    &[("tables", names)],
                ))
            }))
            .child(body)
            .into_any_element()
    }
}

impl Render for SchemaView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync(window, cx);
        let schema = self.schema.ready().cloned();
        let body = match (&schema, self.page) {
            (schema, Page::Compare) => self.compare_page(schema.as_deref(), cx),
            (None, _) => kit::loading(),
            (Some(schema), Page::Objects) => self.objects_page(schema, cx),
            (Some(_), Page::Graph) => self.graph_page(cx),
        };
        // The comparison lists both sides' unread parts itself.
        let incomplete = schema
            .as_deref()
            .filter(|_| self.page != Page::Compare)
            .and_then(incomplete_block);
        let view = cx.entity().downgrade();
        kit::page(
            "kusto-studio-schema",
            localization::text("kusto_studio.schema.title"),
            localization::text("kusto_studio.schema.summary"),
        )
        .child(div().flex().flex_row().child(segmented_control(
            "kusto-schema-pages",
            [
                (
                    Page::Objects,
                    localization::text("kusto_studio.schema.objects_tab"),
                ),
                (
                    Page::Compare,
                    localization::text("kusto_studio.schema.compare_tab"),
                ),
                (
                    Page::Graph,
                    localization::text("kusto_studio.schema.graph_tab"),
                ),
            ],
            self.page,
            move |page, _, cx| {
                let _ = view.update(cx, |this, cx| {
                    this.page = page;
                    if page == Page::Compare {
                        this.load_databases(cx);
                    }
                    cx.notify();
                });
            },
        )))
        .children(incomplete)
        .child(body)
    }
}

// ---- pieces ------------------------------------------------------------------

pub(super) fn note(text: String) -> AnyElement {
    div()
        .text_color(Theme::text_dim())
        .child(text)
        .into_any_element()
}

pub(super) fn warning(text: String) -> AnyElement {
    div()
        .text_color(Theme::warning())
        .child(text)
        .into_any_element()
}

fn code_block(text: &str) -> AnyElement {
    let s = Theme::scaled;
    let more = text.lines().count() > DEFINITION_LINES;
    div()
        .id("kusto-schema-definition")
        .max_h(px(s(360.0)))
        .overflow_y_scroll()
        .p(px(s(8.0)))
        .rounded(px(s(5.0)))
        .border_1()
        .border_color(Theme::border())
        .font_family(Theme::editor_font_family())
        .children(text.lines().take(DEFINITION_LINES).map(|line| {
            // An empty line still takes its height.
            let line = if line.is_empty() { " " } else { line };
            div().child(line.replace('\t', "    "))
        }))
        .when(more, |d| {
            d.child(note(localization::text(
                "kusto_studio.schema.definition_cut",
            )))
        })
        .into_any_element()
}

/// What of `schema` could not be read, by name.
fn incomplete_block(schema: &Schema) -> Option<AnyElement> {
    if schema.is_complete() {
        return None;
    }
    let left = schema.unread.len().saturating_sub(UNREAD_LISTED);
    Some(
        div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(2.0)))
            .child(warning(localization::format(
                "kusto_studio.schema.incomplete",
                &[("name", schema.label.as_str())],
            )))
            .children(
                schema
                    .unread
                    .iter()
                    .take(UNREAD_LISTED)
                    .map(|unread| note(unread_text(unread))),
            )
            .when(left > 0, |d| {
                d.child(note(localization::format(
                    "kusto_studio.schema.unread_more",
                    &[("count", localization::count(left))],
                )))
            })
            .into_any_element(),
    )
}

fn unread_text(unread: &Unread) -> String {
    let what = match (unread.kind, &unread.name) {
        (Some(kind), Some(name)) => {
            localization::format(named_object_key(kind), &[("name", name.as_str())])
        }
        (Some(kind), None) => kinds_label(kind),
        (None, _) => localization::text("kusto_studio.schema.whole_schema"),
    };
    let what = what.as_str();
    match &unread.reason {
        UnreadReason::Failed(message) => localization::format(
            "kusto_studio.schema.unread_failed",
            &[("object", what), ("message", message.trim())],
        ),
        UnreadReason::Truncated => {
            localization::format("kusto_studio.schema.unread_truncated", &[("object", what)])
        }
        UnreadReason::Syntax(line) => localization::format(
            "kusto_studio.schema.unread_syntax",
            &[("command", line.as_str())],
        ),
        UnreadReason::Unsupported(line) => localization::format(
            "kusto_studio.schema.unread_unsupported",
            &[("command", line.as_str())],
        ),
        UnreadReason::OtherKind(line) => localization::format(
            "kusto_studio.schema.unread_other_kind",
            &[("command", line.as_str())],
        ),
        UnreadReason::NotInScript => localization::format(
            "kusto_studio.schema.unread_no_definition",
            &[("object", what)],
        ),
    }
}

/// The message that names one object of a kind: `Table {name}`.
fn named_object_key(kind: ObjectKind) -> &'static str {
    match kind {
        ObjectKind::Table => "kusto_studio.schema.named_table",
        ObjectKind::Mapping => "kusto_studio.schema.named_mapping",
        ObjectKind::ExternalTable => "kusto_studio.schema.named_external_table",
        ObjectKind::Function => "kusto_studio.schema.named_function",
        ObjectKind::MaterializedView => "kusto_studio.schema.named_materialized_view",
        ObjectKind::Policy => "kusto_studio.schema.named_policy",
        ObjectKind::ContinuousExport => "kusto_studio.schema.named_continuous_export",
    }
}

fn object_label(key: &ObjectKey) -> String {
    localization::format(named_object_key(key.kind), &[("name", key.display())])
}

/// The kind of one object, for a grid's Kind column.
fn kind_label(kind: ObjectKind) -> String {
    localization::text(match kind {
        ObjectKind::Table => "kusto_studio.schema.table_kind_cell",
        ObjectKind::Mapping => "kusto_studio.schema.mapping_kind_cell",
        ObjectKind::ExternalTable => "kusto_studio.schema.external_table_kind_cell",
        ObjectKind::Function => "kusto_studio.schema.function_kind_cell",
        ObjectKind::MaterializedView => "kusto_studio.schema.materialized_view_kind_cell",
        ObjectKind::Policy => "kusto_studio.schema.policy_kind_cell",
        ObjectKind::ContinuousExport => "kusto_studio.schema.continuous_export_kind_cell",
    })
}

/// All objects of a kind, for cards and the list of unread parts.
fn kinds_label(kind: ObjectKind) -> String {
    localization::text(match kind {
        ObjectKind::Table => "kusto_studio.schema.tables_kind",
        ObjectKind::Mapping => "kusto_studio.schema.mappings_kind",
        ObjectKind::ExternalTable => "kusto_studio.schema.external_tables_kind",
        ObjectKind::Function => "kusto_studio.schema.functions_kind",
        ObjectKind::MaterializedView => "kusto_studio.schema.materialized_views_kind",
        ObjectKind::Policy => "kusto_studio.schema.policies_kind",
        ObjectKind::ContinuousExport => "kusto_studio.schema.continuous_exports_kind",
    })
}

/// The object with its mappings and policies.
fn definition_text(schema: &Schema, key: &ObjectKey, database: &str) -> String {
    schema
        .objects
        .iter()
        .filter(|(other, _)| *other == key || other.parent().as_ref() == Some(key))
        .flat_map(|(other, definition)| schema_script::create_commands(other, definition, database))
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// A result of text cells for [`kit::grid`].
pub(super) fn text_table(headers: Vec<String>, rows: Vec<Vec<CellValue>>) -> RawTable {
    RawTable {
        columns: headers
            .into_iter()
            .map(|name| ResultColumn {
                name,
                data_type: "string".to_string(),
                nullable: true,
            })
            .collect(),
        rows,
        truncated: false,
    }
}

fn objects_table(schema: &Schema) -> RawTable {
    let rows = schema
        .objects
        .iter()
        .map(|(key, definition)| {
            let (folder, docstring) = match definition {
                Definition::Table(t) => (t.folder.as_str(), t.docstring.as_str()),
                Definition::Function(f) => (f.folder.as_str(), f.docstring.as_str()),
                Definition::MaterializedView(v) => (v.folder.as_str(), v.docstring.as_str()),
                _ => ("", ""),
            };
            [
                kind_label(key.kind),
                key.display(),
                folder.to_string(),
                docstring.to_string(),
            ]
            .map(CellValue::String)
            .to_vec()
        })
        .collect();
    text_table(
        vec![
            localization::text("kusto_studio.schema.kind_column"),
            localization::text("kusto_studio.schema.name_column"),
            localization::text("kusto_studio.schema.folder_column"),
            localization::text("kusto_studio.schema.description_column"),
        ],
        rows,
    )
}

fn diff_table(diff: &Diff) -> RawTable {
    let rows = diff
        .differences
        .iter()
        .map(|d| {
            let details: Vec<String> = d.details.iter().map(detail_text).collect();
            [
                change_label(d.change),
                kind_label(d.key.kind),
                d.key.display(),
                details.join("; "),
            ]
            .map(CellValue::String)
            .to_vec()
        })
        .collect();
    text_table(
        vec![
            localization::text("kusto_studio.schema.change_column"),
            localization::text("kusto_studio.schema.diff_kind_column"),
            localization::text("kusto_studio.schema.diff_name_column"),
            localization::text("kusto_studio.schema.details_column"),
        ],
        rows,
    )
}

fn change_label(change: Change) -> String {
    localization::text(match change {
        Change::Added => "kusto_studio.schema.change_added",
        Change::Changed => "kusto_studio.schema.change_changed",
        Change::Removed => "kusto_studio.schema.change_removed",
        Change::Unknown => "kusto_studio.schema.change_unknown",
    })
}

fn detail_text(detail: &Detail) -> String {
    match detail {
        Detail::ColumnAdded(name) => localization::format(
            "kusto_studio.schema.detail_column_added",
            &[("column", name.as_str())],
        ),
        Detail::ColumnRemoved(name) => localization::format(
            "kusto_studio.schema.detail_column_removed",
            &[("column", name.as_str())],
        ),
        Detail::ColumnType { column, from, to } => localization::format(
            "kusto_studio.schema.detail_column_type",
            &[
                ("column", column.as_str()),
                ("old_type", from.as_str()),
                ("new_type", to.as_str()),
            ],
        ),
        Detail::ColumnOrder => localization::text("kusto_studio.schema.detail_column_order"),
        Detail::ColumnDocs => localization::text("kusto_studio.schema.detail_column_docs"),
        Detail::Folder => localization::text("kusto_studio.schema.detail_folder"),
        Detail::Docstring => localization::text("kusto_studio.schema.detail_docstring"),
        Detail::Text => localization::text("kusto_studio.schema.detail_text"),
        Detail::ViewSource => localization::text("kusto_studio.schema.detail_view_source"),
        Detail::Options => localization::text("kusto_studio.schema.detail_options"),
    }
}

// ---- the drawing -------------------------------------------------------------

fn graph_kind(kind: ObjectKind) -> Option<NodeKind> {
    Some(match kind {
        ObjectKind::Table => NodeKind::Table,
        ObjectKind::Function => NodeKind::Function,
        ObjectKind::MaterializedView => NodeKind::MaterializedView,
        ObjectKind::ExternalTable => NodeKind::ExternalTable,
        ObjectKind::ContinuousExport => NodeKind::ContinuousExport,
        ObjectKind::Mapping | ObjectKind::Policy => return None,
    })
}

/// The graph without the objects nothing uses and that use nothing.
fn connected_part(graph: &Graph) -> Graph {
    let keep: Vec<usize> = graph.connected().into_iter().collect();
    let place = |old: usize| keep.binary_search(&old).ok();
    Graph {
        nodes: keep.iter().map(|&i| graph.nodes[i].clone()).collect(),
        edges: graph
            .edges
            .iter()
            .filter_map(|edge| {
                Some(entity_graph::Edge {
                    from: place(edge.from)?,
                    to: place(edge.to)?,
                    kind: edge.kind,
                })
            })
            .collect(),
        unread_policies: graph.unread_policies.clone(),
    }
}

fn er_graph(graph: &Graph, schema: &Schema) -> ErGraph {
    let row = |name: String, data_type: String| ErColumn {
        name,
        data_type,
        nullable: None,
        in_key: false,
    };
    let nodes: Vec<ErNode> = graph
        .nodes
        .iter()
        .map(|node| {
            // The first row says what the box is.
            let mut columns = vec![row(node_kind_label(node.kind), String::new())];
            let definition = entity_graph::object_key(node).and_then(|k| schema.objects.get(&k));
            if let Some(Definition::Table(table)) = definition {
                columns.extend(
                    table
                        .columns
                        .iter()
                        .take(GRAPH_COLUMNS)
                        .map(|c| row(c.name.clone(), c.data_type.clone())),
                );
            }
            ErNode {
                schema: String::new(),
                table: node.name.clone(),
                columns_in_keys: Vec::new(),
                columns,
            }
        })
        .collect();
    let edges: Vec<ErEdge> = graph
        .edges
        .iter()
        .map(|edge| ErEdge {
            from: edge.from,
            to: edge.to,
            label: edge_label(edge.kind),
            pairs: Vec::new(),
        })
        .collect();
    ErGraph {
        total_tables: nodes.len(),
        total_relationships: edges.len(),
        nodes,
        edges,
        truncated: false,
    }
}

fn node_kind_label(kind: NodeKind) -> String {
    localization::text(match kind {
        NodeKind::Table => "kusto_studio.schema.node_table",
        NodeKind::Function => "kusto_studio.schema.node_function",
        NodeKind::MaterializedView => "kusto_studio.schema.node_materialized_view",
        NodeKind::ExternalTable => "kusto_studio.schema.node_external_table",
        NodeKind::ContinuousExport => "kusto_studio.schema.node_continuous_export",
        NodeKind::Elsewhere => "kusto_studio.schema.node_elsewhere",
        NodeKind::Missing => "kusto_studio.schema.node_missing",
    })
}

fn edge_label(kind: EdgeKind) -> String {
    localization::text(match kind {
        EdgeKind::Uses => "kusto_studio.schema.edge_uses",
        EdgeKind::ViewSource => "kusto_studio.schema.edge_view_source",
        EdgeKind::UpdatePolicy => "kusto_studio.schema.edge_update_policy",
        EdgeKind::UpdatePolicyOff => "kusto_studio.schema.edge_update_policy_off",
        EdgeKind::ExportsTo => "kusto_studio.schema.edge_exports_to",
    })
}

// ---- script files ------------------------------------------------------------

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

/// The picked files, and the `.csl` and `.kql` files in picked folders and
/// the folders below them, in name order.
fn read_files(paths: &[PathBuf]) -> Vec<(String, Result<String, String>)> {
    let mut out = Vec::new();
    let mut folders: Vec<PathBuf> = Vec::new();
    let mut files: Vec<PathBuf> = Vec::new();
    for path in paths {
        if path.is_dir() {
            folders.push(path.clone());
        } else {
            files.push(path.clone());
        }
    }
    while let Some(folder) = folders.pop() {
        let entries = match std::fs::read_dir(&folder) {
            Ok(entries) => entries,
            Err(error) => {
                out.push((file_name(&folder), Err(error.to_string())));
                continue;
            }
        };
        for entry in entries {
            // The entry's own type: a link to a parent folder is not followed.
            let found = entry.and_then(|entry| Ok((entry.path(), entry.file_type()?)));
            match found {
                Ok((path, kind)) if kind.is_dir() => folders.push(path),
                Ok((path, _)) if is_script(&path) => files.push(path),
                Ok(_) => {}
                Err(error) => out.push((file_name(&folder), Err(error.to_string()))),
            }
        }
    }
    files.sort();
    let too_many = files.len() > MAX_FILES;
    for path in files.iter().take(MAX_FILES) {
        out.push((file_name(path), read_file(path)));
    }
    if too_many {
        out.push((
            format!("{MAX_FILES}+"),
            Err(localization::text("kusto_studio.schema.too_many_files")),
        ));
    }
    out
}

fn is_script(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("csl") || e.eq_ignore_ascii_case("kql"))
}

fn read_file(path: &Path) -> Result<String, String> {
    let size = std::fs::metadata(path).map_err(|e| e.to_string())?.len();
    if size > MAX_FILE_BYTES {
        return Err(localization::text("kusto_studio.schema.file_too_large"));
    }
    std::fs::read_to_string(path)
        .map(|text| text.trim_start_matches('\u{feff}').to_string())
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::sync::{Arc, Mutex};

    use gpui::{TestAppContext, VisualTestContext};
    use sqlly_core::{ConnectionProfile, DatabaseType, SecretRef, StudioResult};
    use sqlly_services::query::{QueryEvent, QueryExecutor, QueryHandle};

    use super::super::KustoStudioEvent;
    use super::*;

    fn schema(text: &str) -> Schema {
        let mut schema = Schema::default();
        schema.read_script(text);
        schema
    }

    #[test]
    fn a_definition_carries_its_policies_but_not_its_neighbours() {
        let schema = schema(
            ".create table T (a:int)\n.create table U (a:int)\n.alter table T policy caching hot = 1d\n.create table T ingestion csv mapping 'm' '[]'",
        );
        let text = definition_text(&schema, &ObjectKey::new(ObjectKind::Table, "T"), "D");
        assert!(text.contains("policy caching hot = 1d"), "{text}");
        assert!(text.contains("ingestion csv mapping 'm'"), "{text}");
        assert!(!text.contains("['U']"), "{text}");
    }

    #[test]
    fn a_row_names_the_kind_of_its_one_object() {
        let _guard = crate::localization::test_language(crate::localization::Language::English);
        let table = objects_table(&schema(".create table T (a:int)"));
        assert_eq!(
            table.rows[0][0],
            CellValue::String(kind_label(ObjectKind::Table))
        );
        for kind in ObjectKind::ALL {
            assert_ne!(kind_label(kind), kinds_label(kind));
        }
    }

    #[test]
    fn the_drawing_leaves_out_what_stands_alone() {
        let schema = schema(
            ".create table Alone (a:int)\n.create table T (a:int)\n.create function F() { T }",
        );
        let graph = connected_part(&entity_graph::graph(&schema));
        let drawing = er_graph(&graph, &schema);
        let names: Vec<&str> = drawing.nodes.iter().map(|n| n.table.as_str()).collect();
        assert_eq!(names, ["T", "F"]);
        assert_eq!((drawing.edges[0].from, drawing.edges[0].to), (0, 1));
        // The kind, then the columns.
        assert_eq!(drawing.nodes[0].columns.len(), 2);
    }

    #[test]
    fn folders_are_read_whole_and_only_scripts_count() {
        let root = tempfile::tempdir().expect("temp folder");
        std::fs::create_dir(root.path().join("sub")).expect("folder");
        for (name, text) in [
            ("b.KQL", "\u{feff}.create table B (a:int)"),
            ("sub/a.csl", ".create table A (a:int)"),
            ("notes.txt", "not a script"),
        ] {
            std::fs::write(root.path().join(name), text).expect("file");
        }
        let files = read_files(&[root.path().to_path_buf()]);
        let schema = Schema::from_files("x".to_string(), &files);
        assert!(schema.is_complete(), "{:?}", schema.unread);
        assert_eq!(schema.objects.len(), 2);
    }

    /// A cluster whose databases change while the page is open.
    #[derive(Default)]
    struct Cluster {
        /// Per database its schema script, or why it can't be read.
        scripts: Mutex<BTreeMap<String, Result<String, String>>>,
    }

    impl Cluster {
        fn set(&self, database: &str, script: &str) {
            let mut scripts = self.scripts.lock().unwrap();
            scripts.insert(database.into(), Ok(script.into()));
        }

        fn fail(&self, database: &str) {
            let mut scripts = self.scripts.lock().unwrap();
            scripts.insert(database.into(), Err("Forbidden".into()));
        }
    }

    #[async_trait::async_trait]
    impl QueryExecutor for Cluster {
        async fn execute(
            &self,
            profile: &ConnectionProfile,
            command: &str,
            _: usize,
        ) -> StudioResult<QueryHandle> {
            let database = profile.database.clone().unwrap_or_default();
            let mut script = Ok(None);
            if command == commands::script(&database) {
                script = self.scripts.lock().unwrap()[&database].clone().map(Some);
            }
            let (tx, events) = tokio::sync::mpsc::channel(4);
            match script {
                Ok(text) => {
                    let columns = vec![ResultColumn {
                        name: "DatabaseSchemaScript".into(),
                        data_type: "string".into(),
                        nullable: true,
                    }];
                    let rows = text
                        .into_iter()
                        .map(|text| vec![CellValue::String(text)])
                        .collect();
                    let _ = tx.send(QueryEvent::ResultSet { index: 0, columns }).await;
                    let _ = tx.send(QueryEvent::Rows { index: 0, rows }).await;
                    let _ = tx.send(QueryEvent::Completed { elapsed_ms: 1 }).await;
                }
                Err(message) => {
                    let _ = tx.send(QueryEvent::Error { message }).await;
                }
            }
            Ok(QueryHandle {
                task_id: "fake".into(),
                events,
            })
        }

        async fn cancel(&self, _: &str) -> StudioResult<()> {
            Ok(())
        }
    }

    type Opened = Rc<RefCell<Vec<String>>>;

    /// The Schema page of database `Prod`, and the scripts it opens.
    fn page<'a>(
        cluster: &Arc<Cluster>,
        cx: &'a mut TestAppContext,
    ) -> (Entity<SchemaView>, Opened, &'a mut VisualTestContext) {
        crate::ensure_test_tokio_runtime();
        cx.executor().allow_parking();
        cx.update(|cx| {
            if cx.try_global::<gpui_component::Theme>().is_none() {
                gpui_component::init(cx);
            }
        });
        let mut profile = ConnectionProfile::sql_login(
            "c",
            "https://c.kusto.windows.net",
            "u",
            SecretRef::empty_in_memory(),
        );
        profile.database_type = DatabaseType::Kusto;
        profile.database = Some("Prod".into());
        let opened = Opened::default();
        let keep = opened.clone();
        let ctx = StudioContext {
            executor: cluster.clone(),
            profile,
            emit: Rc::new(move |event, _| {
                if let KustoStudioEvent::OpenKql { text, .. } = event {
                    keep.borrow_mut().push(text);
                }
            }),
        };
        let (view, cx) = cx.add_window_view(|window, cx| SchemaView::new(ctx, window, cx));
        view.update(cx, |view, _| view.page = Page::Compare);
        settle(&view, cx);
        (view, opened, cx)
    }

    fn settle(view: &Entity<SchemaView>, cx: &mut VisualTestContext) {
        for _ in 0..2000 {
            cx.run_until_parked();
            let reading = view.read_with(cx, |view, _| {
                view.reading.is_some() || view.reading_source.is_some()
            });
            if !reading {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        panic!("the page never finished reading");
    }

    /// Compare with `Dev` and give the change script, if there is one.
    fn deploy(
        view: &Entity<SchemaView>,
        opened: &Opened,
        cx: &mut VisualTestContext,
    ) -> Option<String> {
        view.update(cx, |view, cx| view.compare_with_database("Dev".into(), cx));
        settle(view, cx);
        view.update(cx, |view, cx| view.open_deploy_script(cx));
        opened.borrow_mut().pop()
    }

    /// The lines of a script that run.
    fn live(script: &str) -> String {
        script
            .lines()
            .filter(|line| !line.starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn keeps(days: u32) -> String {
        format!(
            ".create table T (a:int)\n.alter table T policy retention '{{\"SoftDeletePeriod\":\"{days}.00:00:00\",\"Recoverability\":\"Enabled\"}}'"
        )
    }

    #[gpui::test]
    fn a_retention_raised_since_the_last_comparison_is_not_shortened(cx: &mut TestAppContext) {
        let cluster = Arc::new(Cluster::default());
        cluster.set("Dev", &keeps(30));
        cluster.set("Prod", &keeps(10));
        let (view, opened, cx) = page(&cluster, cx);
        let script = deploy(&view, &opened, cx).unwrap();
        assert!(live(&script).contains("policy retention"), "{script}");
        assert!(script.starts_with("// Prod was read at 20"), "{script}");

        cluster.set("Prod", &keeps(365));
        let script = deploy(&view, &opened, cx).unwrap();
        assert!(!live(&script).contains("policy retention"), "{script}");
        assert!(script.contains("30 days instead of 365 days"), "{script}");
    }

    #[gpui::test]
    fn row_security_turned_on_since_the_last_comparison_stays(cx: &mut TestAppContext) {
        let table = ".create table T (a:int)";
        let secured = |on: &str, query: &str| {
            format!("{table}\n.alter table T policy row_level_security {on} \"{query}\"")
        };
        let cluster = Arc::new(Cluster::default());
        cluster.set("Dev", &secured("enable", "T | where a > 1"));
        cluster.set("Prod", table);
        let (view, opened, cx) = page(&cluster, cx);
        let script = deploy(&view, &opened, cx).unwrap();
        assert!(live(&script).contains("row_level_security"), "{script}");

        cluster.set("Prod", &secured("enable", "T | where a > 5"));
        let script = deploy(&view, &opened, cx).unwrap();
        assert!(!live(&script).contains("row_level_security"), "{script}");
        assert!(script.contains("==== ACCESS."), "{script}");
    }

    #[gpui::test]
    fn a_failed_second_read_leaves_no_script_from_the_first(cx: &mut TestAppContext) {
        for broken in ["Prod", "Dev"] {
            let cluster = Arc::new(Cluster::default());
            cluster.set("Dev", &keeps(30));
            cluster.set("Prod", &keeps(10));
            let (view, opened, cx) = page(&cluster, cx);
            assert!(deploy(&view, &opened, cx).is_some());

            cluster.fail(broken);
            assert_eq!(deploy(&view, &opened, cx), None);
            view.update(cx, |view, cx| view.open_copy_script(cx));
            assert!(opened.borrow().is_empty());
            view.read_with(cx, |view, _| assert!(view.comparison.is_none()));
        }
    }

    #[gpui::test]
    fn refresh_reads_both_databases_again(cx: &mut TestAppContext) {
        let cluster = Arc::new(Cluster::default());
        cluster.set("Dev", &keeps(30));
        cluster.set("Prod", &keeps(10));
        let (view, opened, cx) = page(&cluster, cx);
        assert!(deploy(&view, &opened, cx).is_some());

        cluster.set("Dev", &keeps(365));
        view.update(cx, |view, cx| view.refresh(cx));
        // Nothing of the first comparison can be opened while it reads.
        view.update(cx, |view, cx| view.open_deploy_script(cx));
        assert!(opened.borrow().is_empty());
        settle(&view, cx);
        view.update(cx, |view, cx| view.open_deploy_script(cx));
        let script = opened.borrow_mut().pop().unwrap();
        assert!(live(&script).contains("365.00:00:00"), "{script}");
    }
}
