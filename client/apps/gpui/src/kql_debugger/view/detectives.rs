//! The three detectives inside the debugger panel: Lost Row (header menu,
//! Rows-grid cell menu, presence column, Evidence view), Join (the Join
//! view of join / lookup stages) and What-if (inline stage editor under
//! the stage, Compare view). State lives in the model; this file is UI.

use std::collections::HashMap;

use gpui::{ScrollHandle, WeakEntity};
use gpui_component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_component::select::{Select, SelectEvent, SelectState};
use sqlly_core::{CellValue, ResultColumn};
use sqlly_datatable::{
    ContextMenuItem, ContextMenuProvider, ContextMenuRequest, ContextMenuTarget,
};
use sqlly_lang::kql::debug_plan::{ApprovalReason, CountObservation, Refusal};
use sqlly_lang::kql::join_detective::{
    JoinFixCandidate, JoinMultiplication, JoinProbeKind, JoinSide, JoinSpec,
};
use sqlly_lang::kql::lost_row::{FailureReason, FilterVerdict, KeySpec};

use super::*;
use crate::kql_debugger::join_checks::{JoinFindings, JoinSession, ProbeAnswer, side_index};
use crate::kql_debugger::lost_row::{
    Evidence, PROBES_PER_RUN, PresenceKind, cell_to_literal, literal_display, typed_literal,
};
use crate::kql_debugger::model::ProbeTarget;
use crate::kql_debugger::what_if::{NULL_CELL, Side, WhatIfError};

const TRACK_ROW: &str = "kql_debugger_track_row";

/// The Evidence verdict kept for `(session stamp, plan stamp, stage)`.
type CachedEvidence = ((u64, u64, usize), Option<std::rc::Rc<Evidence>>);

/// UI-only state of the detectives (inputs, previews, grid caches).
#[derive(Default)]
pub(super) struct DetectiveUi {
    lost_form: Option<LostForm>,
    what_if_input: Option<(usize, Entity<TextareaState>, Subscription)>,
    key_select: Option<KeySelect>,
    /// Built grids by name, each with the stamp of the answer it shows: a
    /// grid is rebuilt (losing its sort, widths and scroll) only when its
    /// own data changed, not when any other answer arrives.
    grids: HashMap<String, (u64, Entity<SqllyDataTable>)>,
    /// What the Join view shows for `(stage, session stamp)`, copied out of
    /// the session once per change instead of on every frame.
    join_view: Option<(usize, u64, std::rc::Rc<JoinView>)>,
    /// The Evidence view's verdict for `(session stamp, plan stamp, stage)`.
    evidence: Option<CachedEvidence>,
    /// Approval reasons allowed once for the next what-if run, and the one
    /// the last run stopped to ask about.
    what_if_approved: Vec<ApprovalReason>,
    what_if_asks: Option<ApprovalReason>,
    /// A one-line message under the lost-row bar or the what-if row.
    note: Option<text::Msg>,
    show_requests: bool,
    fix_preview: Option<usize>,
    /// The Join and Compare tabs' scroll areas; only tracked for
    /// `SQLLY_DEBUG_SCROLL_TO` (see `crate::debug_scroll`).
    join_scroll: ScrollHandle,
    compare_scroll: ScrollHandle,
}

impl DetectiveUi {
    /// Forget everything derived from results (the connection changed).
    pub(super) fn reset(&mut self) {
        *self = Self::default();
    }
}

/// The Join view's content, copied from the session when it changes.
struct JoinView {
    spec: Result<JoinSpec, text::Msg>,
    /// Requests "Run join checks" sends.
    request_count: usize,
    approval: Option<ApprovalReason>,
    refusal: Option<Refusal>,
    has_answers: bool,
    probes: Vec<(JoinProbeKind, Option<String>)>,
    answers: Vec<Option<ProbeAnswer>>,
    findings: JoinFindings,
    fixes: Vec<JoinFixCandidate>,
}

impl JoinView {
    fn of(session: &JoinSession) -> Self {
        let probes: Vec<(JoinProbeKind, Option<String>)> = session
            .probes()
            .iter()
            .map(|p| (p.kind, p.request.as_ref().ok().cloned()))
            .collect();
        Self {
            spec: session.spec().cloned().map_err(text::join_parse_error),
            request_count: session.request_count(),
            approval: session.needs_approval().cloned(),
            refusal: session.refusal().cloned(),
            has_answers: session.has_answers(),
            answers: (0..probes.len())
                .map(|i| session.answer(i).cloned())
                .collect(),
            probes,
            findings: session.findings(),
            fixes: session.fixes().to_vec(),
        }
    }
}

/// Height of a detective grid's box: the grid's own header and up to eight
/// rows, plus a gutter for its horizontal scrollbar (the grid reserves that
/// strip at the bottom whenever a column overflows, so without the gutter
/// the scrollbar sat on the last row) and the box's 1 px borders.
fn grid_box_height(header_height: f32, row_height: f32, rows: usize) -> f32 {
    header_height
        + row_height * rows.clamp(1, 8) as f32
        + sqlly_datatable::grid::SCROLLBAR_SIZE
        + 2.0
}

/// The what-if key-column picker, with the columns it was built for.
type KeySelect = (Vec<String>, Entity<SelectState<Vec<String>>>, Subscription);

struct LostForm {
    columns: Vec<ResultColumn>,
    select: Entity<SelectState<Vec<String>>>,
    input: Entity<InputState>,
    chosen: Option<String>,
    error: Option<text::Msg>,
    _subscriptions: Vec<Subscription>,
}

/// The stage Rows grid's right-click menu: "Track this row through the
/// pipeline" on cells, the standard header menu on headers.
pub(super) struct TrackRowMenu {
    pub panel: WeakEntity<KqlDebuggerPanel>,
    pub stage: usize,
}

impl ContextMenuProvider for TrackRowMenu {
    fn menu_items(&self, request: &ContextMenuRequest) -> Vec<ContextMenuItem> {
        match request.target {
            ContextMenuTarget::Cell { .. } => vec![ContextMenuItem::action(
                TRACK_ROW,
                localization::text("kql_debugger.lost_row.track_menu"),
            )],
            ContextMenuTarget::ColumnHeader { .. } => {
                ContextMenuItem::standard_column_header_items()
            }
            _ => Vec::new(),
        }
    }

    fn on_action(
        &self,
        action_id: &str,
        request: &ContextMenuRequest,
        _state: &mut sqlly_datatable::GridState,
        cx: &mut gpui::App,
    ) {
        if action_id != TRACK_ROW {
            return;
        }
        let Some(cell) = request.clicked_cell() else {
            return;
        };
        let stage = self.stage;
        if let Some(panel) = self.panel.upgrade() {
            panel.update(cx, |p, cx| {
                p.track_cell(stage, cell.source_row_index, cell.column_index, cx)
            });
        }
    }
}

impl KqlDebuggerPanel {
    // ---- shared ------------------------------------------------------------

    pub(super) fn detail_tabs(&self, stage: usize) -> Vec<DetailTab> {
        let mut tabs = vec![DetailTab::Rows, DetailTab::Schema, DetailTab::Kql];
        if self.model.is_join_stage(stage) {
            tabs.push(DetailTab::Join);
        }
        if self.model.what_if().is_some_and(|w| w.stage() == stage) {
            tabs.push(DetailTab::Compare);
        }
        if self.model.lost_row().is_some() {
            tabs.push(DetailTab::Evidence);
        }
        tabs
    }

    /// Drop UI state whose model session is gone (the stage was deleted or
    /// the caret moved to another statement), so no input entity, key
    /// picker or reserved list height outlives it.
    pub(super) fn sync_detectives(&mut self, cx: &mut Context<Self>) {
        let what_if_stage = self.model.what_if().map(|w| w.stage());
        let orphaned = self
            .detectives
            .what_if_input
            .as_ref()
            .is_some_and(|(stage, _, _)| Some(*stage) != what_if_stage);
        if orphaned {
            self.detectives.what_if_input = None;
            self.detectives.key_select = None;
            self.detectives.what_if_approved.clear();
            self.detectives.what_if_asks = None;
            self.detectives.note = None;
            cx.notify();
        }
        if what_if_stage.is_none() && self.detectives.key_select.is_some() {
            self.detectives.key_select = None;
        }
    }

    /// A detective answer arrived.
    pub(super) fn after_probe(&mut self, gone_before: Option<usize>, cx: &mut Context<Self>) {
        let gone = self.model.lost_row().and_then(|l| l.first_gone());
        if gone.is_some() && gone_before.is_none() {
            self.detail_tab = DetailTab::Evidence;
            self.after_selection(cx);
        }
    }

    /// The grid named `key` for the data stamped `stamp`: reused while the
    /// stamp is unchanged, otherwise built from `data` (called only then)
    /// with the connection's masked columns hidden.
    fn cached_grid(
        &mut self,
        key: &str,
        stamp: u64,
        data: impl FnOnce() -> (Vec<ResultColumn>, Vec<Vec<CellValue>>),
        cx: &mut Context<Self>,
    ) -> Option<Entity<SqllyDataTable>> {
        if let Some((v, grid)) = self.detectives.grids.get(key)
            && *v == stamp
        {
            return Some(grid.clone());
        }
        let (columns, rows) = data();
        let masked = self.masked_columns(&columns);
        let set = crate::tool_dialog::ToolQuerySet { columns, rows }.masked_for_display(&masked);
        let grid = crate::tool_dialog::build_result_grid(&set, cx)?;
        self.detectives
            .grids
            .insert(key.to_string(), (stamp, grid.clone()));
        Some(grid)
    }

