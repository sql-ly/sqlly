//! Visual query builder overlay.
//!
//! Tables as cards, FK join lines on a canvas, clauses in a side panel, live
//! formatted SQL preview. The view never executes SQL — Insert and Run emit
//! [`QueryBuilderEvent`] for the host to route through the ordinary tab/gate.

use std::cell::Cell;
use std::sync::Arc;

use gpui::{
    App, Bounds, Entity, EventEmitter, FocusHandle, Focusable, Hsla, IntoElement, MouseButton,
    PaintQuad, ParentElement, Pixels, Point, Render, SharedString, Styled, TextAlign, TextRun,
    Window, canvas, div, point, prelude::*, px, uniform_list,
};
use gpui_component::Disableable as _;
use gpui_component::Sizable as _;
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::checkbox::Checkbox;
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::spinner::Spinner;
use gpui_component::switch::Switch;
use sqlly_intel::intellisense::{CompletionCatalog, CompletionObject};
use sqlly_lang::sqlformat::format_sql;
use sqlly_lang::sqlmodel::DatabaseType;

use crate::dialog::{Dialog, DialogFrame};
use crate::grid_filter_builder::{ALL_OPS, BuilderOp};
use crate::preferences::SqlFormattingPreferences;
use crate::query_builder_model::{
    Aggregate, BuildError, CARD_GAP, ColumnIdentity, Condition, EXPRESSION_TABLE, Join, JoinKind,
    OrderBy, QueryBuilderState, SelectedColumn, SortDir, flow_card_positions, join_dup,
    list_tables, suggest_joins,
};
use crate::theme::Theme;
use crate::tool_dialog::{ToolDialogContext, ToolDialogEvent};
use crate::view_designer_model::{
    Unsupported, ViewDefinition, ViewSaveMode, parse_view_definition, recreate_offered, view_ddl,
    view_designer_supported, view_recreate_ddl,
};

const CARD_W: f32 = 240.0;
const CARD_HEADER: f32 = 32.0;
const COL_ROW: f32 = 22.0;
/// Row height of the left-hand table list; uniform so the list can be
/// virtualized (only visible rows are built each frame).
const TABLE_ROW: f32 = 24.0;

/// One entry of the left-hand table list, precomputed from the catalog so a
/// render never re-filters, re-sorts or re-formats thousands of objects.
#[derive(Clone)]
struct TableRow {
    schema: String,
    name: String,
    label: SharedString,
}

#[derive(Clone)]
pub enum QueryBuilderEvent {
    InsertIntoEditor {
        sql: String,
    },
    Run {
        sql: String,
    },
    /// The view could not be shown in the designer: open its definition in
    /// a new query tab instead (the same text Edit Definition opens).
    OpenDefinitionAsText {
        sql: String,
    },
    Tool(ToolDialogEvent),
    Close,
}

/// An alias box and the column it belongs to.
struct AliasInput {
    key: ColumnIdentity,
    input: Entity<InputState>,
    _sub: gpui::Subscription,
}

/// What the builder knows about the view it is designing.
#[derive(Default)]
pub(crate) struct ViewDesign {
    /// `(schema, name)` of the view being altered; `None` for New View.
    target: Option<(String, String)>,
    /// The fetched definition, as stored.
    definition_text: Option<String>,
    /// Its parts around the SELECT, carried into Alter View.
    definition: Option<ViewDefinition>,
    /// The model as read from the definition, to tell whether the user has
    /// changed anything yet (an unchanged read is re-read when the catalog
    /// arrives, so bare column names can resolve).
    read_state: Option<QueryBuilderState>,
    comments_dropped: bool,
    /// Set when the definition can't be shown; the body explains why.
    unsupported: Option<Unsupported>,
}

pub struct QueryBuilderView {
    #[allow(dead_code)]
    context: ToolDialogContext,
    db: DatabaseType,
    catalog: Arc<CompletionCatalog>,
    pub(crate) state: QueryBuilderState,
    /// The query and schema the dialog opened with (see [`Self::has_changes`]).
    opened: QueryBuilderState,
    opened_schema: String,
    table_filter: Entity<InputState>,
    table_filter_text: String,
    /// The catalog's tables/views matching `table_filter_text`, sorted.
    /// Rebuilt only when the filter or the catalog changes.
    table_rows: Arc<Vec<TableRow>>,
    /// True while the host is still pulling this database's data model, so
    /// the table list shows a spinner instead of looking empty or frozen.
    catalog_loading: bool,
    /// Tables requested (e.g. Explorer → Design Query) before the catalog
    /// had them; added as soon as a catalog update contains them.
    pending_tables: Vec<(String, String)>,
    condition_inputs: Vec<(Entity<InputState>, Entity<InputState>)>,
    /// One alias box per selected column, tagged with the column it belongs
    /// to so the box follows its column when rows shift.
    column_alias_inputs: Vec<AliasInput>,
    limit_input: Entity<InputState>,
    formatting_prefs: SqlFormattingPreferences,
    drag: Option<(usize, (f32, f32))>,
    canvas_bounds: Cell<Option<Bounds<Pixels>>>,
    /// Cards from this index on still need placing in the visible canvas
    /// (the canvas width is only known once it has been laid out).
    layout_from: Option<usize>,
    pub(crate) preview: Result<String, BuildError>,
    focus_handle: FocusHandle,
    adding_join: Option<(usize, usize, String, String)>,
    /// The optional decision provider behind inferred join suggestions;
    /// `None` (the default) leaves the builder exactly as it was.
    decision: Option<sqlly_ai::catalog::DynDecisionProvider>,
    /// Decision-model join suggestions awaiting the user's accept or
    /// dismiss. Never applied to `state.joins` without an explicit accept.
    inferred_suggestions: Vec<Join>,
    /// Bumped whenever table indices may have shifted, so an in-flight
    /// inference result for an older layout is dropped.
    infer_generation: u64,
    frame: DialogFrame,
    /// Set while designing a view (Design View / New View).
    pub(crate) view: Option<ViewDesign>,
    /// Which save panel is open, if any.
    pub(crate) save_mode: Option<ViewSaveMode>,
    /// PostgreSQL Alter View: the user ticked Drop and recreate. Only
    /// honoured while [`Self::offers_drop_recreate`] holds.
    pub(crate) drop_recreate: bool,
    /// The connection runs every script inside a rolled-back transaction
    /// (its own rollback-wrap setting or one inherited from a folder or
    /// environment). Drop and recreate then leaves out its own BEGIN /
    /// COMMIT, which the wrap refuses. Set by the host when it opens the
    /// builder.
    pub(crate) rollback_wrapped: bool,
    /// The host's schema model, for primary keys (the GROUP BY check's
    /// PostgreSQL functional-dependency rule). Empty until the host sets it.
    schema_snapshot: Arc<sqlly_lang::sqlmodel::ModelSnapshot>,
    view_schema_input: Entity<InputState>,
    view_name_input: Entity<InputState>,
    pub(crate) view_schema: String,
    pub(crate) view_name: String,
    custom_column_input: Entity<InputState>,
    custom_column_text: String,
    custom_where_input: Entity<InputState>,
    custom_where_text: String,
    having_input: Entity<InputState>,
    _subs: Vec<gpui::Subscription>,
}

impl EventEmitter<QueryBuilderEvent> for QueryBuilderView {}

