//! Job queues in Redis, and search in its vector indexes: pick a connection,
//! see every queue with its counts, open a state, look inside a job, and
//! retry, promote, remove or drain after a confirmation.

mod changes;
mod jobs;
mod labels;
mod vectors;

use std::sync::Arc;

use chrono::Utc;
use gpui::prelude::*;
use gpui::{
    AnyElement, AnyView, App, Context, Entity, Global, Render, Subscription, Window, div, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::select::{Select, SelectEvent, SelectState};
use gpui_component::{Disableable as _, IndexPath, Selectable as _, Sizable as _};
use sqlly_core::{CellValue, ConnectionProfile, DatabaseType, ResultColumn};
use sqlly_datatable::SqllyDataTable;
use sqlly_services::audit_trail::{AuditAction, AuditEntry, record};
use sqlly_services::redis_queues::{
    self as rq, Discovery, Job, Layout, Page, Queue, QueueRef, RedisPort, State,
};
use sqlly_services::tool_read::{ReadError, ToolTable};
use tokio_util::sync::CancellationToken;

use super::WorkbenchContext;
use super::kit::{self, CancelOnDrop, Load};
use crate::localization::{count, format, text};
use crate::masking_rules::MaskingRules;
use crate::theme::Theme;

/// The connection an explorer menu asked for, for a tab that is open already.
struct Target(ConnectionProfile);
impl Global for Target {}

/// Point the surface at `profile`. Call before opening it: a new tab starts
/// on the active connection, an open one moves here.
pub fn open_on(profile: ConnectionProfile, cx: &mut App) {
    cx.set_global(Target(profile));
}

pub fn build(ctx: WorkbenchContext, window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| QueuesView::new(ctx, window, cx)).into()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Queues,
    Vectors,
}

struct QueuesView {
    ctx: WorkbenchContext,
    rules: MaskingRules,
    profiles: Vec<ConnectionProfile>,
    profile: Option<ConnectionProfile>,
    connection: Entity<SelectState<Vec<String>>>,
    /// Rows for the connection list, and the one to select, on next paint.
    connection_dirty: bool,
    tab: Tab,

    found: Load<Discovery>,
    /// A further step of the walk, a recount or a lookup is running.
    updating: Option<CancelOnDrop>,
    update_error: Option<ReadError>,
    named: Entity<InputState>,
    /// The name that matched no queue.
    not_found: Option<String>,
    queue_grid: Option<(Entity<SqllyDataTable>, Subscription)>,

    queue: Option<QueueRef>,
    state: Option<State>,
    offset: usize,
    page: Load<Page>,
    job_grid: Option<(Entity<SqllyDataTable>, Subscription)>,

    job: Option<Job>,
    detail: Load<rq::Detail>,
    reveal: bool,
    reveal_error: Option<String>,

    change: changes::Change,
    vectors: Entity<vectors::VectorPanel>,

    find_work: Option<CancelOnDrop>,
    page_work: Option<CancelOnDrop>,
    detail_work: Option<CancelOnDrop>,
    _subscriptions: Vec<Subscription>,
}

fn is_redis(profile: &ConnectionProfile) -> bool {
    profile.database_type == DatabaseType::Redis
}

fn same_place(a: &ConnectionProfile, b: &ConnectionProfile) -> bool {
    a.id == b.id && a.database == b.database
}

fn label(profile: &ConnectionProfile) -> String {
    match profile.database.as_deref().filter(|d| !d.is_empty()) {
        Some(database) => format!("{} · {database}", profile.name),
        None => profile.name.clone(),
    }
}

/// A port for one piece of work, stopped by its token.
fn port(
    ctx: &WorkbenchContext,
    profile: &ConnectionProfile,
    cancel: CancellationToken,
) -> RedisPort {
    RedisPort::new(
        Arc::clone(&ctx.services(profile).queries),
        profile.clone(),
        cancel,
    )
}

fn column(name: String, data_type: &str) -> ResultColumn {
    ResultColumn {
        name,
        data_type: data_type.into(),
        nullable: true,
    }
}

