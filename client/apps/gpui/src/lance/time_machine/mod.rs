use std::future::Future;
use std::sync::Arc;

use gpui::{
    AnyElement, App, Context, Entity, EventEmitter, FocusHandle, Focusable, IntoElement, Render,
    ScrollAnchor, ScrollHandle, Subscription, Window, div, prelude::*, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::checkbox::Checkbox;
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::select::{Select, SelectEvent, SelectState};
use gpui_component::{Disableable as _, IndexPath};
use sqlly_core::{CellValue, ConnectionProfile, ResultColumn};
use sqlly_datatable::SqllyDataTable;
use sqlly_lance::mutation::{CommitReceipt, MutationIntent, MutationPreview};
use sqlly_lance::{CancellationToken, VersionList};

use crate::lance::theme::Theme;

use super::management::{lance_error_kind, metadata_grid};
use super::management_backend::{
    DetectedClass, LanceMutationBackend, ManagementError, ManagementResult,
    NativeLanceMutationBackend, OperationConfirmation, RestorePreview, RestorePreviewRequest,
    SharedMutationBackend,
};
use super::management_model::{
    CommitRejection, PreviewGate, PreviewTicket, ReviewGuard, ReviewReceipt, ReviewStatus,
    WritePermission,
};
use super::op_host;
use super::time_machine_model::{
    CompareGate, ComparisonCompleteness, ComparisonTicket, RequestedPair, RestoreGate,
    RowChangeKind, SchemaChangeKind, TimeMachineViewModel, VersionComparison,
};
use super::view_model::{OperationPhase, OperationState};
use super::view_support::{
    action_with_reason, beside_inputs, danger_style, disabled_because, disclosure_toggle,
    empty_text, error_text, field, note, note_text, section_label, sized_grid_pane, text_column,
    warning_text,
};

mod compare_backend;
mod grids;
mod impact;
mod impact_model;
#[cfg(test)]
mod native_tests;
mod operations;
mod refs;
mod refs_backend;
mod refs_model;
mod render;
mod render_impact;
mod render_refs;
mod render_restore;
mod restore;
mod scope;
mod scope_model;
mod text;
mod text_refs;
use compare_backend::scoped_comparison;
pub use compare_backend::{
    NativeCompareBackend, ScopedCompareRequest, SharedCompareBackend, TimeMachineCompareBackend,
};
use grids::*;
use impact::ImpactPanel;
use refs::RefsPanel;
use refs_backend::{NativeRefsBackend, SharedRefsBackend};
use scope::ScopePanel;
use text::*;

const DIFF_DISPLAY_ROW_LIMIT: usize = 1_000;
const RESTORE_SAMPLE_LIMIT: usize = 20;

#[async_trait::async_trait]
pub trait LanceHistoryBackend: Send + Sync + 'static {
    async fn versions(
        &self,
        table: &str,
        cancellation: CancellationToken,
    ) -> ManagementResult<VersionList>;

    async fn schema(
        &self,
        table: &str,
        version: u64,
        cancellation: CancellationToken,
    ) -> ManagementResult<Vec<ResultColumn>>;
}

pub type SharedHistoryBackend = Arc<dyn LanceHistoryBackend>;

/// The backends one Time Machine panel talks to.
pub struct TimeMachineBackends {
    pub history: SharedHistoryBackend,
    pub mutation: Arc<dyn LanceMutationBackend>,
    pub refs: SharedRefsBackend,
    /// Scoped compares and the side-by-side search run here; `history` lists versions and
    /// schemas.
    pub compare: SharedCompareBackend,
}

#[derive(Debug, Clone)]
pub enum LanceTimeMachineEvent {
    WriteOptInRequested,
    ManagementRequested,
    Restored(CommitReceipt),
    /// A main-branch version was checked out read-only; open it in a pinned
    /// historical tab.
    OpenVersion(u64),
    /// A tag or branch was checked out read-only; open its checkout tab.
    OpenCheckout(crate::lance::model::LanceCheckout),
}

/// The Time Machine's inner tabs, in tab-row order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TimeMachineTab {
    #[default]
    Diff,
    Restore,
    Impact,
    References,
}