    fn grid_box(&self, grid: Entity<SqllyDataTable>, rows: usize, cx: &gpui::App) -> Div {
        let s = Theme::scaled;
        let state = grid.read(cx).state.read(cx);
        let height = grid_box_height(state.header_height, state.row_height, rows);
        div()
            .mx(px(s(12.0)))
            .h(px(height))
            .flex_none()
            .border_1()
            .border_color(Theme::border())
            .child(grid)
    }

    /// Extra stage-list height while the inline what-if editor is open, so
    /// its buttons stay visible without dragging the divider.
    pub(super) fn what_if_row_height(&self) -> f32 {
        // Only while the row is really drawn: the model has the session and
        // the input belongs to its stage.
        let stage = self.model.what_if().map(|w| w.stage());
        let shown = self
            .detectives
            .what_if_input
            .as_ref()
            .is_some_and(|(input_stage, _, _)| Some(*input_stage) == stage);
        if shown { Theme::scaled(150.0) } else { 0.0 }
    }

    /// `info_line` whose text wraps inside the panel width.
    fn wrapped_info(&self, text: impl Into<SharedString>) -> Div {
        self.info_line(
            div()
                .flex_1()
                .min_w_0()
                .whitespace_normal()
                .child(text.into()),
        )
    }

    fn caption(&self, text: String) -> Div {
        let s = Theme::scaled;
        div()
            .px(px(s(12.0)))
            .pt(px(s(8.0)))
            .pb(px(s(2.0)))
            .text_size(self.small_text())
            .text_color(Theme::text_dim())
            .child(text)
    }

    fn section_title(&self, text: String) -> Div {
        let s = Theme::scaled;
        div()
            .px(px(s(12.0)))
            .pt(px(s(10.0)))
            .text_color(Theme::text())
            .child(text)
    }

    fn line(&self, msg: &text::Msg) -> Div {
        let s = Theme::scaled;
        div()
            .px(px(s(12.0)))
            .py(px(s(2.0)))
            .text_size(self.small_text())
            .text_color(Theme::text_dim())
            .child(mono_values_wrapping(msg, Theme::text_dim(), Theme::text()))
    }

    /// `label` (a message with one `{count}` slot) filled with the count in
    /// the Rows tab's wording: "48,210 rows · exact", mono digits only.
    fn count_line(&self, label: &'static str, obs: CountObservation) -> Div {
        let s = Theme::scaled;
        let detail = text::provenance_detail(obs.provenance, obs.rows, PREVIEW_ROWS);
        let mut row = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_baseline()
            .px(px(s(12.0)))
            .py(px(s(2.0)))
            .text_size(self.small_text())
            .text_color(Theme::text_dim());
        for (run, is_value) in split_values(&text::Msg::key(label).with("count", "")) {
            row = row.child(if is_value {
                mono_numbers(&detail, Theme::text())
            } else {
                div().whitespace_normal().child(run)
            });
        }
        row
    }

    fn mono_block(&self, text: &str) -> Div {
        let s = Theme::scaled;
        div()
            .mx(px(s(12.0)))
            .my(px(s(2.0)))
            .p(px(s(6.0)))
            .border_1()
            .border_color(Theme::border())
            .rounded(px(s(4.0)))
            .font_family(Theme::editor_font_family())
            .text_size(px(Theme::editor_font_size()))
            .text_color(Theme::text())
            .whitespace_normal()
            .child(text.to_string())
    }