/// One line of the audit trail about `profile`. `subject` names no value.
fn audit(
    action: AuditAction,
    profile: &ConnectionProfile,
    subject: String,
    rows: Option<u64>,
) -> Result<(), String> {
    record(AuditEntry {
        at: Utc::now(),
        action,
        actor: std::env::var("USER")
            .or_else(|_| std::env::var("USERNAME"))
            .unwrap_or_default(),
        connection_id: Some(profile.id.0),
        connection_name: Some(profile.name.clone()),
        database: profile.database.clone(),
        sql_sha256: None,
        sql_redacted: None,
        rows,
        subject: Some(subject),
        reason: None,
    })
    .map_err(|e| e.to_string())
}

/// A quiet line under a control.
fn note(message: String) -> gpui::Div {
    div()
        .text_size(px(Theme::font_size_ratio(0.9)))
        .text_color(Theme::text_dim())
        .child(message)
}

fn warning(message: String) -> gpui::Div {
    div().text_color(Theme::warning()).child(message)
}

fn heading(title: String) -> gpui::Div {
    div().font_weight(gpui::FontWeight::SEMIBOLD).child(title)
}

fn row() -> gpui::Div {
    let s = Theme::scaled;
    div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(px(s(8.0)))
}

impl QueuesView {
    fn new(ctx: WorkbenchContext, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let connection = cx.new(|cx| SelectState::new(Vec::<String>::new(), None, window, cx));
        let named = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::localization::input_placeholder(
                window,
                cx,
                "workbench.queues.find_placeholder",
            ))
        });
        let vectors = cx.new(|cx| vectors::VectorPanel::new(ctx.clone(), window, cx));
        let subscriptions = vec![
            cx.subscribe_in(
                &connection,
                window,
                |this: &mut Self, select, event: &SelectEvent<Vec<String>>, _, cx| {
                    let SelectEvent::Confirm(value) = event;
                    let picked = value
                        .as_ref()
                        .and_then(|_| select.read(cx).selected_index(cx))
                        .and_then(|ix| this.profiles.get(ix.row).cloned());
                    if let Some(profile) = picked {
                        this.connect(profile, cx);
                    }
                },
            ),
            cx.subscribe_in(
                &named,
                window,
                |this: &mut Self, _, event: &InputEvent, _, cx| {
                    if matches!(event, InputEvent::PressEnter { .. }) {
                        this.look_up(cx);
                    }
                },
            ),
            cx.observe_global::<Target>(|this, cx| {
                let profile = cx.global::<Target>().0.clone();
                if is_redis(&profile)
                    && !this
                        .profile
                        .as_ref()
                        .is_some_and(|p| same_place(p, &profile))
                {
                    this.connect(profile, cx);
                }
            }),
        ];
        let start = ctx.profile.clone().filter(is_redis);
        let mut this = Self {
            ctx,
            rules: <MaskingRules as crate::preferences::MaskingRulesFile>::load(),
            profiles: Vec::new(),
            profile: None,
            connection,
            connection_dirty: true,
            tab: Tab::Queues,
            found: Load::Idle,
            updating: None,
            update_error: None,
            named,
            not_found: None,
            queue_grid: None,
            queue: None,
            state: None,
            offset: 0,
            page: Load::Idle,
            job_grid: None,
            job: None,
            detail: Load::Idle,
            reveal: false,
            reveal_error: None,
            change: changes::Change::default(),
            vectors,
            find_work: None,
            page_work: None,
            detail_work: None,
            _subscriptions: subscriptions,
        };
        this.list_connections();
        if let Some(profile) = start {
            this.connect(profile, cx);
        }
        this
    }

    fn list_connections(&mut self) {
        self.profiles = self
            .ctx
            .connections()
            .into_iter()
            .filter(is_redis)
            .collect();
        // The open one may be on another database than the saved one.
        if let Some(open) = &self.profile {
            match self.profiles.iter_mut().find(|p| p.id == open.id) {
                Some(saved) => *saved = open.clone(),
                None => self.profiles.push(open.clone()),
            }
        }
        self.profiles.sort_by_key(|p| p.name.to_lowercase());
        self.connection_dirty = true;
    }

    fn connect(&mut self, profile: ConnectionProfile, cx: &mut Context<Self>) {
        self.profile = Some(profile.clone());
        self.list_connections();
        self.vectors
            .update(cx, |panel, cx| panel.connect(profile, cx));
        self.scan(cx);
    }

    /// Start over: walk the key space from the beginning.
    fn scan(&mut self, cx: &mut Context<Self>) {
        let Some(profile) = self.profile.clone() else {
            return;
        };
        self.found = Load::Loading;
        self.queue_grid = None;
        self.updating = None;
        self.update_error = None;
        self.not_found = None;
        self.close_queue();
        let ctx = self.ctx.clone();
        self.find_work = Some(kit::run_signed(
            &self.ctx,
            [profile],
            cx,
            move |[profile], cancel| {
                let port = port(&ctx, &profile, cancel);
                async move { rq::discover(&port, None).await }
            },
            |this: &mut Self, result, cx| {
                match result {
                    Ok(found) => this.show_found(found, cx),
                    Err(error) => this.found = Load::Error(error),
                }
                cx.notify();
            },
        ));
        cx.notify();
    }

    fn show_found(&mut self, found: Discovery, cx: &mut Context<Self>) {
        self.vectors.update(cx, |panel, cx| {
            panel.suggest_sets(&found.vector_sets, cx);
        });
        let table = queue_table(&found.queues);
        self.queue_grid = (!found.queues.is_empty())
            .then(|| kit::grid(&table, cx))
            .flatten()
            .map(|grid| {
                let state = grid.read(cx).state.clone();
                let watch = cx.observe(&state, |this, _, cx| this.queue_picked(cx));
                (grid, watch)
            });
        self.found = Load::Ready(found);
    }

    /// Look at the next part of the key space.
    fn scan_on(&mut self, cx: &mut Context<Self>) {
        self.update_found(cx, |port, found| async move {
            rq::discover(&port, Some(found)).await
        });
    }

    fn recount(&mut self, cx: &mut Context<Self>) {
        self.update_found(
            cx,
            |port, found| async move { rq::recount(&port, found).await },
        );
    }

    fn update_found<F>(
        &mut self,
        cx: &mut Context<Self>,
        work: impl FnOnce(RedisPort, Discovery) -> F + 'static,
    ) where
        F: Future<Output = Result<Discovery, ReadError>> + Send + 'static,
    {
        let (Some(profile), Some(found)) = (self.profile.clone(), self.found.ready().cloned())
        else {
            return;
        };
        self.update_error = None;
        let ctx = self.ctx.clone();
        self.updating = Some(kit::run_signed(
            &self.ctx,
            [profile],
            cx,
            move |[profile], cancel| work(port(&ctx, &profile, cancel), found),
            |this: &mut Self, result, cx| {
                this.updating = None;
                match result {
                    Ok(found) => this.show_found(found, cx),
                    Err(error) => this.update_error = Some(error),
                }
                cx.notify();
            },
        ));
        cx.notify();
    }

    /// Find the queue typed by name.
    fn look_up(&mut self, cx: &mut Context<Self>) {
        let name = self.named.read(cx).value().trim().to_string();
        if name.is_empty() || self.updating.is_some() {
            return;
        }
        self.not_found = None;
        let before = self.found.ready().map(|found| found.queues.len());
        let wanted = name.clone();
        self.update_found(cx, move |port, mut found| async move {
            let fresh = rq::find(&port, &name).await?;
            rq::merge(&mut found.queues, fresh);
            Ok(found)
        });
        // Told apart when the answer is in: see `render_found`.
        self.not_found = before.map(|_| wanted);
    }

    fn queue_picked(&mut self, cx: &mut Context<Self>) {
        let Some(at) = self
            .queue_grid
            .as_ref()
            .and_then(|(grid, _)| crate::tool_dialog::selected_source_row(grid, cx))
            .and_then(|row| self.found.ready()?.queues.get(row))
            .map(|queue| queue.at.clone())
        else {
            return;
        };
        if self.queue.as_ref() == Some(&at) {
            return;
        }
        self.close_queue();
        self.queue = Some(at);
        // Open what most likely brought the person here.
        let first = self.open_queue().and_then(|queue| {
            let has = |state: &State| queue.count(*state).is_some_and(|n| n > 0);
            [State::Failed, State::Retrying, State::Dead]
                .into_iter()
                .find(has)
                .or_else(|| queue.counts.first().map(|(state, _)| *state))
        });
        if let Some(state) = first {
            self.open_state(state, 0, cx);
        }
        cx.notify();
    }

    fn close_queue(&mut self) {
        self.queue = None;
        self.state = None;
        self.offset = 0;
        self.page = Load::Idle;
        self.page_work = None;
        self.job_grid = None;
        self.change.reset();
        self.close_job();
    }

    fn close_job(&mut self) {
        self.job = None;
        self.detail = Load::Idle;
        self.detail_work = None;
        self.reveal = false;
        self.reveal_error = None;
    }

    /// The open queue as last counted.
    fn open_queue(&self) -> Option<&Queue> {
        let at = self.queue.as_ref()?;
        self.found.ready()?.queues.iter().find(|q| q.at == *at)
    }

    fn render_connection(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        if self.connection_dirty {
            self.connection_dirty = false;
            let labels: Vec<String> = self.profiles.iter().map(label).collect();
            let at = self.profile.as_ref().and_then(|open| {
                self.profiles
                    .iter()
                    .position(|p| same_place(p, open))
                    .map(IndexPath::new)
            });
            self.connection.update(cx, |state, cx| {
                state.set_items(labels, window, cx);
                state.set_selected_index(at, window, cx);
            });
        }
        let s = Theme::scaled;
        let tab = |id: &'static str, label: String, tab: Tab, cx: &mut Context<Self>| {
            Button::new(id)
                .label(label)
                .small()
                .selected(self.tab == tab)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.tab = tab;
                    cx.notify();
                }))
        };
        row()
            .child(text("workbench.queues.connection"))
            .child(
                div()
                    .w(px(s(280.0)))
                    .child(Select::new(&self.connection).small().w_full()),
            )
            .child(tab(
                "queues-tab-queues",
                text("workbench.queues.tab_queues"),
                Tab::Queues,
                cx,
            ))
            .child(tab(
                "queues-tab-vectors",
                text("workbench.queues.tab_vectors"),
                Tab::Vectors,
                cx,
            ))
            .into_any_element()
    }

    fn render_found(&self, cx: &mut Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        let found = match &self.found {
            Load::Idle => {
                return note(text("workbench.queues.pick_connection")).into_any_element();
            }
            Load::Loading => return kit::loading(),
            Load::Error(error) => {
                return div()
                    .flex()
                    .flex_col()
                    .gap(px(s(8.0)))
                    .child(kit::error_block(error))
                    .child(row().child(self.scan_button(cx)))
                    .into_any_element();
            }
            Load::Ready(found) => found,
        };
        let busy = self.updating.is_some();
        let scanned = [("count", count(found.scanned))];
        let extent = if found.cursor.is_some() {
            format("workbench.queues.scanned_part", &scanned)
        } else {
            format("workbench.queues.scanned_all", &scanned)
        };
        let missing = self.not_found.as_ref().filter(|name| {
            let name = name.trim_end_matches(':');
            !busy
                && self.update_error.is_none()
                && !found.queues.iter().any(|q| {
                    let title = q.at.title();
                    !title.is_empty() && (name == title || name.ends_with(&format!(":{title}")))
                })
        });
        div()
            .flex()
            .flex_col()
            .gap(px(s(8.0)))
            .child(
                row()
                    .child(self.scan_button(cx))
                    .child(
                        Button::new("queues-recount")
                            .label(text("workbench.queues.refresh_counts"))
                            .small()
                            .disabled(busy || found.queues.is_empty())
                            .on_click(cx.listener(|this, _, _, cx| this.recount(cx))),
                    )
                    .when(found.cursor.is_some(), |d| {
                        d.child(
                            Button::new("queues-scan-on")
                                .label(text("workbench.queues.scan_further"))
                                .small()
                                .disabled(busy)
                                .on_click(cx.listener(|this, _, _, cx| this.scan_on(cx))),
                        )
                    })
                    .child(div().w(px(s(220.0))).child(Input::new(&self.named).small()))
                    .child(
                        Button::new("queues-find")
                            .label(text("workbench.queues.find"))
                            .small()
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, _, cx| this.look_up(cx))),
                    ),
            )
            .child(note(extent))
            .when(found.skipped > 0, |d| {
                d.child(warning(format(
                    "workbench.queues.skipped",
                    &[("count", count(found.skipped))],
                )))
            })
            .when(found.replica, |d| {
                d.child(warning(text("workbench.queues.replica")))
            })
            .when(busy, |d| d.child(kit::loading()))
            .children(self.update_error.as_ref().map(kit::error_block))
            .children(
                missing
                    .map(|name| warning(format("workbench.queues.not_found", &[("name", name)]))),
            )
            .child(match &self.queue_grid {
                Some((grid, _)) => div()
                    .h(px(s(240.0)))
                    .flex_none()
                    .border_1()
                    .border_color(Theme::border())
                    .child(grid.clone())
                    .into_any_element(),
                None if found.cursor.is_some() => {
                    note(text("workbench.queues.none_yet")).into_any_element()
                }
                None => note(text("workbench.queues.none")).into_any_element(),
            })
            .into_any_element()
    }

    fn scan_button(&self, cx: &mut Context<Self>) -> Button {
        Button::new("queues-scan")
            .label(text("workbench.queues.scan_again"))
            .small()
            .primary()
            .on_click(cx.listener(|this, _, _, cx| this.scan(cx)))
    }
}

