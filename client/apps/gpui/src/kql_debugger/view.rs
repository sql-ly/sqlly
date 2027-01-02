//! The panel view: header, run controls, budget and time-anchor lines, the
//! stage list and the selected stage's detail (Rows | Schema | KQL).

use std::sync::Arc;

use gpui::prelude::*;
use gpui::{
    AnyElement, ClipboardItem, Context, Div, Entity, EventEmitter, FocusHandle, Hsla, KeyDownEvent,
    MouseButton, MouseMoveEvent, MouseUpEvent, Render, ScrollHandle, SharedString, Subscription,
    Window, div, px,
};
use gpui_component::Disableable as _;
use gpui_component::Sizable as _;
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::checkbox::Checkbox;
use gpui_component::spinner::Spinner;
use gpui_component::tab::{Tab, TabBar};
use gpui_component::{Icon, IconName};
use sqlly_core::ConnectionProfile;
use sqlly_datatable::SqllyDataTable;
use sqlly_lang::kql::debug_plan::{ColumnChange, Eligibility, Provenance};
use sqlly_services::QueryExecutor;
use tokio_util::sync::CancellationToken;

use super::model::{
    DebuggerModel, Dispatch, Ending, Failure, MAX_AUTO_STAGES, PREVIEW_ROWS, RequestOutcome,
    RowStatus, RunState, SERVER_TIMEOUT_SECS, StaleReason, anchor_display, anchor_iso,
    format_change,
};
use super::text;
use crate::editor::SqlEditor;
use crate::localization;
use crate::pane_divider::{CollapseDirection, PaneDivider};
use crate::theme::Theme;
use crate::tooltip::AppTooltip as _;

mod detectives;

pub enum KqlDebuggerEvent {
    /// Open a new query tab holding this KQL.
    OpenInNewTab(String),
    /// Replace the editor text (What-if Apply): one undo step.
    ReplaceQuery(String),
    Closed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DetailTab {
    Rows,
    Schema,
    Kql,
    /// Join Detective, on `join` / `lookup` stages.
    Join,
    /// What-if comparison of the stage being changed.
    Compare,
    /// Lost Row Detective evidence, while a row is tracked.
    Evidence,
}

/// Ids and labels of a KQL block's buttons (`open` only where the
/// block is a whole query worth opening).
pub(super) struct KqlActions {
    pub copy: (gpui::ElementId, gpui::SharedString),
    pub open: Option<(gpui::ElementId, gpui::SharedString)>,
}

/// One token list per line of a KQL block (offsets within the line).
type KqlLines = std::rc::Rc<Vec<Vec<(std::ops::Range<usize>, crate::sql_syntax::SyntaxTokenKind)>>>;
/// KQL blocks kept tokenised at once; past this the cache starts over.
const KQL_TOKEN_CACHE: usize = 64;

const MIN_LIST: f32 = 90.0;
/// The tallest the stage list grows on its own before it scrolls.
const MAX_FIT_LIST: f32 = 170.0;
const MIN_DETAIL: f32 = 140.0;
/// A stage row's left padding (before scaling; the focus bar takes 2 px of
/// it), its gap between columns, and the stage number column's width.
const STAGE_ROW_PAD: f32 = 10.0;
const STAGE_ROW_GAP: f32 = 8.0;
const STAGE_NUMBER_W: f32 = 18.0;

pub struct KqlDebuggerPanel {
    model: DebuggerModel,
    editor: Entity<SqlEditor>,
    executor: Arc<dyn QueryExecutor>,
    /// The tab's Kusto connection; `None` when the tab is not on one.
    profile: Option<ConnectionProfile>,
    focus: FocusHandle,
    list_scroll: ScrollHandle,
    detail_tab: DetailTab,
    /// Stage list height after a divider drag; `None` fits the stages.
    list_height: Option<f32>,
    /// Schema tab: the columns this stage removed are listed.
    show_removed_columns: bool,
    drag: Option<(f32, f32)>,
    /// Rendered preview grid for `(stage, result seq)`.
    grid: Option<(usize, u64, Entity<SqllyDataTable>)>,
    /// The sensitive-column patterns, loaded once per panel (as the results
    /// grid does) so every grid here masks what the results pane masks.
    masking_rules: std::cell::OnceCell<crate::masking_rules::MaskingRules>,
    /// Syntax tokens of the KQL blocks on screen, by text: a block is
    /// tokenised when its text first shows, not on every frame.
    kql_tokens: std::cell::RefCell<std::collections::HashMap<String, KqlLines>>,
    cancel: Option<CancellationToken>,
    last_revision: u64,
    last_cursor: usize,
    #[cfg(debug_assertions)]
    demo: bool,
    #[cfg(debug_assertions)]
    demo_step: u8,
    detectives: detectives::DetectiveUi,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<KqlDebuggerEvent> for KqlDebuggerPanel {}

impl KqlDebuggerPanel {
    pub fn new(
        editor: Entity<SqlEditor>,
        executor: Arc<dyn QueryExecutor>,
        profile: Option<ConnectionProfile>,
        cx: &mut Context<Self>,
    ) -> Self {
        let (src, cursor, revision) = {
            let e = editor.read(cx);
            (e.text().to_string(), e.cursor(), e.content_revision())
        };
        let observe = cx.observe(&editor, |this, _editor, cx| this.sync_from_editor(cx));
        // Closing the tab or the window drops the panel without a `release`
        // call: the request still in flight must not keep running (and
        // billing) on the cluster.
        cx.on_release(|this, _cx| {
            if let Some(cancel) = this.cancel.take() {
                cancel.cancel();
            }
        })
        .detach();
        let mut panel = Self {
            model: DebuggerModel::new(&src, cursor),
            editor,
            executor,
            profile: profile.filter(|p| p.database_type.is_kql()),
            focus: cx.focus_handle(),
            list_scroll: ScrollHandle::new(),
            detail_tab: DetailTab::Rows,
            list_height: None,
            show_removed_columns: false,
            drag: None,
            grid: None,
            masking_rules: std::cell::OnceCell::new(),
            kql_tokens: Default::default(),
            cancel: None,
            last_revision: revision,
            last_cursor: cursor,
            #[cfg(debug_assertions)]
            demo: super::demo::enabled(),
            #[cfg(debug_assertions)]
            demo_step: 0,
            detectives: detectives::DetectiveUi::default(),
            _subscriptions: vec![observe],
        };
        panel.after_plan_change(cx);
        panel.sync_highlight(cx);
        panel
    }

    /// Indices of `columns` the connection's masking rules hide. Every grid
    /// and value shown outside the results pane goes through this.
    pub(super) fn masked_columns(&self, columns: &[sqlly_core::ResultColumn]) -> Vec<usize> {
        let rules = self.masking_rules.get_or_init(
            <crate::masking_rules::MaskingRules as crate::preferences::MaskingRulesFile>::load,
        );
        let none = sqlly_core::MaskingOverrides::default();
        let saved = self
            .profile
            .as_ref()
            .and_then(|p| crate::connection::ConnectionStore::global().masking(p.id.0));
        let overrides = saved
            .as_ref()
            .or(self.profile.as_ref().map(|p| &p.masking))
            .unwrap_or(&none);
        let engine = self.profile.as_ref().map(|p| p.database_type);
        let words = sqlly_services::masking::identifiers_on(
            Some(sqlly_core::DatabaseType::Kusto),
            self.model.source(),
        );
        crate::tool_dialog::masked_column_indices(engine, columns, rules, overrides, &words)
    }

    /// Model upkeep that must not happen in render: after the plan or the
    /// selection changes, give a selected join stage its (unsent) session
    /// and drop UI state whose session is gone.
    fn after_plan_change(&mut self, cx: &mut Context<Self>) {
        if let Some(stage) = self.model.selected() {
            self.model.prepare_join(stage);
        }
        self.sync_detectives(cx);
    }

    /// Whether the panel may open for `profile` (a Kusto connection; debug
    /// builds also allow the screenshot demo).
    pub fn available_for(profile: Option<&ConnectionProfile>) -> bool {
        #[cfg(debug_assertions)]
        if super::demo::enabled() {
            return true;
        }
        profile.is_some_and(|p| p.database_type.is_kql())
    }

