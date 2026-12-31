//! The Model Explorer tab: a semantic model's tables, columns, measures,
//! relationships and storage, one page at a time, read only.
//!
//! Every page is a [`CatalogRequest::Section`] the driver answers from the
//! model definition it has already read; Refresh reads it again. Storage is
//! measured by the server, so nothing asks for it until the user does.
//! Nothing here can change a model: a measure is changed as a draft inside a
//! query (`DEFINE MEASURE`).

use std::collections::HashMap;

use gpui::prelude::*;
use gpui::{
    AnyElement, ClipboardItem, Context, Entity, EventEmitter, FocusHandle, Render, Window, div, px,
};
use gpui_component::Disableable as _;
use gpui_component::Sizable as _;
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::tab::{Tab, TabBar};
use sqlly_core::CellValue;
use sqlly_datatable::SqllyDataTable;
use sqlly_fabric::vertipaq::{
    VertiPaqColumnInput, VertiPaqFindingSeverity, VertiPaqModelReport, analyze_vertipaq,
};
use sqlly_intel::semantic_model::answer::{self, measure_draft, storage_from_table};
use sqlly_intel::semantic_model::{CatalogRequest, ColumnStorage, ModelSection};

use crate::localization::{format, text};
use crate::theme::Theme;
use crate::tool_dialog::{
    CANCELLED_MESSAGE, QueryCancel, ToolDialogContext, ToolQueryOutcome, ToolQuerySet,
    build_result_grid, run_query_cancellable, selected_source_row,
};
use crate::tooltip::AppTooltip as _;

/// Rows a page holds, far above any real model. A page this full says so.
const PAGE_ROWS: usize = 200_000;
/// Rows a table preview asks for.
pub(crate) const PREVIEW_ROWS: usize = 1000;
/// Findings listed above the storage grid; the grid has every column.
const SHOWN_FINDINGS: usize = 6;

pub(crate) enum ModelExplorerEvent {
    /// Open this text in a query tab on the explorer's connection.
    OpenQuery(String),
}

/// One page's lifecycle.
#[derive(Default)]
enum Page {
    #[default]
    Idle,
    Loading,
    Ready {
        set: ToolQuerySet,
        notes: Vec<String>,
    },
    Stopped,
    Failed(String),
}

pub(crate) struct ModelExplorerView {
    context: ToolDialogContext,
    section: ModelSection,
    pages: HashMap<ModelSection, Page>,
    /// Answers of an older request are dropped.
    generation: u64,
    edit: u64,
    running: Option<(ModelSection, QueryCancel)>,
    /// The next page request reads the model again.
    reread: bool,
    filter: Entity<InputState>,
    /// The grid of the shown page and the source rows it lists.
    grid: Option<(Entity<SqllyDataTable>, Vec<usize>)>,
    report: Option<VertiPaqModelReport>,
    focus: FocusHandle,
}

impl EventEmitter<ModelExplorerEvent> for ModelExplorerView {}

impl Drop for ModelExplorerView {
    fn drop(&mut self) {
        if let Some((_, run)) = self.running.take() {
            run.stop();
        }
    }
}

/// The label on a page's tab.
fn tab_label(section: ModelSection) -> String {
    match section {
        ModelSection::Tables => text("semantic_model.explorer.section.tables"),
        ModelSection::Columns => text("semantic_model.explorer.section.columns"),
        ModelSection::Measures => text("semantic_model.explorer.section.measures"),
        ModelSection::Relationships => text("semantic_model.explorer.section.relationships"),
        ModelSection::Hierarchies => text("semantic_model.explorer.section.hierarchies"),
        ModelSection::Partitions => text("semantic_model.explorer.section.partitions"),
        ModelSection::Roles => text("semantic_model.explorer.section.roles"),
        ModelSection::Storage => text("semantic_model.explorer.section.storage"),
    }
}

/// What a page says when the model has nothing for it.
fn empty_text(section: ModelSection) -> String {
    match section {
        ModelSection::Tables => text("semantic_model.explorer.empty.tables"),
        ModelSection::Columns => text("semantic_model.explorer.empty.columns"),
        ModelSection::Measures => text("semantic_model.explorer.empty.measures"),
        ModelSection::Relationships => text("semantic_model.explorer.empty.relationships"),
        ModelSection::Hierarchies => text("semantic_model.explorer.empty.hierarchies"),
        ModelSection::Partitions => text("semantic_model.explorer.empty.partitions"),
        ModelSection::Roles => text("semantic_model.explorer.empty.roles"),
        ModelSection::Storage => text("semantic_model.explorer.empty.storage"),
    }
}

