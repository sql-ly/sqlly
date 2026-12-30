//! Report Servers workbench tab: what is on a Reporting Services or Power BI
//! Report Server, which reports a schema change breaks, and moving reports
//! between servers and folders.
//!
//! One place (a saved server or a folder of files) is open at a time and every
//! section works on it. Long work runs through [`ReportServersView::start`],
//! one job at a time, with progress and a Stop button.

mod compare_ui;
mod deploy_ui;
mod export_ui;
mod impact_ui;
mod mapping_ui;
mod reports_ui;
mod review_ui;
mod rows;
mod scope;
mod servers_ui;
#[cfg(test)]
mod tests;
mod upgrade_ui;
mod usage_ui;
mod work;

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use gpui::{
    AnyElement, App, Context, Div, Entity, EventEmitter, FocusHandle, Focusable, FontWeight,
    IntoElement, ParentElement, Render, Styled, Subscription, Window, div, prelude::*, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::checkbox::Checkbox;
use gpui_component::input::{Input, InputState};
use gpui_component::scroll::ScrollableElement as _;
use gpui_component::select::{Select, SelectEvent, SelectState};
use gpui_component::{Disableable as _, Icon, Sizable as _};
use sqlly_datatable::SqllyDataTable;
use sqlly_ssrs::SsrsError;
use sqlly_ssrs::impact::{Impact, ImpactTarget};
use sqlly_ssrs::plan::OverwritePolicy;
use sqlly_ssrs::profiles::{ProfileStore, ServerProfile};
use sqlly_ssrs::secret::KeyringSecretStore;
use sqlly_ssrs::usage::{UnusedReport, UsageLog};

use crate::fabric_studio::grid_cache::GridCache;
use crate::icon_catalog::AppIcon;
use crate::localization::{count, format as tf, text as t};
use crate::theme::Theme;
use crate::tool_dialog::{ToolQuerySet, build_result_grid};
use rows::say;
use scope::Scope;
use work::{Finished, Opened, PlaceRef, Prepared, Reporter, Saved};

pub const KEY_CONTEXT: &str = "ReportServers";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Section {
    Servers,
    Reports,
    Impact,
    Export,
    Deploy,
    Compare,
    Usage,
    Upgrade,
}

impl Section {
    const ALL: [Self; 8] = [
        Self::Servers,
        Self::Reports,
        Self::Impact,
        Self::Export,
        Self::Deploy,
        Self::Compare,
        Self::Usage,
        Self::Upgrade,
    ];

    fn label(self) -> String {
        t(match self {
            Self::Servers => "report_servers.sections.servers",
            Self::Reports => "report_servers.sections.reports",
            Self::Impact => "report_servers.sections.impact",
            Self::Export => "report_servers.sections.export",
            Self::Deploy => "report_servers.sections.deploy",
            Self::Compare => "report_servers.sections.compare",
            Self::Usage => "report_servers.sections.usage",
            Self::Upgrade => "report_servers.sections.upgrade",
        })
    }

    fn icon(self) -> AppIcon {
        match self {
            Self::Servers => AppIcon::Server,
            Self::Reports => AppIcon::Organization,
            Self::Impact => AppIcon::PlanMap,
            Self::Export => AppIcon::Save,
            Self::Deploy => AppIcon::Send,
            Self::Compare => AppIcon::DiffResults,
            Self::Usage => AppIcon::Statistics,
            Self::Upgrade => AppIcon::Diagnostics,
        }
    }
}

pub enum ReportServersEvent {
    OpenSql(String),
    /// Run these on a saved SQL Server connection and hand the rows to
    /// [`ReportServersView::usage_read`] with the same ticket.
    ReadUsage {
        connection: String,
        queries: [String; 2],
        ticket: u64,
    },
}

/// Rows of one result set as text, `None` for NULL.
pub type TextRows = Vec<Vec<Option<String>>>;

struct Job {
    id: u64,
    label: String,
    reporter: Reporter,
    writes: bool,
}

struct Notice {
    problem: bool,
    text: String,
}

enum Transfer {
    Setup,
    Review(Arc<Prepared>),
    Done(Arc<Prepared>, Arc<Finished>),
}

type Signature = (u64, u64);
type HeldGrid = GridCache<Signature, Entity<SqllyDataTable>>;

#[derive(Default)]
struct Grids {
    reports: HeldGrid,
    impact: HeldGrid,
    review: HeldGrid,
    compare: HeldGrid,
    usage: HeldGrid,
}

pub struct ReportServersView {
    focus_handle: FocusHandle,
    saved: Saved,
    section: Section,
    profiles: Vec<ServerProfile>,
    /// Names of the saved SQL Server connections, for the execution log.
    connections: Vec<String>,
    notice: Option<Notice>,
    job: Option<Job>,
    ticket: u64,
    /// Goes up whenever something a grid shows changes.
    revision: u64,
    grids: Grids,

    place: Option<PlaceRef>,
    opened: Option<Arc<Opened>>,
    place_select: Entity<SelectState<Vec<String>>>,
    selects_stale: bool,

    editor: Option<servers_ui::Editor>,

    object: Entity<InputState>,
    column: Entity<InputState>,
    /// The object the explorer asked about, with what the database says
    /// depends on it.
    asked: Option<ImpactTarget>,
    impact: Option<Impact>,
    /// Search as soon as a place is read.
    search_pending: bool,

    scope: Scope,
    dependencies: bool,
    security: bool,
    subscriptions: bool,
    remove_missing: bool,
    exported: Option<sqlly_ssrs::deploy::ExportReport>,

    targets: BTreeSet<String>,
    target_folder: Entity<InputState>,
    policy: OverwritePolicy,
    overwrite_data_sources: bool,
    parameters: bool,
    enable_subscriptions: bool,
    stop_on_error: bool,
    transfer: Transfer,
    /// Runs that can still be finished.
    unfinished: Vec<work::Unfinished>,
    /// Production servers ticked for the plan on show.
    confirmed: BTreeSet<String>,
    mapping: Option<mapping_ui::MappingEditor>,

    other: Option<PlaceRef>,
    other_select: Entity<SelectState<Vec<String>>>,
    compared: Option<Vec<sqlly_ssrs::compare::Compared>>,
    only_differences: bool,

    usage_connection: Entity<SelectState<Vec<String>>>,
    usage_database: Entity<InputState>,
    /// The server whose saved database name is in that field.
    usage_server: Option<String>,
    usage: Option<(UsageLog, Vec<UnusedReport>)>,

    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<ReportServersEvent> for ReportServersView {}

impl Focusable for ReportServersView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Drop for ReportServersView {
    fn drop(&mut self) {
        // A write that has begun is allowed to finish; it stops at no
        // half-done item and keeps its backup either way.
        if let Some(job) = self.job.as_ref().filter(|j| !j.writes) {
            job.reporter.cancel.cancel();
        }
    }
}

pub(super) fn s(v: f32) -> gpui::Pixels {
    px(Theme::scaled(v))
}

impl ReportServersView {
    pub fn new(connections: Vec<String>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let saved = Saved {
            store: ProfileStore::default_location(),
            secrets: Arc::new(KeyringSecretStore),
        };
        Self::with_saved(saved, connections, window, cx)
    }

    fn with_saved(
        saved: Saved,
        connections: Vec<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let select = |items: Vec<String>, window: &mut Window, cx: &mut Context<Self>| {
            cx.new(|cx| SelectState::new(items, None, window, cx))
        };
        let place_select = select(Vec::new(), window, cx);
        let other_select = select(Vec::new(), window, cx);
        let usage_connection = select(connections.clone(), window, cx);
        let input = |key: &'static str, window: &mut Window, cx: &mut Context<Self>| {
            cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(crate::localization::input_placeholder(window, cx, key))
            })
        };
        let object = input("report_servers.impact.object_placeholder", window, cx);
        let column = input("report_servers.impact.column_placeholder", window, cx);
        let target_folder = input("report_servers.deploy.folder_placeholder", window, cx);
        let usage_database = input("report_servers.usage.database_placeholder", window, cx);
        let subscriptions = vec![
            cx.subscribe_in(
                &place_select,
                window,
                |this: &mut Self, _, event: &SelectEvent<Vec<String>>, _, cx| {
                    if let SelectEvent::Confirm(Some(name)) = event
                        && let Some(profile) = this.profiles.iter().find(|p| p.name == *name)
                    {
                        this.open_place(PlaceRef::Server(profile.id.clone()), cx);
                    }
                },
            ),
            cx.subscribe_in(
                &other_select,
                window,
                |this: &mut Self, _, event: &SelectEvent<Vec<String>>, _, cx| {
                    if let SelectEvent::Confirm(Some(name)) = event {
                        this.other = this
                            .profiles
                            .iter()
                            .find(|p| p.name == *name)
                            .map(|p| PlaceRef::Server(p.id.clone()));
                        this.compared = None;
                        cx.notify();
                    }
                },
            ),
            cx.subscribe_in(&object, window, Self::on_impact_input),
            cx.subscribe_in(&column, window, Self::on_impact_input),
        ];
        let mut view = Self {
            focus_handle: cx.focus_handle(),
            saved,
            section: Section::Servers,
            profiles: Vec::new(),
            connections,
            notice: None,
            job: None,
            ticket: 0,
            revision: 0,
            grids: Grids::default(),
            place: None,
            opened: None,
            place_select,
            selects_stale: true,
            editor: None,
            object,
            column,
            asked: None,
            impact: None,
            search_pending: false,
            scope: Scope::default(),
            dependencies: true,
            security: false,
            subscriptions: false,
            remove_missing: false,
            exported: None,
            targets: BTreeSet::new(),
            target_folder,
            policy: OverwritePolicy::Skip,
            overwrite_data_sources: false,
            parameters: true,
            enable_subscriptions: false,
            stop_on_error: false,
            transfer: Transfer::Setup,
            unfinished: Vec::new(),
            confirmed: BTreeSet::new(),
            mapping: None,
            other: None,
            other_select,
            compared: None,
            only_differences: true,
            usage_connection,
            usage_database,
            usage_server: None,
            usage: None,
            _subscriptions: subscriptions,
        };
        view.reload_profiles();
        if !view.profiles.is_empty() {
            view.section = Section::Reports;
        }
        view
    }

    // Jobs.

    fn busy(&self) -> bool {
        self.job.is_some()
    }

    /// Runs one job and hands its result to `done`. A new job stops a running
    /// read; nothing starts while something is being written.
    fn start<T, F>(
        &mut self,
        label: String,
        writes: bool,
        cx: &mut Context<Self>,
        run: impl FnOnce(Reporter) -> F + Send + 'static,
        done: impl FnOnce(&mut Self, T, &mut Context<Self>) + 'static,
    ) where
        T: Send + 'static,
        F: Future<Output = T>,
    {
        if let Some(job) = &self.job {
            if job.writes {
                return;
            }
            job.reporter.cancel.cancel();
        }
        self.ticket += 1;
        let id = self.ticket;
        let reporter = Reporter::default();
        self.notice = None;
        // On a thread of its own: these jobs also read and write whole folders,
        // which should not hold up the shared async workers.
        let handed = reporter.clone();
        let running =
            writes.then(|| crate::quit_question::begin_job("report_servers.tab_title", cx));
        let work = async move {
            let _running = running;
            tokio::task::spawn_blocking(move || crate::tokio_handle().block_on(run(handed)))
                .await
                .unwrap_or_else(|e| std::panic::resume_unwind(e.into_panic()))
        };
        crate::tool_dialog::run_async_service(cx, work, move |this: &mut Self, out, cx| {
            if this.job.as_ref().is_some_and(|j| j.id == id) {
                this.job = None;
                done(this, out, cx);
                cx.notify();
            }
        });
        self.job = Some(Job {
            id,
            label,
            reporter,
            writes,
        });
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(200))
                    .await;
                let running = this.update(cx, |this, cx| {
                    let running = this.job.as_ref().is_some_and(|j| j.id == id);
                    if running {
                        cx.notify();
                    }
                    running
                });
                if !matches!(running, Ok(true)) {
                    break;
                }
            }
        })
        .detach();
        cx.notify();
    }

    fn fail(&mut self, error: &SsrsError) {
        self.notice = Some(if *error == SsrsError::Cancelled {
            Notice {
                problem: false,
                text: t("report_servers.notices.stopped"),
            }
        } else {
            Notice {
                problem: true,
                text: rows::sentence(&say(&error.text())),
            }
        });
    }

    fn tell(&mut self, text: String) {
        self.notice = Some(Notice {
            problem: false,
            text,
        });
    }

    fn touch(&mut self) {
        self.revision += 1;
    }

    fn signature(&self) -> Signature {
        (self.revision, crate::localization::chrome_revision())
    }

    // Places.

    fn reload_profiles(&mut self) {
        match self.saved.store.list() {
            Ok(profiles) => self.profiles = profiles,
            Err(error) => self.fail(&error),
        }
        self.targets
            .retain(|id| self.profiles.iter().any(|p| p.id == *id));
        self.selects_stale = true;
        self.unfinished = work::unfinished(&self.saved.store);
    }

    fn profile(&self, id: &str) -> Option<&ServerProfile> {
        self.profiles.iter().find(|p| p.id == id)
    }

    fn place_name(&self, place: &PlaceRef) -> String {
        match place {
            PlaceRef::Server(id) => self.profile(id).map(|p| p.name.clone()).unwrap_or_default(),
            PlaceRef::Folder(folder) => folder.display().to_string(),
        }
    }

    fn open_place(&mut self, place: PlaceRef, cx: &mut Context<Self>) {
        if self.job.as_ref().is_some_and(|j| j.writes) {
            self.selects_stale = true;
            cx.notify();
            return;
        }
        if self.place.as_ref() != Some(&place) {
            self.scope = Scope::default();
        }
        self.place = Some(place.clone());
        self.selects_stale = true;
        self.opened = None;
        self.impact = None;
        self.compared = None;
        self.usage = None;
        self.exported = None;
        self.transfer = Transfer::Setup;
        self.unfinished = work::unfinished(&self.saved.store);
        self.mapping = None;
        self.touch();
        if self.section == Section::Servers {
            self.section = Section::Reports;
        }
        let saved = self.saved.clone();
        let label = tf(
            "report_servers.jobs.reading",
            &[("name", self.place_name(&place))],
        );
        self.start(
            label,
            false,
            cx,
            move |reporter| work::read(saved, place, reporter),
            |this, result, cx| match result {
                Ok(opened) => {
                    if let Some(why) = &opened.inventory.portal_unread {
                        this.notice = Some(Notice {
                            problem: true,
                            text: rows::sentence(&say(why)),
                        });
                    }
                    this.opened = Some(Arc::new(opened));
                    this.touch();
                    if std::mem::take(&mut this.search_pending) {
                        this.search(cx);
                    }
                }
                Err(error) => this.fail(&error),
            },
        );
    }

    /// Asks for a folder and hands it to `then`.
    fn choose_folder(
        &self,
        prompt: String,
        cx: &mut Context<Self>,
        then: impl FnOnce(&mut Self, PathBuf, &mut Context<Self>) + 'static,
    ) {
        self.choose_path(true, prompt, cx, then);
    }

    fn choose_path(
        &self,
        directories: bool,
        prompt: String,
        cx: &mut Context<Self>,
        then: impl FnOnce(&mut Self, PathBuf, &mut Context<Self>) + 'static,
    ) {
        let answer = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: !directories,
            directories,
            multiple: false,
            prompt: Some(prompt.into()),
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = answer.await
                && let Some(path) = paths.into_iter().next()
            {
                this.update(cx, |this, cx| then(this, path, cx)).ok();
            }
        })
        .detach();
    }

    /// Puts the dropdowns in step with the saved servers.
    fn sync_selects(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // The database that would be read is always the one on show.
        let open = self.opened.as_ref().and_then(|o| o.place.profile());
        if open.map(|p| &p.id) != self.usage_server.as_ref() {
            let database = open.and_then(|p| p.usage_database.clone());
            self.usage_server = open.map(|p| p.id.clone());
            self.usage_database.update(cx, |state, cx| {
                state.set_value(database.unwrap_or_default(), window, cx);
            });
        }
        if !std::mem::take(&mut self.selects_stale) {
            return;
        }
        let names: Vec<String> = self.profiles.iter().map(|p| p.name.clone()).collect();
        for (select, place) in [
            (&self.place_select, &self.place),
            (&self.other_select, &self.other),
        ] {
            let at = match place {
                Some(PlaceRef::Server(id)) => self.profiles.iter().position(|p| p.id == *id),
                _ => None,
            };
            select.update(cx, |state, cx| {
                state.set_items(names.clone(), window, cx);
                state.set_selected_index(at.map(gpui_component::IndexPath::new), window, cx);
            });
        }
    }

    // Shared pieces.

    fn grid(
        &self,
        held: &HeldGrid,
        rows: impl FnOnce() -> ToolQuerySet,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let grid = held.get_or_build(self.signature(), || {
            let grid = build_result_grid(&rows(), cx)?;
            let state = grid.read(cx).state.clone();
            cx.observe(&state, |_, _, cx| cx.notify()).detach();
            Some(grid)
        });
        div()
            .flex_1()
            .min_h(s(160.0))
            .min_w_0()
            .border_t_1()
            .border_color(Theme::border())
            .children(grid)
            .into_any_element()
    }

    fn render_toolbar(&self, cx: &mut Context<Self>) -> Div {
        let writing = self.job.as_ref().is_some_and(|j| j.writes);
        let folder = match &self.place {
            Some(PlaceRef::Folder(folder)) => Some(folder.display().to_string()),
            _ => None,
        };
        let about = self.opened.as_ref().map(|o| match &o.info {
            Some(info) => format!("{} {} {}", info.product, info.version, info.edition),
            None => t("report_servers.toolbar.folder_place"),
        });
        div()
            .flex()
            .flex_row()
            .flex_none()
            .items_center()
            .gap(s(8.0))
            .px(s(12.0))
            .py(s(8.0))
            .border_b_1()
            .border_color(Theme::border())
            .child(
                div()
                    .flex_none()
                    .text_color(Theme::text_dim())
                    .child(t("report_servers.toolbar.place_label")),
            )
            .child(
                div().w(s(240.0)).flex_none().child(
                    Select::new(&self.place_select)
                        .small()
                        .disabled(writing || self.profiles.is_empty())
                        .placeholder(t("report_servers.toolbar.server_placeholder")),
                ),
            )
            .child(
                Button::new("report-open-folder")
                    .small()
                    .outline()
                    .disabled(writing)
                    .label(t("report_servers.toolbar.open_folder_button"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.choose_folder(
                            t("report_servers.toolbar.open_folder_prompt"),
                            cx,
                            |this, folder, cx| this.open_place(PlaceRef::Folder(folder), cx),
                        );
                    })),
            )
            .when_some(self.place.clone(), |bar, place| {
                bar.child(
                    Button::new("report-read-again")
                        .small()
                        .outline()
                        .disabled(writing)
                        .label(t("report_servers.toolbar.read_again_button"))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.open_place(place.clone(), cx);
                        })),
                )
            })
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .text_color(Theme::text_dim())
                    .children(folder.or(about)),
            )
    }

    fn render_rail(&self, cx: &mut Context<Self>) -> Div {
        div()
            .w(s(220.0))
            .flex_none()
            .flex()
            .flex_col()
            .gap(s(2.0))
            .p(s(8.0))
            .border_r_1()
            .border_color(Theme::border())
            .children(Section::ALL.into_iter().enumerate().map(|(ix, section)| {
                let active = self.section == section;
                let ink = Theme::selection_fg(active, Theme::text_dim());
                div()
                    .id(("report-section", ix))
                    .tab_index(0)
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(s(8.0))
                    .h(px(Theme::row_height() + Theme::scaled(4.0)))
                    .px(s(10.0))
                    .rounded(s(4.0))
                    .border_1()
                    .border_color(gpui::transparent_black())
                    .focus_visible(|st| st.border_color(Theme::accent()))
                    .cursor_pointer()
                    .text_color(ink)
                    .map(|row| {
                        if active {
                            row.bg(Theme::selection_fill())
                                .hover(|st| st.bg(Theme::selection_hover_fill()))
                        } else {
                            row.hover(|st| st.bg(Theme::row_hover()).text_color(Theme::text()))
                        }
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.section = section;
                        cx.notify();
                    }))
                    .child(Icon::empty().path(section.icon().path()).text_color(ink))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .child(section.label()),
                    )
            }))
    }

    /// Progress of the running job, or the last message.
    fn render_strip(&self, cx: &mut Context<Self>) -> Option<Div> {
        let bar = div()
            .flex()
            .flex_row()
            .flex_none()
            .items_center()
            .gap(s(8.0))
            .px(s(12.0))
            .py(s(6.0))
            .border_t_1()
            .border_color(Theme::border());
        if let Some(job) = &self.job {
            let at = job.reporter.progress();
            let far = (at.total > 0).then(|| {
                tf(
                    "report_servers.jobs.progress",
                    &[("done", count(at.done)), ("total", count(at.total))],
                )
            });
            let stopping = job.reporter.cancel.is_cancelled();
            let cancel = job.reporter.cancel.clone();
            return Some(
                bar.child(div().flex_none().child(job.label.clone()))
                    .children(far.map(|f| div().flex_none().text_color(Theme::text_dim()).child(f)))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .text_color(Theme::text_dim())
                            .child(at.path),
                    )
                    .child(
                        Button::new("report-stop")
                            .small()
                            .outline()
                            .disabled(stopping)
                            .label(if stopping {
                                t("report_servers.jobs.stopping_button")
                            } else {
                                t("report_servers.jobs.stop_button")
                            })
                            .on_click(cx.listener(move |_, _, _, cx| {
                                cancel.cancel();
                                cx.notify();
                            })),
                    ),
            );
        }
        let notice = self.notice.as_ref()?;
        Some(
            bar.child(
                div()
                    .flex_1()
                    .min_w_0()
                    .whitespace_normal()
                    .text_color(if notice.problem {
                        Theme::error()
                    } else {
                        Theme::text()
                    })
                    .child(notice.text.clone()),
            )
            .child(
                Button::new("report-dismiss")
                    .small()
                    .outline()
                    .label(t("report_servers.notices.dismiss_button"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.notice = None;
                        cx.notify();
                    })),
            ),
        )
    }

    /// Shown by sections that need an open place.
    fn render_nothing_open(&self) -> AnyElement {
        let (title, body) = if self.busy() {
            (
                t("report_servers.empty.reading_title"),
                t("report_servers.empty.reading_body"),
            )
        } else if self.profiles.is_empty() {
            (
                t("report_servers.empty.no_servers_title"),
                t("report_servers.empty.no_servers_body"),
            )
        } else {
            (
                t("report_servers.empty.nothing_open_title"),
                t("report_servers.empty.nothing_open_body"),
            )
        };
        page()
            .child(heading(title))
            .child(hint(body))
            .into_any_element()
    }
}