    pub fn focus_handle(&self) -> &FocusHandle {
        &self.focus
    }

    /// Clear the editor mark; call before dropping the panel.
    pub fn release(&mut self, cx: &mut Context<Self>) {
        self.stop(cx);
        self.editor
            .update(cx, |e, cx| e.set_stage_highlight(None, cx));
    }

    /// The tab's connection as the shell sees it now. Requests always go to
    /// the connection set here, through the services that route it; when the
    /// cluster or database differs from the one the shown results came
    /// from, they are dropped (and anything in flight is canceled) so
    /// nothing reads as the new connection's.
    pub fn set_connection(
        &mut self,
        profile: Option<ConnectionProfile>,
        executor: Arc<dyn QueryExecutor>,
        cx: &mut Context<Self>,
    ) {
        let profile = profile.filter(|p| p.database_type.is_kql());
        let target = |p: &ConnectionProfile| (p.id, p.server.clone(), p.database.clone());
        let retargeted = self.profile.as_ref().map(target) != profile.as_ref().map(target);
        self.profile = profile;
        self.executor = executor;
        if retargeted {
            if self.model.reset_for_connection_change().is_some()
                && let Some(cancel) = self.cancel.take()
            {
                cancel.cancel();
            }
            self.grid = None;
            self.detectives.reset();
        }
        cx.notify();
    }

    /// Whether `profile` is the connection the panel already sends to.
    pub fn connection_is(&self, profile: Option<&ConnectionProfile>) -> bool {
        self.profile.as_ref() == profile.filter(|p| p.database_type.is_kql())
    }

    /// Whether requests already go through `executor`.
    pub fn executor_is(&self, executor: &Arc<dyn QueryExecutor>) -> bool {
        Arc::ptr_eq(&self.executor, executor)
    }

    /// Swap the executor of an unchanged connection (its route's session
    /// was reopened). Nothing shown depends on it, so nothing is redrawn.
    pub fn set_executor(&mut self, executor: Arc<dyn QueryExecutor>) {
        self.executor = executor;
    }

    fn connected(&self) -> bool {
        #[cfg(debug_assertions)]
        if self.demo {
            return true;
        }
        self.profile.is_some()
    }

    // ---- editor sync -------------------------------------------------------

    /// Re-plan when the text changed or the caret left the planned
    /// statement. Local and cheap; never runs anything.
    fn sync_from_editor(&mut self, cx: &mut Context<Self>) {
        let (revision, cursor) = {
            let e = self.editor.read(cx);
            (e.content_revision(), e.cursor())
        };
        let plan = self.model.plan();
        let outside = plan.statement_index.is_none()
            || cursor < plan.statement_start
            || cursor > plan.statement_end;
        if revision == self.last_revision && (cursor == self.last_cursor || !outside) {
            return;
        }
        self.last_revision = revision;
        self.last_cursor = cursor;
        // The text is read in place: the model copies it once, and only
        // when it changed (a caret move copies nothing).
        self.model.replan(self.editor.read(cx).text(), cursor);
        // A stage request whose stage was edited away would be discarded on
        // arrival: stop paying for it now.
        if self.model.abandon_orphaned_run().is_some()
            && let Some(cancel) = self.cancel.take()
        {
            cancel.cancel();
        }
        self.after_plan_change(cx);
        self.sync_highlight(cx);
        cx.notify();
    }

    fn sync_highlight(&mut self, cx: &mut Context<Self>) {
        let range = self
            .model
            .selected()
            .and_then(|s| self.model.stage_range(s));
        let editor = self.editor.clone();
        // Deferred: this can run inside the editor's own observer pass.
        cx.defer(move |cx| editor.update(cx, |e, cx| e.set_stage_highlight(range, cx)));
    }

    // ---- actions -----------------------------------------------------------

    fn select(&mut self, stage: usize, cx: &mut Context<Self>) {
        self.model.select(stage);
        self.after_selection(cx);
    }

    fn after_selection(&mut self, cx: &mut Context<Self>) {
        if let Some(s) = self.model.selected() {
            self.list_scroll.scroll_to_item(s);
        }
        self.after_plan_change(cx);
        self.sync_highlight(cx);
        cx.notify();
    }

    fn run_selected(&mut self, approved: bool, cx: &mut Context<Self>) {
        self.model.run_selected(approved);
        self.pump(cx);
    }

    fn step(&mut self, cx: &mut Context<Self>) {
        self.model.step();
        self.after_selection(cx);
        self.pump(cx);
    }

    fn run_all(&mut self, cx: &mut Context<Self>) {
        self.model.run_all();
        self.pump(cx);
    }

    fn stop(&mut self, cx: &mut Context<Self>) {
        if self.model.stop().is_some()
            && let Some(cancel) = &self.cancel
        {
            cancel.cancel();
        }
        cx.notify();
    }

    fn refreeze(&mut self, cx: &mut Context<Self>) {
        self.model.refreeze(anchor_iso(chrono::Utc::now()));
        cx.notify();
    }

    /// Send the next queued request, if any (one at a time).
    fn pump(&mut self, cx: &mut Context<Self>) {
        let Some(dispatch) = self.model.next_dispatch(|| anchor_iso(chrono::Utc::now())) else {
            self.after_selection(cx);
            return;
        };
        if !self.connected() {
            let outcome = RequestOutcome {
                end: Ending::NotConnected,
                ..Default::default()
            };
            self.apply(dispatch.generation, outcome, cx);
            return;
        }
        #[cfg(debug_assertions)]
        if self.demo {
            self.send_demo(dispatch, cx);
            cx.notify();
            return;
        }
        self.send(dispatch, cx);
        cx.notify();
    }

    fn send(&mut self, dispatch: Dispatch, cx: &mut Context<Self>) {
        let Some(profile) = self.profile.clone() else {
            return;
        };
        let cancel = CancellationToken::new();
        self.cancel = Some(cancel.clone());
        let executor = self.executor.clone();
        let generation = dispatch.generation;
        let (tx, mut rx) = tokio::sync::mpsc::channel::<RequestOutcome>(1);
        let request = dispatch.request;
        cx.background_spawn(async move {
            crate::tokio_handle()
                .spawn(async move {
                    let outcome =
                        super::run::execute_request(executor, profile, request, cancel).await;
                    let _ = tx.send(outcome).await;
                })
                .await
                .ok();
        })
        .detach();
        cx.spawn(async move |this, cx| {
            // No outcome means the request task panicked or was dropped:
            // that is a failure to report, not a cancel the user asked for.
            let outcome = rx.recv().await.unwrap_or(RequestOutcome {
                end: Ending::Lost,
                ..Default::default()
            });
            let _ = this.update(cx, |this, cx| this.apply(generation, outcome, cx));
        })
        .detach();
    }

