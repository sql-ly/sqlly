//! DevOps section: source control, deployments, Direct Lake sources, library
//! variables, jobs and alerts. Nothing loads or changes without a click, and
//! every change is confirmed in one dialog that names the target and what
//! the change does.

mod alerts;
mod deploy;
mod jobs;
mod models;
mod source_control;

use std::hash::{Hash as _, Hasher as _};

use sqlly_datatable::{CellValue as GridCell, Column, ColumnKind, GridData, SqllyDataTable};
use sqlly_fabric::devops::{
    SendError, deploy::DeployReview, failed_after_start, git::SyncStatus, may_have_been_applied,
    runs::StartOutcome, schedule_edit::StoredSchedule,
};
#[cfg(not(target_arch = "wasm32"))]
use sqlly_fabric::rest::{FabricClient, FabricTransport, Sleeper};
#[cfg(not(target_arch = "wasm32"))]
use sqlly_fabric::write_plan::ConfirmedWrite;
use sqlly_fabric::write_plan::{Confirmation, WritePlan};

#[cfg(not(target_arch = "wasm32"))]
use super::super::banners::SentChange;
use super::super::grid_cache::GridCache;
use super::super::*;
use super::PanelQueryResult;
use crate::dialog::{Dialog, DialogFrame};

pub(super) const ICON: AppIcon = AppIcon::RefreshSchema;

type TextGrid = GridCache<u64, Entity<SqllyDataTable>>;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Tab {
    #[default]
    SourceControl,
    Deploy,
    Sources,
    Variables,
    Jobs,
    Alerts,
}

/// An option of the workspace and item pickers.
#[derive(Clone)]
struct Choice {
    id: String,
    title: SharedString,
}

impl SelectItem for Choice {
    type Value = String;

    fn title(&self) -> SharedString {
        self.title.clone()
    }

    fn value(&self) -> &String {
        &self.id
    }

    fn matches(&self, query: &str) -> bool {
        self.title.to_lowercase().contains(&query.to_lowercase())
    }
}

type ChoicePicker = Entity<SelectState<SearchableVec<Choice>>>;

/// One line of text with how loud it is.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Line {
    tone: Severity,
    text: String,
}

impl Line {
    fn new(tone: Severity, text: String) -> Self {
        Self { tone, text }
    }
}

/// What a confirmed change sends, with the state the user reviewed.
#[derive(Clone)]
enum Action {
    Commit {
        workspace: String,
        reviewed: SyncStatus,
    },
    Update {
        workspace: String,
        reviewed: SyncStatus,
    },
    Deploy(DeployReview),
    Start {
        key: ResourceKey,
        job_type: String,
    },
    Cancel,
    NewSchedule {
        key: ResourceKey,
        job_type: String,
        existing: usize,
    },
    ChangeSchedule(StoredSchedule),
}

/// A change waiting for the user's yes.
struct Confirm {
    plan: WritePlan,
    action: Action,
    title: String,
    button: String,
    lines: Vec<Line>,
    sending: bool,
}

#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
enum Done {
    Sent,
    Started(StartOutcome),
}

pub(in crate::fabric_studio) struct PanelState {
    tab: Tab,
    /// What the last change did, or why it did not happen.
    outcome: Option<Line>,
    confirm: Option<Confirm>,
    frame: DialogFrame,
    dialog_focus: FocusHandle,
    typed_name: Entity<InputState>,
    workspace: Option<String>,
    workspace_picker: ChoicePicker,
    item_picker: ChoicePicker,
    /// The generation, inventory and workspace the pickers were filled for.
    picker_sig: Option<(u64, u64, Option<String>)>,
    /// The generation the text fields belong to.
    fields_generation: u64,
    git: source_control::GitTab,
    deploy: deploy::DeployTab,
    models: models::ModelsTab,
    jobs: jobs::JobsTab,
    alerts: alerts::AlertsTab,
}

fn text_field(
    placeholder: &'static str,
    window: &mut Window,
    cx: &mut Context<FabricStudioView>,
) -> Entity<InputState> {
    cx.new(|cx| {
        InputState::new(window, cx).placeholder(crate::localization::input_placeholder(
            window,
            cx,
            placeholder,
        ))
    })
}