/// A scrolling section body.
fn page() -> Div {
    div().flex().flex_col().gap(s(10.0)).p(s(16.0))
}

fn heading(text: String) -> Div {
    div()
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(Theme::text())
        .child(text)
}

fn hint(text: String) -> Div {
    div()
        .max_w(s(720.0))
        .whitespace_normal()
        .text_color(Theme::text_dim())
        .child(text)
}

fn row() -> Div {
    div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(s(8.0))
}

/// A checkbox that flips one field of the view.
fn toggle(
    id: &'static str,
    label: String,
    on: bool,
    disabled: bool,
    cx: &mut Context<ReportServersView>,
    set: impl Fn(&mut ReportServersView, bool) + 'static,
) -> Div {
    crate::form_controls::checkbox_row(
        Checkbox::new(id)
            .checked(on)
            .disabled(disabled)
            .label(label)
            .on_click(cx.listener(move |this, on: &bool, _, cx| {
                set(this, *on);
                cx.notify();
            })),
    )
}

/// A label and its input, kept close together on a wide window.
fn field(label: String, input: &Entity<InputState>) -> AnyElement {
    div()
        .max_w(s(720.0))
        .child(crate::form_controls::labeled_row(
            label,
            crate::form_controls::field(Input::new(input)).w(s(420.0)),
        ))
        .into_any_element()
}