    #[cfg(debug_assertions)]
    fn send_demo(&mut self, dispatch: Dispatch, cx: &mut Context<Self>) {
        let cancel = CancellationToken::new();
        self.cancel = Some(cancel.clone());
        let generation = dispatch.generation;
        let outcome = super::demo::outcome(&dispatch);
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(350))
                .await;
            let outcome = if cancel.is_cancelled() {
                RequestOutcome {
                    end: Ending::Canceled { confirmed: true },
                    ..Default::default()
                }
            } else {
                outcome
            };
            let _ = this.update(cx, |this, cx| this.apply(generation, outcome, cx));
        })
        .detach();
    }

    fn apply(&mut self, generation: u64, outcome: RequestOutcome, cx: &mut Context<Self>) {
        let probe = self.model.running_probe();
        let gone_before = self.model.lost_row().and_then(|l| l.first_gone());
        if self.model.on_outcome(generation, outcome) {
            self.cancel = None;
            if probe.is_some() {
                self.after_probe(gone_before, cx);
            }
        }
        self.pump(cx);
        cx.notify();
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let m = &event.keystroke.modifiers;
        if m.control || m.alt || m.platform {
            return;
        }
        if m.shift {
            // Shift+Enter: Step.
            if event.keystroke.key == "enter" {
                self.step(cx);
                cx.stop_propagation();
            }
            return;
        }
        match event.keystroke.key.as_str() {
            "down" => {
                self.model.select_next();
                self.after_selection(cx);
            }
            "up" => {
                self.model.select_prev();
                self.after_selection(cx);
            }
            "enter" if event.is_held => {}
            "enter" => self.run_selected(false, cx),
            _ => return,
        }
        cx.stop_propagation();
    }

    fn on_mouse_move(&mut self, event: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        let Some((start, height0)) = self.drag else {
            return;
        };
        if event.pressed_button != Some(MouseButton::Left) {
            self.drag = None;
            return;
        }
        self.list_height = Some((height0 + f32::from(event.position.y) - start).max(MIN_LIST));
        cx.notify();
    }

    // ---- render: chrome ----------------------------------------------------

    fn small_text(&self) -> gpui::Pixels {
        px(Theme::font_size_ratio(0.87))
    }

    /// Debug builds: a "Demo data" marker while `SQLLY_DEBUG_KQL_DEBUGGER_DEMO`
    /// answers from the fixture, so its `Events` / `Orders` rows never read
    /// as the active connection's.
    fn render_demo_badge(&self) -> Option<Div> {
        #[cfg(debug_assertions)]
        if self.demo {
            let s = Theme::scaled;
            return Some(
                div()
                    .flex_none()
                    .px(px(s(6.0)))
                    .rounded(px(s(4.0)))
                    .border_1()
                    .border_color(Theme::border())
                    .text_size(px(Theme::font_size_ratio(0.85)))
                    .text_color(Theme::text_dim())
                    .child(localization::text("kql_debugger.panel.demo_data_badge")),
            );
        }
        None
    }

    fn render_header(&self, cx: &mut Context<Self>) -> Div {
        let s = Theme::scaled;
        let n = self.model.stages().len();
        let subtitle = if self.model.plan().refusal.is_some() {
            None
        } else if n == 1 {
            Some(localization::text("kql_debugger.panel.stage_count_one"))
        } else {
            Some(localization::format(
                "kql_debugger.panel.stage_count_many",
                &[("count", n)],
            ))
        };
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(s(8.0)))
            .px(px(s(12.0)))
            .py(px(s(8.0)))
            .border_b_1()
            .border_color(Theme::border())
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .gap(px(s(2.0)))
                    .min_w_0()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(s(6.0)))
                            .child(
                                div()
                                    .text_color(Theme::text())
                                    .child(localization::text("kql_debugger.panel.title")),
                            )
                            .children(self.render_demo_badge()),
                    )
                    .children(subtitle.map(|t| {
                        div()
                            .text_size(px(Theme::font_size_ratio(0.85)))
                            .text_color(Theme::text_dim())
                            .child(t)
                    })),
            )
            // The header's actions sit together at the right edge.
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_none()
                    .items_center()
                    .gap(px(s(4.0)))
                    .children(self.render_header_actions(cx))
                    .child({
                        let close = localization::text("kql_debugger.panel.close_tooltip");
                        Button::new("kql-debugger-close")
                            .icon(IconName::Close)
                            .ghost()
                            .small()
                            .accessibility_label(close.clone())
                            .app_tooltip_text(close)
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(KqlDebuggerEvent::Closed)))
                    }),
            )
    }

    fn render_controls(&self, cx: &mut Context<Self>) -> Div {
        let s = Theme::scaled;
        let planned = self.model.plan().refusal.is_none() && !self.model.stages().is_empty();
        let busy = self.model.is_busy();
        let can_run = planned && !busy && self.connected();
        div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(s(6.0)))
            .px(px(s(12.0)))
            .py(px(s(6.0)))
            .child(
                Button::new("kql-debugger-run-stage")
                    .label(localization::text("kql_debugger.toolbar.run_stage"))
                    .outline()
                    .small()
                    .disabled(!can_run || self.model.selected().is_none())
                    .app_tooltip_text(localization::text("kql_debugger.toolbar.run_stage_tooltip"))
                    .on_click(cx.listener(|this, _, window, cx| {
                        window.focus(&this.focus, cx);
                        this.run_selected(false, cx);
                    })),
            )
            .child(
                Button::new("kql-debugger-step")
                    .label(localization::text("kql_debugger.toolbar.step"))
                    .outline()
                    .small()
                    .disabled(!can_run)
                    .app_tooltip_text(localization::text(
                        "kql_debugger.toolbar.step_shortcut_tooltip",
                    ))
                    .on_click(cx.listener(|this, _, window, cx| {
                        window.focus(&this.focus, cx);
                        this.step(cx);
                    })),
            )
            .child(
                Button::new("kql-debugger-run-all")
                    .label(localization::text("kql_debugger.toolbar.run_all"))
                    .outline()
                    .small()
                    .disabled(!can_run)
                    .app_tooltip_text(localization::format(
                        "kql_debugger.toolbar.run_all_shortcut_tooltip",
                        &[
                            ("max", MAX_AUTO_STAGES.to_string()),
                            (
                                "shortcut",
                                crate::keybindings::shortcut_hint("query.execute"),
                            ),
                        ],
                    ))
                    .on_click(cx.listener(|this, _, window, cx| {
                        window.focus(&this.focus, cx);
                        this.run_all(cx);
                    })),
            )
            .child(
                // Outline like its peers: during a run it is the one live
                // control, so it must read as a button.
                Button::new("kql-debugger-stop")
                    .label(localization::text("kql_debugger.toolbar.stop"))
                    .outline()
                    .small()
                    .disabled(!busy)
                    .app_tooltip_text(localization::text(
                        "kql_debugger.toolbar.stop_shortcut_tooltip",
                    ))
                    .on_click(cx.listener(|this, _, _, cx| this.stop(cx))),
            )
            .child(div().flex_1())
            .child(
                Checkbox::new("kql-debugger-count")
                    .small()
                    .label(localization::text("kql_debugger.toolbar.count_label"))
                    .checked(self.model.count_enabled())
                    .disabled(busy)
                    .tooltip(localization::text("kql_debugger.toolbar.count_tooltip"))
                    .on_click(cx.listener(|this, checked: &bool, _, cx| {
                        this.model.set_count_enabled(*checked);
                        cx.notify();
                    })),
            )
    }

    fn info_line(&self, child: impl IntoElement) -> Div {
        let s = Theme::scaled;
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(s(6.0)))
            .px(px(s(12.0)))
            .min_h(px(Theme::row_height()))
            .text_size(self.small_text())
            .text_color(Theme::text_dim())
            .child(child)
    }

    fn render_info(&self, cx: &mut Context<Self>) -> Div {
        let s = Theme::scaled;
        let budget_key = if self.model.count_enabled() {
            "kql_debugger.budget.line_with_count"
        } else {
            "kql_debugger.budget.line"
        };
        let mut col =
            div()
                .flex()
                .flex_col()
                .pb(px(s(4.0)))
                .child(self.info_line(localization::format(
                    budget_key,
                    &[
                        ("rows", PREVIEW_ROWS.to_string()),
                        ("seconds", SERVER_TIMEOUT_SECS.to_string()),
                    ],
                )));
        if self.model.plan().uses_relative_time && self.model.plan().refusal.is_none() {
            let line = match self.model.anchor() {
                Some(iso) => div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(s(6.0)))
                    .child(localization::format(
                        "kql_debugger.time.frozen",
                        &[("time", anchor_display(iso))],
                    ))
                    .child(
                        Button::new("kql-debugger-refreeze")
                            .label(localization::text("kql_debugger.time.refreeze"))
                            .ghost()
                            .small()
                            .disabled(self.model.is_busy())
                            .app_tooltip_text(localization::text(
                                "kql_debugger.time.refreeze_tooltip",
                            ))
                            .on_click(cx.listener(|this, _, _, cx| this.refreeze(cx))),
                    ),
                None => div().child(localization::text("kql_debugger.time.pending")),
            };
            col = col.child(self.info_line(line));
        }
        if !self.connected() {
            col = col.child(
                self.info_line(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(s(6.0)))
                        .child(status_icon(RowStatus::NeedsApproval))
                        .child(localization::text("kql_debugger.connection.not_kusto")),
                ),
            );
        }
        if let Some(notice) = self.model.notice() {
            col = col.child(self.info_line(text::notice(notice).render()));
        }
        col
    }

    fn render_plan_refusal(&self, refusal: sqlly_lang::kql::debug_plan::PlanRefusal) -> Div {
        let s = Theme::scaled;
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(s(8.0)))
            .p(px(s(24.0)))
            .border_t_1()
            .border_color(Theme::border())
            .child(
                Icon::new(IconName::Info)
                    .size(px(s(28.0)))
                    .text_color(Theme::text_dim()),
            )
            .child(
                div()
                    .text_color(Theme::text())
                    .child(text::plan_refusal_title(refusal).render()),
            )
            .child(
                div()
                    .max_w(px(s(320.0)))
                    .text_center()
                    .whitespace_normal()
                    .text_size(self.small_text())
                    .text_color(Theme::text_dim())
                    .child(text::plan_refusal_body(refusal).render()),
            )
    }

    // ---- render: stage list ------------------------------------------------

    fn render_row(&self, index: usize, list_focused: bool, cx: &mut Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        let Some(stage) = self.model.stages().get(index) else {
            return div().into_any_element();
        };
        let selected = self.model.selected() == Some(index);
        let status = self.model.row_status(index);
        let fg = |resting: Hsla| Theme::selection_fg(selected, resting);
        let raw = self.model.stage_text(index);
        let full_text = one_line(raw);
        let (operator, rest) = split_operator(raw, index, &stage.operator);
        let rest = one_line(rest);
        let mono = Theme::editor_font_family();

        // Count + provenance word when there is a count, otherwise the
        // status word; the glyph leads either way. While a row is tracked
        // the presence column needs the room, so the count stands alone
        // (the Rows tab still names its provenance).
        let tracking = self.model.lost_row().is_some();
        let observation = self.model.count_observation(index);
        let tail: AnyElement = match observation {
            Some(obs) if obs.provenance != Provenance::Unavailable => div()
                .flex()
                .flex_row()
                .items_baseline()
                .gap(px(s(4.0)))
                .flex_none()
                .child(
                    div()
                        .font_family(mono.clone())
                        .text_color(fg(Theme::text()))
                        .child(crate::license::format_thousands(obs.rows)),
                )
                .when(!tracking, |d| {
                    d.child(
                        div()
                            .text_size(self.small_text())
                            .text_color(fg(Theme::text_dim()))
                            .child(text::provenance_word(obs.provenance).render()),
                    )
                })
                .into_any_element(),
            _ => div()
                .flex_none()
                .text_size(self.small_text())
                .text_color(fg(Theme::text_dim()))
                .child(text::row_status(status).render())
                .into_any_element(),
        };
        let change = self.model.change_vs_previous(index).map(|r| {
            div()
                .flex_none()
                .font_family(mono.clone())
                .text_size(self.small_text())
                .text_color(fg(Theme::text_dim()))
                .child(format_change(r))
        });
        let stale = self.model.is_stale(index);
        let label = localization::format(
            "kql_debugger.list.stage_accessibility",
            &[
                ("number", (index + 1).to_string()),
                ("operator", stage.operator.clone()),
                ("status", text::row_status(status).render()),
            ],
        );
        div()
            .id(("kql-stage", index))
            .role(gpui::Role::ListBoxOption)
            .aria_label(label)
            .aria_selected(selected)
            .flex()
            .flex_row()
            .items_center()
            .gap(px(s(STAGE_ROW_GAP)))
            .h(px(Theme::row_height()))
            .pl(px(s(STAGE_ROW_PAD) - 2.0))
            .pr(px(s(10.0)))
            // Keyboard focus shows as an accent bar on the selected row, not
            // as a ring that would double the panel's left hairline.
            .border_l_2()
            .border_color(if selected && list_focused {
                Theme::accent()
            } else {
                gpui::transparent_black()
            })
            .cursor_pointer()
            .when(selected, |d| d.bg(Theme::selection()))
            .when(!selected, |d| d.hover(|st| st.bg(Theme::row_hover())))
            // The row stays one line (fixed row height); a predicate cut by
            // the ellipsis reads in full here, wrapped when it is long.
            .app_tooltip_wrapping(full_text)
            .child(
                div()
                    .flex_none()
                    .w(px(Theme::inline_icon_size()))
                    .flex()
                    .justify_center()
                    .child(status_icon(status)),
            )
            .child(
                div()
                    .flex_none()
                    .w(px(s(STAGE_NUMBER_W)))
                    .font_family(mono.clone())
                    .text_size(self.small_text())
                    .text_color(fg(Theme::text_dim()))
                    .child((index + 1).to_string()),
            )
            .when(!operator.is_empty(), |d| {
                d.child(
                    div()
                        .flex_none()
                        .font_family(mono.clone())
                        .text_color(fg(Theme::text()))
                        .child(operator.to_string()),
                )
            })
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .font_family(mono.clone())
                    .text_color(fg(if operator.is_empty() {
                        Theme::text()
                    } else {
                        Theme::text_dim()
                    }))
                    .child(rest),
            )
            .when(stale, |d| {
                d.child(
                    div()
                        .flex_none()
                        .text_size(self.small_text())
                        .text_color(fg(Theme::text_dim()))
                        .child(localization::text("kql_debugger.list.edited_badge")),
                )
            })
            .child(tail)
            .children(change)
            .children(self.render_presence_cell(index, selected))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _ev: &gpui::MouseDownEvent, window, cx| {
                    window.focus(&this.focus, cx);
                    this.select(index, cx);
                }),
            )
            .into_any_element()
    }

    /// The dragged height, or just tall enough for the stages (capped), so
    /// a short pipeline leaves its room to the detail below.
    fn list_height(&self) -> f32 {
        self.list_height
            .unwrap_or_else(|| fit_list_height(self.model.stages().len(), Theme::row_height()))
    }

    fn render_list(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let focused = self.focus.is_focused(window);
        let mut rows: Vec<AnyElement> = Vec::new();
        for i in 0..self.model.stages().len() {
            rows.push(self.render_row(i, focused, cx));
            if self.model.what_if().is_some_and(|w| w.stage() == i) {
                rows.extend(self.render_what_if_row(i, cx));
            }
        }
        div()
            .id("kql-debugger-stages")
            .track_focus(&self.focus)
            .role(gpui::Role::ListBox)
            .aria_label(localization::text("kql_debugger.list.accessibility_label"))
            .on_key_down(cx.listener(Self::on_key_down))
            .h(px(self.list_height() + self.what_if_row_height()))
            .flex_none()
            .child(
                div()
                    .id("kql-debugger-stage-scroll")
                    .size_full()
                    .overflow_y_scroll()
                    .track_scroll(&self.list_scroll)
                    .children(rows),
            )
            .into_any_element()
    }

    // ---- render: detail ----------------------------------------------------

    fn block(&self, icon: Option<AnyElement>, title: String, body: Option<String>) -> Div {
        let s = Theme::scaled;
        div()
            .flex()
            .flex_col()
            .gap(px(s(2.0)))
            .px(px(s(12.0)))
            .py(px(s(6.0)))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(s(6.0)))
                    .children(icon)
                    .child(div().text_color(Theme::text()).child(title)),
            )
            .children(body.map(|b| {
                div()
                    .whitespace_normal()
                    .text_size(self.small_text())
                    .text_color(Theme::text_dim())
                    .child(b)
            }))
    }

    /// Eligibility, warnings and run-state blocks above the tabs.
    fn render_status_blocks(&self, stage: usize, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let s = Theme::scaled;
        let mut out: Vec<AnyElement> = Vec::new();
        let Some(plan) = self.model.stages().get(stage) else {
            return out;
        };
        match &plan.eligibility {
            Eligibility::Refused(reason) => out.push(
                self.block(
                    Some(status_icon(RowStatus::Refused)),
                    localization::text("kql_debugger.refusal.title"),
                    Some(text::refusal_reason(reason).render()),
                )
                .into_any_element(),
            ),
            Eligibility::NeedsApproval(reason) => out.push(
                self.block(
                    Some(status_icon(RowStatus::NeedsApproval)),
                    localization::text("kql_debugger.approval.title"),
                    Some(text::approval_reason(reason).render()),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(s(8.0)))
                        .pt(px(s(4.0)))
                        .child(
                            Button::new("kql-debugger-allow-once")
                                .label(localization::text("kql_debugger.approval.allow_once"))
                                .outline()
                                .small()
                                .disabled(self.model.is_busy() || !self.connected())
                                .on_click(
                                    cx.listener(|this, _, _, cx| this.run_selected(true, cx)),
                                ),
                        )
                        .child(
                            div()
                                .text_size(self.small_text())
                                .text_color(Theme::text_dim())
                                .child(localization::text("kql_debugger.approval.allow_once_hint")),
                        ),
                )
                .into_any_element(),
            ),
            Eligibility::Ok | Eligibility::Warn(_) => {}
        }
        if !plan.warnings.is_empty() {
            let body = plan
                .warnings
                .iter()
                .map(|w| text::warning(w).render())
                .collect::<Vec<_>>()
                .join(" ");
            out.push(
                self.block(
                    Some(status_icon(RowStatus::Warning)),
                    localization::text("kql_debugger.warning.title"),
                    Some(body),
                )
                .into_any_element(),
            );
        }
        match self.model.row_status(stage) {
            RowStatus::Running => out.push(
                self.block(
                    Some(status_icon(RowStatus::Running)),
                    localization::format("kql_debugger.detail.running", &[("number", stage + 1)]),
                    None,
                )
                .into_any_element(),
            ),
            RowStatus::Queued => out.push(
                self.block(
                    Some(status_icon(RowStatus::Queued)),
                    localization::text("kql_debugger.detail.queued"),
                    None,
                )
                .into_any_element(),
            ),
            _ => {}
        }
        if let Some(result) = self.model.result(stage) {
            match &result.state {
                RunState::Ok => {}
                RunState::Partial(message) => out.push(
                    self.block(
                        Some(status_icon(RowStatus::Partial)),
                        localization::text("kql_debugger.detail.partial_title"),
                        Some(message.clone()),
                    )
                    .into_any_element(),
                ),
                RunState::Failed(failure) => {
                    // A server or network failure may pass on a second try;
                    // a refusal or a missing connection will not.
                    let retryable = matches!(
                        failure,
                        Failure::Server(_)
                            | Failure::Unreachable(_)
                            | Failure::ClientTimeout { .. }
                    );
                    let can_retry = !self.model.is_busy() && self.connected();
                    out.push(
                        self.block(
                            Some(status_icon(RowStatus::Failed)),
                            localization::text("kql_debugger.detail.failed_title"),
                            Some(text::failure(failure).render()),
                        )
                        .when(retryable, |b| {
                            b.child(
                                div().pt(px(s(4.0))).child(
                                    Button::new("kql-debugger-retry")
                                        .label(localization::format(
                                            "kql_debugger.detail.retry_stage",
                                            &[("number", stage + 1)],
                                        ))
                                        .outline()
                                        .small()
                                        .disabled(!can_retry)
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            window.focus(&this.focus, cx);
                                            this.model.select(stage);
                                            this.run_selected(false, cx);
                                        })),
                                ),
                            )
                        })
                        .into_any_element(),
                    );
                }
                RunState::Canceled { confirmed } => out.push(
                    self.block(
                        Some(status_icon(RowStatus::Canceled)),
                        localization::text(if *confirmed {
                            "kql_debugger.detail.canceled_confirmed"
                        } else {
                            "kql_debugger.detail.canceled_client"
                        }),
                        None,
                    )
                    .into_any_element(),
                ),
            }
            // Only the `| count` request failed: the preview rows below are
            // still this stage's rows, just without an exact total.
            if result.count_failed() {
                let reason = match &result.count_state {
                    Some(RunState::Failed(f)) => Some(text::failure(f).render()),
                    Some(RunState::Partial(message)) => Some(message.clone()),
                    _ => None,
                };
                out.push(
                    self.block(
                        Some(status_icon(RowStatus::CountFailed)),
                        localization::text("kql_debugger.detail.count_failed_title"),
                        reason,
                    )
                    .into_any_element(),
                );
            }
        }
        out
    }

    fn render_rows_tab(&mut self, stage: usize, cx: &mut Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        // Only the scalars the header lines need are copied out; the rows
        // themselves are read again (once) when the grid has to be built.
        struct Shown {
            has_rows: bool,
            preview_rows: u32,
            row_count: usize,
            server_ms: Option<f64>,
            client_ms: Option<u128>,
            seq: u64,
        }
        let Some(result) = self.model.result(stage).map(|r| Shown {
            has_rows: r.state.has_rows(),
            preview_rows: r.preview_rows,
            row_count: r.rows.len(),
            server_ms: r.server_ms,
            client_ms: r.client_ms,
            seq: r.seq,
        }) else {
            return self.empty_detail().into_any_element();
        };
        let mut col = div().flex().flex_col().flex_1().min_h_0();
        // Two lines, counts then timings: sans labels, mono numbers, "·"
        // between the parts. Each line wraps instead of clipping.
        let mut parts: Vec<Div> = Vec::new();
        let mut timings: Vec<Div> = Vec::new();
        if let Some(obs) = self.model.count_observation(stage)
            && result.has_rows
        {
            parts.push(mono_numbers(
                &text::provenance_detail(obs.provenance, obs.rows, result.preview_rows),
                Theme::text(),
            ));
            if obs.provenance == Provenance::Exact && obs.rows != result.row_count as u64 {
                parts.push(mono_numbers(
                    &text::Msg::key("kql_debugger.detail.preview_shown")
                        .with("count", result.row_count),
                    Theme::text_dim(),
                ));
            }
        }
        if let Some(ratio) = self.model.change_vs_previous(stage) {
            parts.push(mono_numbers(
                &text::Msg::key("kql_debugger.detail.change")
                    .with("change", format_change(ratio))
                    .with("number", stage),
                Theme::text_dim(),
            ));
        }
        timings.push(match result.server_ms {
            Some(ms) => mono_numbers(
                &text::Msg::key("kql_debugger.detail.timing_server")
                    .with("duration", text::duration(ms).render()),
                Theme::text_dim(),
            ),
            None => div().child(localization::text(
                "kql_debugger.detail.timing_server_not_reported",
            )),
        });
        if let Some(ms) = result.client_ms {
            timings.push(mono_numbers(
                &text::Msg::key("kql_debugger.detail.timing_client")
                    .with("duration", text::duration(ms as f64).render()),
                Theme::text_dim(),
            ));
        }
        let separator = localization::text("kql_debugger.detail.meta_separator");
        let meta_line = |parts: Vec<Div>| {
            let mut line = div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_baseline()
                .gap_x(px(s(6.0)))
                .px(px(s(12.0)))
                .text_size(self.small_text())
                .text_color(Theme::text_dim());
            for (i, part) in parts.into_iter().enumerate() {
                // The separator leads its part, so a wrapped line never
                // ends on a dangling "·".
                let mut item = div().flex().flex_row().items_baseline().flex_none();
                if i > 0 {
                    item = item.gap(px(s(6.0))).child(separator.clone());
                }
                line = line.child(item.child(part));
            }
            line
        };
        col = col.child(
            div()
                .flex()
                .flex_col()
                .gap(px(s(2.0)))
                .py(px(s(4.0)))
                .when(!parts.is_empty(), |d| d.child(meta_line(parts)))
                .child(meta_line(timings)),
        );
        if !result.has_rows {
            return col.into_any_element();
        }
        if result.row_count == 0 {
            // An earlier stage already returned nothing: say so, and hunt
            // there, not here.
            if let Some(upstream) = self.model.empty_upstream(stage) {
                return col
                    .child(self.info_line(localization::format(
                        "kql_debugger.detail.empty_input",
                        &[("number", upstream + 1)],
                    )))
                    .into_any_element();
            }
            // A later stage that lost every row is where a lost-row hunt
            // starts: offer it right here instead of only in the ⋮ menu.
            let offer_hunt = stage > 0 && self.connected() && !self.model.is_busy();
            return col
                .child(
                    self.info_line(localization::text("kql_debugger.detail.no_rows"))
                        .when(offer_hunt, |line| {
                            line.child(
                                Button::new("kql-debugger-empty-find-lost")
                                    .label(localization::text("kql_debugger.detail.find_lost_row"))
                                    .ghost()
                                    .small()
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.open_lost_form(window, cx);
                                    })),
                            )
                        }),
                )
                .into_any_element();
        }
        let grid = match &self.grid {
            Some((g_stage, seq, grid)) if *g_stage == stage && *seq == result.seq => grid.clone(),
            _ => {
                let Some(stored) = self.model.result(stage) else {
                    return col.into_any_element();
                };
                let masked = self.masked_columns(&stored.columns);
                let set = crate::tool_dialog::ToolQuerySet {
                    columns: stored.columns.clone(),
                    rows: stored.rows.clone(),
                }
                .masked_for_display(&masked);
                let provider = detectives::TrackRowMenu {
                    panel: cx.entity().downgrade(),
                    stage,
                };
                let Some(grid) =
                    crate::tool_dialog::build_result_grid_with_menu(&set, provider, cx)
                else {
                    return col.into_any_element();
                };
                self.grid = Some((stage, result.seq, grid.clone()));
                grid
            }
        };
        col.child(
            div()
                .flex_1()
                .min_h_0()
                .border_t_1()
                .border_color(Theme::border())
                .child(grid),
        )
        .into_any_element()
    }

    fn render_schema_tab(&self, stage: usize, cx: &mut Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        let Some(result) = self.model.result(stage).filter(|r| r.state.has_rows()) else {
            return self
                .info_line(localization::text("kql_debugger.schema.not_run"))
                .into_any_element();
        };
        let mono = Theme::editor_font_family();
        // What the stage outputs comes first, in output order; the columns
        // it dropped follow in one group that starts collapsed.
        let (output, removed, summary): (Vec<ColumnChange>, Vec<ColumnChange>, String) = match self
            .model
            .schema_diff(stage)
        {
            Some(diff) => {
                let (removed, output): (Vec<_>, Vec<_>) = diff
                    .into_iter()
                    .partition(|c| matches!(c, ColumnChange::Removed { .. }));
                let summary = schema_summary(&output, removed.len(), stage);
                (output, removed, summary)
            }
            None => (
                result
                    .columns
                    .iter()
                    .map(|c| ColumnChange::Unchanged {
                        name: c.name.clone(),
                        ty: c.data_type.clone(),
                    })
                    .collect(),
                Vec::new(),
                if stage == 0 {
                    localization::text("kql_debugger.schema.first_stage")
                } else {
                    localization::format("kql_debugger.schema.compare_hint", &[("number", stage)])
                },
            ),
        };
        let row = |change: ColumnChange| {
            let dim = matches!(change, ColumnChange::Removed { .. });
            let (name, ty, badge): (String, String, Option<(Icon, String)>) = match change {
                ColumnChange::Added { name, ty } => (
                    name,
                    ty,
                    Some((
                        Icon::new(IconName::Plus),
                        localization::text("kql_debugger.schema.added"),
                    )),
                ),
                ColumnChange::Removed { name, ty } => (
                    name,
                    ty,
                    // A circled minus: a bare Minus beside the word reads as
                    // a dash ("datetime — removed"), not a badge.
                    Some((
                        Icon::empty().path(crate::icon_catalog::AppIcon::MinusCircle.path()),
                        localization::text("kql_debugger.schema.removed"),
                    )),
                ),
                ColumnChange::TypeChanged { name, from, to } => (
                    name,
                    to.clone(),
                    Some((
                        Icon::new(IconName::Replace),
                        localization::format(
                            "kql_debugger.schema.type_changed",
                            &[("from", from), ("to", to)],
                        ),
                    )),
                ),
                ColumnChange::Unchanged { name, ty } => (name, ty, None),
            };
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(s(8.0)))
                .h(px(Theme::row_height()))
                .px(px(s(12.0)))
                .border_b_1()
                .border_color(Theme::border())
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .text_ellipsis()
                        .whitespace_nowrap()
                        .font_family(mono.clone())
                        .text_color(if dim {
                            Theme::text_dim()
                        } else {
                            Theme::text()
                        })
                        .child(name),
                )
                .child(
                    div()
                        .flex_none()
                        .font_family(mono.clone())
                        .text_color(Theme::text_dim())
                        .child(ty),
                )
                .children(badge.map(|(icon, word)| {
                    div()
                        .flex_none()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(s(4.0)))
                        .text_size(self.small_text())
                        .text_color(Theme::text_dim())
                        .child(
                            icon.size(px(Theme::inline_icon_size()))
                                .text_color(Theme::text_dim()),
                        )
                        .child(word)
                }))
        };
        let removed_count = removed.len();
        let show_removed = self.show_removed_columns;
        div()
            .id("kql-debugger-schema")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .child(self.info_line(summary))
            .children(output.into_iter().map(&row))
            .when(removed_count > 0, |d| {
                d.child(
                    div().px(px(s(12.0))).py(px(s(4.0))).child(
                        Button::new("kql-debugger-schema-removed")
                            .label(if show_removed {
                                localization::text("kql_debugger.schema.hide_removed")
                            } else {
                                localization::format(
                                    "kql_debugger.schema.show_removed",
                                    &[("count", removed_count)],
                                )
                            })
                            .icon(if show_removed {
                                IconName::ChevronDown
                            } else {
                                IconName::ChevronRight
                            })
                            .ghost()
                            .small()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.show_removed_columns = !this.show_removed_columns;
                                cx.notify();
                            })),
                    ),
                )
                .when(show_removed, |d| d.children(removed.into_iter().map(&row)))
            })
            .into_any_element()
    }

    /// A captioned, highlighted KQL block. Long lines scroll sideways inside
    /// the frame instead of running past it.
    fn render_kql_block(&self, id: impl Into<gpui::ElementId>, caption: String, kql: &str) -> Div {
        let s = Theme::scaled;
        let lines = {
            let mut cache = self.kql_tokens.borrow_mut();
            match cache.get(kql) {
                Some(lines) => lines.clone(),
                None => {
                    if cache.len() >= KQL_TOKEN_CACHE {
                        cache.clear();
                    }
                    let lines: KqlLines =
                        std::rc::Rc::new(crate::sql_to_kql::kql_syntax_tokens(kql));
                    cache.insert(kql.to_string(), lines.clone());
                    lines
                }
            }
        };
        let body = kql.split('\n').zip(lines.iter()).map(|(line, tokens)| {
            let mut row = div()
                .flex()
                .flex_row()
                .whitespace_nowrap()
                .flex_none()
                .min_h(px(Theme::line_height()));
            let mut at = 0;
            for (range, kind) in tokens.iter().cloned() {
                if range.start > at {
                    row = row.child(
                        div()
                            .text_color(Theme::text())
                            .child(line[at..range.start].to_string()),
                    );
                }
                row = row.child(
                    div()
                        .text_color(Theme::syntax_color(kind))
                        .child(line[range.clone()].to_string()),
                );
                at = range.end;
            }
            if at < line.len() {
                row = row.child(
                    div()
                        .text_color(Theme::text())
                        .child(line[at..].to_string()),
                );
            }
            row
        });
        div()
            .flex()
            .flex_col()
            .gap(px(s(4.0)))
            .px(px(s(12.0)))
            .py(px(s(6.0)))
            .child(
                div()
                    .text_size(self.small_text())
                    .text_color(Theme::text_dim())
                    .child(caption),
            )
            .child(
                div()
                    .id(id)
                    .flex()
                    .flex_col()
                    // Rows keep their natural width so the frame can scroll.
                    .items_start()
                    .overflow_x_scroll()
                    .p(px(s(8.0)))
                    .border_1()
                    .border_color(Theme::border())
                    .rounded(px(s(4.0)))
                    .font_family(Theme::editor_font_family())
                    .text_size(px(Theme::editor_font_size()))
                    .children(body),
            )
    }

    fn render_kql_tab(&self, stage: usize, cx: &mut Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        let result = self.model.result(stage);
        let (caption, request) = match result.filter(|r| !r.request.is_empty()) {
            Some(r) => (
                localization::text("kql_debugger.kql.sent_caption"),
                Ok(r.request.clone()),
            ),
            None => (
                localization::text("kql_debugger.kql.next_caption"),
                self.model.preview_request(stage),
            ),
        };
        let request = match request {
            Ok(r) => r,
            Err(refusal) => {
                return self
                    .info_line(text::request_refusal(&refusal).render())
                    .into_any_element();
            }
        };
        let count_request = result.and_then(|r| r.count_request.clone());
        div()
            .id("kql-debugger-kql")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .child(
                self.kql_action_buttons(
                    KqlActions {
                        copy: (
                            "kql-debugger-copy".into(),
                            localization::text("kql_debugger.kql.copy").into(),
                        ),
                        open: Some((
                            "kql-debugger-open".into(),
                            localization::text("kql_debugger.kql.open_in_new_tab").into(),
                        )),
                    },
                    &request,
                    cx,
                )
                .pt(px(s(6.0))),
            )
            .child(self.render_kql_block("kql-debugger-request", caption, &request))
            .children(count_request.map(|c| {
                self.render_kql_block(
                    "kql-debugger-count-request",
                    localization::text("kql_debugger.kql.count_caption"),
                    &c,
                )
            }))
            .into_any_element()
    }

    /// The Copy (and optionally Open in New Query Tab) buttons above a KQL
    /// block: the one button row every view of the panel uses.
    pub(super) fn kql_action_buttons(
        &self,
        actions: KqlActions,
        kql: &str,
        cx: &mut Context<Self>,
    ) -> Div {
        let s = Theme::scaled;
        let copy_text = kql.to_string();
        let (copy_id, copy_label) = actions.copy;
        let mut row = div()
            .flex()
            .flex_row()
            .gap(px(s(6.0)))
            .px(px(s(12.0)))
            .pt(px(s(4.0)))
            .child(
                Button::new(copy_id)
                    .icon(IconName::Copy)
                    .label(copy_label)
                    .ghost()
                    .small()
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(copy_text.clone()));
                    })),
            );
        if let Some((open_id, open_label)) = actions.open {
            let open_text = kql.to_string();
            row = row.child(
                Button::new(open_id)
                    .icon(IconName::ExternalLink)
                    .label(open_label)
                    .ghost()
                    .small()
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.emit(KqlDebuggerEvent::OpenInNewTab(open_text.clone()));
                    })),
            );
        }
        row
    }

    fn empty_detail(&self) -> Div {
        let s = Theme::scaled;
        let hint = match self.model.selected() {
            Some(stage) => localization::format(
                "kql_debugger.detail.empty_selected",
                &[("number", stage + 1)],
            ),
            None => localization::text("kql_debugger.detail.empty"),
        };
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .items_center()
            .justify_center()
            .p(px(s(16.0)))
            .child(
                div()
                    .max_w(px(s(300.0)))
                    .text_center()
                    .whitespace_normal()
                    .text_color(Theme::text_dim())
                    .child(hint),
            )
    }

    fn render_detail(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        let Some(stage) = self.model.selected() else {
            return self.empty_detail().into_any_element();
        };
        // The selection is clamped by the model, but a render must never
        // index the plan on trust.
        let Some(plan) = self.model.stages().get(stage) else {
            return self.empty_detail().into_any_element();
        };
        let operator = heading_operator(self.model.stage_text(stage), stage, &plan.operator);
        let status = self.model.row_status(stage);
        let stale_note = self.model.stale_reason(stage).map(|r| match r {
            StaleReason::Edited => localization::text("kql_debugger.detail.edited_since_run"),
            StaleReason::TimeAnchor => {
                localization::text("kql_debugger.detail.time_changed_since_run")
            }
        });
        let heading = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(s(6.0)))
            .px(px(s(12.0)))
            .pt(px(s(8.0)))
            .pb(px(s(2.0)))
            .child(status_icon(status))
            .child(div().text_color(Theme::text()).child(localization::format(
                "kql_debugger.detail.heading",
                &[("number", (stage + 1).to_string()), ("operator", operator)],
            )))
            .child(
                div()
                    .text_size(self.small_text())
                    .text_color(Theme::text_dim())
                    .child(text::row_status(status).render()),
            )
            .children(stale_note.map(|n| {
                div()
                    .text_size(self.small_text())
                    .text_color(Theme::text_dim())
                    .child(n)
            }))
            .child(div().flex_1())
            .children(self.render_try_change_button(stage, cx));
        let blocks = self.render_status_blocks(stage, cx);
        let this = cx.entity();
        let available = self.detail_tabs(stage);
        if !available.contains(&self.detail_tab) {
            self.detail_tab = DetailTab::Rows;
        }
        let selected = available
            .iter()
            .position(|t| *t == self.detail_tab)
            .unwrap_or(0);
        let tab_order = available.clone();
        let mut tabs = TabBar::new("kql-debugger-detail-tabs")
            .segmented()
            .small()
            .selected_index(selected)
            .on_click(move |index: &usize, _window, app| {
                let tab = tab_order.get(*index).copied().unwrap_or(DetailTab::Rows);
                this.update(app, |v, cx| {
                    v.detail_tab = tab;
                    cx.notify();
                });
            });
        for tab in &available {
            tabs = tabs.child(Tab::new().label(localization::text(match tab {
                DetailTab::Rows => "kql_debugger.detail.tab_rows",
                DetailTab::Schema => "kql_debugger.detail.tab_schema",
                DetailTab::Kql => "kql_debugger.detail.tab_kql",
                DetailTab::Join => "kql_debugger.detail.tab_join",
                DetailTab::Compare => "kql_debugger.detail.tab_compare",
                DetailTab::Evidence => "kql_debugger.detail.tab_evidence",
            })));
        }
        let body = match self.detail_tab {
            DetailTab::Rows => {
                let never_run =
                    self.model.result(stage).is_none() && matches!(status, RowStatus::Pending);
                if never_run {
                    self.empty_detail().into_any_element()
                } else {
                    self.render_rows_tab(stage, cx)
                }
            }
            DetailTab::Schema => self.render_schema_tab(stage, cx),
            DetailTab::Kql => self.render_kql_tab(stage, cx),
            DetailTab::Join => self.render_join_tab(stage, cx),
            DetailTab::Compare => self.render_compare_tab(stage, cx),
            DetailTab::Evidence => self.render_evidence_tab(stage, cx),
        };
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .child(heading)
            .children(blocks)
            .child(div().px(px(s(12.0))).py(px(s(6.0))).child(tabs))
            .child(body)
            .into_any_element()
    }
}