    /// A KQL block with Copy KQL and, optionally, Open in New Query Tab.
    fn kql_with_actions(
        &self,
        id: (&'static str, usize),
        caption: String,
        kql: &str,
        open: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        let actions = KqlActions {
            copy: (
                (id.0, id.1 * 2).into(),
                localization::text("kql_debugger.detective.copy_kql").into(),
            ),
            open: open.then(|| {
                (
                    (id.0, id.1 * 2 + 1).into(),
                    localization::text("kql_debugger.detective.open_in_new_tab").into(),
                )
            }),
        };
        div()
            .flex()
            .flex_col()
            .child(self.kql_action_buttons(actions, kql, cx))
            .child(self.render_kql_block((id.0, id.1 * 2 + 1_000_000), caption, kql))
    }

    // ---- header ------------------------------------------------------------

    /// The Lost Row Detective's entry point, as a visible button (it was
    /// the only item of a ⋮ menu); hidden when the plan is refused.
    pub(super) fn render_header_actions(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.model.plan().refusal.is_some() {
            return None;
        }
        Some(
            Button::new("kql-debugger-find-lost")
                .icon(IconName::Search)
                .label(localization::text("kql_debugger.lost_row.find_menu"))
                .ghost()
                .small()
                .on_click(cx.listener(|this, _, window, cx| this.open_lost_form(window, cx)))
                .into_any_element(),
        )
    }

    // ---- Lost Row Detective -----------------------------------------------

    /// Columns the key can be picked from: the source stage's result, else
    /// the selected stage's.
    fn key_columns(&self) -> Vec<ResultColumn> {
        let from = |stage: usize| {
            self.model
                .result(stage)
                .filter(|r| r.state.has_rows())
                .map(|r| r.columns.clone())
        };
        from(0)
            .or_else(|| self.model.selected().and_then(from))
            .unwrap_or_default()
    }

    pub(super) fn open_lost_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let columns = self.key_columns();
        let names: Vec<String> = columns.iter().map(|c| c.name.clone()).collect();
        // An `…Id` column is the usual key to follow; start on it.
        let preselected = likely_key_column(&names);
        let select = cx.new(|cx| {
            SelectState::new(
                names.clone(),
                preselected.map(gpui_component::IndexPath::new),
                window,
                cx,
            )
        });
        let input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::localization::input_placeholder(
                window,
                cx,
                "kql_debugger.lost_row.value_placeholder",
            ))
        });
        let subs = vec![
            cx.subscribe_in(
                &select,
                window,
                |this: &mut Self, _, ev: &SelectEvent<Vec<String>>, _, cx| {
                    let SelectEvent::Confirm(value) = ev;
                    if let Some(form) = &mut this.detectives.lost_form {
                        form.chosen = value.clone();
                        form.error = None;
                    }
                    cx.notify();
                },
            ),
            cx.subscribe_in(
                &input,
                window,
                |this: &mut Self, _, ev: &InputEvent, _, cx| {
                    if matches!(ev, InputEvent::PressEnter { .. }) {
                        this.submit_lost_form(cx);
                    }
                },
            ),
        ];
        self.detectives.lost_form = Some(LostForm {
            columns,
            select: select.clone(),
            input: input.clone(),
            chosen: preselected.map(|i| names[i].clone()),
            error: None,
            _subscriptions: subs,
        });
        // The column comes first; with one already picked, the value.
        if preselected.is_some() {
            input.update(cx, |s, cx| s.focus(window, cx));
        } else {
            select.update(cx, |s, cx| s.focus(window, cx));
        }
        cx.notify();
    }

    fn submit_lost_form(&mut self, cx: &mut Context<Self>) {
        let Some(form) = &mut self.detectives.lost_form else {
            return;
        };
        let Some(column) = form
            .chosen
            .as_ref()
            .and_then(|n| form.columns.iter().find(|c| &c.name == n))
            .cloned()
        else {
            form.error = Some(text::Msg::key("kql_debugger.lost_row.pick_column"));
            cx.notify();
            return;
        };
        let raw = form.input.read(cx).value().to_string();
        let Some(value) = typed_literal(&column.data_type, &raw) else {
            form.error = Some(
                text::Msg::key("kql_debugger.lost_row.invalid_value")
                    .with("type", &column.data_type),
            );
            cx.notify();
            return;
        };
        self.start_lost_row(
            KeySpec {
                column: column.name,
                value,
            },
            cx,
        );
    }

    /// "Track this row through the pipeline" on a cell of `stage`'s rows.
    pub(super) fn track_cell(
        &mut self,
        stage: usize,
        row: usize,
        column: usize,
        cx: &mut Context<Self>,
    ) {
        let Some(result) = self.model.result(stage) else {
            return;
        };
        let (Some(col), Some(cell)) = (
            result.columns.get(column),
            result.rows.get(row).and_then(|r| r.get(column)),
        ) else {
            return;
        };
        // A masked cell's value would show in the tracking bar and in every
        // probe's KQL: it cannot be the key.
        if self.masked_columns(&result.columns).contains(&column) {
            self.detectives.note = Some(text::Msg::key("kql_debugger.lost_row.masked_value"));
            cx.notify();
            return;
        }
        match cell_to_literal(&col.data_type, cell) {
            Some(value) => {
                let key = KeySpec {
                    column: col.name.clone(),
                    value,
                };
                self.start_lost_row(key, cx);
            }
            None => {
                self.detectives.note = Some(text::Msg::key("kql_debugger.lost_row.null_value"));
                cx.notify();
            }
        }
    }

    fn start_lost_row(&mut self, key: KeySpec, cx: &mut Context<Self>) {
        if self.model.is_busy() || !self.connected() {
            return;
        }
        self.detectives.lost_form = None;
        self.detectives.note = None;
        self.model.start_lost_row(key);
        self.pump(cx);
        cx.notify();
    }

    pub(super) fn render_lost_row_bar(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let s = Theme::scaled;
        if let Some(form) = &self.detectives.lost_form {
            let has_columns = !form.columns.is_empty();
            let mut row = div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(s(6.0)))
                .px(px(s(12.0)))
                .py(px(s(6.0)))
                .border_t_1()
                .border_color(Theme::border())
                .child(div().child(localization::text("kql_debugger.lost_row.form_title")));
            if has_columns {
                row = row
                    .child(
                        div()
                            .w(px(s(130.0)))
                            .child(Select::new(&form.select).small().placeholder(
                                localization::text("kql_debugger.lost_row.column_placeholder"),
                            )),
                    )
                    .child(
                        div().flex_1().min_w(px(s(100.0))).child(
                            Input::new(&form.input)
                                .small()
                                .font_family(Theme::editor_font_family()),
                        ),
                    )
                    .child(
                        Button::new("kql-lost-find")
                            .label(localization::text("kql_debugger.lost_row.find"))
                            .outline()
                            .small()
                            .disabled(self.model.is_busy() || !self.connected())
                            .on_click(cx.listener(|this, _, _, cx| this.submit_lost_form(cx))),
                    );
            }
            row = row.child(
                Button::new("kql-lost-cancel")
                    .label(localization::text("kql_debugger.lost_row.cancel"))
                    .ghost()
                    .small()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.detectives.lost_form = None;
                        cx.notify();
                    })),
            );
            let hint = if has_columns {
                form.error.clone().map(|e| e.render())
            } else {
                Some(localization::text("kql_debugger.lost_row.no_columns"))
            };
            // What Find will send, before it is pressed.
            let probe = form
                .chosen
                .as_deref()
                .map(|c| probe_kql(&format!("{c} == …")));
            return Some(
                div()
                    .flex()
                    .flex_col()
                    .child(row)
                    .children(hint.map(|h| self.wrapped_info(h)))
                    .when(has_columns, |d| d.child(self.probe_hint(probe)))
                    .into_any_element(),
            );
        }
        let note = self.detectives.note.clone();
        let Some(session) = self.model.lost_row() else {
            return note.map(|n| self.wrapped_info(n.render()).into_any_element());
        };
        let key = format!(
            "{} == {}",
            session.key().column,
            literal_display(&session.key().value)
        );
        let (done, total) = session.progress();
        let busy = self.model.is_busy();
        let stale = self.model.lost_row_stale();
        let gone = session.first_gone();
        let more = session.has_more() && !stale;
        let approval = session.needs_approval() && !stale;
        let summary = match gone {
            Some(g) => text::Msg::key("kql_debugger.lost_row.gone_at").with("stage", g + 1),
            None if !more && !approval && done == total && total > 0 => {
                text::Msg::key("kql_debugger.lost_row.never_gone")
            }
            None => text::Msg::key("kql_debugger.lost_row.progress")
                .with("done", done)
                .with("total", total),
        };
        let bar = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(s(6.0)))
            .px(px(s(12.0)))
            .py(px(s(5.0)))
            .border_t_1()
            .border_color(Theme::border())
            .child(
                Icon::new(IconName::Search)
                    .size(px(Theme::inline_icon_size()))
                    .text_color(Theme::text_dim()),
            )
            .child(div().child(localization::text("kql_debugger.lost_row.tracking")))
            .child(
                div()
                    .min_w_0()
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .font_family(Theme::editor_font_family())
                    .child(key.clone()),
            )
            .child(
                div()
                    .text_size(self.small_text())
                    .text_color(Theme::text_dim())
                    .child(mono_numbers(&summary, Theme::text())),
            )
            .when(stale, |d| {
                d.child(
                    div()
                        .text_size(self.small_text())
                        .text_color(Theme::text_dim())
                        .child(edited_since_run_text()),
                )
            })
            .child(div().flex_1())
            .when(more, |d| {
                d.child(
                    Button::new("kql-lost-more")
                        .label(localization::text("kql_debugger.lost_row.check_more"))
                        .outline()
                        .small()
                        .disabled(busy || !self.connected())
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.model.continue_lost_row();
                            this.pump(cx);
                        })),
                )
            })
            .when(approval, |d| {
                d.child(
                    Button::new("kql-lost-allow")
                        .label(localization::text("kql_debugger.lost_row.allow_once"))
                        .outline()
                        .small()
                        .disabled(busy || !self.connected())
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.model.approve_lost_row();
                            this.pump(cx);
                        })),
                )
            })
            .child(
                Button::new("kql-lost-end")
                    .label(localization::text("kql_debugger.lost_row.end"))
                    .ghost()
                    .small()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.model.end_lost_row();
                        if this.detail_tab == DetailTab::Evidence {
                            this.detail_tab = DetailTab::Rows;
                        }
                        cx.notify();
                    })),
            );
        Some(
            div()
                .flex()
                .flex_col()
                .child(bar)
                .child(self.probe_hint(Some(probe_kql(&key))))
                .into_any_element(),
        )
    }

    /// What a lost-row hunt sends: up to one run's worth of probes, one at
    /// a time, each `probe` (KQL, in mono) or a generic one before a column
    /// is chosen.
    fn probe_hint(&self, probe: Option<String>) -> Div {
        let probe = probe.unwrap_or_else(|| {
            probe_kql(&localization::text(
                "kql_debugger.lost_row.probe_placeholder",
            ))
        });
        self.line(
            &text::Msg::key("kql_debugger.lost_row.probe_hint")
                .with("max", PROBES_PER_RUN)
                .with("probe", probe),
        )
    }

    pub(super) fn render_presence_cell(&self, index: usize, selected: bool) -> Option<AnyElement> {
        let s = Theme::scaled;
        let presence = self.model.lost_row()?.presence(index)?;
        let running = self.model.running_probe() == Some(ProbeTarget::LostRow { stage: index });
        let fg = |c: Hsla| Theme::selection_fg(selected, c);
        let glyph = if running {
            status_icon(RowStatus::Running)
        } else {
            presence_icon(presence.kind())
        };
        Some(
            div()
                .flex_none()
                .w(px(s(92.0)))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(s(4.0)))
                .text_size(self.small_text())
                .text_color(fg(Theme::text_dim()))
                .child(glyph)
                .child(text::presence_word(presence.kind()).render())
                .into_any_element(),
        )
    }

    /// The Evidence view's verdict for `stage`, worked out when the session
    /// or the plan changes rather than on every frame.
    fn evidence_for(&mut self, stage: usize) -> Option<std::rc::Rc<Evidence>> {
        let session = self.model.lost_row()?;
        if session.first_gone() != Some(stage) {
            return None;
        }
        let key = (session.stamp(), self.model.plan_stamp(), stage);
        if let Some((cached, evidence)) = &self.detectives.evidence
            && *cached == key
        {
            return evidence.clone();
        }
        let evidence = session
            .evidence(self.model.plan(), self.model.src())
            .map(std::rc::Rc::new);
        self.detectives.evidence = Some((key, evidence.clone()));
        evidence
    }

    pub(super) fn render_evidence_tab(
        &mut self,
        stage: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let s = Theme::scaled;
        let evidence = self.evidence_for(stage);
        let Some(session) = self.model.lost_row() else {
            return self.empty_detail().into_any_element();
        };
        let mut col = div()
            .id("kql-debugger-evidence")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .pb(px(s(8.0)));
        if let Some(presence) = session.presence(stage) {
            col = col.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(s(6.0)))
                    .px(px(s(12.0)))
                    .pt(px(s(6.0)))
                    .child(presence_icon(presence.kind()))
                    .child(text::presence_word(presence.kind()).render()),
            );
            col = col.child(self.line(&text::presence_detail(presence)));
        }
        if let Some(evidence) = evidence.as_deref() {
            col = col.child(self.section_title(localization::text("kql_debugger.evidence.title")));
            col = col.child(self.line(&text::evidence(evidence)));
            match &evidence {
                Evidence::Filter {
                    predicate,
                    verdict,
                    last_present,
                } => {
                    col = col
                        .child(self.caption(localization::text("kql_debugger.evidence.predicate")))
                        .child(self.mono_block(predicate));
                    if let FilterVerdict::Fails { conjunct, reason } = verdict {
                        if let Some(part) = predicate.get(conjunct.0..conjunct.1)
                            && part.trim() != predicate.trim()
                        {
                            col = col
                                .child(self.caption(localization::text(
                                    "kql_debugger.evidence.failing_part",
                                )))
                                .child(self.mono_block(part));
                        }
                        let masked = |columns: &[ResultColumn], at: usize| {
                            self.masked_columns(columns).contains(&at)
                        };
                        if let Some(seen) = seen_value(session, *last_present, reason, masked) {
                            col = col
                                .child(self.caption(localization::format(
                                    "kql_debugger.evidence.seen_at",
                                    &[("stage", last_present + 1)],
                                )))
                                .child(self.mono_block(&seen));
                        }
                        // The fix the sentence names, one click away: it
                        // opens Try a Change with the rewritten stage.
                        let failing = predicate.get(conjunct.0..conjunct.1).unwrap_or(predicate);
                        let stage_text = self.model.stage_text(stage).to_string();
                        if let Some((operator, fixed)) = suggested_fix(failing, reason)
                            && stage_text.contains(failing)
                        {
                            let candidate = stage_text.replacen(failing, &fixed, 1);
                            col = col.child(
                                div().px(px(s(12.0))).pt(px(s(6.0))).child(
                                    Button::new("kql-evidence-try-fix")
                                        .label(localization::format(
                                            "kql_debugger.evidence.try_fix",
                                            &[("operator", operator)],
                                        ))
                                        .outline()
                                        .small()
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.open_what_if_with(
                                                stage,
                                                Some(&candidate),
                                                window,
                                                cx,
                                            );
                                        })),
                                ),
                            );
                        }
                    }
                }
                Evidence::FilterWithoutRow { predicate } => {
                    col = col
                        .child(self.caption(localization::text("kql_debugger.evidence.predicate")))
                        .child(self.mono_block(predicate));
                }
                Evidence::Join { stage_text } => {
                    col = col.child(self.mono_block(stage_text)).child(
                        div().px(px(s(12.0))).pt(px(s(4.0))).child(
                            Button::new("kql-evidence-join")
                                .label(localization::text("kql_debugger.evidence.open_join"))
                                .outline()
                                .small()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.detail_tab = DetailTab::Join;
                                    cx.notify();
                                })),
                        ),
                    );
                }
                Evidence::Operator { stage_text } => {
                    col = col.child(self.mono_block(stage_text));
                }
                Evidence::NotInSource => {}
            }
        }
        if let Some(request) = session.request(stage).map(str::to_string) {
            col = col.child(self.kql_with_actions(
                ("kql-lost-probe", stage),
                localization::text("kql_debugger.lost_row.probe_caption"),
                &request,
                false,
                cx,
            ));
        }
        col.into_any_element()
    }

    // ---- Join Detective ----------------------------------------------------

    /// The Join view's content for `stage`: read from the model (which
    /// built the session when the stage was selected) and copied only when
    /// the session changed.
    fn join_view(&mut self, stage: usize) -> Option<std::rc::Rc<JoinView>> {
        let session = self.model.join(stage)?;
        let stamp = session.stamp();
        if let Some((s, v, view)) = &self.detectives.join_view
            && (*s, *v) == (stage, stamp)
        {
            return Some(view.clone());
        }
        let view = std::rc::Rc::new(JoinView::of(session));
        self.detectives.join_view = Some((stage, stamp, view.clone()));
        Some(view)
    }

    pub(super) fn render_join_tab(&mut self, stage: usize, cx: &mut Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        let Some(view) = self.join_view(stage) else {
            return self.empty_detail().into_any_element();
        };
        let mut col = div()
            .id("kql-debugger-join")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .when(crate::debug_scroll::wants("join-fixes"), |d| {
                d.track_scroll(&self.detectives.join_scroll)
            })
            .pb(px(s(8.0)));
        let spec = match &view.spec {
            Ok(spec) => spec,
            Err(message) => return col.child(self.line(message)).into_any_element(),
        };
        col = col
            .children(self.join_summary_lines(spec))
            .children(self.join_run_controls(stage, &view, cx));
        if self.model.join_stale(stage) && view.has_answers {
            col = col.child(self.wrapped_info(edited_since_run_text()));
        }
        if view.has_answers {
            col = col
                .children(self.join_count_lines(&view.findings))
                .children(self.join_key_lines(&view.findings))
                .children(self.join_answer_grids(stage, &view, cx));
        }
        col.children(self.join_fix_previews(&view.fixes, cx))
            .children(self.join_request_list(&view.probes, cx))
            .into_any_element()
    }

    /// Kind as written and as applied, then the keys.
    fn join_summary_lines(&self, spec: &JoinSpec) -> Vec<Div> {
        let written = match spec.written_kind {
            Some(k) => text::Msg::key("kql_debugger.join.kind_written").with("kind", k.keyword()),
            None => text::Msg::key("kql_debugger.join.kind_not_written"),
        };
        let applied = text::Msg::key("kql_debugger.join.kind_applied")
            .with("kind", spec.effective_kind.keyword());
        let keys = spec
            .keys
            .iter()
            .map(|k| {
                if k.left == k.right {
                    k.left.clone()
                } else {
                    format!("$left.{} == $right.{}", k.left, k.right)
                }
            })
            .collect::<Vec<_>>()
            .join(", ");
        let mut lines = vec![self.line(&written), self.line(&applied)];
        lines.extend(
            text::kind_explanation(spec.operator, spec.effective_kind).map(|m| self.line(&m)),
        );
        lines.push(self.line(&text::Msg::key("kql_debugger.join.keys").with("keys", keys)));
        lines
    }

    /// Run / Allow once, the refusal, and what the button costs.
    fn join_run_controls(&self, stage: usize, view: &JoinView, cx: &mut Context<Self>) -> Vec<Div> {
        let s = Theme::scaled;
        let busy = self.model.is_busy();
        let connected = self.connected();
        let mut out = Vec::new();
        let mut actions = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(s(8.0)))
            .px(px(s(12.0)))
            .pt(px(s(8.0)));
        if view.refusal.is_none() {
            actions = actions.child(
                Button::new("kql-join-run")
                    .label(localization::format(
                        "kql_debugger.join.run_checks",
                        &[("count", view.request_count)],
                    ))
                    .outline()
                    .small()
                    .disabled(busy || !connected || view.request_count == 0)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.model.run_join_checks(stage, false);
                        this.pump(cx);
                    })),
            );
        }
        if let Some(reason) = &view.approval {
            actions = actions.child(
                Button::new("kql-join-allow")
                    .label(localization::text("kql_debugger.join.allow_once"))
                    .outline()
                    .small()
                    .disabled(busy || !connected)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.model.run_join_checks(stage, true);
                        this.pump(cx);
                    })),
            );
            out.push(self.line(&text::approval_reason(reason)));
        }
        out.push(actions);
        if let Some(r) = &view.refusal {
            out.push(self.line(&text::request_refusal(r)));
        }
        // Say what the button costs: the exact counts can scan whole inputs.
        let exact_counts = view
            .probes
            .iter()
            .filter(|(kind, request)| {
                request.is_some()
                    && matches!(
                        kind,
                        JoinProbeKind::RowCount(_) | JoinProbeKind::JoinedRowCount
                    )
            })
            .count();
        out.push(self.wrapped_info(localization::format(
            "kql_debugger.join.budget_hint_counts",
            &[("counts", exact_counts)],
        )));
        out
    }

    /// The three exact counts and whether the join multiplied rows.
    fn join_count_lines(&self, findings: &JoinFindings) -> Vec<Div> {
        let count_line = |key: &'static str, missing: &'static str, v: Option<u64>| match v {
            Some(n) => text::Msg::key(key).with("count", crate::license::format_thousands(n)),
            None => text::Msg::key(missing),
        };
        let multiplication = match findings.multiplication {
            Some(JoinMultiplication::Exact {
                left,
                joined,
                ratio_to_left,
                multiplied: true,
                ..
            }) => text::Msg::key("kql_debugger.join.multiplied")
                .with("joined", crate::license::format_thousands(joined))
                .with("left", crate::license::format_thousands(left))
                .with("ratio", format_ratio(ratio_to_left)),
            Some(JoinMultiplication::Exact { .. }) => {
                text::Msg::key("kql_debugger.join.not_multiplied")
            }
            _ => text::Msg::key("kql_debugger.join.multiplication_unavailable"),
        };
        vec![
            self.section_title(localization::text("kql_debugger.join.counts_title")),
            self.line(&count_line(
                "kql_debugger.join.left_rows",
                "kql_debugger.join.left_rows_unavailable",
                findings.left_rows,
            )),
            self.line(&count_line(
                "kql_debugger.join.right_rows",
                "kql_debugger.join.right_rows_unavailable",
                findings.right_rows,
            )),
            self.line(&count_line(
                "kql_debugger.join.joined_rows",
                "kql_debugger.join.joined_rows_unavailable",
                findings.joined_rows,
            )),
            self.line(&multiplication),
        ]
    }

    /// Null / empty keys and case-variant keys, per side.
    fn join_key_lines(&self, findings: &JoinFindings) -> Vec<Div> {
        let mut out = vec![self.section_title(localization::text("kql_debugger.join.keys_title"))];
        for side in [JoinSide::Left, JoinSide::Right] {
            let i = side_index(side);
            let (ne_key, case_key) = match side {
                JoinSide::Left => (
                    "kql_debugger.join.null_empty_left",
                    "kql_debugger.join.case_left",
                ),
                JoinSide::Right => (
                    "kql_debugger.join.null_empty_right",
                    "kql_debugger.join.case_right",
                ),
            };
            if let Some(ne) = findings.null_or_empty[i] {
                let msg = text::Msg::key(ne_key)
                    .with("count", crate::license::format_thousands(ne.null_or_empty))
                    .with("rows", crate::license::format_thousands(ne.rows));
                out.push(self.line(&msg));
            }
            if let Some(n) = findings.case_variant_keys[i] {
                out.push(self.line(&text::Msg::key(case_key).with("count", n)));
            }
        }
        out
    }

    /// Failed probes as lines; key-frequency and unmatched samples as grids,
    /// each keyed on its own answer.
    fn join_answer_grids(
        &mut self,
        stage: usize,
        view: &JoinView,
        cx: &mut Context<Self>,
    ) -> Vec<Div> {
        let mut out = Vec::new();
        for (i, (kind, _)) in view.probes.iter().enumerate() {
            let Some(answer) = view.answers.get(i).and_then(Option::as_ref) else {
                continue;
            };
            match &answer.state {
                RunState::Failed(f) => {
                    let msg = text::Msg::key("kql_debugger.join.probe_failed")
                        .with("probe", text::probe_kind(*kind).render())
                        .with("reason", text::failure(f).render());
                    out.push(self.line(&msg));
                    continue;
                }
                RunState::Canceled { .. } => continue,
                _ => {}
            }
            let caption = match kind {
                JoinProbeKind::KeyFrequency(JoinSide::Left) => "kql_debugger.join.frequency_left",
                JoinProbeKind::KeyFrequency(JoinSide::Right) => "kql_debugger.join.frequency_right",
                JoinProbeKind::UnmatchedSample(JoinSide::Left) => {
                    "kql_debugger.join.unmatched_left"
                }
                JoinProbeKind::UnmatchedSample(JoinSide::Right) => {
                    "kql_debugger.join.unmatched_right"
                }
                _ => continue,
            };
            out.push(self.caption(localization::text(caption)));
            if answer.rows.is_empty() {
                out.push(self.line(&text::Msg::key("kql_debugger.join.none_found")));
                continue;
            }
            let grid = self.cached_grid(
                &format!("join-{stage}-{i}"),
                answer.stamp,
                || (answer.columns.clone(), answer.rows.clone()),
                cx,
            );
            if let Some(grid) = grid {
                out.push(self.grid_box(grid, answer.rows.len(), cx));
            }
        }
        out
    }

    /// Candidate fixes: previews only.
    fn join_fix_previews(&self, fixes: &[JoinFixCandidate], cx: &mut Context<Self>) -> Vec<Div> {
        let s = Theme::scaled;
        if fixes.is_empty() {
            return Vec::new();
        }
        let busy = self.model.is_busy();
        let mut out = vec![
            self.section_title(localization::text("kql_debugger.join.fixes_title"))
                .relative()
                .children(crate::debug_scroll::marker_while_busy(
                    "join-fixes",
                    &self.detectives.join_scroll,
                    busy,
                )),
            self.line(&text::Msg::key("kql_debugger.join.fixes_hint")),
        ];
        for (i, fix) in fixes.iter().enumerate() {
            let open = self.detectives.fix_preview == Some(i);
            out.push(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap(px(s(8.0)))
                    .px(px(s(12.0)))
                    .pt(px(s(6.0)))
                    .child(div().child(text::fix_title(&fix.fix).render()))
                    .child(
                        div()
                            .text_size(self.small_text())
                            .text_color(Theme::text_dim())
                            .child(localization::text(if fix.changes_semantics {
                                "kql_debugger.join.changes_results"
                            } else {
                                "kql_debugger.join.keeps_results"
                            })),
                    )
                    .child(div().flex_1())
                    .child(
                        Button::new(("kql-join-fix-preview", i))
                            .label(localization::text(if open {
                                "kql_debugger.join.hide_preview"
                            } else {
                                "kql_debugger.join.preview"
                            }))
                            .ghost()
                            .small()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.detectives.fix_preview = (!open).then_some(i);
                                cx.notify();
                            })),
                    ),
            );
            if open {
                out.push(self.kql_with_actions(
                    ("kql-join-fix", i),
                    localization::text("kql_debugger.join.fix_caption"),
                    &fix.statement,
                    true,
                    cx,
                ));
            }
        }
        out
    }

    /// The probe set as KQL, behind a toggle.
    fn join_request_list(
        &self,
        probes: &[(JoinProbeKind, Option<String>)],
        cx: &mut Context<Self>,
    ) -> Vec<Div> {
        let s = Theme::scaled;
        let shown = self.detectives.show_requests;
        let mut out = vec![
            div().px(px(s(12.0))).pt(px(s(10.0))).child(
                Button::new("kql-join-requests")
                    .label(if shown {
                        localization::text("kql_debugger.join.hide_requests")
                    } else {
                        localization::format(
                            "kql_debugger.join.show_requests",
                            &[("count", probes.iter().filter(|p| p.1.is_some()).count())],
                        )
                    })
                    .ghost()
                    .small()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.detectives.show_requests = !shown;
                        cx.notify();
                    })),
            ),
        ];
        if shown {
            for (i, (kind, request)) in probes.iter().enumerate() {
                if let Some(request) = request {
                    out.push(self.kql_with_actions(
                        ("kql-join-probe", i),
                        text::probe_kind(*kind).render(),
                        request,
                        false,
                        cx,
                    ));
                }
            }
        }
        out
    }

    // ---- What-if -----------------------------------------------------------

    pub(super) fn render_try_change_button(
        &self,
        stage: usize,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        // Nothing to compare against before the stage has run.
        if self.model.what_if().is_some_and(|w| w.stage() == stage)
            || self.model.result(stage).is_none()
        {
            return None;
        }
        Some(
            Button::new("kql-what-if-open")
                .label(localization::text("kql_debugger.what_if.try_change"))
                .ghost()
                .small()
                .on_click(
                    cx.listener(move |this, _, window, cx| this.open_what_if(stage, window, cx)),
                )
                .into_any_element(),
        )
    }

    fn open_what_if(&mut self, stage: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.open_what_if_with(stage, None, window, cx);
    }

    fn open_what_if_with(
        &mut self,
        stage: usize,
        candidate: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.model.start_what_if(stage);
        if let Some(c) = candidate {
            self.model.set_what_if_candidate(c);
        }
        let Some(seed) = self.model.what_if().map(|w| w.candidate().to_string()) else {
            return;
        };
        let input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .soft_wrap(true)
                .default_value(seed)
        });
        self.highlight_what_if(&input, cx);
        let sub = cx.subscribe_in(
            &input,
            window,
            |this: &mut Self, input, ev: &InputEvent, _, cx| {
                if let InputEvent::Change = ev {
                    let text = input.read(cx).value().to_string();
                    this.model.set_what_if_candidate(&text);
                    this.highlight_what_if(input, cx);
                    cx.notify();
                }
            },
        );
        input.update(cx, |s, cx| s.focus(window, cx));
        self.detectives.what_if_input = Some((stage, input, sub));
        self.detectives.key_select = None;
        self.detectives.note = None;
        self.detectives.what_if_approved.clear();
        self.detectives.what_if_asks = None;
        cx.notify();
    }

    /// Colour the candidate stage with the editor's KQL highlighting, so the
    /// what-if input reads like every other KQL surface in the panel.
    fn highlight_what_if(&self, input: &Entity<TextareaState>, cx: &mut Context<Self>) {
        let bold = self.editor.read(cx).syntax_bold();
        input.update(cx, |state, cx| {
            let decorations = crate::editor::kql::text_decorations(&state.value(), &bold);
            state.set_decorations(decorations, cx);
        });
    }

    /// Run the comparison. Nothing is approved by a plain Run: a stage (the
    /// original or the edited one) that reads external data or another
    /// cluster stops here and is asked about by name.
    fn run_what_if(&mut self, cx: &mut Context<Self>) {
        self.detectives.what_if_approved.clear();
        self.send_what_if(cx);
    }

    /// "Allow once" for the reason the last run asked about, then run again;
    /// a second, different reason is asked about in turn.
    fn allow_what_if_once(&mut self, cx: &mut Context<Self>) {
        if let Some(reason) = self.detectives.what_if_asks.take()
            && !self.detectives.what_if_approved.contains(&reason)
        {
            self.detectives.what_if_approved.push(reason);
        }
        self.send_what_if(cx);
    }

    fn send_what_if(&mut self, cx: &mut Context<Self>) {
        let approved = std::mem::take(&mut self.detectives.what_if_approved);
        let result = self
            .model
            .run_what_if(&approved, || anchor_iso(chrono::Utc::now()));
        self.detectives.what_if_asks = None;
        self.detectives.note = match result {
            Ok(()) => None,
            Err(WhatIfError::NeedsApproval(reason)) => {
                // Keep what was allowed so far for the next press of Allow
                // once; a plain Run starts over.
                self.detectives.what_if_approved = approved;
                self.detectives.what_if_asks = Some(reason.clone());
                Some(text::approval_reason(&reason))
            }
            Err(e) => Some(text::what_if_error(&e)),
        };
        self.detail_tab = DetailTab::Compare;
        self.detectives.key_select = None;
        self.pump(cx);
        cx.notify();
    }

    fn close_what_if(&mut self, cx: &mut Context<Self>) {
        self.model.discard_what_if();
        self.detectives.what_if_input = None;
        self.detectives.key_select = None;
        self.detectives.note = None;
        self.detectives.what_if_approved.clear();
        self.detectives.what_if_asks = None;
        if self.detail_tab == DetailTab::Compare {
            self.detail_tab = DetailTab::Rows;
        }
        cx.notify();
    }

    fn apply_what_if(&mut self, cx: &mut Context<Self>) {
        match self.model.apply_what_if() {
            Ok(text) => {
                self.detectives.what_if_input = None;
                self.detectives.key_select = None;
                self.detectives.note = None;
                if self.detail_tab == DetailTab::Compare {
                    self.detail_tab = DetailTab::Rows;
                }
                cx.emit(KqlDebuggerEvent::ReplaceQuery(text));
            }
            Err(e) => self.detectives.note = Some(text::apply_error(&e)),
        }
        cx.notify();
    }

    pub(super) fn render_what_if_row(
        &self,
        stage: usize,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let s = Theme::scaled;
        let (input_stage, input, _) = self.detectives.what_if_input.as_ref()?;
        if *input_stage != stage {
            return None;
        }
        let busy = self.model.is_busy();
        // Apply only after a comparison: never write an untested change.
        let can_apply = self.model.what_if().is_some_and(|w| {
            w.has_answers() && w.candidate().trim() != w.original_stage_text().trim()
        });
        let note = self.detectives.note.clone();
        let asks_approval = self.detectives.what_if_asks.is_some();
        Some(
            div()
                .flex()
                .flex_col()
                .gap(px(s(4.0)))
                .pl(px(stage_text_inset()))
                .pr(px(s(10.0)))
                .py(px(s(6.0)))
                .border_b_1()
                .border_color(Theme::border())
                .child(
                    div()
                        .text_size(self.small_text())
                        .text_color(Theme::text_dim())
                        .child(localization::text("kql_debugger.what_if.editor_caption")),
                )
                .child(
                    Textarea::new(input)
                        .font_family(Theme::editor_font_family())
                        .h(px(s(64.0))),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .gap(px(s(6.0)))
                        .child(
                            Button::new("kql-what-if-run")
                                .label(localization::text("kql_debugger.what_if.run"))
                                .outline()
                                .small()
                                .disabled(busy || !self.connected())
                                .on_click(cx.listener(|this, _, _, cx| this.run_what_if(cx))),
                        )
                        .when(asks_approval, |d| {
                            d.child(
                                Button::new("kql-what-if-allow")
                                    .label(localization::text("kql_debugger.what_if.allow_once"))
                                    .outline()
                                    .small()
                                    .disabled(busy || !self.connected())
                                    .on_click(
                                        cx.listener(|this, _, _, cx| this.allow_what_if_once(cx)),
                                    ),
                            )
                        })
                        .child(
                            Button::new("kql-what-if-apply")
                                .label(localization::text("kql_debugger.what_if.apply"))
                                .outline()
                                .small()
                                .disabled(busy || !can_apply)
                                .app_tooltip_text(localization::text(
                                    "kql_debugger.what_if.apply_tooltip",
                                ))
                                .on_click(cx.listener(|this, _, _, cx| this.apply_what_if(cx))),
                        )
                        .child(
                            Button::new("kql-what-if-discard")
                                .label(localization::text("kql_debugger.what_if.discard"))
                                .ghost()
                                .small()
                                .on_click(cx.listener(|this, _, _, cx| this.close_what_if(cx))),
                        ),
                )
                .children(note.map(|n| {
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(s(6.0)))
                        .text_size(self.small_text())
                        .text_color(Theme::text_dim())
                        .child(status_icon(RowStatus::Warning))
                        .child(n.render())
                }))
                .into_any_element(),
        )
    }

    pub(super) fn render_compare_tab(
        &mut self,
        stage: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let s = Theme::scaled;
        let Some(w) = self.model.what_if().filter(|w| w.stage() == stage) else {
            return self.empty_detail().into_any_element();
        };
        let mut col = div()
            .id("kql-debugger-compare")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .when(crate::debug_scroll::wants("try-change-diff"), |d| {
                d.track_scroll(&self.detectives.compare_scroll)
            })
            .pb(px(s(8.0)));
        if !w.has_answers() {
            return col
                .child(self.wrapped_info(localization::text("kql_debugger.what_if.empty")))
                .into_any_element();
        }
        if self.model.what_if_stale() {
            col = col.child(self.wrapped_info(edited_since_run_text()));
        }
        col = col
            .children(self.compare_count_lines(w))
            .children(self.compare_schema_lines(w));
        if w.comparison().is_some() {
            col = col.children(self.compare_row_diff(cx));
        }
        // The paired requests.
        let requests = self.model.what_if().map_or(&[][..], |w| w.requests());
        for (i, (slot, request)) in requests.iter().enumerate() {
            col = col.child(self.kql_with_actions(
                ("kql-what-if-request", i),
                localization::text(match slot.side {
                    Side::Original => "kql_debugger.what_if.original_request",
                    Side::Candidate => "kql_debugger.what_if.candidate_request",
                }),
                request,
                false,
                cx,
            ));
        }
        col.into_any_element()
    }

    /// Counts with provenance, worded like the Rows tab, and each side's
    /// failure.
    fn compare_count_lines(&self, w: &crate::kql_debugger::what_if::WhatIfSession) -> Vec<Div> {
        let count_or_pending = |label: &'static str, obs: Option<CountObservation>| match obs {
            Some(o) => self.count_line(label, o),
            None => self.line(&text::Msg::key(label).with(
                "count",
                localization::text("kql_debugger.what_if.not_run_yet"),
            )),
        };
        let a = w.answer(Side::Original).count();
        let b = w.answer(Side::Candidate).count();
        let mut out = vec![
            self.section_title(localization::text("kql_debugger.what_if.rows_title")),
            count_or_pending("kql_debugger.what_if.original_count", a),
            count_or_pending("kql_debugger.what_if.candidate_count", b),
        ];
        if let Some(ratio) = sqlly_lang::kql::debug_plan::count_change(a, b) {
            let msg = text::Msg::key("kql_debugger.what_if.count_change")
                .with("change", format_change(ratio));
            out.push(self.line(&msg));
        }
        for side in [Side::Original, Side::Candidate] {
            if let Some(RunState::Failed(f)) = &w.answer(side).state {
                let msg = text::Msg::key(match side {
                    Side::Original => "kql_debugger.what_if.original_failed",
                    Side::Candidate => "kql_debugger.what_if.candidate_failed",
                })
                .with("reason", text::failure(f).render());
                out.push(self.line(&msg));
            }
        }
        out
    }

    /// Columns the candidate adds, removes or retypes.
    fn compare_schema_lines(&self, w: &crate::kql_debugger::what_if::WhatIfSession) -> Vec<Div> {
        let Some(changes) = w.schema_diff() else {
            return Vec::new();
        };
        let mut out =
            vec![self.section_title(localization::text("kql_debugger.what_if.columns_title"))];
        let before = out.len();
        for change in changes {
            let msg = match change {
                ColumnChange::Added { name, ty } => {
                    text::Msg::key("kql_debugger.what_if.column_added")
                        .with("name", name)
                        .with("type", ty)
                }
                ColumnChange::Removed { name, ty } => {
                    text::Msg::key("kql_debugger.what_if.column_removed")
                        .with("name", name)
                        .with("type", ty)
                }
                ColumnChange::TypeChanged { name, from, to } => {
                    text::Msg::key("kql_debugger.what_if.column_retyped")
                        .with("name", name)
                        .with("from", from)
                        .with("to", to)
                }
                ColumnChange::Unchanged { .. } => continue,
            };
            out.push(self.line(&msg));
        }
        if out.len() == before {
            out.push(self.line(&text::Msg::key("kql_debugger.what_if.same_columns")));
        }
        out
    }

    /// The key picker, the diff summary and the row differences grid. The
    /// comparison is the session's own (rebuilt when an answer or the keys
    /// change); its grid rows are only laid out when that happens.
    fn compare_row_diff(&mut self, cx: &mut Context<Self>) -> Vec<Div> {
        let Some(w) = self.model.what_if() else {
            return Vec::new();
        };
        let Some(c) = w.comparison() else {
            return Vec::new();
        };
        let stamp = w.version();
        let shared = w.shared_columns();
        let keys = w.key_columns().to_vec();
        let mut out = vec![
            self.section_title(localization::text("kql_debugger.what_if.diff_title"))
                .relative()
                .children(crate::debug_scroll::marker(
                    "try-change-diff",
                    &self.detectives.compare_scroll,
                )),
        ];
        out.push(self.compare_key_row(shared, &keys, cx));
        let d = &c.diff;
        let summary = text::Msg::key("kql_debugger.what_if.diff_summary")
            .with("added", d.added_count)
            .with("removed", d.removed_count)
            .with("changed", d.changed_count)
            .with("unchanged", d.unchanged_count);
        out.push(self.line(&summary));
        if c.sampled {
            let msg =
                text::Msg::key("kql_debugger.what_if.sampled_note").with("rows", PREVIEW_ROWS);
            out.push(self.line(&msg));
        }
        if d.truncated {
            let msg = text::Msg::key("kql_debugger.what_if.truncated_note")
                .with("cap", sqlly_lang::kql::what_if::DEFAULT_DIFF_CAP);
            out.push(self.line(&msg));
        }
        if d.added_count + d.removed_count + d.changed_count == 0 {
            out.push(self.line(&text::Msg::key("kql_debugger.what_if.no_differences")));
            return out;
        }
        let shown_rows = d.added.len() + d.removed.len() + 2 * d.changed.len();
        // Only when the comparison changed is it copied out and laid out as
        // grid rows; every other frame reuses the grid built from it.
        let fresh = match self.detectives.grids.get("what-if-diff") {
            Some((built, _)) if *built == stamp => None,
            _ => Some(c.clone()),
        };
        let grid = self.cached_grid(
            "what-if-diff",
            stamp,
            || fresh.as_ref().map(diff_grid).unwrap_or_default(),
            cx,
        );
        if let Some(grid) = grid {
            out.push(self.grid_box(grid, shown_rows, cx));
        }
        out
    }

    /// "Match rows by": the key picker, or a button that opens it.
    fn compare_key_row(&self, shared: Vec<String>, keys: &[String], cx: &mut Context<Self>) -> Div {
        let s = Theme::scaled;
        let select = match &self.detectives.key_select {
            Some((cols, sel, _)) if *cols == shared => Some(sel.clone()),
            _ => None,
        };
        let mut key_row = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(s(6.0)))
            .px(px(s(12.0)))
            .pt(px(s(4.0)))
            .text_size(self.small_text())
            .child(localization::text("kql_debugger.what_if.match_by"));
        match select {
            Some(sel) => {
                key_row = key_row.child(
                    div()
                        .w(px(s(160.0)))
                        .child(Select::new(&sel).small().placeholder(whole_rows_text())),
                );
            }
            None => {
                key_row = key_row.child(
                    Button::new("kql-what-if-keys")
                        .label(if keys.is_empty() {
                            whole_rows_text()
                        } else {
                            keys.join(", ")
                        })
                        .ghost()
                        .small()
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.open_key_select(shared.clone(), window, cx);
                        })),
                );
            }
        }
        if !keys.is_empty() {
            key_row = key_row.child(
                Button::new("kql-what-if-keys-clear")
                    .label(localization::text("kql_debugger.what_if.clear_keys"))
                    .ghost()
                    .small()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.model.set_what_if_keys(Vec::new());
                        this.detectives.key_select = None;
                        cx.notify();
                    })),
            );
        }
        key_row
    }

    fn open_key_select(
        &mut self,
        columns: Vec<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let select = cx.new(|cx| SelectState::new(columns.clone(), None, window, cx));
        let sub = cx.subscribe_in(
            &select,
            window,
            |this: &mut Self, _, ev: &SelectEvent<Vec<String>>, _, cx| {
                let SelectEvent::Confirm(value) = ev;
                this.model
                    .set_what_if_keys(value.clone().into_iter().collect());
                cx.notify();
            },
        );
        self.detectives.key_select = Some((columns, select, sub));
        cx.notify();
    }
}