impl Render for ReportServersView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync_selects(window, cx);
        let main = match self.section {
            Section::Servers => self.render_servers(window, cx),
            // A retry opens its source by itself.
            Section::Deploy
                if self.mapping.is_some() || !matches!(self.transfer, Transfer::Setup) =>
            {
                self.render_deploy(window, cx)
            }
            Section::Deploy if self.opened.is_none() => div()
                .size_full()
                .overflow_y_scrollbar()
                .children(
                    self.render_unfinished(cx)
                        .map(|runs| page().pb_0().child(runs)),
                )
                .child(self.render_nothing_open())
                .into_any_element(),
            _ if self.opened.is_none() => self.render_nothing_open(),
            Section::Reports => self.render_reports(cx),
            Section::Impact => self.render_impact(cx),
            Section::Export => self.render_export(cx),
            Section::Deploy => self.render_deploy(window, cx),
            Section::Compare => self.render_compare(cx),
            Section::Usage => self.render_usage(cx),
            Section::Upgrade => self.render_upgrade(cx),
        };
        div()
            .id("report-servers-workbench")
            .key_context(KEY_CONTEXT)
            .track_focus(&self.focus_handle)
            .size_full()
            .flex()
            .flex_col()
            .bg(Theme::bg())
            .text_color(Theme::text())
            .font_family(Theme::font_family())
            .text_size(px(Theme::font_size()))
            .line_height(px(Theme::line_height()))
            .child(self.render_toolbar(cx))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_row()
                    .child(self.render_rail(cx))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .min_h_0()
                            .flex()
                            .flex_col()
                            .child(main),
                    ),
            )
            .children(self.render_strip(cx))
    }
}