/// `(operator, rest)` for a stage row: the source stage shows its text whole.
fn split_operator<'a>(raw: &'a str, index: usize, operator: &str) -> (&'a str, &'a str) {
    if index == 0 || operator.is_empty() {
        return ("", raw);
    }
    match raw.get(..operator.len()) {
        Some(head) if head.eq_ignore_ascii_case(operator) => {
            (head, raw[operator.len()..].trim_start())
        }
        _ => ("", raw),
    }
}

/// The operator as the user wrote it, for the detail heading: the source
/// stage shows its table name, later stages their keyword in source casing.
fn heading_operator(raw: &str, index: usize, operator: &str) -> String {
    let (head, rest) = split_operator(raw, index, operator);
    if !head.is_empty() {
        return head.to_string();
    }
    rest.split_whitespace()
        .next()
        .map(str::to_string)
        .unwrap_or_else(|| operator.to_string())
}

/// Splits a localized message into its fixed text and its placeholder
/// values: `(text, is_value)` runs in display order. Placeholders are
/// swapped for private-use sentinels so the translation stays whole.
fn split_values(msg: &text::Msg) -> Vec<(String, bool)> {
    let sentinel = |i: usize| char::from_u32(0xE000 + i as u32).unwrap_or('\u{E000}');
    let mut marked = msg.clone();
    for (i, arg) in marked.args.iter_mut().enumerate() {
        arg.1 = sentinel(i).to_string();
    }
    let rendered = marked.render();
    let mut out: Vec<(String, bool)> = Vec::new();
    let mut fixed = String::new();
    for ch in rendered.chars() {
        let value = (ch as u32)
            .checked_sub(0xE000)
            .map(|i| i as usize)
            .and_then(|i| msg.args.get(i));
        match value {
            Some((_, v)) => {
                if !fixed.is_empty() {
                    out.push((std::mem::take(&mut fixed), false));
                }
                out.push((v.clone(), true));
            }
            None => fixed.push(ch),
        }
    }
    if !fixed.is_empty() {
        out.push((fixed, false));
    }
    out
}