impl QueryBuilderView {
    pub fn new(
        context: ToolDialogContext,
        catalog: Arc<CompletionCatalog>,
        db: DatabaseType,
        formatting_prefs: SqlFormattingPreferences,
        catalog_loading: bool,
        window: &mut Window,
        cx: &mut gpui::Context<Self>,
    ) -> Self {
        let table_filter = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::localization::input_placeholder(
                window,
                cx,
                "query.builder.filter_tables_placeholder",
            ))
        });
        let limit_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::localization::input_placeholder(
                window,
                cx,
                "query.builder.limit_placeholder",
            ))
        });
        let filter_sub = cx.subscribe_in(
            &table_filter,
            window,
            |this: &mut Self, input, event: &InputEvent, _window, cx| {
                if let InputEvent::Change = event {
                    this.table_filter_text = input.read(cx).value().to_string();
                    this.rebuild_table_rows();
                    cx.notify();
                }
            },
        );
        let limit_sub = cx.subscribe_in(
            &limit_input,
            window,
            |this: &mut Self, input, event: &InputEvent, _window, cx| {
                if let InputEvent::Change = event {
                    let text = input.read(cx).value().to_string();
                    this.state.limit = parse_limit(&text);
                    this.refresh_preview(cx);
                }
            },
        );
        let view_schema_input =
            Self::make_input("query.builder.view.schema_placeholder", window, cx);
        let view_name_input = Self::make_input("query.builder.view.name_placeholder", window, cx);
        let custom_column_input =
            Self::make_input("query.builder.view.custom_column_placeholder", window, cx);
        let custom_where_input =
            Self::make_input("query.builder.view.custom_where_placeholder", window, cx);
        let having_input = Self::make_input("query.builder.view.having_placeholder", window, cx);
        let schema_sub = cx.subscribe_in(
            &view_schema_input,
            window,
            |this: &mut Self, input, event: &InputEvent, _window, cx| {
                if let InputEvent::Change = event {
                    this.view_schema = input.read(cx).value().to_string();
                    cx.notify();
                }
            },
        );
        let name_sub = cx.subscribe_in(
            &view_name_input,
            window,
            |this: &mut Self, input, event: &InputEvent, _window, cx| {
                if let InputEvent::Change = event {
                    this.view_name = input.read(cx).value().to_string();
                    cx.notify();
                }
            },
        );
        let custom_column_sub = cx.subscribe_in(
            &custom_column_input,
            window,
            |this: &mut Self, input, event: &InputEvent, window, cx| match event {
                InputEvent::Change => {
                    this.custom_column_text = input.read(cx).value().to_string();
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => this.add_custom_column(window, cx),
                _ => {}
            },
        );
        let custom_where_sub = cx.subscribe_in(
            &custom_where_input,
            window,
            |this: &mut Self, input, event: &InputEvent, window, cx| match event {
                InputEvent::Change => {
                    this.custom_where_text = input.read(cx).value().to_string();
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => this.add_custom_where(window, cx),
                _ => {}
            },
        );
        let having_sub = cx.subscribe_in(
            &having_input,
            window,
            |this: &mut Self, input, event: &InputEvent, _window, cx| {
                if let InputEvent::Change = event {
                    let text = input.read(cx).value().to_string();
                    let having = (!text.trim().is_empty()).then_some(text);
                    if this.state.having != having {
                        this.state.having = having;
                        this.refresh_preview(cx);
                    }
                }
            },
        );
        let table_rows = Arc::new(build_table_rows(&catalog, ""));
        Self {
            context,
            db,
            catalog,
            state: QueryBuilderState::default(),
            opened: QueryBuilderState::default(),
            opened_schema: String::new(),
            table_filter,
            table_filter_text: String::new(),
            table_rows,
            catalog_loading,
            pending_tables: Vec::new(),
            condition_inputs: Vec::new(),
            column_alias_inputs: Vec::new(),
            limit_input,
            formatting_prefs,
            drag: None,
            canvas_bounds: Cell::new(None),
            layout_from: None,
            preview: Err(BuildError::NoTables),
            focus_handle: cx.focus_handle(),
            adding_join: None,
            decision: crate::decision_ai::decision_provider(),
            inferred_suggestions: Vec::new(),
            infer_generation: 0,
            frame: DialogFrame::new(Theme::scaled(1100.0), Theme::scaled(700.0)),
            view: None,
            save_mode: None,
            drop_recreate: false,
            rollback_wrapped: false,
            schema_snapshot: Arc::new(sqlly_lang::sqlmodel::ModelSnapshot::empty()),
            view_schema_input,
            view_name_input,
            view_schema: String::new(),
            view_name: String::new(),
            custom_column_input,
            custom_column_text: String::new(),
            custom_where_input,
            custom_where_text: String::new(),
            having_input,
            _subs: vec![
                filter_sub,
                limit_sub,
                schema_sub,
                name_sub,
                custom_column_sub,
                custom_where_sub,
                having_sub,
            ],
        }
    }

    fn make_input(
        placeholder_key: &'static str,
        window: &mut Window,
        cx: &mut gpui::Context<Self>,
    ) -> Entity<InputState> {
        cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::localization::input_placeholder(
                window,
                cx,
                placeholder_key,
            ))
        })
    }

    /// Design an existing view: read its stored definition onto the canvas,
    /// or explain why it can't be and keep the text for Open as Text.
    pub fn open_view_definition(
        &mut self,
        schema: String,
        name: String,
        definition: String,
        window: &mut Window,
        cx: &mut gpui::Context<Self>,
    ) {
        let mut design = ViewDesign {
            target: Some((schema, name)),
            definition_text: Some(definition.clone()),
            ..Default::default()
        };
        match parse_view_definition(&definition, self.db, &self.catalog) {
            Ok((parts, parsed)) => {
                design.definition = Some(parts);
                design.comments_dropped = parsed.comments_dropped;
                design.read_state = Some(parsed.state.clone());
                self.load_state(parsed.state, window, cx);
            }
            Err(unsupported) => design.unsupported = Some(unsupported),
        }
        self.view = Some(design);
        self.opened = Self::query_content(&self.state);
        self.save_mode = None;
        self.drop_recreate = false;
        self.refresh_preview(cx);
    }

    /// Start an empty view design (Views folder → New View…), with the
    /// schema prefilled from the folder.
    pub fn start_new_view(
        &mut self,
        schema: String,
        window: &mut Window,
        cx: &mut gpui::Context<Self>,
    ) {
        self.view = Some(ViewDesign::default());
        self.save_mode = None;
        self.view_schema_input
            .update(cx, |s, cx| s.set_value(schema.clone(), window, cx));
        self.opened_schema.clone_from(&schema);
        self.view_schema = schema;
        cx.notify();
    }

    /// The query without the card positions: placing or dragging a card
    /// changes nothing that could be lost.
    fn query_content(state: &QueryBuilderState) -> QueryBuilderState {
        let mut content = state.clone();
        for table in &mut content.tables {
            table.position = (0.0, 0.0);
        }
        content
    }

    /// Whether closing now would lose something the user picked or typed.
    fn has_changes(&self) -> bool {
        Self::query_content(&self.state) != self.opened
            || self.view_schema != self.opened_schema
            || [
                &self.view_name,
                &self.custom_column_text,
                &self.custom_where_text,
            ]
            .iter()
            .any(|text| !text.trim().is_empty())
    }

    /// Open with a table on the canvas (Explorer → Design Query). The user
    /// has not built anything yet, so it does not count as a change.
    pub fn design_table(&mut self, schema: &str, name: &str, cx: &mut gpui::Context<Self>) {
        let untouched = !self.has_changes();
        self.add_table_named(schema, name, cx);
        if untouched {
            self.opened = Self::query_content(&self.state);
        }
    }

    #[cfg(test)]
    pub(crate) fn custom_column_input(&self) -> &Entity<InputState> {
        &self.custom_column_input
    }

    /// Replace the whole query with `state` (a view read from its
    /// definition), resetting the per-row inputs so they rebuild from it.
    fn load_state(
        &mut self,
        state: QueryBuilderState,
        window: &mut Window,
        cx: &mut gpui::Context<Self>,
    ) {
        self.state = state;
        self.layout_from = Some(0);
        self.pending_tables.clear();
        self.inferred_suggestions.clear();
        self.infer_generation += 1;
        self.adding_join = None;
        self.condition_inputs.clear();
        self.column_alias_inputs.clear();
        let limit = self.state.limit.map(|n| n.to_string()).unwrap_or_default();
        let having = self.state.having.clone().unwrap_or_default();
        self.limit_input
            .update(cx, |s, cx| s.set_value(limit, window, cx));
        self.having_input
            .update(cx, |s, cx| s.set_value(having, window, cx));
    }

    /// A view read before the catalog loaded left bare column names as
    /// written; read it again now, unless the user has already changed it.
    fn reread_view_with_catalog(&mut self) {
        let Some(view) = self.view.as_mut() else {
            return;
        };
        if view.read_state.as_ref() != Some(&self.state) {
            return;
        }
        let Some(text) = view.definition_text.as_deref() else {
            return;
        };
        if let Ok((parts, parsed)) = parse_view_definition(text, self.db, &self.catalog)
            && parsed.state != self.state
        {
            view.definition = Some(parts);
            view.comments_dropped = parsed.comments_dropped;
            view.read_state = Some(parsed.state.clone());
            self.state = parsed.state;
            self.layout_from = Some(0);
            self.condition_inputs.clear();
            self.column_alias_inputs.clear();
            self.preview = self.build_select();
        }
    }

    fn add_custom_column(&mut self, window: &mut Window, cx: &mut gpui::Context<Self>) {
        let expr = self.custom_column_text.trim().to_string();
        if expr.is_empty() {
            return;
        }
        self.state.columns.push(SelectedColumn {
            table: EXPRESSION_TABLE,
            column: String::new(),
            aggregate: Aggregate::None,
            alias: None,
            expression: Some(expr),
        });
        self.custom_column_text.clear();
        self.custom_column_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.refresh_preview(cx);
    }

    fn add_custom_where(&mut self, window: &mut Window, cx: &mut gpui::Context<Self>) {
        let cond = self.custom_where_text.trim().to_string();
        if cond.is_empty() {
            return;
        }
        self.state.where_raw.push(cond);
        self.custom_where_text.clear();
        self.custom_where_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.refresh_preview(cx);
    }

    /// The CREATE / ALTER script for the open save panel, or why there
    /// isn't one yet.
    pub(crate) fn view_script(&self) -> Result<String, String> {
        let Some(mode) = self.save_mode else {
            return Err(String::new());
        };
        let select = self.preview.as_ref().map_err(|e| e.to_string())?;
        if self.db.connection_kind() == sqlly_lang::sqlmodel::ConnectionKind::Tds
            && self.state.sorts()
            && self.state.limit.is_none()
        {
            // SQL Server refuses ORDER BY in a view without TOP, OFFSET or
            // FOR XML (Msg 1033); the builder only writes TOP.
            return Err(crate::localization::text(
                "query.builder.view.order_by_needs_top",
            ));
        }
        let formatted = format_sql(select, &self.formatting_prefs, None);
        match mode {
            ViewSaveMode::Create => {
                let name = self.view_name.trim();
                if name.is_empty() {
                    return Err(crate::localization::text(
                        "query.builder.view.name_required",
                    ));
                }
                Ok(view_ddl(
                    self.db,
                    mode,
                    self.view_schema.trim(),
                    name,
                    &formatted,
                    None,
                ))
            }
            ViewSaveMode::Alter => {
                let view = self.view.as_ref();
                let Some((schema, name)) = view.and_then(|v| v.target.as_ref()) else {
                    return Err(String::new());
                };
                if self.drop_recreate && self.offers_drop_recreate() {
                    return Ok(view_recreate_ddl(
                        self.db,
                        schema,
                        name,
                        &formatted,
                        view.and_then(|v| v.definition.as_ref()),
                        self.rollback_wrapped,
                    ));
                }
                Ok(view_ddl(
                    self.db,
                    mode,
                    schema,
                    name,
                    &formatted,
                    view.and_then(|v| v.definition.as_ref()),
                ))
            }
        }
    }

    /// Tell the builder whether the connection's safety settings wrap each
    /// run in a rolled-back transaction, so the save script fits that wrap.
    pub(crate) fn set_rollback_wrapped(&mut self, wrapped: bool, cx: &mut gpui::Context<Self>) {
        if self.rollback_wrapped != wrapped {
            self.rollback_wrapped = wrapped;
            cx.notify();
        }
    }

    /// PostgreSQL's CREATE OR REPLACE VIEW can only append columns: it
    /// refuses a SELECT that drops, renames or reorders the view's columns
    /// (SQLSTATE 42P16). The script runs in a query tab after the designer
    /// closes, so the refusal can't be caught here; instead Alter View
    /// offers Drop and recreate whenever the view's columns, as read, are
    /// not a prefix of the designed ones.
    pub(crate) fn offers_drop_recreate(&self) -> bool {
        if self.save_mode != Some(ViewSaveMode::Alter) || !recreate_offered(self.db) {
            return false;
        }
        let Some(original) = self.view.as_ref().and_then(|v| v.read_state.as_ref()) else {
            return false;
        };
        let before = original.output_column_keys();
        let after = self.state.output_column_keys();
        !after.starts_with(&before)
    }

    /// Hand the save script to the host: into a new tab for review, or into
    /// a new tab and run through the normal execution path (so the
    /// connection's safety settings apply).
    fn emit_view_script(&mut self, run: bool, cx: &mut gpui::Context<Self>) {
        let Ok(sql) = self.view_script() else {
            return;
        };
        let profile = Box::new(self.context.profile.clone());
        let event = if run {
            ToolDialogEvent::ScriptToEditorForProfileAndRun { sql, profile }
        } else {
            ToolDialogEvent::ScriptToEditorForProfile { sql, profile }
        };
        cx.emit(QueryBuilderEvent::Tool(event));
        cx.emit(QueryBuilderEvent::Close);
    }

    fn open_definition_as_text(&mut self, cx: &mut gpui::Context<Self>) {
        if let Some(sql) = self.view.as_ref().and_then(|v| v.definition_text.clone()) {
            cx.emit(QueryBuilderEvent::OpenDefinitionAsText { sql });
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn add_table_by_index(&mut self, index: usize, cx: &mut gpui::Context<Self>) {
        let Some(obj) = list_tables(&self.catalog, "").get(index).copied() else {
            return;
        };
        let obj = obj.clone();
        self.add_object(&obj, cx);
    }

    pub fn add_table_named(&mut self, schema: &str, name: &str, cx: &mut gpui::Context<Self>) {
        let Some(obj) = self.find_object(schema, name).cloned() else {
            // The data model is still loading: remember the request and add
            // the table when the catalog arrives instead of silently dropping it.
            if self.catalog_loading
                && !self
                    .pending_tables
                    .iter()
                    .any(|(s, n)| s == schema && n == name)
            {
                self.pending_tables
                    .push((schema.to_string(), name.to_string()));
                cx.notify();
            }
            return;
        };
        self.add_object(&obj, cx);
    }

    fn find_object(&self, schema: &str, name: &str) -> Option<&CompletionObject> {
        self.catalog
            .objects
            .iter()
            .find(|o| o.schema.as_deref().unwrap_or("") == schema && o.name == name)
    }

    /// Install the host's live catalog. The builder opens with whatever
    /// catalog is live at that moment — often empty or disk-seeded right after
    /// a connect or database switch — so the host pushes every update here.
    pub fn set_catalog(
        &mut self,
        catalog: Arc<CompletionCatalog>,
        loading: bool,
        cx: &mut gpui::Context<Self>,
    ) {
        let changed = !Arc::ptr_eq(&self.catalog, &catalog);
        if !changed && self.catalog_loading == loading {
            return;
        }
        self.catalog_loading = loading;
        if changed {
            let untouched = !self.has_changes();
            self.catalog = catalog;
            self.rebuild_table_rows();
            for (schema, name) in std::mem::take(&mut self.pending_tables) {
                match self.find_object(&schema, &name).cloned() {
                    Some(obj) => self.add_object(&obj, cx),
                    None => self.pending_tables.push((schema, name)),
                }
            }
            self.reread_view_with_catalog();
            if untouched {
                self.opened = Self::query_content(&self.state);
            }
        }
        if !self.catalog_loading {
            // Nothing more is coming: a still-missing table does not exist.
            self.pending_tables.clear();
        }
        cx.notify();
    }

    fn rebuild_table_rows(&mut self) {
        self.table_rows = Arc::new(build_table_rows(&self.catalog, &self.table_filter_text));
    }

    fn add_object(&mut self, obj: &CompletionObject, cx: &mut gpui::Context<Self>) {
        let before = self.state.tables.len();
        let idx = self.state.add_table(obj);
        if self.state.tables.len() > before {
            self.layout_from = Some(self.layout_from.map_or(idx, |from| from.min(idx)));
            self.apply_pending_layout();
        }
        let suggested = suggest_joins(&self.catalog, &self.state, idx);
        let no_fk = suggested.is_empty();
        for join in suggested {
            self.state.joins.push(join);
        }
        // No declared FK connects the newly added table to anything on the
        // canvas: ask the optional decision model for inferred candidates.
        // With no provider configured (the default) nothing happens at all.
        if no_fk && self.state.tables.len() > before && self.state.tables.len() >= 2 {
            self.spawn_infer_joins(idx, cx);
        }
        self.refresh_preview(cx);
    }

    /// The inference view of the table at `index`: schema-qualified name plus
    /// column names. The builder catalog carries no column types, so types
    /// are unknown — only names ever leave here, never data.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    fn infer_table_cols(&self, index: usize) -> Option<sqlly_ai::catalog::TableCols> {
        let table = self.state.tables.get(index)?;
        let name = if table.schema.is_empty() {
            table.name.clone()
        } else {
            format!("{}.{}", table.schema, table.name)
        };
        Some(sqlly_ai::catalog::TableCols {
            name,
            columns: table.columns.iter().map(|c| (c.clone(), None)).collect(),
        })
    }

    /// Browser build: the Jev client is native-only and `decision_provider`
    /// always returns `None`, so there is nothing to spawn.
    #[cfg(target_arch = "wasm32")]
    fn spawn_infer_joins(&mut self, _new_table: usize, _cx: &mut gpui::Context<Self>) {}

    /// Judge candidate joins between the newly added table and every table
    /// already on the canvas, off the UI thread. Fire-and-forget: the
    /// builder never waits on it, and an error or timeout simply leaves no
    /// suggestions — behaviour is unchanged from today.
    #[cfg(not(target_arch = "wasm32"))]
    fn spawn_infer_joins(&mut self, new_table: usize, cx: &mut gpui::Context<Self>) {
        let Some(provider) = self.decision.clone() else {
            return;
        };
        let Some(added) = self.infer_table_cols(new_table) else {
            return;
        };
        let others: Vec<(usize, sqlly_ai::catalog::TableCols)> = (0..self.state.tables.len())
            .filter(|index| *index != new_table)
            .filter_map(|index| Some((index, self.infer_table_cols(index)?)))
            .collect();
        if others.is_empty() {
            return;
        }
        let generation = self.infer_generation;
        type InferOutcome = Vec<(usize, sqlly_ai::catalog::InferredJoin)>;
        let (tx, rx) = tokio::sync::oneshot::channel::<InferOutcome>();
        cx.background_spawn(async move {
            crate::tokio_handle()
                .spawn(async move {
                    let mut found = Vec::new();
                    for (index, other) in &others {
                        for inferred in
                            sqlly_ai::catalog::infer_joins(provider.as_ref(), &added, other).await
                        {
                            found.push((*index, inferred));
                        }
                    }
                    let _ = tx.send(found);
                })
                .await
                .ok();
        })
        .detach();
        let async_cx = cx.to_async();
        let weak_self = cx.weak_entity();
        cx.spawn(async move |_this, _cx| {
            if let Ok(found) = rx.await {
                let mut cx = async_cx.clone();
                weak_self
                    .update(&mut cx, |this, cx| {
                        this.apply_inferred_suggestions(generation, new_table, found, cx);
                    })
                    .ok();
            }
        })
        .detach();
    }

    /// Turn inference results into pending suggestions. Suggestions are
    /// never pushed into `state.joins` here — only an explicit accept does
    /// that. Results from a stale table layout are dropped.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    fn apply_inferred_suggestions(
        &mut self,
        generation: u64,
        new_table: usize,
        found: Vec<(usize, sqlly_ai::catalog::InferredJoin)>,
        cx: &mut gpui::Context<Self>,
    ) {
        if generation != self.infer_generation {
            return;
        }
        for (other, inferred) in found {
            if new_table >= self.state.tables.len() || other >= self.state.tables.len() {
                continue;
            }
            let join = Join {
                from: new_table,
                from_column: inferred.a_col,
                to: other,
                to_column: inferred.b_col,
                kind: JoinKind::Inner,
                from_fk: false,
                inferred: Some(inferred.probability),
                on_sql: None,
            };
            if !join_dup(&self.state.joins, &join) && !join_dup(&self.inferred_suggestions, &join) {
                self.inferred_suggestions.push(join);
            }
        }
        cx.notify();
    }

    /// Accept one pending suggestion: move it into the query's joins.
    fn accept_inferred_suggestion(&mut self, index: usize, cx: &mut gpui::Context<Self>) {
        if index >= self.inferred_suggestions.len() {
            return;
        }
        let join = self.inferred_suggestions.remove(index);
        if !join_dup(&self.state.joins, &join) {
            self.state.joins.push(join);
        }
        self.refresh_preview(cx);
    }

    /// Dismiss one pending suggestion without applying it.
    fn dismiss_inferred_suggestion(&mut self, index: usize, cx: &mut gpui::Context<Self>) {
        if index < self.inferred_suggestions.len() {
            self.inferred_suggestions.remove(index);
        }
        cx.notify();
    }

    pub fn refresh_preview(&mut self, cx: &mut gpui::Context<Self>) {
        self.preview = self.build_select();
        cx.notify();
    }

    /// The SELECT for the current state, with primary keys from the
    /// schema model for the GROUP BY check.
    fn build_select(&self) -> Result<String, BuildError> {
        let snapshot = &self.schema_snapshot;
        self.state
            .to_sql_with_keys(self.db, &|table| primary_key_of(snapshot, table))
    }

    /// Install the host's schema model (primary keys). Rebuilds the
    /// preview, since a GROUP BY the check refused may now be accepted.
    pub fn set_schema_snapshot(
        &mut self,
        snapshot: Arc<sqlly_lang::sqlmodel::ModelSnapshot>,
        cx: &mut gpui::Context<Self>,
    ) {
        if Arc::ptr_eq(&self.schema_snapshot, &snapshot) {
            return;
        }
        self.schema_snapshot = snapshot;
        self.refresh_preview(cx);
    }

    fn formatted_preview(&self) -> String {
        match &self.preview {
            Ok(sql) => format_sql(sql, &self.formatting_prefs, None),
            Err(err) => err.to_string(),
        }
    }

    fn emit_insert(&mut self, cx: &mut gpui::Context<Self>) {
        if let Ok(sql) = &self.preview {
            let formatted = format_sql(sql, &self.formatting_prefs, None);
            cx.emit(QueryBuilderEvent::InsertIntoEditor { sql: formatted });
        }
    }

    fn emit_run(&mut self, cx: &mut gpui::Context<Self>) {
        if let Ok(sql) = &self.preview {
            let formatted = format_sql(sql, &self.formatting_prefs, None);
            cx.emit(QueryBuilderEvent::Run { sql: formatted });
        }
    }

    fn close(&mut self, cx: &mut gpui::Context<Self>) {
        cx.emit(QueryBuilderEvent::Close);
        cx.emit(QueryBuilderEvent::Tool(ToolDialogEvent::Close));
    }

    fn canvas_local(&self, position: Point<Pixels>) -> Option<(f32, f32)> {
        let bounds = self.canvas_bounds.get()?;
        let lx = f32::from(position.x - bounds.origin.x);
        let ly = f32::from(position.y - bounds.origin.y);
        Some((lx, ly))
    }

    fn card_height(column_count: usize) -> f32 {
        CARD_HEADER + column_count as f32 * COL_ROW + 8.0
    }

    /// Place the cards still waiting for a spot (see `layout_from`) in a
    /// grid that wraps to the canvas width. Cards before them keep the spot
    /// they have, dragged or not. Waits until the canvas has a width.
    fn apply_pending_layout(&mut self) {
        let Some(from) = self.layout_from else {
            return;
        };
        let Some(bounds) = self.canvas_bounds.get() else {
            return;
        };
        let width = f32::from(bounds.size.width);
        if width <= 0.0 {
            return;
        }
        let heights: Vec<f32> = self
            .state
            .tables
            .iter()
            .map(|t| Self::card_height(t.columns.len()))
            .collect();
        let slots = flow_card_positions(&heights, CARD_W, CARD_GAP, width);
        // Placing cards isn't a user edit: an untouched view read stays
        // "unchanged" (so it is still re-read when the catalog lands).
        let untouched = self.view.as_ref().and_then(|v| v.read_state.as_ref()) == Some(&self.state);
        for (table, slot) in self.state.tables.iter_mut().zip(slots).skip(from) {
            table.position = slot;
        }
        if untouched && let Some(view) = self.view.as_mut() {
            view.read_state = Some(self.state.clone());
        }
        self.layout_from = None;
    }

    fn on_mouse_move(
        &mut self,
        event: &gpui::MouseMoveEvent,
        _window: &mut Window,
        cx: &mut gpui::Context<Self>,
    ) {
        if event.pressed_button != Some(MouseButton::Left) {
            return;
        }
        let Some((index, grab)) = self.drag else {
            return;
        };
        let Some((mx, my)) = self.canvas_local(event.position) else {
            return;
        };
        if let Some(table) = self.state.tables.get_mut(index) {
            table.position = ((mx - grab.0).max(0.0), (my - grab.1).max(0.0));
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn on_mouse_up(
        &mut self,
        _event: &gpui::MouseUpEvent,
        _window: &mut Window,
        cx: &mut gpui::Context<Self>,
    ) {
        if self.drag.take().is_some() {
            cx.notify();
        }
    }

    fn start_drag(&mut self, index: usize, position: Point<Pixels>, cx: &mut gpui::Context<Self>) {
        let Some((mx, my)) = self.canvas_local(position) else {
            return;
        };
        let Some(table) = self.state.tables.get(index) else {
            return;
        };
        self.drag = Some((index, (mx - table.position.0, my - table.position.1)));
        cx.notify();
    }

    fn sync_condition_inputs(&mut self, window: &mut Window, cx: &mut gpui::Context<Self>) {
        while self.condition_inputs.len() < self.state.conditions.len() {
            let i = self.condition_inputs.len();
            let a_val = self.state.conditions[i].a.clone();
            let b_val = self.state.conditions[i].b.clone();
            let a = cx.new(|cx| {
                let mut s = InputState::new(window, cx).placeholder(
                    crate::localization::input_placeholder(
                        window,
                        cx,
                        "query.builder.value_placeholder",
                    ),
                );
                s.set_value(a_val.clone(), window, cx);
                s
            });
            let b = cx.new(|cx| {
                let mut s = InputState::new(window, cx).placeholder(
                    crate::localization::input_placeholder(
                        window,
                        cx,
                        "query.builder.and_placeholder",
                    ),
                );
                s.set_value(b_val.clone(), window, cx);
                s
            });
            let a_sub = cx.subscribe_in(
                &a,
                window,
                move |this: &mut Self, input, event: &InputEvent, _w, cx| {
                    if let InputEvent::Change = event
                        && let Some(row) = this.state.conditions.get_mut(i)
                    {
                        row.a = input.read(cx).value().to_string();
                        this.refresh_preview(cx);
                    }
                },
            );
            let b_sub = cx.subscribe_in(
                &b,
                window,
                move |this: &mut Self, input, event: &InputEvent, _w, cx| {
                    if let InputEvent::Change = event
                        && let Some(row) = this.state.conditions.get_mut(i)
                    {
                        row.b = input.read(cx).value().to_string();
                        this.refresh_preview(cx);
                    }
                },
            );
            self._subs.push(a_sub);
            self._subs.push(b_sub);
            self.condition_inputs.push((a, b));
        }
        self.condition_inputs.truncate(self.state.conditions.len());
    }

    /// Keep one alias box per selected column, keyed by the column's
    /// identity rather than its row: unticking, removing or reordering a
    /// column moves its box (and the alias typed in it) along with it.
    fn sync_alias_inputs(&mut self, window: &mut Window, cx: &mut gpui::Context<Self>) {
        let keys = self.state.column_identities();
        if self.column_alias_inputs.len() == keys.len()
            && self
                .column_alias_inputs
                .iter()
                .zip(&keys)
                .all(|(slot, key)| slot.key == *key)
        {
            return;
        }
        let mut old = std::mem::take(&mut self.column_alias_inputs);
        let mut synced = Vec::with_capacity(keys.len());
        for (ci, key) in keys.into_iter().enumerate() {
            if let Some(pos) = old.iter().position(|slot| slot.key == key) {
                synced.push(old.remove(pos));
                continue;
            }
            let val = self.state.columns[ci].alias.clone().unwrap_or_default();
            let input = cx.new(|cx| {
                let mut s = InputState::new(window, cx).placeholder(
                    crate::localization::input_placeholder(
                        window,
                        cx,
                        "query.builder.alias_placeholder",
                    ),
                );
                s.set_value(val.clone(), window, cx);
                s
            });
            let sub = cx.subscribe_in(
                &input,
                window,
                move |this: &mut Self, inp, event: &InputEvent, _w, cx| {
                    if let InputEvent::Change = event {
                        let v = inp.read(cx).value().to_string();
                        this.apply_alias_edit(inp.entity_id(), v, cx);
                    }
                },
            );
            synced.push(AliasInput {
                key,
                input,
                _sub: sub,
            });
        }
        self.column_alias_inputs = synced;
    }

    /// An alias box changed: write its text to the column the box belongs
    /// to now, found by the box itself rather than the row it was made for.
    fn apply_alias_edit(
        &mut self,
        input: gpui::EntityId,
        value: String,
        cx: &mut gpui::Context<Self>,
    ) {
        let Some(ci) = self
            .column_alias_inputs
            .iter()
            .position(|slot| slot.input.entity_id() == input)
        else {
            return;
        };
        if let Some(col) = self.state.columns.get_mut(ci) {
            col.alias = if value.trim().is_empty() {
                None
            } else {
                Some(value)
            };
            self.refresh_preview(cx);
        }
    }

    fn all_column_choices(&self) -> Vec<(usize, String, String)> {
        let mut out = Vec::new();
        for (ti, table) in self.state.tables.iter().enumerate() {
            for col in &table.columns {
                out.push((ti, col.clone(), format!("{}.{}", table.alias, col)));
            }
        }
        out
    }

    fn render_table_list(&self, cx: &mut gpui::Context<Self>) -> gpui::AnyElement {
        let s = Theme::scaled;
        let rows = self.table_rows.clone();
        let status = self.render_table_list_status();
        let list = uniform_list(
            "qb-table-list",
            rows.len(),
            cx.processor(
                move |this: &mut Self, range: std::ops::Range<usize>, _window, cx| {
                    let mut items = Vec::with_capacity(range.len());
                    for ix in range {
                        let Some(row) = rows.get(ix) else {
                            continue;
                        };
                        let already = this
                            .state
                            .tables
                            .iter()
                            .any(|t| t.schema == row.schema && t.name == row.name);
                        let schema = row.schema.clone();
                        let name = row.name.clone();
                        items.push(
                            div()
                                .id(("qb-tbl", ix))
                                .h(px(s(TABLE_ROW)))
                                .px(px(s(6.0)))
                                .flex()
                                .items_center()
                                .rounded(px(s(6.0)))
                                .cursor_pointer()
                                .hover(|d| d.bg(Theme::row_hover()))
                                .when(already, |d| d.bg(Theme::selection_fill()))
                                .text_color(Theme::text())
                                .text_size(px(Theme::font_size_ratio(0.85)))
                                .whitespace_nowrap()
                                .overflow_hidden()
                                .text_ellipsis()
                                .child(row.label.clone())
                                .on_click(cx.listener(move |this, _, _window, cx| {
                                    this.add_table_named(&schema, &name, cx);
                                })),
                        );
                    }
                    items
                },
            ),
        );
        div()
            .flex()
            .flex_col()
            .gap(px(s(8.0)))
            .w(px(s(240.0)))
            .h_full()
            .min_h_0()
            .child(Input::new(&self.table_filter).cleanable(true))
            .when_some(status, |d, status| d.child(status))
            .child(list.flex_1().min_h_0())
            .into_any_element()
    }

    /// The line under the filter box: a spinner while the data model loads,
    /// or an empty-state message once it has loaded with nothing to show.
    fn render_table_list_status(&self) -> Option<gpui::AnyElement> {
        let s = Theme::scaled;
        let empty = self.table_rows.is_empty();
        let key = if self.catalog_loading {
            if empty {
                "query.builder.loading_tables"
            } else {
                "query.builder.refreshing_tables"
            }
        } else if !empty {
            return None;
        } else if self.table_filter_text.trim().is_empty() {
            "query.builder.no_tables"
        } else {
            "query.builder.no_matching_tables"
        };
        Some(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(s(6.0)))
                .px(px(s(6.0)))
                .text_color(Theme::text_dim())
                .text_size(px(Theme::font_size_ratio(0.8)))
                .when(self.catalog_loading, |d| {
                    d.child(Spinner::new().color(Theme::text_dim()))
                })
                .child(crate::localization::text(key))
                .into_any_element(),
        )
    }

    fn render_card(&self, index: usize, cx: &mut gpui::Context<Self>) -> gpui::AnyElement {
        let s = Theme::scaled;
        let Some(table) = self.state.tables.get(index) else {
            return div().into_any_element();
        };
        let (x, y) = table.position;
        let title = if table.schema.is_empty() {
            format!("{} ({})", table.name, table.alias)
        } else {
            format!("{}.{} ({})", table.schema, table.name, table.alias)
        };
        let mut body = div().flex().flex_col();
        for col in &table.columns {
            let checked = self.state.column_selected(index, col);
            let col_name = col.clone();
            body = body.child(
                div()
                    .h(px(COL_ROW))
                    .px(px(s(6.0)))
                    .flex()
                    .flex_row()
                    .items_center()
                    .child(
                        Checkbox::new(format!("qb-col-{index}-{col}"))
                            .checked(checked)
                            .label(col.clone())
                            .on_click(cx.listener(move |this, _checked, _w, cx| {
                                this.state.toggle_column(index, &col_name);
                                this.refresh_preview(cx);
                            })),
                    ),
            );
        }
        div()
            .absolute()
            .left(px(x))
            .top(px(y))
            .w(px(CARD_W))
            .bg(Theme::popup_bg())
            .border_1()
            .border_color(Theme::border())
            .rounded(px(s(6.0)))
            .child(
                div()
                    .h(px(CARD_HEADER))
                    .px(px(s(8.0)))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(s(4.0)))
                    .border_b_1()
                    .border_color(Theme::border())
                    .cursor(gpui::CursorStyle::PointingHand)
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, ev: &gpui::MouseDownEvent, _w, cx| {
                            this.start_drag(index, ev.position, cx);
                            cx.stop_propagation();
                        }),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .text_size(px(Theme::font_size_ratio(0.85)))
                            .text_color(Theme::text())
                            .child(title),
                    )
                    .child(
                        Button::new(("qb-rm", index))
                            .small()
                            .ghost()
                            .label("×")
                            .on_click(cx.listener(move |this, _, _w, cx| {
                                this.state.remove_table(index);
                                // Table indices shifted: pending and
                                // in-flight suggestions are stale.
                                this.inferred_suggestions.clear();
                                this.infer_generation += 1;
                                this.refresh_preview(cx);
                            })),
                    ),
            )
            .child(body)
            .into_any_element()
    }

    fn render_canvas(&self, cx: &mut gpui::Context<Self>) -> gpui::AnyElement {
        let paint = self.build_paint();
        let entity = cx.entity();
        let mut stack = div()
            .id("qb-canvas")
            .relative()
            .flex_1()
            .min_w(px(0.0))
            .min_h(px(0.0))
            .overflow_hidden()
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .child(
                canvas(
                    move |bounds, window, cx| {
                        let view = entity.read(cx);
                        let resized = view.canvas_bounds.get().map(|b| b.size) != Some(bounds.size);
                        view.canvas_bounds.set(Some(bounds));
                        // Cards waiting for the canvas width (a view just
                        // opened, before the first layout) get placed on the
                        // next frame now that the width is known.
                        if resized && view.layout_from.is_some() {
                            window.on_next_frame(|window, _| window.refresh());
                        }
                        paint.clone()
                    },
                    move |bounds, paint, window, cx| paint_joins(&paint, bounds, window, cx),
                )
                .size_full()
                .absolute()
                .top_0()
                .left_0(),
            );
        for i in 0..self.state.tables.len() {
            stack = stack.child(self.render_card(i, cx));
        }
        stack.into_any_element()
    }

    fn build_paint(&self) -> JoinPaint {
        let mut cards = Vec::new();
        for table in &self.state.tables {
            cards.push(CardPaint {
                x: table.position.0,
                y: table.position.1,
                h: Self::card_height(table.columns.len()),
            });
        }
        let mut edges = Vec::new();
        for join in &self.state.joins {
            edges.push(JoinEdgePaint {
                from: join.from,
                to: join.to,
                label: join.kind.label().to_string(),
                from_fk: join.from_fk,
            });
        }
        JoinPaint {
            cards,
            edges,
            background: Theme::panel_bg(),
            line: Theme::text_dim(),
            font_size: Theme::font_size(),
        }
    }

    fn render_clauses(&self, cx: &mut gpui::Context<Self>) -> gpui::AnyElement {
        let s = Theme::scaled;
        let caption = |text: &str| {
            div()
                .text_size(px(Theme::font_size_ratio(0.74)))
                .text_color(Theme::text_dim())
                .child(text.to_string())
        };
        let choices = self.all_column_choices();
        let mut joins = div().flex().flex_col().gap(px(s(4.0)));
        for (ji, join) in self.state.joins.iter().enumerate() {
            let from_a = self
                .state
                .tables
                .get(join.from)
                .map(|t| t.alias.as_str())
                .unwrap_or("?");
            let to_a = self
                .state
                .tables
                .get(join.to)
                .map(|t| t.alias.as_str())
                .unwrap_or("?");
            let label = match join.on_sql.as_deref() {
                // A condition kept as written: show it, it is the join.
                Some(on) => format!("{from_a} → {to_a}: {on}"),
                None => format!("{from_a}.{} → {to_a}.{}", join.from_column, join.to_column),
            };
            joins = joins.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(s(4.0)))
                    .h(px(Theme::row_height()))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .text_size(px(Theme::font_size_ratio(0.8)))
                            .text_color(Theme::text())
                            .child(label),
                    )
                    .when_some(join.inferred, |d, probability| {
                        d.child(
                            div()
                                .text_size(px(Theme::font_size_ratio(0.74)))
                                .text_color(Theme::text_dim())
                                .child(inferred_label(probability)),
                        )
                    })
                    .child(
                        Button::new(("qb-jk", ji))
                            .small()
                            .label(join.kind.label())
                            .on_click(cx.listener(move |this, _, _w, cx| {
                                this.state.cycle_join_kind(ji);
                                this.refresh_preview(cx);
                            })),
                    )
                    .child(
                        Button::new(("qb-jrm", ji))
                            .small()
                            .ghost()
                            .label("×")
                            .on_click(cx.listener(move |this, _, _w, cx| {
                                if ji < this.state.joins.len() {
                                    this.state.joins.remove(ji);
                                }
                                this.refresh_preview(cx);
                            })),
                    ),
            );
        }
        // Pending decision-model suggestions: shown in the same list, dim,
        // and applied only through their Add button.
        for (si, suggestion) in self.inferred_suggestions.iter().enumerate() {
            let from_a = self
                .state
                .tables
                .get(suggestion.from)
                .map(|t| t.alias.as_str())
                .unwrap_or("?");
            let to_a = self
                .state
                .tables
                .get(suggestion.to)
                .map(|t| t.alias.as_str())
                .unwrap_or("?");
            let label = format!(
                "{from_a}.{} → {to_a}.{}",
                suggestion.from_column, suggestion.to_column
            );
            joins = joins.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(s(4.0)))
                    .h(px(Theme::row_height()))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .text_size(px(Theme::font_size_ratio(0.8)))
                            .text_color(Theme::text_dim())
                            .child(label),
                    )
                    .child(
                        div()
                            .text_size(px(Theme::font_size_ratio(0.74)))
                            .text_color(Theme::text_dim())
                            .child(inferred_label(suggestion.inferred.unwrap_or(0.0))),
                    )
                    .child(
                        Button::new(("qb-inf-add", si))
                            .small()
                            .label(crate::localization::text(
                                "query.builder.accept_inferred_join_button",
                            ))
                            .on_click(cx.listener(move |this, _, _w, cx| {
                                this.accept_inferred_suggestion(si, cx);
                            })),
                    )
                    .child(
                        Button::new(("qb-inf-rm", si))
                            .small()
                            .ghost()
                            .label("×")
                            .on_click(cx.listener(move |this, _, _w, cx| {
                                this.dismiss_inferred_suggestion(si, cx);
                            })),
                    ),
            );
        }
        joins = joins.child(
            Button::new("qb-add-join")
                .small()
                .label(crate::localization::text("query.builder.add_join_button"))
                .on_click(cx.listener(|this, _, _w, cx| {
                    if this.state.tables.len() >= 2 {
                        this.adding_join = Some((
                            0,
                            1.min(this.state.tables.len() - 1),
                            this.state.tables[0]
                                .columns
                                .first()
                                .cloned()
                                .unwrap_or_default(),
                            this.state.tables[1.min(this.state.tables.len() - 1)]
                                .columns
                                .first()
                                .cloned()
                                .unwrap_or_default(),
                        ));
                    }
                    cx.notify();
                })),
        );
        if let Some((from, to, from_col, to_col)) = &self.adding_join {
            let from = *from;
            let to = *to;
            let from_col = from_col.clone();
            let to_col = to_col.clone();
            joins = joins.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(s(4.0)))
                    .child(self.render_join_pickers(from, to, &from_col, &to_col, &choices, cx))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .gap(px(s(4.0)))
                            .child(
                                Button::new("qb-join-ok")
                                    .small()
                                    .label(crate::localization::text(
                                        "query.builder.confirm_join_button",
                                    ))
                                    .on_click(cx.listener(move |this, _, _w, cx| {
                                        this.state.joins.push(Join {
                                            from,
                                            from_column: from_col.clone(),
                                            to,
                                            to_column: to_col.clone(),
                                            kind: JoinKind::Inner,
                                            from_fk: false,
                                            inferred: None,
                                            on_sql: None,
                                        });
                                        this.adding_join = None;
                                        this.refresh_preview(cx);
                                    })),
                            )
                            .child(
                                Button::new("qb-join-cancel")
                                    .small()
                                    .ghost()
                                    .label(crate::localization::text(
                                        "query.builder.cancel_join_button",
                                    ))
                                    .on_click(cx.listener(|this, _, _w, cx| {
                                        this.adding_join = None;
                                        cx.notify();
                                    })),
                            ),
                    ),
            );
        }

        let mut cols = div().flex().flex_col().gap(px(s(4.0)));
        cols = cols.child(
            Switch::new("qb-distinct")
                .label("DISTINCT")
                .checked(self.state.distinct)
                .on_click(cx.listener(|this, checked, _w, cx| {
                    this.state.distinct = *checked;
                    this.refresh_preview(cx);
                })),
        );
        for (ci, col) in self.state.columns.iter().enumerate() {
            let is_expression = col.expression.is_some();
            let label = match col.expression.as_deref() {
                Some(expr) => expr.to_string(),
                None => self
                    .state
                    .tables
                    .get(col.table)
                    .map(|t| format!("{}.{}", t.alias, col.column))
                    .unwrap_or_else(|| col.column.clone()),
            };
            let alias_input = self.column_alias_inputs.get(ci).map(|s| s.input.clone());
            cols = cols.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(s(4.0)))
                    .h(px(Theme::row_height()))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .text_size(px(Theme::font_size_ratio(0.8)))
                            .text_color(Theme::text())
                            .whitespace_nowrap()
                            .overflow_hidden()
                            .text_ellipsis()
                            .child(label),
                    )
                    .when(!is_expression, |d| {
                        d.child(
                            Button::new(("qb-agg", ci))
                                .small()
                                .label(col.aggregate.label())
                                .on_click(cx.listener(move |this, _, _w, cx| {
                                    if let Some(c) = this.state.columns.get_mut(ci) {
                                        c.aggregate = c.aggregate.cycle();
                                    }
                                    this.refresh_preview(cx);
                                })),
                        )
                    })
                    .when_some(alias_input, |d, input| {
                        d.child(div().w(px(s(88.0))).child(Input::new(&input)))
                    })
                    .when(is_expression, |d| {
                        d.child(
                            Button::new(("qb-exprm", ci))
                                .small()
                                .ghost()
                                .label("×")
                                .on_click(cx.listener(move |this, _, _w, cx| {
                                    if ci < this.state.columns.len() {
                                        this.state.columns.remove(ci);
                                    }
                                    this.refresh_preview(cx);
                                })),
                        )
                    }),
            );
        }
        cols = cols.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(s(4.0)))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .child(Input::new(&self.custom_column_input)),
                )
                .child(
                    Button::new("qb-add-expr")
                        .small()
                        .label(crate::localization::text(
                            "query.builder.view.add_column_button",
                        ))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.add_custom_column(window, cx);
                        })),
                ),
        );

        let mut wheres = div().flex().flex_col().gap(px(s(4.0)));
        for (ri, cond) in self.state.conditions.iter().enumerate() {
            let cond_label = self
                .state
                .tables
                .get(cond.table)
                .map(|t| format!("{}.{}", t.alias, cond.column))
                .unwrap_or_else(|| cond.column.clone());
            let inputs = self.condition_inputs.get(ri).cloned();
            let show_a = cond.op.needs_a();
            let show_b = cond.op.needs_b();
            wheres = wheres.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(s(2.0)))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(s(4.0)))
                            .child(
                                Button::new(("qb-wcol", ri))
                                    .small()
                                    .label(cond_label)
                                    .on_click(cx.listener(move |this, _, _w, cx| {
                                        this.cycle_condition_column(ri);
                                        this.refresh_preview(cx);
                                    })),
                            )
                            .child(
                                Button::new(("qb-wop", ri))
                                    .small()
                                    .label(cond.op.label())
                                    .on_click(cx.listener(move |this, _, _w, cx| {
                                        if let Some(c) = this.state.conditions.get_mut(ri) {
                                            c.op = cycle_op(c.op);
                                        }
                                        this.refresh_preview(cx);
                                    })),
                            )
                            .child(
                                Button::new(("qb-wrm", ri))
                                    .small()
                                    .ghost()
                                    .label("×")
                                    .on_click(cx.listener(move |this, _, _w, cx| {
                                        if ri < this.state.conditions.len() {
                                            this.state.conditions.remove(ri);
                                        }
                                        this.refresh_preview(cx);
                                    })),
                            ),
                    )
                    .when(show_a, |d| {
                        d.when_some(inputs.clone(), |d, (a, _)| d.child(Input::new(&a)))
                    })
                    .when(show_b, |d| {
                        d.when_some(inputs, |d, (_, b)| d.child(Input::new(&b)))
                    }),
            );
        }
        for (wi, raw) in self.state.where_raw.iter().enumerate() {
            wheres = wheres.child(self.render_raw_row(
                ("qb-wraw", wi),
                raw,
                cx.listener(move |this, _, _w, cx| {
                    if wi < this.state.where_raw.len() {
                        this.state.where_raw.remove(wi);
                    }
                    this.refresh_preview(cx);
                }),
            ));
        }
        wheres = wheres.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(s(4.0)))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .child(Input::new(&self.custom_where_input)),
                )
                .child(
                    Button::new("qb-add-where-sql")
                        .small()
                        .label(crate::localization::text(
                            "query.builder.view.add_condition_button",
                        ))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.add_custom_where(window, cx);
                        })),
                ),
        );
        wheres = wheres.child(
            Button::new("qb-add-where")
                .small()
                .label(crate::localization::text("query.builder.add_filter_button"))
                .on_click(cx.listener(|this, _, _w, cx| {
                    if let Some((table, column, _)) = this.all_column_choices().first().cloned() {
                        this.state.conditions.push(Condition {
                            table,
                            column,
                            op: BuilderOp::Contains,
                            a: String::new(),
                            b: String::new(),
                        });
                        this.refresh_preview(cx);
                    }
                })),
        );

        let mut groups = div().flex().flex_col().gap(px(s(2.0)));
        for col in self
            .state
            .columns
            .iter()
            .filter(|c| c.aggregate == Aggregate::None && c.expression.is_none())
        {
            let checked = self
                .state
                .group_by
                .contains(&(col.table, col.column.clone()));
            let table = col.table;
            let column = col.column.clone();
            let label = self
                .state
                .tables
                .get(table)
                .map(|t| format!("{}.{}", t.alias, column))
                .unwrap_or_else(|| column.clone());
            groups = groups.child(
                Checkbox::new(format!("qb-gb-{table}-{column}"))
                    .checked(checked)
                    .label(label)
                    .on_click(cx.listener(move |this, _, _w, cx| {
                        let key = (table, column.clone());
                        if let Some(i) = this.state.group_by.iter().position(|g| g == &key) {
                            this.state.group_by.remove(i);
                        } else {
                            this.state.group_by.push(key);
                        }
                        this.refresh_preview(cx);
                    })),
            );
        }

        for (gi, raw) in self.state.group_by_raw.iter().enumerate() {
            groups = groups.child(self.render_raw_row(
                ("qb-graw", gi),
                raw,
                cx.listener(move |this, _, _w, cx| {
                    if gi < this.state.group_by_raw.len() {
                        this.state.group_by_raw.remove(gi);
                    }
                    this.refresh_preview(cx);
                }),
            ));
        }

        let mut orders = div().flex().flex_col().gap(px(s(4.0)));
        for (oi, order) in self.state.order_by.iter().enumerate() {
            let label = match order.expression.as_deref() {
                Some(expr) => expr.to_string(),
                None => self
                    .state
                    .tables
                    .get(order.table)
                    .map(|t| format!("{}.{}", t.alias, order.column))
                    .unwrap_or_else(|| order.column.clone()),
            };
            orders = orders.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(s(4.0)))
                    .child(
                        div()
                            .flex_1()
                            .text_size(px(Theme::font_size_ratio(0.8)))
                            .text_color(Theme::text())
                            .child(label),
                    )
                    .child(
                        Button::new(("qb-odir", oi))
                            .small()
                            .label(order.dir.sql())
                            .on_click(cx.listener(move |this, _, _w, cx| {
                                if let Some(o) = this.state.order_by.get_mut(oi) {
                                    o.dir = o.dir.cycle();
                                }
                                this.refresh_preview(cx);
                            })),
                    )
                    .child(
                        Button::new(("qb-orm", oi))
                            .small()
                            .ghost()
                            .label("×")
                            .on_click(cx.listener(move |this, _, _w, cx| {
                                if oi < this.state.order_by.len() {
                                    this.state.order_by.remove(oi);
                                }
                                this.refresh_preview(cx);
                            })),
                    ),
            );
        }
        orders = orders.child(
            Button::new("qb-add-order")
                .small()
                .label(crate::localization::text("query.builder.add_order_button"))
                .on_click(cx.listener(|this, _, _w, cx| {
                    if let Some(col) = this.state.columns.first() {
                        this.state.order_by.push(OrderBy {
                            table: col.table,
                            column: col.column.clone(),
                            dir: SortDir::Asc,
                            expression: col.expression.clone(),
                        });
                        this.refresh_preview(cx);
                    }
                })),
        );

        let preview_color = if self.preview.is_ok() {
            Theme::text()
        } else {
            Theme::text_dim()
        };
        let comments_dropped = self.view.as_ref().is_some_and(|v| v.comments_dropped);
        div()
            .flex()
            .flex_col()
            .gap(px(s(10.0)))
            .w(px(s(280.0)))
            .h_full()
            .min_h_0()
            .id("qb-clauses")
            .overflow_y_scroll()
            .when_some(self.render_save_panel(cx), |d, panel| d.child(panel))
            .when(comments_dropped, |d| {
                d.child(
                    div()
                        .text_size(px(Theme::font_size_ratio(0.78)))
                        .text_color(Theme::text_dim())
                        .child(crate::localization::text(
                            "query.builder.view.comments_dropped",
                        )),
                )
            })
            .child(caption(&crate::localization::text(
                "query.builder.joins_caption",
            )))
            .child(joins)
            .child(caption(&crate::localization::text(
                "query.builder.columns_caption",
            )))
            .child(cols)
            .child(caption(&crate::localization::text(
                "query.builder.where_caption",
            )))
            .child(wheres)
            .child(caption(&crate::localization::text(
                "query.builder.group_by_caption",
            )))
            .child(groups)
            .child(caption(&crate::localization::text(
                "query.builder.view.having_caption",
            )))
            .child(Input::new(&self.having_input))
            .child(caption(&crate::localization::text(
                "query.builder.order_by_caption",
            )))
            .child(orders)
            .child(caption(&crate::localization::text(
                "query.builder.limit_caption",
            )))
            .child(Input::new(&self.limit_input))
            .child(caption(&crate::localization::text(
                "query.builder.preview_caption",
            )))
            .child(
                div()
                    .p(px(s(8.0)))
                    .rounded(px(s(6.0)))
                    .border_1()
                    .border_color(Theme::border())
                    .bg(Theme::panel_bg())
                    .font_family(Theme::editor_font_family())
                    .text_size(px(Theme::font_size_ratio(0.8)))
                    .text_color(preview_color)
                    .whitespace_normal()
                    .child(self.formatted_preview()),
            )
            .into_any_element()
    }

    /// One clause item kept as written: its SQL and a remove button.
    fn render_raw_row(
        &self,
        id: (&'static str, usize),
        sql: &str,
        on_remove: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
    ) -> gpui::AnyElement {
        let s = Theme::scaled;
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(s(4.0)))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .font_family(Theme::editor_font_family())
                    .text_size(px(Theme::font_size_ratio(0.78)))
                    .text_color(Theme::text())
                    .child(sql.to_string()),
            )
            .child(
                Button::new(id)
                    .small()
                    .ghost()
                    .label("×")
                    .on_click(on_remove),
            )
            .into_any_element()
    }

    /// The Save as View / Alter View panel: name inputs (new views only),
    /// the exact script, and Script to Editor / Run / Cancel.
    fn render_save_panel(&self, cx: &mut gpui::Context<Self>) -> Option<gpui::AnyElement> {
        let mode = self.save_mode?;
        let s = Theme::scaled;
        let heading = match mode {
            ViewSaveMode::Create => crate::localization::text("query.builder.view.save_caption"),
            ViewSaveMode::Alter => {
                let name = self
                    .view
                    .as_ref()
                    .and_then(|v| v.target.as_ref())
                    .map(|(schema, name)| qualified_label(schema, name))
                    .unwrap_or_default();
                crate::localization::format("query.builder.view.alter_caption", &[("name", &name)])
            }
        };
        let script = self.view_script();
        let ready = script.is_ok();
        let (script_text, script_color) = match script {
            Ok(sql) => (sql, Theme::text()),
            Err(why) => (why, Theme::text_dim()),
        };
        Some(
            div()
                .flex()
                .flex_col()
                .gap(px(s(6.0)))
                .p(px(s(8.0)))
                .rounded(px(s(6.0)))
                .border_1()
                .border_color(Theme::border())
                .child(
                    div()
                        .text_size(px(Theme::font_size_ratio(0.85)))
                        .text_color(Theme::text())
                        .child(heading),
                )
                .when(mode == ViewSaveMode::Create, |d| {
                    d.child(Input::new(&self.view_schema_input))
                        .child(Input::new(&self.view_name_input))
                })
                .when(self.offers_drop_recreate(), |d| {
                    d.child(
                        Checkbox::new("qb-view-drop-recreate")
                            .label(crate::localization::text(
                                "query.builder.view.drop_recreate",
                            ))
                            .checked(self.drop_recreate)
                            .on_click(cx.listener(|this, checked: &bool, _w, cx| {
                                this.drop_recreate = *checked;
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .text_size(px(Theme::font_size_ratio(0.78)))
                            .text_color(Theme::text_dim())
                            .whitespace_normal()
                            .child(crate::localization::text(
                                "query.builder.view.drop_recreate_hint",
                            )),
                    )
                })
                .child(
                    div()
                        .p(px(s(8.0)))
                        .rounded(px(s(6.0)))
                        .bg(Theme::panel_bg())
                        .font_family(Theme::editor_font_family())
                        .text_size(px(Theme::font_size_ratio(0.78)))
                        .text_color(script_color)
                        .whitespace_normal()
                        .child(script_text),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap(px(s(4.0)))
                        .child(
                            Button::new("qb-view-script")
                                .small()
                                .label(crate::localization::text(
                                    "query.builder.view.script_button",
                                ))
                                .disabled(!ready)
                                .on_click(cx.listener(|this, _, _w, cx| {
                                    this.emit_view_script(false, cx);
                                })),
                        )
                        .child(
                            Button::new("qb-view-run")
                                .small()
                                .primary()
                                .label(crate::localization::text("query.builder.view.run_button"))
                                .disabled(!ready)
                                .on_click(cx.listener(|this, _, _w, cx| {
                                    this.emit_view_script(true, cx);
                                })),
                        )
                        .child(
                            Button::new("qb-view-cancel")
                                .small()
                                .ghost()
                                .label(crate::localization::text(
                                    "query.builder.view.cancel_button",
                                ))
                                .on_click(cx.listener(|this, _, _w, cx| {
                                    this.save_mode = None;
                                    cx.notify();
                                })),
                        ),
                )
                .into_any_element(),
        )
    }

    /// Body shown instead of the canvas when a view can't be designed.
    fn render_unsupported(&self, reason: &Unsupported) -> gpui::AnyElement {
        let s = Theme::scaled;
        div()
            .flex()
            .flex_col()
            .flex_1()
            .gap(px(s(10.0)))
            .p(px(s(20.0)))
            .font(Theme::ui_font())
            .child(
                div()
                    .text_size(px(Theme::font_size_ratio(1.0)))
                    .text_color(Theme::text())
                    .child(crate::localization::text(
                        "query.builder.view.unsupported_title",
                    )),
            )
            .child(
                div()
                    .text_size(px(Theme::font_size_ratio(0.85)))
                    .text_color(Theme::text())
                    .child(reason.to_string()),
            )
            .child(
                div()
                    .text_size(px(Theme::font_size_ratio(0.85)))
                    .text_color(Theme::text_dim())
                    .child(crate::localization::text(
                        "query.builder.view.unsupported_hint",
                    )),
            )
            .into_any_element()
    }

    fn render_join_pickers(
        &self,
        from: usize,
        to: usize,
        from_col: &str,
        to_col: &str,
        _choices: &[(usize, String, String)],
        cx: &mut gpui::Context<Self>,
    ) -> gpui::AnyElement {
        let s = Theme::scaled;
        let from_label = self
            .state
            .tables
            .get(from)
            .map(|t| format!("{}.{}", t.alias, from_col))
            .unwrap_or_default();
        let to_label = self
            .state
            .tables
            .get(to)
            .map(|t| format!("{}.{}", t.alias, to_col))
            .unwrap_or_default();
        div()
            .flex()
            .flex_row()
            .gap(px(s(4.0)))
            .child(
                Button::new("qb-jf")
                    .small()
                    .label(from_label)
                    .on_click(cx.listener(|this, _, _w, cx| {
                        this.cycle_adding_join_from();
                        cx.notify();
                    })),
            )
            .child(
                Button::new("qb-jt")
                    .small()
                    .label(to_label)
                    .on_click(cx.listener(|this, _, _w, cx| {
                        this.cycle_adding_join_to();
                        cx.notify();
                    })),
            )
            .into_any_element()
    }

    fn cycle_adding_join_from(&mut self) {
        let choices = self.all_column_choices();
        if choices.is_empty() {
            return;
        }
        let Some((from, _to, from_col, _to_col)) = self.adding_join.as_ref() else {
            return;
        };
        let cur = choices
            .iter()
            .position(|(t, c, _)| t == from && c == from_col)
            .unwrap_or(0);
        let next = (cur + 1) % choices.len();
        if let Some(slot) = self.adding_join.as_mut() {
            slot.0 = choices[next].0;
            slot.2 = choices[next].1.clone();
        }
    }

    fn cycle_adding_join_to(&mut self) {
        let choices = self.all_column_choices();
        if choices.is_empty() {
            return;
        }
        let Some((_from, to, _from_col, to_col)) = self.adding_join.as_ref() else {
            return;
        };
        let cur = choices
            .iter()
            .position(|(t, c, _)| t == to && c == to_col)
            .unwrap_or(0);
        let next = (cur + 1) % choices.len();
        if let Some(slot) = self.adding_join.as_mut() {
            slot.1 = choices[next].0;
            slot.3 = choices[next].1.clone();
        }
    }

    fn cycle_condition_column(&mut self, ri: usize) {
        let choices = self.all_column_choices();
        if choices.is_empty() {
            return;
        }
        let Some(cond) = self.state.conditions.get_mut(ri) else {
            return;
        };
        let cur = choices
            .iter()
            .position(|(t, c, _)| *t == cond.table && c == &cond.column)
            .unwrap_or(0);
        let next = (cur + 1) % choices.len();
        cond.table = choices[next].0;
        cond.column = choices[next].1.clone();
    }
}

impl Focusable for QueryBuilderView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for QueryBuilderView {
    fn render(&mut self, window: &mut Window, cx: &mut gpui::Context<Self>) -> impl IntoElement {
        self.sync_condition_inputs(window, cx);
        self.sync_alias_inputs(window, cx);
        self.apply_pending_layout();
        let s = Theme::scaled;
        let can_apply = self.preview.is_ok();
        let focus_handle = self.focus_handle.clone();
        let title = match self.view.as_ref() {
            Some(ViewDesign {
                target: Some((schema, name)),
                ..
            }) => crate::localization::format(
                "query.builder.view.dialog_title_design",
                &[("name", &qualified_label(schema, name))],
            ),
            Some(_) => crate::localization::text("query.builder.view.dialog_title_new"),
            None => crate::localization::text("query.builder.dialog_title"),
        };
        let unsupported = self.view.as_ref().and_then(|v| v.unsupported.clone());
        let designing = self.view.is_some();
        let can_alter = self.view.as_ref().is_some_and(|v| v.target.is_some());
        let dirty = self.has_changes();
        self.frame.set_dirty(dirty);
        let dialog = Dialog::new("query-builder", |this: &mut Self| &mut this.frame)
            .title(title)
            .easy_close(true)
            .key_context("QueryBuilderView")
            .track_focus(&focus_handle)
            .on_close(|this, _window, cx| this.close(cx))
            .bare_body();
        if let Some(reason) = unsupported {
            return dialog
                .child(self.render_unsupported(&reason))
                .button(
                    Button::new("qb-open-text")
                        .primary()
                        .label(crate::localization::text(
                            "query.builder.view.open_as_text_button",
                        ))
                        .on_click(cx.listener(|this, _, _w, cx| this.open_definition_as_text(cx))),
                )
                .build(self, window, cx);
        }
        let mut dialog = dialog
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_1()
                    .min_h(px(0.0))
                    .gap(px(s(8.0)))
                    .p(px(s(14.0)))
                    .font(Theme::ui_font())
                    .child(self.render_table_list(cx))
                    .child(self.render_canvas(cx))
                    .child(self.render_clauses(cx)),
            )
            .button(
                Button::new("qb-insert")
                    .label(crate::localization::text("query.builder.insert_button"))
                    .disabled(!can_apply)
                    .on_click(cx.listener(|this, _, _w, cx| this.emit_insert(cx))),
            )
            .button(
                Button::new("qb-run")
                    .when(!designing, |b| b.primary())
                    .label(crate::localization::text("query.builder.run_button"))
                    .disabled(!can_apply)
                    .on_click(cx.listener(|this, _, _w, cx| this.emit_run(cx))),
            );
        if view_designer_supported(self.db) {
            dialog = dialog.button(
                Button::new("qb-save-view")
                    .when(designing && !can_alter, |b| b.primary())
                    .label(crate::localization::text(
                        "query.builder.view.save_as_button",
                    ))
                    .on_click(cx.listener(|this, _, _w, cx| {
                        this.save_mode = Some(ViewSaveMode::Create);
                        cx.notify();
                    })),
            );
            if can_alter {
                dialog = dialog.button(
                    Button::new("qb-alter-view")
                        .primary()
                        .label(crate::localization::text("query.builder.view.alter_button"))
                        .on_click(cx.listener(|this, _, _w, cx| {
                            this.save_mode = Some(ViewSaveMode::Alter);
                            this.drop_recreate = false;
                            cx.notify();
                        })),
                );
            }
        }
        dialog.build(self, window, cx)
    }
}

/// `table`'s primary key columns from the schema model, or none when the
/// model doesn't know the table (or it has no key).
fn primary_key_of(
    snapshot: &sqlly_lang::sqlmodel::ModelSnapshot,
    table: &crate::query_builder_model::TableRef,
) -> Vec<String> {
    let schema_of = |e: &sqlly_lang::sqlmodel::ObjectEntry| {
        e.reference
            .namespace
            .as_ref()
            .map(|n| n.spelling().to_string())
            .unwrap_or_default()
    };
    let exact = snapshot
        .objects()
        .find(|e| e.reference.name.spelling() == table.name && schema_of(e) == table.schema);
    let entry = exact.or_else(|| {
        snapshot.objects().find(|e| {
            e.reference
                .name
                .spelling()
                .eq_ignore_ascii_case(&table.name)
                && schema_of(e).eq_ignore_ascii_case(&table.schema)
        })
    });
    entry
        .and_then(|e| e.table())
        .and_then(|t| t.primary_key.as_ref())
        .map(|key| {
            key.columns
                .iter()
                .map(|c| c.spelling().to_string())
                .collect()
        })
        .unwrap_or_default()
}

/// The table list rows for `filter`, in [`list_tables`] order.
fn build_table_rows(catalog: &CompletionCatalog, filter: &str) -> Vec<TableRow> {
    list_tables(catalog, filter)
        .into_iter()
        .map(|obj| {
            let schema = obj.schema.clone().unwrap_or_default();
            let label = if schema.is_empty() {
                obj.name.clone()
            } else {
                format!("{schema}.{}", obj.name)
            };
            TableRow {
                schema,
                name: obj.name.clone(),
                label: label.into(),
            }
        })
        .collect()
}

/// The dim marker text for an inferred join, e.g. `Inferred (87%)`.
fn inferred_label(probability: f32) -> String {
    crate::localization::format(
        "query.builder.inferred_join_label",
        &[(
            "percent",
            &format!("{:.0}", (probability * 100.0).clamp(0.0, 100.0)),
        )],
    )
}

/// `schema.name`, or just `name` when there is no schema.
fn qualified_label(schema: &str, name: &str) -> String {
    if schema.is_empty() {
        name.to_string()
    } else {
        format!("{schema}.{name}")
    }
}

fn parse_limit(text: &str) -> Option<u64> {
    let t = text.trim();
    if t.is_empty() {
        return None;
    }
    t.parse().ok()
}

fn cycle_op(op: BuilderOp) -> BuilderOp {
    let i = ALL_OPS.iter().position(|o| *o == op).unwrap_or(0);
    ALL_OPS[(i + 1) % ALL_OPS.len()]
}

#[derive(Clone)]
struct CardPaint {
    x: f32,
    y: f32,
    h: f32,
}

#[derive(Clone)]
struct JoinEdgePaint {
    from: usize,
    to: usize,
    label: String,
    from_fk: bool,
}

#[derive(Clone)]
struct JoinPaint {
    cards: Vec<CardPaint>,
    edges: Vec<JoinEdgePaint>,
    background: Hsla,
    line: Hsla,
    font_size: f32,
}

fn rect_border_point(center: (f32, f32), half: (f32, f32), toward: (f32, f32)) -> (f32, f32) {
    let dx = toward.0 - center.0;
    let dy = toward.1 - center.1;
    if dx == 0.0 && dy == 0.0 {
        return center;
    }
    let sx = if dx != 0.0 {
        half.0 / dx.abs()
    } else {
        f32::INFINITY
    };
    let sy = if dy != 0.0 {
        half.1 / dy.abs()
    } else {
        f32::INFINITY
    };
    let s = sx.min(sy).min(1.0);
    (center.0 + dx * s, center.1 + dy * s)
}

fn paint_joins(p: &JoinPaint, bounds: Bounds<Pixels>, window: &mut Window, cx: &mut App) {
    window.paint_quad(PaintQuad {
        bounds,
        background: p.background.into(),
        border_color: gpui::transparent_black(),
        border_widths: Default::default(),
        corner_radii: Default::default(),
        border_style: Default::default(),
    });
    let ox = f32::from(bounds.origin.x);
    let oy = f32::from(bounds.origin.y);
    let text_system = window.text_system().clone();
    let font = Theme::ui_font();
    let shape = |text: &str, color: Hsla, fs: f32| {
        let run = TextRun {
            len: text.len(),
            color,
            font: font.clone(),
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        text_system.shape_line(text.to_owned().into(), px(fs), &[run], None)
    };
    for edge in &p.edges {
        if edge.from == edge.to {
            continue;
        }
        let Some(a) = p.cards.get(edge.from) else {
            continue;
        };
        let Some(b) = p.cards.get(edge.to) else {
            continue;
        };
        let ha = (CARD_W / 2.0, a.h / 2.0);
        let hb = (CARD_W / 2.0, b.h / 2.0);
        let ca = (ox + a.x + ha.0, oy + a.y + ha.1);
        let cb = (ox + b.x + hb.0, oy + b.y + hb.1);
        let start = rect_border_point(ca, ha, cb);
        let end = rect_border_point(cb, hb, ca);
        if edge.from_fk {
            let mut stroke = gpui::PathBuilder::stroke(px(1.5));
            stroke.move_to(point(px(start.0), px(start.1)));
            stroke.line_to(point(px(end.0), px(end.1)));
            if let Ok(path) = stroke.build() {
                window.paint_path(path, p.line);
            }
        } else {
            paint_dashed(window, start, end, p.line, 6.0, 4.0);
        }
        let fs = p.font_size * 0.72;
        let line = shape(&edge.label, p.line, fs);
        let mid = ((start.0 + end.0) / 2.0, (start.1 + end.1) / 2.0);
        let _ = line.paint(
            Point {
                x: px(mid.0 - f32::from(line.width) / 2.0),
                y: px(mid.1 - fs * 1.2),
            },
            px(fs * 1.4),
            TextAlign::Left,
            None,
            window,
            cx,
        );
    }
}

fn paint_dashed(
    window: &mut Window,
    start: (f32, f32),
    end: (f32, f32),
    color: Hsla,
    dash: f32,
    gap: f32,
) {
    let dx = end.0 - start.0;
    let dy = end.1 - start.1;
    let len = (dx * dx + dy * dy).sqrt();
    if len < 1.0 {
        return;
    }
    let ux = dx / len;
    let uy = dy / len;
    let mut d = 0.0;
    while d < len {
        let d2 = (d + dash).min(len);
        let mut stroke = gpui::PathBuilder::stroke(px(1.5));
        stroke.move_to(point(px(start.0 + ux * d), px(start.1 + uy * d)));
        stroke.line_to(point(px(start.0 + ux * d2), px(start.1 + uy * d2)));
        if let Ok(path) = stroke.build() {
            window.paint_path(path, color);
        }
        d += dash + gap;
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use sqlly_ai::catalog::{Answer, InferredJoin, StubDecisionProvider};
    use sqlly_core::{ConnectionProfile, SecretProvider, SecretRef};
    use sqlly_intel::intellisense::{CompletionObject, FkRelation};
    use sqlly_services::Services;

    fn ensure_components_initialized(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            if cx.try_global::<gpui_component::Theme>().is_none() {
                gpui_component::init(cx);
            }
        });
    }

    fn test_context() -> ToolDialogContext {
        let secret = SecretRef {
            provider: SecretProvider::InMemory,
            key: "k".to_string(),
        };
        let profile = ConnectionProfile::sql_login("test", "host", "sa", secret);
        ToolDialogContext::new(profile, Services::new())
    }

    fn test_catalog() -> Arc<CompletionCatalog> {
        let customers =
            CompletionObject::table("dbo", "Customers", vec!["Id".into(), "Name".into()]);
        let mut orders =
            CompletionObject::table("dbo", "Orders", vec!["Id".into(), "CustomerId".into()]);
        orders.foreign_keys.push(FkRelation {
            column: "CustomerId".into(),
            target_schema: "dbo".into(),
            target_table: "Customers".into(),
            target_column: "Id".into(),
            constraint: None,
        });
        Arc::new(CompletionCatalog {
            objects: vec![customers, orders],
            ..Default::default()
        })
    }

    /// The same two tables as [`test_catalog`] but with no declared foreign
    /// key between them.
    fn no_fk_catalog() -> Arc<CompletionCatalog> {
        let customers =
            CompletionObject::table("dbo", "Customers", vec!["Id".into(), "Name".into()]);
        let orders =
            CompletionObject::table("dbo", "Orders", vec!["Id".into(), "CustomerId".into()]);
        Arc::new(CompletionCatalog {
            objects: vec![customers, orders],
            ..Default::default()
        })
    }

    fn open_view(
        cx: &mut gpui::TestAppContext,
    ) -> (gpui::Entity<QueryBuilderView>, &mut gpui::VisualTestContext) {
        open_view_with(test_catalog(), cx)
    }

    fn open_view_with(
        catalog: Arc<CompletionCatalog>,
        cx: &mut gpui::TestAppContext,
    ) -> (gpui::Entity<QueryBuilderView>, &mut gpui::VisualTestContext) {
        open_view_for(DatabaseType::Postgres, catalog, cx)
    }

    fn open_view_for(
        db: DatabaseType,
        catalog: Arc<CompletionCatalog>,
        cx: &mut gpui::TestAppContext,
    ) -> (gpui::Entity<QueryBuilderView>, &mut gpui::VisualTestContext) {
        ensure_components_initialized(cx);
        cx.add_window_view(|window, cx| {
            QueryBuilderView::new(
                test_context(),
                catalog,
                db,
                SqlFormattingPreferences::default(),
                false,
                window,
                cx,
            )
        })
    }

    #[gpui::test]
    fn design_query_before_catalog_loads_adds_table_on_arrival(cx: &mut gpui::TestAppContext) {
        let (view, cx) = open_view_with(Arc::new(CompletionCatalog::default()), cx);
        view.update(cx, |v, cx| {
            v.set_catalog(Arc::new(CompletionCatalog::default()), true, cx);
            v.add_table_named("dbo", "Customers", cx);
            assert!(v.state.tables.is_empty());
            assert!(v.table_rows.is_empty());
            v.set_catalog(test_catalog(), true, cx);
            assert_eq!(v.state.tables.len(), 1);
            assert_eq!(v.state.tables[0].name, "Customers");
            assert!(v.pending_tables.is_empty());
            assert!(!v.table_rows.is_empty());
        });
    }

    #[gpui::test]
    fn finished_load_drops_missing_pending_table(cx: &mut gpui::TestAppContext) {
        let (view, cx) = open_view_with(Arc::new(CompletionCatalog::default()), cx);
        view.update(cx, |v, cx| {
            v.set_catalog(Arc::new(CompletionCatalog::default()), true, cx);
            v.add_table_named("dbo", "Nope", cx);
            assert_eq!(v.pending_tables.len(), 1);
            v.set_catalog(test_catalog(), false, cx);
            assert!(v.pending_tables.is_empty());
            assert!(v.state.tables.is_empty());
        });
    }

    #[gpui::test]
    fn table_rows_follow_filter(cx: &mut gpui::TestAppContext) {
        let (view, cx) = open_view(cx);
        view.update(cx, |v, _cx| {
            let all = v.table_rows.len();
            assert!(all >= 2);
            v.table_filter_text = "orders".into(); // case-insensitive
            v.rebuild_table_rows();
            assert_eq!(v.table_rows.len(), 1);
            assert_eq!(v.table_rows[0].name, "Orders");
        });
    }

    #[gpui::test]
    fn adding_two_fk_related_tables_suggests_a_join_and_previews_sql(
        cx: &mut gpui::TestAppContext,
    ) {
        let (view, cx) = open_view(cx);
        view.update(cx, |view, cx| {
            view.add_table_by_index(0, cx);
            view.add_table_by_index(1, cx);
            view.state.toggle_column(0, "Name");
            view.refresh_preview(cx);
            assert_eq!(view.state.joins.len(), 1);
            assert!(view.preview.is_ok(), "{:?}", view.preview);
        });
    }

    #[gpui::test]
    fn fk_joins_unchanged(cx: &mut gpui::TestAppContext) {
        let (view, cx) = open_view(cx);
        view.update(cx, |view, cx| {
            // Even with a decision provider present, declared-FK joins are
            // auto-applied exactly as before and no inference runs.
            view.decision = Some(Arc::new(StubDecisionProvider::with_answers(
                BTreeMap::from([("p0".to_string(), Answer::Noul { probability: 0.99 })]),
            )));
            view.add_table_named("dbo", "Customers", cx);
            view.add_table_named("dbo", "Orders", cx);
            assert_eq!(view.state.joins.len(), 1);
            let join = &view.state.joins[0];
            assert!(join.from_fk);
            assert_eq!(join.inferred, None);
            assert!(view.inferred_suggestions.is_empty());
        });
    }

    #[gpui::test]
    fn inferred_joins_never_auto_applied(cx: &mut gpui::TestAppContext) {
        crate::ensure_test_tokio_runtime();
        let (view, cx) = open_view_with(no_fk_catalog(), cx);
        view.update(cx, |view, cx| {
            // With no provider (the default), adding unrelated tables
            // behaves exactly as before this feature existed.
            view.decision = None;
            view.add_table_named("dbo", "Customers", cx);
            view.add_table_named("dbo", "Orders", cx);
            assert!(view.state.joins.is_empty());
            assert!(view.inferred_suggestions.is_empty());

            // Judge the same pair through the scripted stub: three candidate
            // pairs, only Orders.CustomerId → Customers.Id passes 0.7.
            let added = view.infer_table_cols(1).expect("orders");
            let other = view.infer_table_cols(0).expect("customers");
            let stub = StubDecisionProvider::with_answers(BTreeMap::from([
                ("p0".to_string(), Answer::Noul { probability: 0.4 }),
                ("p1".to_string(), Answer::Noul { probability: 0.87 }),
                ("p2".to_string(), Answer::Noul { probability: 0.1 }),
            ]));
            let found = crate::tokio_handle()
                .block_on(async { sqlly_ai::catalog::infer_joins(&stub, &added, &other).await });
            assert_eq!(found.len(), 1, "{found:?}");

            // Results land as pending suggestions, never in the query.
            let generation = view.infer_generation;
            let found: Vec<(usize, InferredJoin)> =
                found.into_iter().map(|join| (0, join)).collect();
            view.apply_inferred_suggestions(generation, 1, found, cx);
            assert!(
                view.state.joins.is_empty(),
                "inferred joins must never auto-apply"
            );
            assert_eq!(view.inferred_suggestions.len(), 1);
            let suggestion = &view.inferred_suggestions[0];
            assert!(!suggestion.from_fk);
            assert_eq!(suggestion.from_column, "CustomerId");
            assert_eq!(suggestion.to_column, "Id");
            assert_eq!(suggestion.inferred, Some(0.87));

            // A result from a stale table layout is dropped.
            let stale = vec![(
                0,
                InferredJoin {
                    a_col: "Id".to_string(),
                    b_col: "Id".to_string(),
                    probability: 0.9,
                },
            )];
            view.apply_inferred_suggestions(generation + 1, 1, stale, cx);
            assert_eq!(view.inferred_suggestions.len(), 1);

            // Only an explicit accept moves the suggestion into the query.
            view.accept_inferred_suggestion(0, cx);
            assert!(view.inferred_suggestions.is_empty());
            assert_eq!(view.state.joins.len(), 1);
            assert!(!view.state.joins[0].from_fk);
            assert_eq!(view.state.joins[0].inferred, Some(0.87));
        });
    }

    #[gpui::test]
    fn remove_table_clears_preview_to_no_tables_error(cx: &mut gpui::TestAppContext) {
        let (view, cx) = open_view(cx);
        view.update(cx, |view, cx| {
            view.add_table_by_index(0, cx);
            view.state.toggle_column(0, "Name");
            view.refresh_preview(cx);
            assert!(view.preview.is_ok());
            view.state.remove_table(0);
            view.refresh_preview(cx);
            assert_eq!(view.preview, Err(BuildError::NoTables));
        });
    }

    const VIEW_DEF: &str = "CREATE OR REPLACE VIEW public.customer_orders AS\n SELECT c.\"Name\", o.\"Id\" AS order_id\n   FROM (\"Customers\" c\n     JOIN \"Orders\" o ON ((o.\"CustomerId\" = c.\"Id\")))\n  WHERE (c.\"Name\" IS NOT NULL);";

    /// Four tables on a ~620px canvas used to land at x = 0/260/520/780: the
    /// third under the clause panel, the fourth off the canvas. They now
    /// wrap inside the canvas, and a table added later finds a free slot.
    #[gpui::test]
    fn cards_are_laid_out_inside_the_visible_canvas(cx: &mut gpui::TestAppContext) {
        let (view, cx) = open_view(cx);
        view.update_in(cx, |v, window, cx| {
            let mut state = QueryBuilderState::default();
            for name in ["A", "B", "C", "D"] {
                state.add_table(&CompletionObject::table(
                    "dbo",
                    name,
                    vec!["Id".into(), "Name".into()],
                ));
            }
            // No canvas width yet: nothing is placed until there is one.
            v.canvas_bounds.set(None);
            v.load_state(state, window, cx);
            v.apply_pending_layout();
            assert!(v.layout_from.is_some());
            v.canvas_bounds.set(Some(Bounds {
                origin: gpui::point(px(0.0), px(0.0)),
                size: gpui::size(px(620.0), px(500.0)),
            }));
            v.apply_pending_layout();
            assert!(v.layout_from.is_none());
            for t in &v.state.tables {
                assert!(
                    t.position.0 + CARD_W <= 620.0,
                    "{} at {:?}",
                    t.name,
                    t.position
                );
            }
            assert_eq!(v.state.tables[2].position.0, 0.0, "third card wraps");

            // A dragged card keeps its spot; a newly added one is placed.
            v.state.tables[0].position = (300.0, 300.0);
            let customers = v.catalog.objects[0].clone();
            v.add_object(&customers, cx);
            assert_eq!(v.state.tables[0].position, (300.0, 300.0));
            let added = v.state.tables.last().expect("added");
            assert!(added.position.0 + CARD_W <= 620.0, "{:?}", added.position);
        });
    }

    #[gpui::test]
    fn alias_box_follows_its_column_when_an_earlier_column_is_unticked(
        cx: &mut gpui::TestAppContext,
    ) {
        let (view, cx) = open_view(cx);
        view.update_in(cx, |v, window, cx| {
            v.open_view_definition(
                "public".into(),
                "customer_orders".into(),
                VIEW_DEF.into(),
                window,
                cx,
            );
            // c.Name, o.Id AS order_id, then tick o.CustomerId after them.
            let orders = v.state.tables.iter().position(|t| t.name == "Orders");
            let orders = orders.expect("orders table");
            v.state.toggle_column(orders, "CustomerId");
            v.sync_alias_inputs(window, cx);
            let boxes = |v: &QueryBuilderView, cx: &gpui::App| -> Vec<String> {
                v.column_alias_inputs
                    .iter()
                    .map(|s| s.input.read(cx).value().to_string())
                    .collect()
            };
            assert_eq!(boxes(v, cx), vec!["", "order_id", ""]);

            // Untick the first column: the alias box stays with o.Id.
            let customers = v.state.tables.iter().position(|t| t.name == "Customers");
            v.state.toggle_column(customers.expect("customers"), "Name");
            v.sync_alias_inputs(window, cx);
            assert_eq!(v.state.columns[0].column, "Id");
            assert_eq!(boxes(v, cx), vec!["order_id", ""]);

            // Typing into o.CustomerId's box (now row 1) aliases that column.
            let id = v.column_alias_inputs[1].input.entity_id();
            v.apply_alias_edit(id, "cust".into(), cx);
            assert_eq!(v.state.columns[0].alias.as_deref(), Some("order_id"));
            assert_eq!(v.state.columns[1].alias.as_deref(), Some("cust"));
        });
    }

    #[gpui::test]
    fn design_view_reads_the_definition_and_scripts_an_alter(cx: &mut gpui::TestAppContext) {
        let (view, cx) = open_view(cx);
        view.update_in(cx, |v, window, cx| {
            v.open_view_definition(
                "public".into(),
                "customer_orders".into(),
                VIEW_DEF.into(),
                window,
                cx,
            );
            let design = v.view.as_ref().expect("designing");
            assert!(design.unsupported.is_none());
            assert_eq!(v.state.tables.len(), 2);
            assert_eq!(v.state.tables[0].columns, vec!["Id", "Name"]);
            assert_eq!(v.state.joins.len(), 1);
            assert_eq!(v.state.conditions.len(), 1);
            assert!(v.preview.is_ok(), "{:?}", v.preview);
            v.save_mode = Some(ViewSaveMode::Alter);
            let script = v.view_script().expect("script");
            assert!(
                script.starts_with("CREATE OR REPLACE VIEW \"public\".\"customer_orders\" AS\n"),
                "{script}"
            );
            assert!(script.ends_with(';'), "{script}");
        });
    }

    #[gpui::test]
    fn save_as_view_needs_a_name_and_scripts_a_create(cx: &mut gpui::TestAppContext) {
        let (view, cx) = open_view(cx);
        view.update_in(cx, |v, window, cx| {
            v.start_new_view("public".into(), window, cx);
            v.add_table_named("dbo", "Customers", cx);
            v.state.toggle_column(0, "Name");
            v.refresh_preview(cx);
            v.save_mode = Some(ViewSaveMode::Create);
            assert_eq!(
                v.view_script(),
                Err(crate::localization::text(
                    "query.builder.view.name_required"
                ))
            );
            v.view_name = "customer_names".into();
            let script = v.view_script().expect("script");
            assert!(
                script.starts_with("CREATE VIEW \"public\".\"customer_names\" AS\n"),
                "{script}"
            );
        });
    }

    #[gpui::test]
    fn unsupported_view_offers_its_definition_as_text(cx: &mut gpui::TestAppContext) {
        let (view, cx) = open_view(cx);
        let definition = "CREATE VIEW public.both AS SELECT 1 AS x FROM \"Customers\" UNION SELECT 2 FROM \"Orders\"";
        let opened = Arc::new(std::sync::Mutex::new(None::<String>));
        let seen = opened.clone();
        cx.update(|_window, cx| {
            cx.subscribe(&view, move |_, event: &QueryBuilderEvent, _cx| {
                if let QueryBuilderEvent::OpenDefinitionAsText { sql } = event {
                    *seen.lock().expect("lock") = Some(sql.clone());
                }
            })
            .detach();
        });
        view.update_in(cx, |v, window, cx| {
            v.open_view_definition(
                "public".into(),
                "both".into(),
                definition.into(),
                window,
                cx,
            );
            assert_eq!(
                v.view.as_ref().and_then(|d| d.unsupported.clone()),
                Some(Unsupported::Construct("UNION".into()))
            );
            assert!(
                v.state.tables.is_empty(),
                "nothing half-read onto the canvas"
            );
            v.open_definition_as_text(cx);
        });
        cx.run_until_parked();
        assert_eq!(opened.lock().expect("lock").as_deref(), Some(definition));
    }

    #[gpui::test]
    fn view_read_before_the_catalog_rereads_when_it_arrives(cx: &mut gpui::TestAppContext) {
        let (view, cx) = open_view_with(Arc::new(CompletionCatalog::default()), cx);
        view.update_in(cx, |v, window, cx| {
            v.open_view_definition(
                "public".into(),
                "names".into(),
                "CREATE VIEW public.names AS SELECT \"Name\" FROM \"Customers\" c".into(),
                window,
                cx,
            );
            assert_eq!(v.state.columns[0].expression.as_deref(), Some("\"Name\""));
            v.set_catalog(test_catalog(), false, cx);
            assert!(v.state.columns[0].expression.is_none());
            assert_eq!(v.state.columns[0].column, "Name");
        });
    }

    #[gpui::test]
    fn sql_server_view_with_order_by_needs_a_row_limit(cx: &mut gpui::TestAppContext) {
        let (view, cx) = open_view_for(DatabaseType::SqlServer, test_catalog(), cx);
        view.update_in(cx, |v, window, cx| {
            v.start_new_view("dbo".into(), window, cx);
            v.add_table_named("dbo", "Customers", cx);
            v.state.toggle_column(0, "Name");
            v.state.order_by.push(OrderBy {
                table: 0,
                column: "Name".into(),
                dir: SortDir::Asc,
                expression: None,
            });
            v.refresh_preview(cx);
            assert!(v.preview.is_ok(), "the plain query still builds");
            v.save_mode = Some(ViewSaveMode::Create);
            v.view_name = "sorted_names".into();
            assert_eq!(
                v.view_script(),
                Err(crate::localization::text(
                    "query.builder.view.order_by_needs_top"
                ))
            );
            v.state.limit = Some(10);
            v.refresh_preview(cx);
            let script = v.view_script().expect("TOP makes it valid");
            assert!(
                script.starts_with("CREATE VIEW [dbo].[sorted_names] AS\nSELECT TOP (10)"),
                "{script}"
            );
        });
    }

    #[gpui::test]
    fn order_by_without_a_limit_is_fine_outside_sql_server(cx: &mut gpui::TestAppContext) {
        let (view, cx) = open_view(cx);
        view.update_in(cx, |v, window, cx| {
            v.start_new_view("public".into(), window, cx);
            v.add_table_named("dbo", "Customers", cx);
            v.state.toggle_column(0, "Name");
            v.state.order_by.push(OrderBy {
                table: 0,
                column: "Name".into(),
                dir: SortDir::Asc,
                expression: None,
            });
            v.refresh_preview(cx);
            v.save_mode = Some(ViewSaveMode::Create);
            v.view_name = "sorted_names".into();
            assert!(v.view_script().is_ok());
        });
    }

    #[gpui::test]
    fn postgres_alter_offers_drop_and_recreate_only_when_columns_change(
        cx: &mut gpui::TestAppContext,
    ) {
        let (view, cx) = open_view(cx);
        view.update_in(cx, |v, window, cx| {
            v.open_view_definition(
                "public".into(),
                "customer_orders".into(),
                VIEW_DEF.into(),
                window,
                cx,
            );
            v.save_mode = Some(ViewSaveMode::Alter);
            assert!(!v.offers_drop_recreate(), "nothing changed yet");
            // A stray tick is ignored while the option isn't offered.
            v.drop_recreate = true;
            assert!(
                v.view_script()
                    .expect("script")
                    .starts_with("CREATE OR REPLACE VIEW"),
            );

            // Appending a column is something CREATE OR REPLACE can do.
            v.state.columns.push(SelectedColumn {
                table: EXPRESSION_TABLE,
                column: String::new(),
                aggregate: Aggregate::None,
                alias: Some("extra".into()),
                expression: Some("1".into()),
            });
            v.refresh_preview(cx);
            assert!(!v.offers_drop_recreate());

            // Dropping the first column is not.
            v.state.columns.remove(0);
            v.refresh_preview(cx);
            assert!(v.offers_drop_recreate());
            v.drop_recreate = false;
            assert!(
                v.view_script()
                    .expect("script")
                    .starts_with("CREATE OR REPLACE VIEW"),
                "unticked by default: the ordinary replace"
            );
            v.drop_recreate = true;
            let script = v.view_script().expect("script");
            assert!(
                script.starts_with(
                    "BEGIN;\nDROP VIEW \"public\".\"customer_orders\";\nCREATE VIEW \"public\".\"customer_orders\" AS\n"
                ),
                "{script}"
            );
            assert!(script.ends_with(";\nCOMMIT;"), "{script}");

            // Under the connection's rollback wrap the script leaves out its
            // own BEGIN / COMMIT, which the wrap would refuse.
            v.set_rollback_wrapped(true, cx);
            let script = v.view_script().expect("script");
            assert!(
                script.starts_with(
                    "DROP VIEW \"public\".\"customer_orders\";\nCREATE VIEW \"public\".\"customer_orders\" AS\n"
                ),
                "{script}"
            );
            assert!(!script.contains("COMMIT"), "{script}");
            v.set_rollback_wrapped(false, cx);

            // Renaming a column (an alias change) counts too.
            v.open_view_definition(
                "public".into(),
                "customer_orders".into(),
                VIEW_DEF.into(),
                window,
                cx,
            );
            assert!(!v.drop_recreate, "reset for each view");
            v.save_mode = Some(ViewSaveMode::Alter);
            v.state.columns[1].alias = Some("order_number".into());
            v.refresh_preview(cx);
            assert!(v.offers_drop_recreate());
        });
    }

    /// A schema model where `dbo.Customers` has primary key `Id`.
    fn customers_key_snapshot() -> Arc<sqlly_lang::sqlmodel::ModelSnapshot> {
        use sqlly_lang::sqlmodel as m;
        let d = m::Dialect::Postgres;
        let name = |s: &str| m::SqlName::new(s, d, true);
        let fragment = m::ObjectFragment {
            reference: m::ObjectRef::new(None, Some(name("dbo")), name("Customers")),
            kind: m::ObjectKind::Table,
            dialect: d,
            body: m::ObjectBody::Table(m::TableBody {
                primary_key: Some(m::KeyDef {
                    name: None,
                    columns: vec![name("Id")],
                }),
                ..m::TableBody::default()
            }),
            provenance: m::Provenance::Database {
                profile: "p".into(),
            },
            fidelity: m::Fidelity::Exact,
            references: vec![],
        };
        let (snap, _) = m::ModelSnapshot::empty().apply(
            1,
            vec![fragment],
            &std::collections::BTreeSet::new(),
            m::IncompleteRegions::default(),
        );
        Arc::new(snap)
    }

    #[gpui::test]
    fn postgres_group_by_primary_key_uses_the_schema_models_keys(cx: &mut gpui::TestAppContext) {
        let (view, cx) = open_view(cx);
        view.update(cx, |v, cx| {
            v.add_table_named("dbo", "Customers", cx);
            v.add_table_named("dbo", "Orders", cx);
            v.state.toggle_column(0, "Id");
            v.state.toggle_column(0, "Name");
            v.state.columns.push(SelectedColumn {
                table: 1,
                column: "Id".into(),
                aggregate: Aggregate::Count,
                alias: Some("orders".into()),
                expression: None,
            });
            v.state.group_by.push((0, "Id".into()));
            v.refresh_preview(cx);
            assert_eq!(v.preview, Err(BuildError::EmptyGroupByWithAggregates));
            v.set_schema_snapshot(customers_key_snapshot(), cx);
            let sql = v.preview.clone().expect("grouped by the primary key");
            assert!(sql.ends_with("GROUP BY \"t1\".\"Id\""), "{sql}");
        });
    }

    #[gpui::test]
    fn sql_server_group_by_primary_key_stays_strict(cx: &mut gpui::TestAppContext) {
        let (view, cx) = open_view_for(DatabaseType::SqlServer, test_catalog(), cx);
        view.update(cx, |v, cx| {
            v.set_schema_snapshot(customers_key_snapshot(), cx);
            v.add_table_named("dbo", "Customers", cx);
            v.state.toggle_column(0, "Name");
            v.state.columns.push(SelectedColumn {
                table: 0,
                column: "*".into(),
                aggregate: Aggregate::Count,
                alias: None,
                expression: None,
            });
            v.state.group_by.push((0, "Id".into()));
            v.refresh_preview(cx);
            assert_eq!(v.preview, Err(BuildError::EmptyGroupByWithAggregates));
        });
    }

    /// Sets the field's text and sends the change event, as typing does.
    fn type_into(
        input: &gpui::Entity<InputState>,
        text: &str,
        window: &mut gpui::Window,
        cx: &mut gpui::App,
    ) {
        input.update(cx, |input, cx| {
            input.set_value(text.to_string(), window, cx);
            cx.emit(InputEvent::Change);
        });
    }

    #[gpui::test]
    fn an_added_expression_is_not_added_again(cx: &mut gpui::TestAppContext) {
        let (view, cx) = open_view(cx);
        view.update_in(cx, |view, window, cx| {
            type_into(&view.custom_column_input, "now()", window, cx);
        });
        cx.run_until_parked();
        for _ in 0..2 {
            view.update_in(cx, |view, window, cx| view.add_custom_column(window, cx));
            cx.run_until_parked();
        }
        view.read_with(cx, |view, cx| {
            assert_eq!(view.custom_column_input.read(cx).value().as_ref(), "");
            assert_eq!(view.state.columns.len(), 1);
        });
    }

    #[gpui::test]
    fn an_added_condition_is_not_added_again(cx: &mut gpui::TestAppContext) {
        let (view, cx) = open_view(cx);
        view.update_in(cx, |view, window, cx| {
            type_into(&view.custom_where_input, "1 = 1", window, cx);
        });
        cx.run_until_parked();
        for _ in 0..2 {
            view.update_in(cx, |view, window, cx| view.add_custom_where(window, cx));
            cx.run_until_parked();
        }
        view.read_with(cx, |view, cx| {
            assert_eq!(view.custom_where_input.read(cx).value().as_ref(), "");
            assert_eq!(view.state.where_raw, ["1 = 1"]);
        });
    }
}