fn choice_picker(window: &mut Window, cx: &mut Context<FabricStudioView>) -> ChoicePicker {
    cx.new(|cx| {
        SelectState::new(SearchableVec::new(Vec::<Choice>::new()), None, window, cx)
            .searchable(true)
    })
}

impl PanelState {
    pub(super) fn new(window: &mut Window, cx: &mut Context<FabricStudioView>) -> Self {
        let workspace_picker = choice_picker(window, cx);
        let item_picker = choice_picker(window, cx);
        cx.subscribe_in(
            &workspace_picker,
            window,
            |this: &mut FabricStudioView, _, ev: &SelectEvent<SearchableVec<Choice>>, _w, cx| {
                let SelectEvent::Confirm(id) = ev;
                if let Some(id) = id.clone() {
                    this.pick_devops_workspace(id, cx);
                }
            },
        )
        .detach();
        cx.subscribe_in(
            &item_picker,
            window,
            |this: &mut FabricStudioView, _, ev: &SelectEvent<SearchableVec<Choice>>, _w, cx| {
                let SelectEvent::Confirm(id) = ev;
                if let Some(id) = id.clone() {
                    this.pick_job_item(id, cx);
                }
            },
        )
        .detach();
        Self {
            tab: Tab::default(),
            outcome: None,
            confirm: None,
            frame: DialogFrame::new_auto(Theme::scaled(560.0)),
            dialog_focus: cx.focus_handle(),
            typed_name: text_field("fabric_studio.devops.confirm_name_placeholder", window, cx),
            workspace: None,
            workspace_picker,
            item_picker,
            picker_sig: None,
            fields_generation: 0,
            git: source_control::GitTab::new(window, cx),
            deploy: deploy::DeployTab::new(window, cx),
            models: models::ModelsTab::default(),
            jobs: jobs::JobsTab::new(window, cx),
            alerts: alerts::AlertsTab::new(window, cx),
        }
    }

    /// Drops everything loaded for the previous account or sample.
    pub(super) fn reset(&mut self) {
        self.outcome = None;
        self.confirm = None;
        self.workspace = None;
        self.git.clear();
        self.deploy.clear();
        self.models = models::ModelsTab::default();
        self.jobs.clear();
        self.alerts.clear();
    }
}

/// Sends a confirmed change. Each call reads the current state first and
/// refuses if it is not what the user reviewed.
#[cfg(not(target_arch = "wasm32"))]
async fn perform<T: FabricTransport + ?Sized, S: Sleeper + ?Sized>(
    client: &FabricClient<'_, T, S>,
    write: ConfirmedWrite,
    action: &Action,
) -> Result<Done, SendError> {
    match action {
        Action::Commit {
            workspace,
            reviewed,
        }
        | Action::Update {
            workspace,
            reviewed,
        } => client.send_git_write(write, workspace, reviewed).await?,
        Action::Deploy(reviewed) => client.send_deployment(write, reviewed).await?,
        Action::Start { key, job_type } => {
            return Ok(Done::Started(client.start_job(write, key, job_type).await?));
        }
        Action::Cancel => client.cancel_job(write).await?,
        Action::NewSchedule {
            key,
            job_type,
            existing,
        } => {
            client
                .send_new_schedule(write, key, job_type, *existing)
                .await?
        }
        Action::ChangeSchedule(reviewed) => client.send_schedule_change(write, reviewed).await?,
    }
    Ok(Done::Sent)
}

/// What came of a confirmed change.
#[cfg(not(target_arch = "wasm32"))]
fn sent_line(action: &Action, result: &Result<Result<Done, SendError>, Failure>) -> Line {
    match result {
        Ok(result) => outcome_line(action, result),
        // The token was refused before anything was sent.
        Err(f) => Line::new(
            Severity::Error,
            tf(
                "fabric_studio.devops.send_failed",
                &[("message", failure_line(f).as_str())],
            ),
        ),
    }
}