#[cfg(debug_assertions)]
impl KqlDebuggerPanel {
    /// Screenshot demo: drive the panel into one detective state, one step
    /// per idle frame.
    pub(super) fn drive_demo(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        use super::super::demo::{self, Scenario};
        let Some(scenario) = demo::scenario() else {
            return;
        };
        if self.model.is_busy() {
            return;
        }
        let query = if scenario == Scenario::Join {
            demo::JOIN_QUERY
        } else {
            demo::EVENTS_QUERY
        };
        match (scenario, self.demo_step) {
            (_, 0) => {
                let editor = self.editor.clone();
                cx.defer(move |cx| {
                    editor.update(cx, |e, cx| {
                        e.replace_document(query, cx);
                        e.go_to_offset(0, cx);
                    })
                });
                self.demo_step = 1;
            }
            (_, 1) if self.model.src() == query => {
                self.model.run_all();
                self.pump(cx);
                self.demo_step = 2;
            }
            (Scenario::LostRow, 2) => {
                self.start_lost_row(demo::lost_row_key(), cx);
                self.demo_step = 3;
            }
            (Scenario::Join, 2) => {
                self.select(2, cx);
                self.detail_tab = DetailTab::Join;
                self.model.run_join_checks(2, false);
                self.pump(cx);
                self.demo_step = 3;
            }
            (Scenario::WhatIf, 2) => {
                self.select(2, cx);
                self.open_what_if_with(2, Some(demo::WHAT_IF_CANDIDATE), window, cx);
                self.demo_step = 3;
            }
            (Scenario::WhatIf, 3) => {
                self.run_what_if(cx);
                self.demo_step = 4;
            }
            _ => return,
        }
        cx.notify();
    }
}