/// Source rows of `set` with `needle` in any cell.
fn matching_rows(set: &ToolQuerySet, needle: &str) -> Vec<usize> {
    let needle = needle.trim().to_lowercase();
    let found = |cell: &CellValue| match cell {
        CellValue::String(s) => s.to_lowercase().contains(&needle),
        CellValue::I64(n) => n.to_string().contains(&needle),
        _ => false,
    };
    (0..set.rows.len())
        .filter(|&i| needle.is_empty() || set.rows[i].iter().any(found))
        .collect()
}

/// A named text cell of one row.
fn cell<'a>(set: &'a ToolQuerySet, row: usize, column: &str) -> &'a str {
    set.columns
        .iter()
        .position(|c| c.name == column)
        .and_then(|at| set.rows.get(row)?.get(at))
        .map_or("", |value| match value {
            CellValue::String(s) => s.as_str(),
            _ => "",
        })
}

/// What the selected row offers: its title, its formula or source, and the
/// query that opens from it.
#[derive(Debug, Default, PartialEq)]
struct Detail {
    title: String,
    code: String,
    /// The query and the key of its button.
    query: Option<(String, &'static str)>,
}

fn detail(section: ModelSection, set: &ToolQuerySet, row: usize) -> Option<Detail> {
    if row >= set.rows.len() {
        return None;
    }
    let get = |name: &str| cell(set, row, name);
    let table = get("Table");
    let member = |name: &str| {
        std::format!(
            "{}{}",
            sqlly_lang::dax::quote_table(table),
            sqlly_lang::dax::quote_column(name)
        )
    };
    let rows_of = |table: &str| {
        (
            answer::preview_query(table, PREVIEW_ROWS),
            "semantic_model.explorer.show_rows",
        )
    };
    Some(match section {
        ModelSection::Tables => Detail {
            title: table.to_string(),
            code: get("Expression").to_string(),
            query: Some(rows_of(table)),
        },
        ModelSection::Columns => Detail {
            title: member(get("Column")),
            code: get("Expression").to_string(),
            query: Some((
                std::format!("EVALUATE\nVALUES({})\n", member(get("Column"))),
                "semantic_model.explorer.show_values",
            )),
        },
        ModelSection::Measures => Detail {
            title: get("Measure").to_string(),
            code: get("Expression").to_string(),
            query: Some((
                measure_draft(table, get("Measure"), get("Expression")),
                "semantic_model.explorer.draft_measure",
            )),
        },
        ModelSection::Partitions => Detail {
            title: get("Partition").to_string(),
            code: get("Source").to_string(),
            query: None,
        },
        _ => return None,
    })
}

/// Column sizes as the existing VertiPaq analyzer takes them. A DAX query
/// cannot tell whether a column is used in a report, so none is reported as
/// unused.
pub(crate) fn vertipaq_input(columns: Vec<ColumnStorage>) -> Vec<VertiPaqColumnInput> {
    columns
        .into_iter()
        .map(|c| VertiPaqColumnInput {
            table_name: c.table,
            column_name: c.column,
            data_type: c.data_type,
            cardinality: c.cardinality.unwrap_or(0),
            data_bytes: c.data_bytes,
            dictionary_bytes: c.dictionary_bytes,
            hierarchy_bytes: c.hierarchy_bytes,
            is_referenced: true,
            encoding: Some(c.encoding).filter(|e| !e.is_empty()),
        })
        .collect()
}

/// Whether two profiles read the same model as the same identity.
fn same_view(a: &sqlly_core::ConnectionProfile, b: &sqlly_core::ConnectionProfile) -> bool {
    a.database == b.database && same_identity(a, b)
}

/// Whether two profiles sign in to the same server as the same identity.
pub(crate) fn same_identity(
    a: &sqlly_core::ConnectionProfile,
    b: &sqlly_core::ConnectionProfile,
) -> bool {
    let sign_in = |p: &sqlly_core::ConnectionProfile| {
        (
            std::mem::discriminant(&p.authentication),
            p.authentication.username().map(str::to_string),
        )
    };
    a.id == b.id
        && a.server == b.server
        && a.port == b.port
        && a.semantic_model == b.semantic_model
        && a.entra_account == b.entra_account
        && sign_in(a) == sign_in(b)
}

impl ModelExplorerView {
    pub(crate) fn new(
        context: ToolDialogContext,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let filter = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(text("semantic_model.explorer.filter_placeholder"))
        });
        cx.subscribe(&filter, |this, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                this.grid = None;
                cx.notify();
            }
        })
        .detach();
        let mut this = Self {
            context,
            section: ModelSection::Tables,
            pages: HashMap::new(),
            generation: 0,
            edit: 0,
            running: None,
            reread: false,
            filter,
            grid: None,
            report: None,
            focus: cx.focus_handle(),
        };
        this.load(ModelSection::Tables, cx);
        this
    }

    /// Whether this tab shows `profile`'s model.
    pub(crate) fn shows(&self, profile: &sqlly_core::ConnectionProfile) -> bool {
        same_view(&self.context.profile, profile)
    }

    /// Whether any page still holds rows.
    #[cfg(test)]
    pub(crate) fn shows_rows(&self) -> bool {
        self.pages
            .values()
            .any(|page| matches!(page, Page::Ready { .. }))
    }

    /// Stand in for an answer from a server.
    #[cfg(test)]
    pub(crate) fn show_for_test(&mut self) {
        self.pages.insert(
            ModelSection::Tables,
            Page::Ready {
                set: crate::tool_dialog::sample_tool_set(3),
                notes: Vec::new(),
            },
        );
    }

    pub(crate) fn profile(&self) -> &sqlly_core::ConnectionProfile {
        &self.context.profile
    }

    /// The connection was edited: what is shown was read as whoever it was
    /// before, so it goes at once. The pages are read again when `adopt`
    /// brings the new sign-in.
    pub(crate) fn drop_view(
        &mut self,
        saved: &sqlly_core::ConnectionProfile,
        cx: &mut Context<Self>,
    ) {
        if let Some((_, run)) = self.running.take() {
            run.cancel(cx);
        }
        self.generation += 1;
        self.edit += 1;
        self.pages.clear();
        self.grid = None;
        self.report = None;
        let database = crate::app::model_after_edit(self.context.profile.database.as_ref(), saved);
        self.context.profile = saved.clone();
        self.context.profile.database = database;
        cx.notify();
    }

    /// Counts the edits of the connection this view has seen.
    pub(crate) fn edit(&self) -> u64 {
        self.edit
    }

    /// Read again with the signed-in profile of an edited connection.
    pub(crate) fn adopt(&mut self, context: ToolDialogContext, cx: &mut Context<Self>) {
        let database = self.context.profile.database.take();
        self.context = context;
        self.context.profile.database = database;
        // The storage page waits for its button.
        if self.section != ModelSection::Storage {
            self.load(self.section, cx);
        }
        cx.notify();
    }

    fn select(&mut self, section: ModelSection, cx: &mut Context<Self>) {
        if self.section == section {
            return;
        }
        self.section = section;
        self.grid = None;
        // The storage page waits for its button.
        if section != ModelSection::Storage
            && matches!(self.pages.get(&section), None | Some(Page::Idle))
        {
            self.load(section, cx);
        }
        cx.notify();
    }

    fn load(&mut self, section: ModelSection, cx: &mut Context<Self>) {
        // One request at a time: a page nobody is looking at is dropped.
        if let Some((old, run)) = self.running.take() {
            run.cancel(cx);
            self.pages.insert(old, Page::Idle);
        }
        self.generation += 1;
        let generation = self.generation;
        let request = CatalogRequest::Section {
            section,
            refresh: std::mem::take(&mut self.reread),
        };
        self.pages.insert(section, Page::Loading);
        self.grid = None;
        let context = self.context.clone();
        let run = run_query_cancellable(
            &context,
            request.to_text(),
            PAGE_ROWS,
            cx,
            move |this, outcome, cx| this.apply(section, generation, outcome, cx),
        );
        self.running = Some((section, run));
        cx.notify();
    }

    fn apply(
        &mut self,
        section: ModelSection,
        generation: u64,
        outcome: ToolQueryOutcome,
        cx: &mut Context<Self>,
    ) {
        if generation != self.generation {
            return;
        }
        self.running = None;
        // What could not be read follows the page as a second result.
        let mut sets = outcome.sets.into_iter();
        let set = sets.next();
        let mut notes: Vec<String> = sets
            .next()
            .map(|set| {
                (0..set.rows.len())
                    .map(|row| cell(&set, row, answer::NOTE_COLUMN).to_string())
                    .collect()
            })
            .unwrap_or_default();
        if set.as_ref().is_some_and(|set| set.rows.len() >= PAGE_ROWS) {
            notes.push(format(
                "semantic_model.explorer.page_full",
                &[("count", &PAGE_ROWS.to_string())],
            ));
        }
        let page = match (outcome.error, set) {
            (Some(error), _) if error == CANCELLED_MESSAGE => Page::Stopped,
            (Some(error), _) => Page::Failed(error),
            (None, set) => Page::Ready {
                set: set.unwrap_or_default(),
                notes,
            },
        };
        if section == ModelSection::Storage {
            self.report = match &page {
                Page::Ready { set, .. } if !set.rows.is_empty() => {
                    let columns = storage_from_table(&sqlly_core::MaterializedResultSet {
                        columns: set.columns.clone(),
                        rows: set.rows.clone(),
                    });
                    Some(analyze_vertipaq(
                        self.context.profile.database.as_deref().unwrap_or_default(),
                        vertipaq_input(columns),
                    ))
                }
                _ => None,
            };
        }
        self.pages.insert(section, page);
        self.grid = None;
        cx.notify();
    }

    /// Read the model again. Every page is stale; the shown one loads now.
    fn refresh(&mut self, cx: &mut Context<Self>) {
        self.pages.clear();
        self.report = None;
        self.reread = true;
        self.load(self.section, cx);
    }

    fn stop(&mut self, cx: &mut Context<Self>) {
        let Some((section, run)) = self.running.take() else {
            return;
        };
        run.cancel(cx);
        self.generation += 1;
        self.pages.insert(section, Page::Stopped);
        cx.notify();
    }

    fn ensure_grid(&mut self, cx: &mut Context<Self>) {
        if self.grid.is_some() {
            return;
        }
        let Some(Page::Ready { set, .. }) = self.pages.get(&self.section) else {
            return;
        };
        let rows = matching_rows(set, &self.filter.read(cx).value());
        if rows.is_empty() {
            return;
        }
        let shown = ToolQuerySet {
            columns: set.columns.clone(),
            rows: rows.iter().map(|&i| set.rows[i].clone()).collect(),
        };
        if let Some(grid) = build_result_grid(&shown, cx) {
            // Shares of the model read as 18.47, not with the grid's default precision.
            #[cfg(not(target_arch = "wasm32"))]
            {
                let shares: Vec<usize> = shown
                    .columns
                    .iter()
                    .enumerate()
                    .filter(|(_, column)| column.name == "% of model")
                    .map(|(index, _)| index)
                    .collect();
                crate::lance::view_support::decimal_columns(&grid, &shares, 2, cx);
            }
            // The selected row's formula follows the grid's selection.
            let state = grid.read(cx).state.clone();
            cx.observe(&state, |_, _, cx| cx.notify()).detach();
            self.grid = Some((grid, rows));
        }
    }

    fn selected_detail(&self, cx: &gpui::App) -> Option<Detail> {
        let (grid, rows) = self.grid.as_ref()?;
        let Some(Page::Ready { set, .. }) = self.pages.get(&self.section) else {
            return None;
        };
        detail(
            self.section,
            set,
            *rows.get(selected_source_row(grid, cx)?)?,
        )
    }

    fn render_toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let s = Theme::scaled;
        let model = self.context.profile.database.clone().unwrap_or_default();
        let running = self.running.is_some();
        div()
            .flex()
            .flex_row()
            .items_center()
            .flex_none()
            .h(px(Theme::chrome_bar_height()))
            .px(px(s(12.0)))
            .gap(px(s(8.0)))
            .border_b_1()
            .border_color(Theme::border())
            .child(text("semantic_model.explorer.title"))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_color(Theme::text_dim())
                    .child(if model.is_empty() {
                        self.context.profile.name.clone()
                    } else {
                        model
                    }),
            )
            .child(
                div()
                    .w(px(s(240.0)))
                    .child(Input::new(&self.filter).small().cleanable(true)),
            )
            .when(running, |d| {
                d.child(
                    Button::new("model-stop")
                        .small()
                        .outline()
                        .label(text("semantic_model.explorer.stop"))
                        .on_click(cx.listener(|this, _, _, cx| this.stop(cx))),
                )
            })
            .child(
                Button::new("model-refresh")
                    .small()
                    .ghost()
                    .label(text("semantic_model.explorer.refresh"))
                    .app_tooltip_text(text("semantic_model.explorer.refresh_tooltip"))
                    .disabled(running)
                    .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
            )
    }

    fn render_tabs(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let this = cx.entity();
        TabBar::new("model-sections")
            .underline()
            .px(px(Theme::scaled(12.0)))
            .selected_index(
                ModelSection::ALL
                    .iter()
                    .position(|s| *s == self.section)
                    .unwrap_or(0),
            )
            .on_click(move |index: &usize, _, app| {
                if let Some(section) = ModelSection::ALL.get(*index) {
                    this.update(app, |this, cx| this.select(*section, cx));
                }
            })
            .children(ModelSection::ALL.map(|s| Tab::new().label(tab_label(s))))
    }

    /// A centered line, and the button that moves on from it.
    fn notice(
        &self,
        message: String,
        detail: Option<String>,
        button: Option<String>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let s = Theme::scaled;
        let section = self.section;
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(s(10.0)))
            .p(px(s(24.0)))
            .child(
                div()
                    .max_w(px(s(560.0)))
                    .text_center()
                    .whitespace_normal()
                    .child(message),
            )
            .children(detail.map(|detail| {
                div()
                    .max_w(px(s(560.0)))
                    .whitespace_normal()
                    .text_color(Theme::text_dim())
                    .child(detail)
            }))
            .children(button.map(|label| {
                Button::new("model-load")
                    .small()
                    .outline()
                    .label(label)
                    .on_click(cx.listener(move |this, _, _, cx| this.load(section, cx)))
            }))
            .into_any_element()
    }

    fn render_findings(&self) -> Option<AnyElement> {
        let s = Theme::scaled;
        let report = self
            .report
            .as_ref()
            .filter(|_| self.section == ModelSection::Storage)?;
        let size = |bytes: u64| crate::number_format::short_bytes(bytes);
        let more = report.findings.len().saturating_sub(SHOWN_FINDINGS);
        Some(
            div()
                .flex_none()
                .flex()
                .flex_col()
                .gap(px(s(4.0)))
                .p(px(s(12.0)))
                .border_b_1()
                .border_color(Theme::border())
                .child(format(
                    "semantic_model.explorer.storage_summary",
                    &[
                        ("total", &size(report.total_bytes)),
                        ("data", &size(report.total_data_bytes)),
                        ("dictionaries", &size(report.total_dictionary_bytes)),
                        ("hierarchies", &size(report.total_hierarchy_bytes)),
                    ],
                ))
                .children(report.findings.iter().take(SHOWN_FINDINGS).map(|f| {
                    div()
                        .whitespace_normal()
                        .text_color(match f.severity {
                            VertiPaqFindingSeverity::Info => Theme::text_dim(),
                            VertiPaqFindingSeverity::Warning
                            | VertiPaqFindingSeverity::Critical => Theme::warning(),
                        })
                        .child(std::format!("{} {}", f.message, f.recommendation))
                }))
                .when(more > 0, |d| {
                    d.child(div().text_color(Theme::text_dim()).child(format(
                        "semantic_model.explorer.more_findings",
                        &[("count", &more.to_string())],
                    )))
                })
                .into_any_element(),
        )
    }

    fn render_page(&self, cx: &mut Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        let (set, notes) = match self.pages.get(&self.section) {
            None | Some(Page::Idle) => {
                let storage = self.section == ModelSection::Storage;
                return self.notice(
                    text(if storage {
                        "semantic_model.explorer.storage_intro"
                    } else {
                        "semantic_model.explorer.not_loaded"
                    }),
                    storage.then(|| text("semantic_model.explorer.storage_needs")),
                    Some(text(if storage {
                        "semantic_model.explorer.measure_storage"
                    } else {
                        "semantic_model.explorer.load"
                    })),
                    cx,
                );
            }
            Some(Page::Loading) => {
                return self.notice(text("semantic_model.explorer.loading"), None, None, cx);
            }
            Some(Page::Stopped) => {
                return self.notice(
                    text("semantic_model.explorer.stopped"),
                    None,
                    Some(text("semantic_model.explorer.load")),
                    cx,
                );
            }
            Some(Page::Failed(error)) => {
                return self.notice(
                    text("semantic_model.explorer.failed"),
                    Some(error.clone()),
                    Some(text("semantic_model.explorer.retry")),
                    cx,
                );
            }
            Some(Page::Ready { set, notes }) => (set, notes),
        };
        let body = match &self.grid {
            Some((grid, _)) => div()
                .flex_1()
                .min_h_0()
                .child(grid.clone())
                .into_any_element(),
            None if set.rows.is_empty() => self.notice(empty_text(self.section), None, None, cx),
            None => self.notice(text("semantic_model.explorer.no_match"), None, None, cx),
        };
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .children((!notes.is_empty()).then(|| {
                div()
                    .flex_none()
                    .px(px(s(12.0)))
                    .py(px(s(6.0)))
                    .border_b_1()
                    .border_color(Theme::border())
                    .text_color(Theme::text_dim())
                    .children(
                        notes
                            .iter()
                            .map(|note| div().whitespace_normal().child(note.clone())),
                    )
            }))
            .children(self.render_findings())
            .child(body)
            .into_any_element()
    }

    fn render_detail(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let s = Theme::scaled;
        let detail = self.selected_detail(cx)?;
        let code = detail.code.trim().to_string();
        let formula = (!code.is_empty()).then(|| {
            div()
                .id("model-formula")
                .max_h(px(s(180.0)))
                .overflow_y_scroll()
                .font_family(Theme::editor_font_family())
                .whitespace_normal()
                // Each line on its own: the shaper takes no line breaks.
                .children(
                    code.lines()
                        .map(|line| div().min_h(px(s(16.0))).child(line.to_string())),
                )
        });
        let without_formula = code.is_empty() && self.section == ModelSection::Measures;
        Some(
            div()
                .flex_none()
                .flex()
                .flex_col()
                .gap(px(s(8.0)))
                .p(px(s(12.0)))
                .border_t_1()
                .border_color(Theme::border())
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(s(8.0)))
                        .child(div().flex_1().min_w_0().truncate().child(detail.title))
                        .when(!code.is_empty(), |d| {
                            d.child(
                                Button::new("model-copy")
                                    .small()
                                    .ghost()
                                    .label(text("semantic_model.explorer.copy_formula"))
                                    .on_click(move |_, _, cx| {
                                        cx.write_to_clipboard(ClipboardItem::new_string(
                                            code.clone(),
                                        ))
                                    }),
                            )
                        })
                        .children(detail.query.map(|(query, label)| {
                            Button::new("model-open")
                                .small()
                                .outline()
                                .label(text(label))
                                .on_click(cx.listener(move |_, _, _, cx| {
                                    cx.emit(ModelExplorerEvent::OpenQuery(query.clone()))
                                }))
                        })),
                )
                .children(formula)
                .when(without_formula, |d| {
                    d.child(
                        div()
                            .whitespace_normal()
                            .text_color(Theme::text_dim())
                            .child(text("semantic_model.explorer.formula_hidden")),
                    )
                })
                .into_any_element(),
        )
    }
}