/// What to tell the user once a change was sent.
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
fn outcome_line(action: &Action, result: &Result<Done, SendError>) -> Line {
    match result {
        Ok(Done::Sent) => Line::new(
            Severity::Info,
            t(match action {
                Action::Commit { .. } => "fabric_studio.devops.done_commit",
                Action::Update { .. } => "fabric_studio.devops.done_update",
                Action::Deploy(_) => "fabric_studio.devops.done_deploy",
                Action::Cancel => "fabric_studio.devops.done_cancel",
                _ => "fabric_studio.devops.done_schedule",
            }),
        ),
        Ok(Done::Started(StartOutcome::Accepted { run_id: Some(id) })) => Line::new(
            Severity::Info,
            tf("fabric_studio.devops.started_run", &[("id", id.as_str())]),
        ),
        Ok(Done::Started(StartOutcome::Accepted { run_id: None })) => {
            Line::new(Severity::Info, t("fabric_studio.devops.started_no_id"))
        }
        Ok(Done::Started(StartOutcome::FoundAfterLostAnswer { run })) => Line::new(
            Severity::Warning,
            tf(
                "fabric_studio.devops.started_found",
                &[("id", run.id.as_str())],
            ),
        ),
        Ok(Done::Started(StartOutcome::Unknown { error })) => Line::new(
            Severity::Error,
            tf(
                "fabric_studio.devops.started_unknown",
                &[("message", api_error_line(error).as_str())],
            ),
        ),
        Err(SendError::ChangedSinceReview) => {
            Line::new(Severity::Warning, t("fabric_studio.devops.changed_since"))
        }
        Err(SendError::Api(ApiError::OperationPending { .. })) => {
            Line::new(Severity::Warning, t("fabric_studio.devops.still_running"))
        }
        Err(SendError::Api(e)) if failed_after_start(e) => Line::new(
            Severity::Error,
            tf(
                "fabric_studio.devops.failed_after_start",
                &[("message", api_error_line(e).as_str())],
            ),
        ),
        Err(SendError::Api(e)) if may_have_been_applied(e) => Line::new(
            Severity::Error,
            tf(
                "fabric_studio.devops.maybe_applied",
                &[("message", api_error_line(e).as_str())],
            ),
        ),
        Err(SendError::Api(e)) => Line::new(
            Severity::Error,
            tf(
                "fabric_studio.devops.send_failed",
                &[("message", api_error_line(e).as_str())],
            ),
        ),
    }
}

fn tone_color(tone: Severity) -> Hsla {
    match tone {
        Severity::Info => Theme::text(),
        Severity::Warning => Theme::warning(),
        Severity::Error => Theme::error(),
    }
}

fn render_line(line: &Line) -> Div {
    let glyph = match line.tone {
        Severity::Info => None,
        Severity::Warning => Some(IconName::TriangleAlert),
        Severity::Error => Some(IconName::CircleX),
    };
    div()
        .flex()
        .flex_row()
        .items_start()
        .gap(s(6.0))
        .children(glyph.map(|g| {
            div()
                .flex_none()
                .child(Icon::new(g).text_color(tone_color(line.tone)))
        }))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .whitespace_normal()
                .text_color(Theme::text())
                .child(line.text.clone()),
        )
}

fn heading(text: String) -> Div {
    div()
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(Theme::text())
        .child(text)
}

fn hint(text: String) -> Div {
    div()
        .whitespace_normal()
        .text_size(px(Theme::font_size_ratio(0.88)))
        .text_color(Theme::text_dim())
        .child(text)
}

fn labelled(label: String, field: impl IntoElement) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(s(4.0))
        .child(hint(label))
        .child(field)
}

fn toolbar() -> Div {
    div()
        .flex_none()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(s(8.0))
        .px(s(16.0))
        .py(s(8.0))
        .border_b_1()
        .border_color(Theme::border())
}

/// A page that scrolls as a whole.
fn page(id: &'static str) -> Stateful<Div> {
    div()
        .id(id)
        .size_full()
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .gap(s(12.0))
        .px(s(16.0))
        .py(s(12.0))
}