/// A message with its numbers in the editor's mono face and its words in
/// the UI face.
fn mono_numbers(msg: &text::Msg, value_color: Hsla) -> Div {
    let mono = Theme::editor_font_family();
    let mut row = div().flex().flex_row().items_baseline().whitespace_nowrap();
    for (run, is_value) in split_values(msg) {
        row = row.child(if is_value {
            div()
                .font_family(mono.clone())
                .text_color(value_color)
                .child(run)
        } else {
            div().child(run)
        });
    }
    row
}

/// The Schema tab's first line: how this stage's columns differ from the
/// previous stage's (`stage` is the zero-based index, so the previous
/// stage's one-based number).
fn schema_summary(output: &[ColumnChange], removed: usize, stage: usize) -> String {
    let added = output
        .iter()
        .filter(|c| matches!(c, ColumnChange::Added { .. }))
        .count();
    let retyped = output
        .iter()
        .filter(|c| matches!(c, ColumnChange::TypeChanged { .. }))
        .count();
    if added + retyped + removed == 0 {
        localization::format("kql_debugger.schema.no_changes", &[("number", stage)])
    } else {
        localization::format(
            "kql_debugger.schema.change_summary",
            &[
                ("columns", output.len()),
                ("added", added),
                ("retyped", retyped),
                ("removed", removed),
                ("number", stage),
            ],
        )
    }
}