impl Render for ModelExplorerView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.ensure_grid(cx);
        let _ = window;
        div()
            .id("model-explorer")
            .key_context("ModelExplorer")
            .track_focus(&self.focus)
            .on_action(
                cx.listener(|this, _: &crate::app::ExecuteActiveQuery, _, cx| {
                    if this.running.is_none() {
                        this.refresh(cx);
                    }
                }),
            )
            .size_full()
            .flex()
            .flex_col()
            .bg(Theme::bg())
            .font(Theme::ui_font())
            .text_size(px(Theme::font_size()))
            .text_color(Theme::text())
            .child(self.render_toolbar(cx))
            .child(self.render_tabs(cx))
            .child(self.render_page(cx))
            .children(self.render_detail(cx))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_intel::semantic_model::{ModelCatalog, ModelMeasure, ModelTable};

    fn page(section: ModelSection) -> ToolQuerySet {
        let catalog = ModelCatalog {
            tables: vec![ModelTable {
                name: "Sales".into(),
                ..Default::default()
            }],
            measures: vec![
                ModelMeasure {
                    table: "Sales".into(),
                    name: "Total".into(),
                    expression: "SUM(Sales[Amount])".into(),
                    ..Default::default()
                },
                ModelMeasure {
                    table: "Sales".into(),
                    name: "Hidden".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let set = answer::answer(
            &CatalogRequest::Section {
                section,
                refresh: false,
            },
            &catalog,
        );
        ToolQuerySet {
            columns: set.columns,
            rows: set.rows,
        }
    }

    #[test]
    fn a_measure_opens_as_a_draft_that_only_queries() {
        let set = page(ModelSection::Measures);
        for row in 0..2 {
            let found = detail(ModelSection::Measures, &set, row).unwrap();
            let (query, _) = found.query.unwrap();
            assert!(sqlly_intel::query::safety::dax::first_non_query(&query).is_none());
            assert_eq!(query.contains("DEFINE"), !found.code.is_empty());
        }
        assert_eq!(detail(ModelSection::Measures, &set, 9), None);
    }

    #[test]
    fn a_table_opens_its_rows() {
        let set = page(ModelSection::Tables);
        let (query, _) = detail(ModelSection::Tables, &set, 0)
            .unwrap()
            .query
            .unwrap();
        assert_eq!(query, "EVALUATE\nTOPN(1000, 'Sales')\n");
        assert_eq!(detail(ModelSection::Roles, &set, 0), None);
    }

    #[test]
    fn the_filter_reads_names_and_formulas() {
        let set = page(ModelSection::Measures);
        assert_eq!(matching_rows(&set, " amount "), [0]);
        assert_eq!(matching_rows(&set, "").len(), 2);
        assert!(matching_rows(&set, "nothing").is_empty());
    }

    #[test]
    fn every_section_has_its_words() {
        for section in ModelSection::ALL {
            for words in [tab_label(section), empty_text(section)] {
                assert!(!words.contains("semantic_model."));
            }
        }
    }

    #[test]
    fn storage_reaches_the_vertipaq_analyzer() {
        let columns = vec![ColumnStorage {
            table: "Sales".into(),
            column: "Id".into(),
            cardinality: Some(20_000_000),
            data_bytes: 10,
            dictionary_bytes: 1_000,
            ..Default::default()
        }];
        let set = answer::storage_table(&columns);
        let report = analyze_vertipaq("Demo", vertipaq_input(storage_from_table(&set)));
        assert_eq!(report.total_bytes, 1_010);
        assert!(!report.findings.is_empty());
        assert!(
            report
                .findings
                .iter()
                .all(|f| !f.message.contains("unused"))
        );
    }

    /// Everything that decides what a sign-in gets to see.
    #[test]
    fn another_view_of_a_model_is_another_tab() {
        use sqlly_core::{AuthenticationType, ConnectionProfile, SecretRef, SemanticModelSettings};
        let mut base = ConnectionProfile::sql_login(
            "m",
            "https://bi.example/olap/msmdpump.dll",
            "ann",
            SecretRef::empty_in_memory(),
        );
        base.database = Some("Sales".into());
        let differs = |edit: &dyn Fn(&mut ConnectionProfile)| {
            let mut other = base.clone();
            edit(&mut other);
            !same_view(&base, &other)
        };
        assert!(differs(
            &|p| p.semantic_model = SemanticModelSettings::from_text("West", "")
        ));
        assert!(differs(
            &|p| p.semantic_model = SemanticModelSettings::from_text("", "bo")
        ));
        assert!(differs(
            &|p| p.server = "https://other/olap/msmdpump.dll".into()
        ));
        assert!(differs(&|p| p.database = Some("HR".into())));
        assert!(differs(&|p| p.id = sqlly_core::ConnectionId::new()));
        assert!(differs(
            &|p| p.authentication = AuthenticationType::EntraBrowser
        ));
        assert!(differs(&|p| p.authentication =
            AuthenticationType::SqlLogin {
                username: "bo".into(),
                secret_ref: SecretRef::empty_in_memory(),
            }));
        let account = |id: &str| {
            Some(sqlly_core::connection::EntraAccountBinding {
                account_id: id.into(),
                tenant_id: "t".into(),
                username: None,
            })
        };
        assert!(differs(&|p| p.entra_account = account("a")));
        assert!(!differs(&|p| {
            p.name = "renamed".into();
            p.runtime_entra_access_token = Some("newer".into());
        }));
    }
}