/// Names on one line, cut after a few with how many are left.
fn name_list(names: &[String]) -> String {
    const SHOWN: usize = 12;
    let mut out = names
        .iter()
        .take(SHOWN)
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    if names.len() > SHOWN {
        out.push(' ');
        out.push_str(&tf(
            "fabric_studio.devops.and_more",
            &[("count", (names.len() - SHOWN).to_string().as_str())],
        ));
    }
    out
}

/// A read-only grid, rebuilt only when its text changes.
fn text_grid(
    cache: &TextGrid,
    headers: Vec<(String, f32)>,
    rows: Vec<Vec<String>>,
    cx: &mut Context<FabricStudioView>,
) -> Option<Entity<SqllyDataTable>> {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for (title, _) in &headers {
        title.hash(&mut hasher);
    }
    rows.hash(&mut hasher);
    cache.get_or_build(hasher.finish(), || {
        let columns = headers
            .into_iter()
            .map(|(title, w)| Column::new(title, ColumnKind::Text, w))
            .collect();
        let cells = rows
            .into_iter()
            .map(|r| r.into_iter().map(GridCell::Text).collect())
            .collect();
        let data = GridData::new(columns, cells).unwrap_or_else(|_| {
            GridData::new(Vec::new(), Vec::new()).expect("an empty grid is valid")
        });
        let view = SqllyDataTable::builder(data)
            .config(Default::default())
            .context_menu_visibility(crate::grid_bridge::grid_menu_tooltip_policy)
            .theme(crate::grid_bridge::build_grid_theme())
            .build(cx);
        Some(cx.new(|_| view))
    })
}