impl TimeMachineTab {
    pub const ALL: [Self; 4] = [Self::Diff, Self::Restore, Self::Impact, Self::References];

    pub fn at(index: usize) -> Option<Self> {
        Self::ALL.get(index).copied()
    }

    pub fn index(self) -> usize {
        Self::ALL
            .iter()
            .position(|tab| *tab == self)
            .unwrap_or_default()
    }

    pub fn label_key(self) -> &'static str {
        match self {
            Self::Diff => "lance.time_machine.diff_tab",
            Self::Restore => "lance.time_machine.restore_tab",
            Self::Impact => "lance.time_machine.impact_tab",
            Self::References => "lance.time_machine.refs_tab",
        }
    }

    /// The version pickers drive Diff, Restore and Search impact; References
    /// does not use them.
    fn shows_version_controls(self) -> bool {
        self != Self::References
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TimeValidation {
    Compare(CompareGate),
    Restore(RestoreGate),
    Commit(CommitRejection),
    SchemaRequired,
}

pub struct LanceTimeMachineView {
    profile: ConnectionProfile,
    table: String,
    history_backend: SharedHistoryBackend,
    mutation_backend: SharedMutationBackend,
    refs_backend: SharedRefsBackend,
    compare_backend: SharedCompareBackend,
    refs: RefsPanel,
    scope: ScopePanel,
    impact: ImpactPanel,
    model: TimeMachineViewModel,
    columns: Vec<ResultColumn>,
    comparison: Option<VersionComparison>,
    schema_grid: Option<Entity<SqllyDataTable>>,
    /// The schema grid lists only changed columns unless this is on.
    show_unchanged_schema: bool,
    /// Whether the Restore section's "About restoring" disclosure is open.
    restore_about_open: bool,
    row_grid: Option<Entity<SqllyDataTable>>,
    restore_preview: Option<MutationPreview>,
    /// The rows the rehearsed restore would add, remove or change.
    restore_delta: Option<VersionComparison>,
    restore_delta_grid: Option<Entity<SqllyDataTable>>,
    receipt: Option<CommitReceipt>,
    /// The comparison on screen ran before the last restore: it stays as
    /// context, and the restore section shows the receipt in its place.
    comparison_predates_restore: bool,
    /// Whether that pre-restore comparison is unfolded on the Diff tab.
    stale_comparison_open: bool,
    /// The panel's scroll area, so a finished restore can bring its
    /// receipt into view instead of leaving it wherever the content shrank to.
    scroll_handle: ScrollHandle,
    receipt_anchor: ScrollAnchor,
    receipt_scroll_pending: bool,
    versions_error: Option<ManagementError>,
    schema_error: Option<ManagementError>,
    compare_error: Option<ManagementError>,
    restore_error: Option<ManagementError>,
    /// Speaks each restore outcome once for screen readers.
    announcer: crate::announce::StatusAnnouncer,
    validation: Option<TimeValidation>,
    versions_operation: OperationState,
    schema_operation: OperationState,
    compare_operation: OperationState,
    restore_preview_operation: OperationState,
    restore_commit_operation: OperationState,
    base_select: Entity<SelectState<Vec<String>>>,
    target_select: Entity<SelectState<Vec<String>>>,
    key_select: Entity<SelectState<Vec<String>>>,
    confirmation_input: Entity<InputState>,
    confirmation_reset_pending: bool,
    selects_dirty: bool,
    syncing_selects: bool,
    focus_handle: FocusHandle,
    focus_pending: bool,
    closed: bool,
    tab: TimeMachineTab,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<LanceTimeMachineEvent> for LanceTimeMachineView {}

impl Focusable for LanceTimeMachineView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl LanceTimeMachineView {
    pub fn new(
        profile: ConnectionProfile,
        table: String,
        checkout_version: Option<u64>,
        history_backend: Arc<dyn LanceHistoryBackend>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mutation_backend = Arc::new(NativeLanceMutationBackend::new(profile.clone()));
        let refs_backend = Arc::new(NativeRefsBackend::new(profile.clone()));
        let compare_backend = Arc::new(NativeCompareBackend::new(profile.clone()));
        Self::with_backends(
            profile,
            table,
            checkout_version,
            TimeMachineBackends {
                history: history_backend,
                mutation: mutation_backend,
                refs: refs_backend,
                compare: compare_backend,
            },
            window,
            cx,
        )
    }

    pub fn with_backends(
        profile: ConnectionProfile,
        table: String,
        checkout_version: Option<u64>,
        backends: TimeMachineBackends,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let TimeMachineBackends {
            history: history_backend,
            mutation: mutation_backend,
            refs: refs_backend,
            compare: compare_backend,
        } = backends;
        let base_select = cx.new(|cx| SelectState::new(Vec::<String>::new(), None, window, cx));
        let target_select = cx.new(|cx| SelectState::new(Vec::<String>::new(), None, window, cx));
        let key_select = cx.new(|cx| SelectState::new(Vec::<String>::new(), None, window, cx));
        let confirmation_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::localization::input_placeholder(
                window,
                cx,
                "lance.time_machine.confirmation_hash_placeholder",
            ))
        });
        let permission = WritePermission::from_profile(&profile, checkout_version);
        let model = TimeMachineViewModel::new(ReviewGuard::new(permission));
        let (refs, mut subscriptions) = RefsPanel::new(window, cx);
        let (scope, scope_subscriptions) = ScopePanel::new(window, cx);
        subscriptions.extend(scope_subscriptions);
        let (impact, impact_subscriptions) = ImpactPanel::new(window, cx);
        let scroll_handle = ScrollHandle::new();
        subscriptions.extend(impact_subscriptions);
        subscriptions.push(cx.subscribe_in(
            &base_select,
            window,
            |this, select, event: &SelectEvent<Vec<String>>, _window, cx| {
                let SelectEvent::Confirm(Some(_)) = event else {
                    return;
                };
                if this.syncing_selects || this.restore_commit_operation.is_active() {
                    return;
                }
                let Some(index) = select.read(cx).selected_index(cx).map(|index| index.row) else {
                    return;
                };
                let Some(version) = this.model.versions().get(index).copied() else {
                    return;
                };
                if this.model.select_base_version(version) {
                    this.invalidate_comparison();
                    this.invalidate_restore(cx);
                    this.load_schema(cx);
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &target_select,
            window,
            |this, select, event: &SelectEvent<Vec<String>>, _window, cx| {
                let SelectEvent::Confirm(Some(_)) = event else {
                    return;
                };
                if this.syncing_selects || this.restore_commit_operation.is_active() {
                    return;
                }
                let Some(index) = select.read(cx).selected_index(cx).map(|index| index.row) else {
                    return;
                };
                let Some(version) = this.model.versions().get(index).copied() else {
                    return;
                };
                if this.model.select_target_version(version) {
                    this.invalidate_comparison();
                    this.invalidate_restore(cx);
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &key_select,
            window,
            |this, select, event: &SelectEvent<Vec<String>>, _window, cx| {
                let SelectEvent::Confirm(Some(_)) = event else {
                    return;
                };
                if this.syncing_selects || this.restore_commit_operation.is_active() {
                    return;
                }
                let Some(index) = select.read(cx).selected_index(cx).map(|index| index.row) else {
                    return;
                };
                let Some(column) = this.columns.get(index).map(|column| column.name.clone()) else {
                    return;
                };
                if this.model.select_key_column(column) {
                    this.invalidate_comparison();
                    this.invalidate_restore(cx);
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &confirmation_input,
            window,
            |this, input, event: &InputEvent, _window, cx| {
                if matches!(event, InputEvent::Change) && !this.restore_commit_operation.is_active()
                {
                    let value = input.read(cx).value().to_string();
                    this.model.confirm_restore(&value);
                    this.validation = None;
                    cx.notify();
                }
            },
        ));
        subscriptions.push(op_host::observe_localization_changed(
            window,
            cx,
            |this, _window, cx| {
                this.selects_dirty = true;
                this.rebuild_localized_grids(cx);
                cx.notify();
            },
        ));
        let mut this = Self {
            profile,
            table,
            history_backend,
            mutation_backend,
            refs_backend,
            compare_backend,
            refs,
            scope,
            impact,
            model,
            columns: Vec::new(),
            comparison: None,
            schema_grid: None,
            show_unchanged_schema: false,
            restore_about_open: false,
            row_grid: None,
            restore_preview: None,
            restore_delta: None,
            restore_delta_grid: None,
            receipt: None,
            comparison_predates_restore: false,
            stale_comparison_open: false,
            scroll_handle: scroll_handle.clone(),
            receipt_anchor: ScrollAnchor::for_handle(scroll_handle),
            receipt_scroll_pending: false,
            versions_error: None,
            schema_error: None,
            compare_error: None,
            restore_error: None,
            announcer: Default::default(),
            validation: None,
            versions_operation: OperationState::default(),
            schema_operation: OperationState::default(),
            compare_operation: OperationState::default(),
            restore_preview_operation: OperationState::default(),
            restore_commit_operation: OperationState::default(),
            base_select,
            target_select,
            key_select,
            confirmation_input,
            confirmation_reset_pending: false,
            selects_dirty: true,
            syncing_selects: false,
            focus_handle: cx.focus_handle(),
            focus_pending: true,
            closed: false,
            tab: TimeMachineTab::default(),
            _subscriptions: subscriptions,
        };
        this.load_versions(cx);
        this.load_refs(cx);
        this
    }

    pub fn profile(&self) -> &ConnectionProfile {
        &self.profile
    }

    pub fn table(&self) -> &str {
        &self.table
    }

    pub fn refresh_versions(&mut self, cx: &mut Context<Self>) {
        self.load_versions(cx);
        self.load_refs(cx);
    }

    fn rebuild_localized_grids(&mut self, cx: &mut Context<Self>) {
        self.schema_grid = self.comparison.as_ref().and_then(|comparison| {
            comparison_schema_grid(comparison, self.show_unchanged_schema, cx)
        });
        self.row_grid = self
            .comparison
            .as_ref()
            .and_then(|comparison| comparison_row_grid(comparison, false, cx));
        self.restore_delta_grid = self
            .restore_delta
            .as_ref()
            .and_then(|delta| comparison_row_grid(delta, true, cx));
        self.impact.movement_grid = self.impact.impact.as_ref().and_then(|impact| {
            render_impact::movement_grid(&impact.diff, Some(&impact.correlation), cx)
        });
        self.impact.verification_grid =
            self.impact.verification.as_ref().and_then(|verification| {
                render_impact::movement_grid(&verification.before_after, None, cx)
            });
    }

    /// Preselect From and To (Compare versions… from Browse → Versions or an
    /// explorer version row). `from: None` is the table's current version.
    /// Before the version list loads the pair waits for it.
    pub fn preselect_versions(&mut self, from: Option<u64>, to: u64, cx: &mut Context<Self>) {
        if self.restore_commit_operation.is_active() {
            return;
        }
        self.tab = TimeMachineTab::Diff;
        if self.model.request_pair(RequestedPair { from, to }) {
            self.invalidate_comparison();
            self.invalidate_restore(cx);
            self.selects_dirty = true;
            self.load_schema(cx);
        }
        cx.notify();
    }

    /// Shows inner tab `index` (palette jump or ⌘⌥digit); `false` when the
    /// row has no such tab.
    pub fn show_tab(&mut self, index: usize, cx: &mut Context<Self>) -> bool {
        let Some(tab) = TimeMachineTab::at(index) else {
            return false;
        };
        self.tab = tab;
        cx.notify();
        true
    }

    /// The selected inner tab.
    pub fn selected_tab(&self) -> usize {
        self.tab.index()
    }

    /// How many tabs the inner tab row shows.
    pub fn tab_count() -> usize {
        TimeMachineTab::ALL.len()
    }

    pub fn observe_head(&mut self, actual_head_version: u64, cx: &mut Context<Self>) {
        self.model.observe_head(actual_head_version);
        cx.notify();
    }

    pub fn request_focus(&mut self, cx: &mut Context<Self>) {
        self.focus_pending = true;
        cx.notify();
    }

    pub fn cancel_active_operation(&mut self, cx: &mut Context<Self>) -> bool {
        let mut cancelled = self.versions_operation.cancel();
        cancelled |= self.schema_operation.cancel();
        cancelled |= self.compare_operation.cancel();
        cancelled |= self.restore_preview_operation.cancel();
        cancelled |= self.restore_commit_operation.cancel();
        cancelled |= op_host::cancel_all(&mut self.refs.operations_mut());
        cancelled |= op_host::cancel_all(&mut self.impact.operations_mut());
        if cancelled {
            cx.notify();
        }
        cancelled
    }

    pub fn shutdown(&mut self) {
        self.closed = true;
        for operation in self.operations_mut() {
            operation.close();
        }
        self.refs.shutdown();
        for operation in self.impact.operations_mut() {
            operation.close();
        }
    }

    fn operations_mut(&mut self) -> [&mut OperationState; 5] {
        [
            &mut self.versions_operation,
            &mut self.schema_operation,
            &mut self.compare_operation,
            &mut self.restore_preview_operation,
            &mut self.restore_commit_operation,
        ]
    }
}

#[derive(Debug, Clone, Copy)]
enum RetryAction {
    Versions,
    Schema,
    Compare,
    RestorePreview,
}

impl RetryAction {
    fn index(self) -> usize {
        match self {
            Self::Versions => 0,
            Self::Schema => 1,
            Self::Compare => 2,
            Self::RestorePreview => 3,
        }
    }

    fn label_key(self) -> &'static str {
        match self {
            Self::Versions => "lance.time_machine.retry_versions_button",
            Self::Schema => "lance.time_machine.retry_schema_button",
            Self::Compare => "lance.time_machine.retry_compare_button",
            Self::RestorePreview => "lance.time_machine.retry_rehearsal_button",
        }
    }
}

impl Render for LanceTimeMachineView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.focus_pending {
            self.focus_pending = false;
            window.focus(&self.focus_handle, cx);
        }
        self.sync_refs_controls(window, cx);
        self.sync_controls(window, cx);
        self.sync_impact_controls(window, cx);
        self.sync_scope_controls(window, cx);
        self.announce_restore_outcome();
        if std::mem::take(&mut self.receipt_scroll_pending) {
            // Moves the scroll area on the next frame (after this one lays
            // the receipt out), then redraws at the new position.
            self.receipt_anchor.scroll_to(window, cx);
            window.request_animation_frame();
        }
        div()
            .flex()
            .flex_col()
            .size_full()
            .min_h_0()
            .bg(Theme::bg())
            .track_focus(&self.focus_handle)
            // Escape is bound app-wide (to the tab switcher's cancel), so
            // it reaches this view as that action, never as a key event.
            .on_action(
                cx.listener(|this, _: &crate::app::CancelTabSwitcher, _, cx| {
                    if !this.cancel_active_operation(cx) {
                        cx.propagate();
                    }
                }),
            )
            .child({
                let tabs = self.render_tabs(cx);
                self.render_header(tabs, cx)
            })
            .when(self.tab.shows_version_controls(), |element| {
                element.child(self.render_version_controls(cx))
            })
            .children(self.validation.as_ref().map(|validation| {
                div()
                    .px(px(Theme::scaled(12.0)))
                    .py(px(Theme::scaled(4.0)))
                    .child(warning_text(time_validation_text(validation)))
                    .into_any_element()
            }))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .relative()
                    .child(
                        div()
                            .id("lance-time-machine-scroll")
                            .flex()
                            .flex_col()
                            .size_full()
                            .overflow_y_scroll()
                            .track_scroll(&self.scroll_handle)
                            .child(match self.tab {
                                TimeMachineTab::Diff => self.render_comparison(cx),
                                TimeMachineTab::Restore => self.render_restore_tab(cx),
                                TimeMachineTab::Impact => self.render_impact(cx),
                                TimeMachineTab::References => self.render_refs(cx),
                            }),
                    )
                    .child(gpui_component::scroll::Scrollbar::vertical(
                        &self.scroll_handle,
                    )),
            )
    }
}

impl Drop for LanceTimeMachineView {
    fn drop(&mut self) {
        self.shutdown();
    }
}