/// How many times the left input the join returned, to two places. The
/// digits are a value inside a translated sentence, not prose.
fn format_ratio(ratio_to_left: Option<f64>) -> String {
    match ratio_to_left {
        Some(ratio) if ratio.is_finite() => format!("{ratio:.2}"),
        _ => "\u{221E}".to_string(),
    }
}

/// "Edited since this ran" note shown on stale detective results.
fn edited_since_run_text() -> String {
    localization::text("kql_debugger.detail.edited_since_run")
}

/// Label for comparing what-if output by whole rows (no key columns).
fn whole_rows_text() -> String {
    localization::text("kql_debugger.what_if.whole_rows")
}

/// The diff as grid data: a Change column, then the shared columns.
fn diff_grid(
    c: &crate::kql_debugger::what_if::Comparison,
) -> (Vec<ResultColumn>, Vec<Vec<CellValue>>) {
    let text_col = |name: String| ResultColumn {
        name,
        data_type: "string".into(),
        nullable: true,
    };
    let mut columns = vec![text_col(localization::text(
        "kql_debugger.what_if.change_column",
    ))];
    columns.extend(c.columns.iter().cloned().map(text_col));
    // The labels are looked up once, not once per row; a null cell shows
    // the catalog's null word instead of its internal marker.
    let null = text::null_cell().render();
    let label = |key: &str| CellValue::String(localization::text(key));
    let (added, removed, original, candidate) = (
        label("kql_debugger.what_if.row_added"),
        label("kql_debugger.what_if.row_removed"),
        label("kql_debugger.what_if.row_changed_original"),
        label("kql_debugger.what_if.row_changed_candidate"),
    );
    let row = |label: &CellValue, values: &[String]| {
        let mut r = vec![label.clone()];
        r.extend(values.iter().map(|v| {
            CellValue::String(if v == NULL_CELL {
                null.clone()
            } else {
                v.clone()
            })
        }));
        r
    };
    let mut rows = Vec::new();
    for v in &c.diff.added {
        rows.push(row(&added, v));
    }
    for v in &c.diff.removed {
        rows.push(row(&removed, v));
    }
    for (a, b) in &c.diff.changed {
        rows.push(row(&original, a));
        rows.push(row(&candidate, b));
    }
    (columns, rows)
}