/// Where a stage row's text starts: its left padding, the status glyph and
/// the number column with their gaps. The inline what-if editor lines up
/// with it.
fn stage_text_inset() -> f32 {
    let s = Theme::scaled;
    s(STAGE_ROW_PAD)
        + Theme::inline_icon_size()
        + s(STAGE_ROW_GAP)
        + s(STAGE_NUMBER_W)
        + s(STAGE_ROW_GAP)
}

fn fit_list_height(stages: usize, row_height: f32) -> f32 {
    (stages as f32 * row_height + 2.0).clamp(MIN_LIST, MAX_FIT_LIST)
}

fn one_line(text: &str) -> SharedString {
    text.split_whitespace().collect::<Vec<_>>().join(" ").into()
}

fn status_icon(status: RowStatus) -> AnyElement {
    let size = px(Theme::inline_icon_size());
    let icon = |name: IconName, color: Hsla| {
        Icon::new(name)
            .size(size)
            .text_color(color)
            .into_any_element()
    };
    match status {
        RowStatus::Pending => icon(IconName::Dash, Theme::text_dim()),
        RowStatus::Queued => icon(IconName::Ellipsis, Theme::text_dim()),
        RowStatus::Running => Spinner::new()
            .xsmall()
            .color(Theme::text_dim())
            .into_any_element(),
        RowStatus::Ok => icon(IconName::CircleCheck, Theme::success()),
        RowStatus::Warning | RowStatus::Partial | RowStatus::CountFailed => {
            icon(IconName::TriangleAlert, Theme::warning())
        }
        RowStatus::NeedsApproval => icon(IconName::CircleAlert, Theme::warning()),
        RowStatus::Refused => icon(IconName::Ban, Theme::text_dim()),
        RowStatus::Failed => icon(IconName::CircleX, Theme::error()),
        RowStatus::Canceled => icon(IconName::Square, Theme::text_dim()),
    }
}

