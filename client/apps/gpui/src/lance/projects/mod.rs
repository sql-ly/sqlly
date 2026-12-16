//! Projects (WOW-10): open a portable retrieval project folder, bind its
//! connection and text parameters on this machine, check every pinned
//! dataset read-only, and save or export the deterministic manifest after an
//! artifact scan. Bindings are never written into the project.

pub(crate) mod model;
mod operations;
mod render;
pub(crate) mod resolver;
mod text;

use std::path::PathBuf;

use gpui::{
    AnyElement, App, Context, Entity, EventEmitter, FocusHandle, Focusable, IntoElement, Render,
    Subscription, Task, Window, div, prelude::*, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::checkbox::Checkbox;
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::scroll::ScrollableElement as _;
use gpui_component::select::{Select, SelectEvent, SelectState};
use gpui_component::{Disableable as _, IndexPath};
use sqlly_core::{CellValue, ConnectionProfile};
use sqlly_datatable::SqllyDataTable;
use sqlly_retrieval::{ArtifactScanReport, ParameterKind, ProjectOpenReport};

use crate::lance::theme::Theme;
use crate::tool_dialog::{ToolQuerySet, build_result_grid};

use super::view_model::{OperationPhase, OperationState};
use super::view_support::{
    column, error_text, field, note, note_text, resizable_pane, section_label, status_line,
    warning_text,
};
use model::{BindingDraft, OpenedProject, parameters_of};

/// Emitted when the project changed on disk (saved or exported).
#[derive(Debug, Clone)]
pub enum ProjectsEvent {
    Saved(PathBuf),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProjectError {
    pub key: &'static str,
    pub detail: String,
    /// Why the manifest is invalid, as data, worded in the app language
    /// when shown; `detail` holds the English text.
    pub problem: Option<sqlly_retrieval::ProjectProblem>,
    /// File-count or byte-size limit hit while scanning or exporting, worded
    /// in the app language when shown.
    pub scan_limit: Option<model::ProjectScanLimit>,
}

/// The scan of what an export would write, and whether the user reviewed
/// its findings.
#[derive(Debug, Clone)]
pub(crate) struct ExportReview {
    pub report: ArtifactScanReport,
    pub acknowledged: bool,
}

pub struct ProjectsView {
    project: Option<OpenedProject>,
    draft: BindingDraft,
    report: Option<ProjectOpenReport>,
    export_review: Option<ExportReview>,
    lance_profiles: Vec<ConnectionProfile>,
    load_operation: OperationState,
    open_operation: OperationState,
    save_operation: OperationState,
    error: Option<ProjectError>,
    status: Option<(&'static str, String)>,
    environment_select: Entity<SelectState<Vec<String>>>,
    connection_selects: Vec<(String, Entity<SelectState<Vec<String>>>)>,
    text_inputs: Vec<(String, Entity<InputState>)>,
    scan_grid: Option<Entity<SqllyDataTable>>,
    bound_grid: Option<Entity<SqllyDataTable>>,
    missing_grid: Option<Entity<SqllyDataTable>>,
    export_grid: Option<Entity<SqllyDataTable>>,
    controls_dirty: bool,
    syncing_controls: bool,
    path_prompt: Option<Task<()>>,
    focus_handle: FocusHandle,
    focus_pending: bool,
    closed: bool,
    control_subscriptions: Vec<Subscription>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<ProjectsEvent> for ProjectsView {}

impl Focusable for ProjectsView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl ProjectsView {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let environment_select =
            cx.new(|cx| SelectState::new(Vec::<String>::new(), None, window, cx));
        let mut subscriptions = vec![cx.subscribe_in(
            &environment_select,
            window,
            |this, select, event: &SelectEvent<Vec<String>>, _window, cx| {
                if this.syncing_controls || !matches!(event, SelectEvent::Confirm(Some(_))) {
                    return;
                }
                let Some(row) = select.read(cx).selected_index(cx).map(|index| index.row) else {
                    return;
                };
                // Row 0 is "no environment".
                this.draft.environment = row.checked_sub(1).and_then(|index| {
                    this.project
                        .as_ref()?
                        .manifest
                        .environments
                        .keys()
                        .nth(index)
                        .cloned()
                });
                this.invalidate_report();
                cx.notify();
            },
        )];
        subscriptions.push(super::op_host::observe_localization_changed(
            window,
            cx,
            |this, _window, cx| {
                this.controls_dirty = true;
                this.rebuild_grids(cx);
                cx.notify();
            },
        ));
        Self {
            project: None,
            draft: BindingDraft::default(),
            report: None,
            export_review: None,
            lance_profiles: lance_profiles(),
            load_operation: OperationState::default(),
            open_operation: OperationState::default(),
            save_operation: OperationState::default(),
            error: None,
            status: None,
            environment_select,
            connection_selects: Vec::new(),
            text_inputs: Vec::new(),
            scan_grid: None,
            bound_grid: None,
            missing_grid: None,
            export_grid: None,
            controls_dirty: true,
            syncing_controls: false,
            path_prompt: None,
            focus_handle: cx.focus_handle(),
            focus_pending: false,
            closed: false,
            control_subscriptions: Vec::new(),
            _subscriptions: subscriptions,
        }
    }

    pub fn request_focus(&mut self, cx: &mut Context<Self>) {
        self.focus_pending = true;
        cx.notify();
    }

    /// Re-reads the open project folder and the saved Lance connections.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.lance_profiles = lance_profiles();
        self.controls_dirty = true;
        if let Some(dir) = self.project.as_ref().map(|project| project.dir.clone()) {
            self.load_project(dir, cx);
        }
        cx.notify();
    }

    pub fn cancel_active_operation(&mut self, cx: &mut Context<Self>) -> bool {
        let cancelled = super::op_host::cancel_all(&mut [
            &mut self.load_operation,
            &mut self.open_operation,
            &mut self.save_operation,
        ]);
        if cancelled {
            cx.notify();
        }
        cancelled
    }

    pub fn shutdown(&mut self) {
        self.closed = true;
        self.path_prompt = None;
        super::op_host::close_all(&mut [
            &mut self.load_operation,
            &mut self.open_operation,
            &mut self.save_operation,
        ]);
    }

    fn busy(&self) -> bool {
        self.load_operation.is_active()
            || self.open_operation.is_active()
            || self.save_operation.is_active()
    }

    /// Any change to the bindings makes the last open report stale.
    fn invalidate_report(&mut self) {
        self.report = None;
        self.bound_grid = None;
        self.missing_grid = None;
    }

    fn rebuild_grids(&mut self, cx: &mut Context<Self>) {
        self.scan_grid = self
            .project
            .as_ref()
            .and_then(|project| render::scan_grid(&project.scan, cx));
        self.export_grid = self
            .export_review
            .as_ref()
            .and_then(|review| render::scan_grid(&review.report, cx));
        match &self.report {
            Some(report) => {
                self.bound_grid = render::bound_grid(report, cx);
                self.missing_grid = render::missing_grid(report, cx);
            }
            None => {
                self.bound_grid = None;
                self.missing_grid = None;
            }
        }
    }

    /// Rebuilds the per-parameter controls when a project is opened or the
    /// connection list changed. Needs the window, so it runs from render.
    fn sync_controls(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.controls_dirty {
            return;
        }
        self.controls_dirty = false;
        self.syncing_controls = true;
        self.control_subscriptions.clear();
        self.connection_selects.clear();
        self.text_inputs.clear();
        if let Some(project) = &self.project {
            let manifest = project.manifest.clone();
            let mut environments = vec![crate::localization::text("lance.projects.no_environment")];
            environments.extend(manifest.environments.keys().cloned());
            let selected = self
                .draft
                .environment
                .as_ref()
                .and_then(|name| manifest.environments.keys().position(|key| key == name))
                .map_or(0, |index| index + 1);
            self.environment_select.update(cx, |select, cx| {
                select.set_items(environments, window, cx);
                select.set_selected_index(Some(IndexPath::new(selected)), window, cx);
            });
            let names: Vec<String> = self
                .lance_profiles
                .iter()
                .map(|profile| profile.name.clone())
                .collect();
            for parameter in parameters_of(&manifest, ParameterKind::Connection) {
                let current = self.draft.values.get(&parameter).and_then(|value| {
                    self.lance_profiles
                        .iter()
                        .position(|profile| profile.id.0.to_string() == *value)
                });
                let items = names.clone();
                let select =
                    cx.new(|cx| SelectState::new(items, current.map(IndexPath::new), window, cx));
                let name = parameter.clone();
                self.control_subscriptions.push(cx.subscribe_in(
                    &select,
                    window,
                    move |this, select, event: &SelectEvent<Vec<String>>, _window, cx| {
                        if this.syncing_controls || !matches!(event, SelectEvent::Confirm(Some(_)))
                        {
                            return;
                        }
                        let id = select
                            .read(cx)
                            .selected_index(cx)
                            .and_then(|index| this.lance_profiles.get(index.row))
                            .map(|profile| profile.id.0.to_string());
                        if let Some(id) = id {
                            this.draft.values.insert(name.clone(), id);
                            this.invalidate_report();
                            cx.notify();
                        }
                    },
                ));
                self.connection_selects.push((parameter, select));
            }
            for parameter in parameters_of(&manifest, ParameterKind::Text) {
                let value = self
                    .draft
                    .values
                    .get(&parameter)
                    .cloned()
                    .unwrap_or_default();
                let input = cx.new(|cx| InputState::new(window, cx).default_value(value));
                let name = parameter.clone();
                self.control_subscriptions.push(cx.subscribe_in(
                    &input,
                    window,
                    move |this, input, event: &InputEvent, _window, cx| {
                        if let InputEvent::Change = event
                            && !this.syncing_controls
                        {
                            let value = input.read(cx).value().to_string();
                            this.draft.values.insert(name.clone(), value);
                            this.invalidate_report();
                            cx.notify();
                        }
                    },
                ));
                self.text_inputs.push((parameter, input));
            }
        }
        self.syncing_controls = false;
    }
}

/// Saved connections that can hold a project's datasets.
fn lance_profiles() -> Vec<ConnectionProfile> {
    crate::connection::ConnectionStore::global()
        .list()
        .into_iter()
        .filter(|profile| profile.database_type.is_lance())
        .collect()
}

impl Render for ProjectsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.focus_pending {
            self.focus_pending = false;
            window.focus(&self.focus_handle, cx);
        }
        self.sync_controls(window, cx);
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
            .child(self.render_toolbar(cx))
            .child(crate::lance::view_support::verdict_inset(
                self.render_verdict(),
            ))
            .children(self.render_status())
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .gap(px(Theme::scaled(10.0)))
                    .p(px(Theme::scaled(12.0)))
                    .child(self.render_body(cx)),
            )
    }
}

impl Drop for ProjectsView {
    fn drop(&mut self) {
        self.shutdown();
    }
}