/// `column: value` as it was at the last stage where the key was present.
fn seen_value(
    session: &crate::kql_debugger::lost_row::LostRowSession,
    stage: usize,
    reason: &FailureReason,
    masked: impl Fn(&[ResultColumn], usize) -> bool,
) -> Option<String> {
    let column = match reason {
        FailureReason::CaseMismatch { column, .. }
        | FailureReason::NullFailsComparison { column }
        | FailureReason::TypeMismatch { column, .. }
        | FailureReason::ValueDiffers { column, .. }
        | FailureReason::NotAWholeTerm { column, .. }
        | FailureReason::ExcludedValue { column, .. }
        | FailureReason::ExpectedNullOrEmpty { column, .. }
        | FailureReason::EmptyValue { column } => column,
    };
    let row = session.probe_row(stage)?;
    let at = row.columns.iter().position(|c| &c.name == column)?;
    let value = match cell_to_literal(&row.columns[at].data_type, row.row.get(at)?) {
        // A column the results grid masks stays masked here.
        Some(_) if masked(&row.columns, at) => crate::tool_dialog::MASKED_CELL.to_string(),
        Some(l) => literal_display(&l),
        // The KQL literal, as in the predicate beside it.
        None => "null".into(),
    };
    // `:`, not `=`: in a mono box `=` reads as KQL assignment.
    Some(format!("{column}: {value}"))
}