/// The name shown for a queue; the sets a library shares have none.
fn queue_name(at: &QueueRef) -> String {
    if at.is_shared() {
        text("workbench.queues.all_queues")
    } else {
        at.title()
    }
}

fn queue_table(queues: &[Queue]) -> ToolTable {
    let sum = |queue: &Queue, states: &[State]| {
        let counts: Vec<i64> = states.iter().filter_map(|s| queue.count(*s)).collect();
        if counts.is_empty() {
            CellValue::Null
        } else {
            CellValue::I64(counts.iter().sum())
        }
    };
    ToolTable {
        columns: vec![
            column(text("workbench.queues.column_queue"), "string"),
            column(text("workbench.queues.column_library"), "string"),
            column(labels::state(State::Waiting), "integer"),
            column(labels::state(State::Active), "integer"),
            column(labels::state(State::Delayed), "integer"),
            column(labels::state(State::Failed), "integer"),
            column(labels::state(State::Completed), "integer"),
            column(text("workbench.queues.column_prefix"), "string"),
            column(text("workbench.queues.column_version"), "string"),
            column(text("workbench.queues.column_note"), "string"),
        ],
        rows: queues
            .iter()
            .map(|queue| {
                let remark = if let Some(error) = &queue.error {
                    Some(format("workbench.queues.queue_error", &[("error", error)]))
                } else if queue.at.layout == Layout::Unknown {
                    Some(text("workbench.queues.unknown_layout"))
                } else if queue.at.layout == Layout::BullMqOld {
                    Some(text("workbench.queues.old_layout"))
                } else {
                    queue.paused.then(|| text("workbench.queues.is_paused"))
                };
                vec![
                    CellValue::String(queue_name(&queue.at)),
                    CellValue::String(queue.at.library.name().into()),
                    sum(queue, &[State::Waiting, State::Paused, State::Prioritized]),
                    sum(queue, &[State::Active]),
                    sum(queue, &[State::Delayed]),
                    sum(queue, &[State::Failed, State::Retrying, State::Dead]),
                    sum(queue, &[State::Completed]),
                    CellValue::String(String::from_utf8_lossy(&queue.at.prefix).into_owned()),
                    queue
                        .version
                        .clone()
                        .map_or(CellValue::Null, CellValue::String),
                    remark.map_or(CellValue::Null, CellValue::String),
                ]
            })
            .collect(),
        truncated: false,
    }
}