impl Render for KqlDebuggerPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        #[cfg(debug_assertions)]
        if self.demo {
            self.drive_demo(window, cx);
        }
        let mut root = div()
            .id("kql-debugger")
            .key_context("KqlDebugger")
            // With the stage list focused, the app's Run shortcut runs all
            // stages here instead of the editor's query.
            .on_action(
                cx.listener(|this, _: &crate::app::ExecuteActiveQuery, window, cx| {
                    if this.focus.is_focused(window) {
                        this.run_all(cx);
                    } else {
                        cx.propagate();
                    }
                }),
            )
            // Esc stops a run; the app's own Esc handling still follows.
            .on_action(
                cx.listener(|this, _: &crate::app::CancelTabSwitcher, _, cx| {
                    if this.model.is_busy() {
                        this.stop(cx);
                    }
                    cx.propagate();
                }),
            )
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _: &MouseUpEvent, _, _| this.drag = None),
            )
            .size_full()
            .flex()
            .flex_col()
            .bg(Theme::panel_bg())
            .border_l_1()
            .border_color(Theme::border())
            .font(Theme::ui_font())
            .text_size(px(Theme::font_size()))
            .text_color(Theme::text())
            .child(self.render_header(cx));
        if let Some(refusal) = self.model.plan().refusal {
            return root.child(self.render_plan_refusal(refusal));
        }
        root = root
            .child(self.render_controls(cx))
            .child(self.render_info(cx))
            .children(self.render_lost_row_bar(cx));
        let this = cx.entity();
        let list = self.render_list(window, cx);
        let detail = self.render_detail(cx);
        root.child(list)
            .child(
                PaneDivider::horizontal("kql-debugger-detail-divider", CollapseDirection::Down)
                    .label(localization::text(
                        "kql_debugger.panel.detail_divider_label",
                    ))
                    .on_drag_start(move |at, _, app| {
                        this.update(app, |v, _| v.drag = Some((at, v.list_height())))
                    }),
            )
            .child(
                div()
                    .flex_1()
                    .min_h(px(MIN_DETAIL))
                    .flex()
                    .flex_col()
                    .child(detail),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stage_list_fits_short_pipelines() {
        assert_eq!(fit_list_height(2, 24.0), MIN_LIST);
        assert_eq!(fit_list_height(5, 24.0), 122.0);
        assert_eq!(fit_list_height(40, 24.0), MAX_FIT_LIST);
    }

    #[test]
    fn heading_keeps_source_casing() {
        assert_eq!(heading_operator("Events", 0, "events"), "Events");
        assert_eq!(heading_operator("Where x > 1", 1, "where"), "Where");
        assert_eq!(
            heading_operator("summarize count()", 3, "summarize"),
            "summarize"
        );
    }

    #[test]
    fn values_split_out_of_messages() {
        let runs = split_values(
            &text::Msg::key("kql_debugger.detail.timing_server").with("duration", "410 ms"),
        );
        assert!(runs.contains(&("410 ms".to_string(), true)));
        assert!(runs.iter().any(|(t, v)| !v && !t.trim().is_empty()));
    }

    #[test]
    fn rows_split_operator_from_text() {
        assert_eq!(
            split_operator("where Timestamp > ago(7d)", 1, "where"),
            ("where", "Timestamp > ago(7d)")
        );
        assert_eq!(split_operator("Events", 0, "events"), ("", "Events"));
        assert_eq!(
            split_operator("project-away x", 2, "project-away"),
            ("project-away", "x")
        );
        assert_eq!(
            one_line("summarize\n   count()  by S").as_ref(),
            "summarize count() by S"
        );
    }
}