/// The rewrite an Evidence reason suggests for the failing part of a
/// predicate: `(the operator to try, the rewritten part)`.
fn suggested_fix(part: &str, reason: &FailureReason) -> Option<(&'static str, String)> {
    let swaps: &[(&str, &'static str)] = match reason {
        FailureReason::CaseMismatch { .. } => &[
            ("==", "=~"),
            ("has_cs", "has"),
            ("contains_cs", "contains"),
            ("startswith_cs", "startswith"),
            ("endswith_cs", "endswith"),
            ("in", "in~"),
        ],
        FailureReason::NotAWholeTerm { .. } => &[("has_cs", "contains"), ("has", "contains")],
        _ => return None,
    };
    swaps.iter().find_map(|(from, to)| {
        let at = find_operator(part, from)?;
        Some((
            *to,
            format!("{}{to}{}", &part[..at], &part[at + from.len()..]),
        ))
    })
}

/// Byte offset of operator `op` in `text`, outside string literals. A word
/// operator (`has`, `in`) must stand alone, so `has` never matches inside
/// `has_cs` and `in` never matches `in~` or a column name.
fn find_operator(text: &str, op: &str) -> Option<usize> {
    let word = op.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    let joins = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '~');
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for (i, c) in text.char_indices() {
        if let Some(q) = quote {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == q {
                quote = None;
            }
            continue;
        }
        if c == '"' || c == '\'' {
            quote = Some(c);
            continue;
        }
        if text[i..].starts_with(op)
            && (!word
                || (!joins(text[..i].chars().next_back())
                    && !joins(text[i + op.len()..].chars().next())))
        {
            return Some(i);
        }
    }
    None
}