impl Render for QueuesView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let connection = self.render_connection(window, cx);
        let page = kit::page(
            "workbench-queues",
            text("workbench.queues.tab_title"),
            text("workbench.queues.summary"),
        )
        .child(connection);
        if self.profiles.is_empty() {
            return page.child(note(text("workbench.queues.no_connections")));
        }
        match self.tab {
            Tab::Vectors => page.child(self.vectors.clone()),
            Tab::Queues => {
                let found = self.render_found(cx);
                let queue = self.render_queue(cx);
                page.child(found).children(queue)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use sqlly_services::redis_queues::{Library, Pace};

    use super::*;

    #[test]
    fn unknown_counts_stay_empty_and_known_ones_are_added_up() {
        let queue = Queue {
            at: QueueRef {
                library: Library::BullMq,
                layout: Layout::BullMq6,
                prefix: b"bull".to_vec(),
                name: b"mail".to_vec(),
            },
            version: Some("bullmq:6.9.3".into()),
            paused: false,
            counts: vec![
                (State::Waiting, Some(2)),
                (State::Prioritized, Some(3)),
                (State::Active, None),
            ],
            pace: Pace::NotRecorded,
            error: None,
        };
        let table = queue_table(&[queue]);
        assert_eq!(table.rows[0].len(), table.columns.len());
        assert_eq!(table.rows[0][2], CellValue::I64(5));
        assert_eq!(table.rows[0][3], CellValue::Null);
    }
}