impl FabricStudioView {
    pub(super) fn render_devops(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if self.state.inventory.ready().is_none() {
            return self.render_not_loaded(cx);
        }
        self.sync_devops_pickers(window, cx);
        let view = cx.entity().downgrade();
        let tab = self.panels.devops.tab;
        let tabs = segmented_control(
            "fabric-devops-tabs",
            [
                (
                    Tab::SourceControl,
                    t("fabric_studio.devops.tab_source_control"),
                ),
                (Tab::Deploy, t("fabric_studio.devops.tab_deploy")),
                (Tab::Sources, t("fabric_studio.devops.tab_sources")),
                (Tab::Variables, t("fabric_studio.devops.tab_variables")),
                (Tab::Jobs, t("fabric_studio.devops.tab_jobs")),
                (Tab::Alerts, t("fabric_studio.devops.tab_alerts")),
            ],
            tab,
            move |tab, _w, cx| {
                let _ = view.update(cx, |this, cx| {
                    this.panels.devops.tab = tab;
                    cx.notify();
                });
            },
        );
        let header = self.section_header(Section::DevOps, cx).child(tabs);
        let body = match tab {
            Tab::SourceControl => self.render_source_control(window, cx),
            Tab::Deploy => self.render_deploy(window, cx),
            Tab::Sources => self.render_model_sources(cx),
            Tab::Variables => self.render_variables(cx),
            Tab::Jobs => self.render_jobs(window, cx),
            Tab::Alerts => self.render_alerts(window, cx),
        };
        let outcome = self.panels.devops.outcome.as_ref().map(|line| {
            div()
                .flex_none()
                .flex()
                .flex_row()
                .items_center()
                .gap(s(8.0))
                .px(s(16.0))
                .py(s(8.0))
                .border_b_1()
                .border_color(Theme::border())
                .bg(Theme::row_hover())
                .child(render_line(line).flex_1().min_w_0())
                .child(
                    Button::new("fabric-devops-outcome-close")
                        .xsmall()
                        .ghost()
                        .icon(Icon::empty().path(AppIcon::Close.path()))
                        .tooltip(t("fabric_studio.devops.dismiss"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.panels.devops.outcome = None;
                            cx.notify();
                        })),
                )
        });
        let dialog = self.render_devops_confirm(window, cx);
        div()
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .child(header)
            .children(outcome)
            .child(div().flex_1().min_h_0().child(body))
            .children(dialog)
            .into_any_element()
    }

    /// Retry of the tab on show.
    pub(super) fn reload_devops(&mut self, cx: &mut Context<Self>) {
        match self.panels.devops.tab {
            Tab::SourceControl => self.load_git_status(cx),
            Tab::Deploy => match self.state.envs.pipelines.ready() {
                None => self.load_pipelines(cx),
                Some(_) => self.review_devops_deployment(cx),
            },
            Tab::Sources => self.load_model_sources(cx),
            Tab::Variables => self.load_variables(cx),
            Tab::Jobs => self.load_job_item(cx),
            Tab::Alerts => {}
        }
    }

    pub(super) fn apply_devops_query(
        &mut self,
        _request: u64,
        _result: PanelQueryResult,
        _cx: &mut Context<Self>,
    ) {
    }

    // ---- workspace and item pickers ---------------------------------------

    fn sync_devops_pickers(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.panels.devops.fields_generation != self.generation {
            self.panels.devops.fields_generation = self.generation;
            self.clear_devops_fields(window, cx);
        }
        if self.panels.devops.workspace.is_none() {
            let selected = self.state.selected.as_ref().map(|k| k.workspace_id.clone());
            let first = self
                .state
                .inventory
                .ready()
                .and_then(|inv| inv.workspaces.first())
                .map(|w| w.id.clone());
            self.panels.devops.workspace = selected.or(first);
        }
        let workspace = self.panels.devops.workspace.clone();
        let sig = (self.generation, self.state.inv_rev, workspace.clone());
        if self.panels.devops.picker_sig.as_ref() == Some(&sig) {
            return;
        }
        let Some(inv) = self.state.inventory.ready() else {
            return;
        };
        let workspaces: Vec<Choice> = inv
            .workspaces
            .iter()
            .map(|w| Choice {
                id: w.id.clone(),
                title: workspace_title(w).into(),
            })
            .collect();
        let items: Vec<Choice> = inv
            .items
            .iter()
            .filter(|i| Some(&i.key.workspace_id) == workspace.as_ref() && jobs::has_jobs(i))
            .map(|i| Choice {
                id: i.key.item_id.clone(),
                title: format!("{} ({})", i.display_name, item_type_label(&i.item_type)).into(),
            })
            .collect();
        let item = self.panels.devops.jobs.item_id();
        for (picker, options, chosen) in [
            (
                self.panels.devops.workspace_picker.clone(),
                workspaces,
                workspace,
            ),
            (self.panels.devops.item_picker.clone(), items, item),
        ] {
            picker.update(cx, |st, cx| {
                st.set_items(SearchableVec::new(options), window, cx);
                match &chosen {
                    Some(id) => st.set_selected_value(id, window, cx),
                    None => st.set_selected_index(None, window, cx),
                }
            });
        }
        self.panels.devops.picker_sig = Some(sig);
    }

    fn clear_devops_fields(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let p = &self.panels.devops;
        for field in [&p.git.comment, &p.deploy.note, &p.alerts.subject] {
            field.update(cx, |st, cx| st.set_value("", window, cx));
        }
        p.jobs
            .parameters
            .update(cx, |st, cx| st.set_value("", window, cx));
    }

    fn pick_devops_workspace(&mut self, id: String, cx: &mut Context<Self>) {
        let p = &mut self.panels.devops;
        if p.workspace.as_ref() == Some(&id) {
            return;
        }
        p.workspace = Some(id);
        p.outcome = None;
        p.git.clear();
        p.models = models::ModelsTab::default();
        p.jobs.clear();
        cx.notify();
    }

    /// The picked workspace's id and name.
    fn devops_workspace(&self) -> Option<(String, String)> {
        let id = self.panels.devops.workspace.clone()?;
        let name = self
            .state
            .inventory
            .ready()?
            .workspace(&id)?
            .display_name
            .clone();
        Some((id, name))
    }

    /// An answer for a workspace the user has since left is dropped.
    #[cfg(not(target_arch = "wasm32"))]
    fn devops_workspace_is(&self, id: &str) -> bool {
        self.panels.devops.workspace.as_deref() == Some(id)
    }

    fn devops_workspace_picker(&self) -> Div {
        div().w(s(300.0)).child(
            Select::new(&self.panels.devops.workspace_picker)
                .small()
                .menu_width(s(380.0)),
        )
    }

    /// "Reading…", with a count once the sweep reports one.
    fn devops_loading(&self) -> AnyElement {
        let body = match self.panels.progress(Section::DevOps) {
            Some((done, total)) if total > 0 => tf(
                "fabric_studio.devops.reading_progress",
                &[
                    ("done", done.to_string().as_str()),
                    ("total", total.to_string().as_str()),
                ],
            ),
            _ => String::new(),
        };
        self.render_center_state(
            AppIcon::Loading,
            t("fabric_studio.devops.reading"),
            body,
            None,
        )
    }

    // ---- confirming a change ----------------------------------------------

    fn open_devops_confirm(
        &mut self,
        confirm: Confirm,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let typed = confirm.plan.needs_typed_target();
        let p = &mut self.panels.devops;
        p.outcome = None;
        p.confirm = Some(confirm);
        p.frame = DialogFrame::new_auto(Theme::scaled(560.0));
        let field = p.typed_name.clone();
        let focus = p.dialog_focus.clone();
        field.update(cx, |st, cx| st.set_value("", window, cx));
        if typed {
            field.update(cx, |st, cx| st.focus(window, cx));
        } else {
            window.focus(&focus, cx);
        }
        cx.notify();
    }

    fn close_devops_confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Once sent, the answer is what tells the user what happened.
        if self
            .panels
            .devops
            .confirm
            .as_ref()
            .is_some_and(|c| c.sending)
        {
            return;
        }
        self.panels.devops.confirm = None;
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    fn render_devops_confirm(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        let p = &self.panels.devops;
        let confirm = p.confirm.as_ref()?;
        let typed = p.typed_name.read(cx).value();
        let needs_name = confirm.plan.needs_typed_target();
        let ready = !confirm.sending && (!needs_name || typed.trim() == confirm.plan.target.trim());
        let sending = confirm.sending;
        let label = if sending {
            t("fabric_studio.devops.sending")
        } else {
            confirm.button.clone()
        };
        let mut ok = Button::new("fabric-devops-confirm-ok")
            .label(label)
            .disabled(!ready)
            .on_click(cx.listener(|this, _, _, cx| this.send_devops_confirmed(cx)));
        ok = if needs_name {
            ok.danger()
        } else {
            ok.primary()
        };
        let name_field = needs_name.then(|| {
            labelled(
                tf(
                    "fabric_studio.devops.confirm_type_name",
                    &[("name", confirm.plan.target.as_str())],
                ),
                Input::new(&p.typed_name).disabled(sending),
            )
        });
        let lines: Vec<Div> = confirm.lines.iter().map(render_line).collect();
        let title = confirm.title.clone();
        let focus = p.dialog_focus.clone();
        Some(
            Dialog::new("fabric-devops-confirm", |this: &mut Self| {
                &mut this.panels.devops.frame
            })
            .title(title)
            // The dialog covers this section, not the window, so it stays
            // where it is centred.
            .movable(false)
            .resizable(false)
            .use_default_close(false)
            .dismiss_on_scrim_click(false)
            .track_focus(&focus)
            .on_close(|this, window, cx| this.close_devops_confirm(window, cx))
            .children_body(lines)
            .children_body(name_field)
            .button(
                Button::new("fabric-devops-confirm-cancel")
                    .label(t("fabric_studio.devops.cancel"))
                    .disabled(sending)
                    .on_click(
                        cx.listener(|this, _, window, cx| this.close_devops_confirm(window, cx)),
                    ),
            )
            .button(ok)
            .build(self, window, cx),
        )
    }

    fn send_devops_confirmed(&mut self, cx: &mut Context<Self>) {
        let typed = self.panels.devops.typed_name.read(cx).value().to_string();
        let sample = self.state.is_sample();
        let p = &mut self.panels.devops;
        let Some(confirm) = p.confirm.as_mut().filter(|c| !c.sending) else {
            return;
        };
        let how = if confirm.plan.needs_typed_target() {
            Confirmation::TypedTarget(typed)
        } else {
            Confirmation::Accepted
        };
        let Ok(write) = confirm.plan.clone().confirm(&how) else {
            return;
        };
        if sample {
            p.confirm = None;
            p.outcome = Some(Line::new(
                Severity::Info,
                t("fabric_studio.devops.sample_not_sent"),
            ));
            cx.notify();
            return;
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            confirm.sending = true;
            let action = confirm.action.clone();
            let target = confirm.plan.target.clone();
            cx.notify();
            let sent = action.clone();
            let late = action.clone();
            let change = self.devops_change(&action, target);
            self.send_change(
                sqlly_fabric::rest::FABRIC_SCOPE,
                Op::Panel(Section::DevOps),
                change,
                cx,
                async move |live, _progress| perform(&live.client(), write, &sent).await,
                move |result| {
                    let line = sent_line(&late, result);
                    (line.tone, line.text)
                },
                move |this, result, cx| {
                    this.panels.devops.confirm = None;
                    this.panels.devops.outcome = Some(sent_line(&action, &result));
                    if result.is_ok() {
                        this.after_devops_change(&action, cx);
                    }
                    cx.notify();
                },
            );
        }
        #[cfg(target_arch = "wasm32")]
        drop(write);
    }

    /// Names the change by the workspace it changes.
    #[cfg(not(target_arch = "wasm32"))]
    fn devops_change(&self, action: &Action, target: String) -> SentChange {
        match action {
            Action::Commit { workspace, .. } | Action::Update { workspace, .. } => {
                self.sent_change(Some(workspace), target)
            }
            Action::Deploy(review) => {
                let stage = &review.target;
                let mut change = self.sent_change(stage.workspace_id.as_deref(), target);
                if let Some(name) = &stage.workspace_name {
                    change.workspace = Some(name.clone());
                }
                change
            }
            Action::Start { key, .. } | Action::NewSchedule { key, .. } => {
                self.sent_change(Some(&key.workspace_id), target)
            }
            Action::Cancel | Action::ChangeSchedule(_) => {
                let item = self.job_item().map(|(item, _)| item.key.workspace_id);
                self.sent_change(item.as_deref(), target)
            }
        }
    }

    /// Shows the state as it is now, also after a failure: the change may
    /// have been refused because something else changed first.
    #[cfg(not(target_arch = "wasm32"))]
    fn after_devops_change(&mut self, action: &Action, cx: &mut Context<Self>) {
        match action {
            Action::Commit { workspace, .. } | Action::Update { workspace, .. } => {
                if self.devops_workspace_is(workspace) {
                    self.load_git_status(cx);
                }
            }
            Action::Deploy(review) => {
                self.panels.devops.deploy.clear();
                self.state.envs.details.remove(&review.pipeline_id);
                self.load_selected_detail(cx);
            }
            _ => self.load_job_item(cx),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lost_answer_is_never_reported_as_not_sent() {
        let lost = Err(SendError::Api(ApiError::Transport("timed out".into())));
        let refused = Err(SendError::Api(ApiError::Forbidden {
            message: "no".into(),
            request_id: None,
        }));
        let lost = outcome_line(&Action::Cancel, &lost);
        let refused = outcome_line(&Action::Cancel, &refused);
        assert!(
            lost.text
                .starts_with(&t("fabric_studio.devops.maybe_applied")[..10])
        );
        assert_ne!(lost.text, refused.text);
        assert_eq!(lost.tone, Severity::Error);
    }

    #[test]
    fn long_name_lists_say_how_many_are_left() {
        let names: Vec<String> = (0..15).map(|n| format!("t{n}")).collect();
        let text = name_list(&names);
        assert!(text.contains("t11") && !text.contains("t12"));
        assert!(text.contains('3'));
        assert_eq!(name_list(&names[..2]), "t0, t1");
    }
}