fn presence_icon(kind: PresenceKind) -> AnyElement {
    let size = px(Theme::inline_icon_size());
    let (name, color) = match kind {
        PresenceKind::Present => (IconName::CircleCheck, Theme::success()),
        PresenceKind::Gone => (IconName::CircleX, Theme::warning()),
        PresenceKind::Ambiguous => (IconName::CircleAlert, Theme::text_dim()),
        PresenceKind::NotChecked => (IconName::Dash, Theme::text_dim()),
    };
    Icon::new(name)
        .size(size)
        .text_color(color)
        .into_any_element()
}

/// The KQL one lost-row probe appends for `condition`.
fn probe_kql(condition: &str) -> String {
    format!("where {condition} | take 1")
}

/// The column a lost-row hunt most likely follows: the first whose name
/// ends in `Id` (`RequestId`, `event_id`, `ID`).
fn likely_key_column(names: &[String]) -> Option<usize> {
    names.iter().position(|n| {
        let lower = n.to_ascii_lowercase();
        lower == "id"
            || (lower.ends_with("id")
                && n.len() > 2
                && (n.ends_with("Id") || n.ends_with("ID") || lower.ends_with("_id")))
    })
}

/// Like `mono_numbers`, but wraps: values in the editor's mono face. One
/// text run per piece of a single paragraph, so lines break between words
/// and punctuation stays with the value before it.
fn mono_values_wrapping(msg: &text::Msg, fixed_color: Hsla, value_color: Hsla) -> Div {
    let (text, runs) = styled_runs(
        &split_values(msg),
        Theme::ui_font(),
        gpui::font(Theme::editor_font_family()),
        fixed_color,
        value_color,
    );
    div()
        .w_full()
        .whitespace_normal()
        .child(gpui::StyledText::new(text).with_runs(runs))
}

/// The paragraph text and its runs: fixed text in `ui`, values in `mono`.
fn styled_runs(
    pieces: &[(String, bool)],
    ui: gpui::Font,
    mono: gpui::Font,
    fixed_color: Hsla,
    value_color: Hsla,
) -> (String, Vec<gpui::TextRun>) {
    let mut text = String::new();
    let mut runs = Vec::new();
    for (piece, is_value) in pieces.iter().filter(|(p, _)| !p.is_empty()) {
        text.push_str(piece);
        runs.push(gpui::TextRun {
            len: piece.len(),
            font: if *is_value { mono.clone() } else { ui.clone() },
            color: if *is_value { value_color } else { fixed_color },
            background_color: None,
            underline: None,
            strikethrough: None,
        });
    }
    (text, runs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_lang::kql::what_if::RowDiff;

    // Regression (DBG-N2): Try a Change's three-row Row differences grid
    // was sized from the app's row height, shorter than the grid's own
    // header and rows, so the horizontal scrollbar covered the third row.
    #[test]
    fn a_detective_grid_box_fits_its_rows_and_a_scrollbar() {
        let (header, row) = (32.0, 24.0);
        let scrollbar = sqlly_datatable::grid::SCROLLBAR_SIZE;
        let h = grid_box_height(header, row, 3);
        assert!(
            h - 2.0 - scrollbar >= header + 3.0 * row,
            "three rows clear the scrollbar strip ({h})"
        );
        // Long answers stop growing at eight rows and scroll.
        assert_eq!(
            grid_box_height(header, row, 40),
            grid_box_height(header, row, 8)
        );
        assert_eq!(
            grid_box_height(header, row, 0),
            grid_box_height(header, row, 1)
        );
    }

    /// The what-if stage input colours KQL like the editor, and keeps
    /// colouring as the user edits it.
    #[gpui::test]
    fn the_what_if_input_is_kql_highlighted(cx: &mut gpui::TestAppContext) {
        use crate::sql_syntax::SyntaxTokenKind;
        crate::ensure_test_tokio_runtime();
        cx.update(|cx| {
            if cx.try_global::<gpui_component::Theme>().is_none() {
                gpui_component::init(cx);
            }
        });
        let (panel, cx) = cx.add_window_view(|_, cx| {
            let editor = cx.new(SqlEditor::new);
            editor.update(cx, |e, cx| {
                e.set_text("StormEvents\n| where State == \"TEXAS\"\n| take 5", cx)
            });
            let executor = sqlly_services::Services::new().queries.clone();
            KqlDebuggerPanel::new(editor, executor, None, cx)
        });
        let keyword = Theme::syntax_color(SyntaxTokenKind::Keyword);
        let colour_of = |state: &TextareaState, word: &str| {
            let text = state.value().to_string();
            let start = text.find(word).expect("word in the input");
            state
                .decorations()
                .iter()
                .find(|d| d.range == (start..start + word.len()))
                .and_then(|d| d.style.color)
        };
        let input = cx.update(|window, cx| {
            panel.update(cx, |p, cx| {
                p.open_what_if(1, window, cx);
                p.detectives.what_if_input.as_ref().unwrap().1.clone()
            })
        });
        cx.update(|_, cx| {
            let state = input.read(cx);
            assert_eq!(colour_of(state, "where"), Some(keyword));
            assert_eq!(
                colour_of(state, "\"TEXAS\""),
                Some(Theme::syntax_color(SyntaxTokenKind::String))
            );
        });
        cx.update(|window, cx| {
            input.update(cx, |s, cx| {
                s.replace_all("summarize count() by State", window, cx)
            })
        });
        cx.run_until_parked();
        cx.update(|_, cx| {
            let state = input.read(cx);
            assert_eq!(colour_of(state, "summarize"), Some(keyword));
            assert_eq!(colour_of(state, "by"), Some(keyword));
            assert_eq!(
                colour_of(state, "count"),
                Some(Theme::syntax_color(SyntaxTokenKind::Function))
            );
            assert_eq!(
                panel.read(cx).model.what_if().unwrap().candidate(),
                "summarize count() by State"
            );
        });
    }

    #[test]
    fn lost_row_form_preselects_an_id_column() {
        let names = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            likely_key_column(&names(&["StartTime", "State", "EventId"])),
            Some(2)
        );
        assert_eq!(likely_key_column(&names(&["event_id", "ID"])), Some(0));
        assert_eq!(likely_key_column(&names(&["id"])), Some(0));
        // "Paid" and "Valid" end in "id" but are not keys.
        assert_eq!(likely_key_column(&names(&["Paid", "Valid", "State"])), None);
    }

    #[test]
    fn evidence_fixes_rewrite_only_the_operator() {
        let case = FailureReason::CaseMismatch {
            column: "State".into(),
            expected: "\"Texas\"".into(),
            actual: "\"TEXAS\"".into(),
        };
        assert_eq!(
            suggested_fix("State == \"Texas\"", &case),
            Some(("=~", "State =~ \"Texas\"".to_string()))
        );
        // An operator inside a string literal is left alone.
        assert_eq!(
            suggested_fix("Note == \"a==b\"", &case),
            Some(("=~", "Note =~ \"a==b\"".to_string()))
        );
        assert_eq!(
            suggested_fix("Name has_cs \"Abc\"", &case),
            Some(("has", "Name has \"Abc\"".to_string()))
        );
        assert_eq!(
            suggested_fix("State in (\"Texas\", \"Ohio\")", &case),
            Some(("in~", "State in~ (\"Texas\", \"Ohio\")".to_string()))
        );
        // `in` inside a column name is not the operator.
        assert_eq!(
            suggested_fix("Inbox == 'x'", &case).unwrap().1,
            "Inbox =~ 'x'"
        );
        let term = FailureReason::NotAWholeTerm {
            column: "Message".into(),
            term: "err".into(),
            actual: "\"errors\"".into(),
        };
        assert_eq!(
            suggested_fix("Message has \"err\"", &term),
            Some(("contains", "Message contains \"err\"".to_string()))
        );
        let null = FailureReason::NullFailsComparison { column: "x".into() };
        assert_eq!(suggested_fix("x == 1", &null), None);
    }

    #[test]
    fn styled_runs_cover_the_text_once() {
        let pieces = vec![
            ("Joining turns ".to_string(), false),
            ("48,210".to_string(), true),
            (String::new(), true),
            (" (×".to_string(), false),
            ("1.08".to_string(), true),
            (").".to_string(), false),
        ];
        let (text, runs) = styled_runs(
            &pieces,
            gpui::font("UI"),
            gpui::font("Mono"),
            gpui::black(),
            gpui::white(),
        );
        assert_eq!(text, "Joining turns 48,210 (×1.08).");
        assert_eq!(runs.iter().map(|r| r.len).sum::<usize>(), text.len());
        assert_eq!(runs.len(), 5, "empty pieces get no run");
        assert_eq!(runs[1].font.family.as_ref(), "Mono");
    }

    #[test]
    fn diff_grid_labels_each_row() {
        let c = crate::kql_debugger::what_if::Comparison {
            columns: vec!["Service".into()],
            diff: RowDiff {
                added: vec![vec!["auth".into()]],
                removed: vec![vec!["search".into()]],
                changed: vec![(vec!["a".into()], vec!["b".into()])],
                added_count: 1,
                removed_count: 1,
                changed_count: 1,
                ..Default::default()
            },
            sampled: false,
        };
        let (cols, rows) = diff_grid(&c);
        assert_eq!(cols.len(), 2);
        assert_eq!(rows.len(), 4, "a changed row shows both sides");
        assert!(rows.iter().all(|r| r.len() == 2));
    }
}
