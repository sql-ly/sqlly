//! The Data Change window: preview one UPDATE or DELETE, have it approved,
//! run it in a guarded transaction, and undo it later.
//!
//! The view owns the steps and their results. It never decides that a change
//! may run: every step that touches a database is announced as
//! [`DataChangeEvent::Wanted`], and the workbench (`host.rs`) resolves the
//! connection's current policy, applies the same gates as an editor run and
//! then calls [`DataChangeView::begin`].

mod grid;
mod history;
mod jobs;
mod people;
mod render;
mod request_pane;
mod text;

use std::path::PathBuf;
use std::sync::Arc;

use gpui::{
    AppContext as _, Context, Entity, EventEmitter, FocusHandle, Focusable, Subscription, Window,
};
use gpui_component::IndexPath;
use gpui_component::input::{InputEvent, InputState, TextareaState};
use gpui_component::select::{SelectEvent, SelectState};
use sqlly_core::{ConnectionProfile, DatabaseType, DisplayMessage};
use sqlly_datatable::SqllyDataTable;
use sqlly_services::data_change::{
    self as service, ApprovalState, ChangeError, ChangeRequest, ChangeResult, ChangeStore, Masks,
    Preview, RunOutcome,
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::connection::ConnectionStore;
use crate::dialog::DialogFrame;
use crate::localization::{deferred, deferred_text};
use crate::masking_rules::MaskingRules;
use crate::mutation_review::{SafetyFeatures, requires_approved_changes};
use crate::theme::Theme;
use crate::tool_dialog::{SavedMasks, run_async_service};
use jobs::{Crew, HistoryRow, app_masks};
use text::gate_sql;

const HISTORY_PAGE: usize = 100;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Page {
    Change,
    History,
    People,
}

const PAGES: [Page; 3] = [Page::Change, Page::History, Page::People];

/// Work in progress. One at a time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Task {
    Preview,
    Undo(Uuid),
    Run,
    Settle(Uuid),
    /// Request files, names and keys. Never touches a database.
    Local,
}

pub(crate) enum DataChangeEvent {
    /// The workbench must check the policy and answer with `begin`, `ask` or
    /// `refuse`, quoting the ticket.
    Wanted {
        task: Task,
        ticket: u64,
    },
    /// The person confirmed the run in the review step.
    Confirmed {
        ticket: u64,
    },
    /// The connection changed: say again whether it accepts writes.
    PolicyNeeded,
    Close,
}

/// Where the masking rules come from.
#[derive(Clone)]
pub(crate) enum RulesSource {
    File(PathBuf),
    #[cfg(test)]
    These(MaskingRules),
}

impl RulesSource {
    fn load(&self) -> ChangeResult<MaskingRules> {
        match self {
            Self::File(path) => service::saved_rules(path),
            #[cfg(test)]
            Self::These(rules) => Ok(rules.clone()),
        }
    }
}

/// The saved connections. A damaged file of them lists as empty, which would
/// be no mask at all, so it is an error here.
fn saved_connections() -> ChangeResult<Vec<ConnectionProfile>> {
    let store = ConnectionStore::global();
    match store.load_error() {
        Some(detail) => Err(service::connections_damaged(store.path(), detail)),
        None => Ok(store.list()),
    }
}

struct Busy {
    ticket: u64,
    task: Task,
    started: bool,
    stopping: bool,
    cancel: CancellationToken,
}

struct Draft {
    preview: Preview,
}

struct Opened {
    request: ChangeRequest,
    path: Option<PathBuf>,
    /// `None` while the signatures are being checked.
    state: Option<Result<ApprovalState, ChangeError>>,
}

/// What the workbench wants confirmed before a run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Ask {
    pub bottom_line: String,
    pub unbounded: bool,
    pub production: bool,
    /// The connection and database it runs on.
    pub place: String,
    pub ai_required: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum AiReview {
    NotNeeded,
    Reading,
    Ready(String),
}

struct Review {
    ticket: u64,
    ask: Ask,
    ai: AiReview,
}

struct Notice {
    error: bool,
    message: DisplayMessage,
}

struct Finished {
    run: Uuid,
    outcome: RunOutcome,
    rows: u64,
    also_changed: Vec<String>,
    problem: Option<DisplayMessage>,
    /// The request has a trigger, which may have written outside this change.
    trigger: bool,
    /// The run is over; only the note in the request file is missing.
    receipt_error: Option<DisplayMessage>,
}

pub(crate) struct DataChangeView {
    frame: DialogFrame,
    focus_handle: FocusHandle,
    page: Page,
    store: Arc<ChangeStore>,
    connections: Vec<ConnectionProfile>,
    /// The chosen connection as it was picked. Its policy is looked up again
    /// for every step.
    profile: Option<ConnectionProfile>,
    /// Whether that connection was in the saved list when it was picked.
    saved: bool,
    connection_select: Entity<SelectState<Vec<String>>>,
    /// Why the connection accepts no writes right now, from the workbench.
    policy_block: Option<DisplayMessage>,
    sql: Entity<TextareaState>,
    reason: Entity<InputState>,
    work_item: Entity<InputState>,
    /// The approver has said they know the file leaves something out.
    accept_unseen: bool,
    /// The reason and ticket belong to a request that was already made.
    reason_used: bool,
    /// Empty the reason and ticket on the next draw, which has the window.
    clear_reason: bool,
    /// Changes to start the page at its top again.
    scroll_key: usize,
    comment: Entity<InputState>,
    my_name: Entity<InputState>,
    person_name: Entity<InputState>,
    person_key: Entity<InputState>,
    /// The person's own choice; `None` follows the connection.
    second_person: Option<bool>,
    crew: Option<Crew>,
    crew_error: Option<DisplayMessage>,
    pub(crate) rules: RulesSource,
    /// The rules as last read, or why they cannot be. Then nothing is shown.
    known_rules: ChangeResult<MaskingRules>,
    /// The saved masks that the grid was built with.
    masks_seen: SavedMasks,
    next_ticket: u64,
    busy: Option<Busy>,
    draft: Option<Draft>,
    opened: Option<Opened>,
    assess_token: u64,
    show_all: bool,
    grid: Option<Entity<SqllyDataTable>>,
    review: Option<Review>,
    notice: Option<Notice>,
    finished: Option<Finished>,
    history: Option<Result<Vec<HistoryRow>, DisplayMessage>>,
    history_token: u64,
    history_limit: usize,
    expanded: Option<Uuid>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<DataChangeEvent> for DataChangeView {}

impl Focusable for DataChangeView {
    fn focus_handle(&self, _: &gpui::App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

fn is_file_engine(db: DatabaseType) -> bool {
    matches!(db, DatabaseType::Sqlite | DatabaseType::DuckDb)
}

/// Fills in the saved tunnel, which the request's address and the connection
/// itself need. The service refuses a profile that still names one, so a
/// tunnel that no longer exists is never skipped.
pub(crate) fn with_tunnel(mut profile: ConnectionProfile) -> ConnectionProfile {
    if ConnectionStore::resolve_tunnel_profile(&mut profile).is_ok() {
        profile.tunnel_profile = None;
    }
    profile
}

impl DataChangeView {
    pub(crate) fn new(
        store: Arc<ChangeStore>,
        profile: Option<ConnectionProfile>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut connections: Vec<ConnectionProfile> = ConnectionStore::global()
            .list()
            .into_iter()
            .map(with_tunnel)
            .filter(|p| service::check_connection(p).is_ok())
            .collect();
        connections.sort_by_key(|p| p.name.to_lowercase());
        let names = connections.iter().map(|p| p.name.clone()).collect();
        let connection_select = cx.new(|cx| SelectState::new(names, None, window, cx));

        let sql = cx.new(|cx| {
            let hint = crate::localization::input_placeholder(
                window,
                cx,
                "data_change.change.statement_placeholder",
            );
            TextareaState::new(window, cx)
                .soft_wrap(true)
                .auto_grow(4, 10)
                .placeholder(hint)
        });
        let reason = cx.new(|cx| {
            let hint = crate::localization::input_placeholder(
                window,
                cx,
                "data_change.change.reason_placeholder",
            );
            InputState::new(window, cx).placeholder(hint)
        });
        let work_item = cx.new(|cx| {
            let hint = crate::localization::input_placeholder(
                window,
                cx,
                "data_change.change.ticket_placeholder",
            );
            InputState::new(window, cx).placeholder(hint)
        });
        let comment = cx.new(|cx| {
            let hint = crate::localization::input_placeholder(
                window,
                cx,
                "data_change.request.comment_placeholder",
            );
            InputState::new(window, cx).placeholder(hint)
        });
        let my_name = cx.new(|cx| {
            let hint = crate::localization::input_placeholder(
                window,
                cx,
                "data_change.people.my_name_placeholder",
            );
            InputState::new(window, cx).placeholder(hint)
        });
        let person_name = cx.new(|cx| {
            let hint = crate::localization::input_placeholder(
                window,
                cx,
                "data_change.people.person_name_placeholder",
            );
            InputState::new(window, cx).placeholder(hint)
        });
        let person_key = cx.new(|cx| {
            let hint = crate::localization::input_placeholder(
                window,
                cx,
                "data_change.people.person_key_placeholder",
            );
            InputState::new(window, cx).placeholder(hint)
        });

        let subscriptions = vec![
            cx.subscribe(&sql, |this: &mut Self, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    this.statement_edited(cx);
                }
            }),
            // Buttons depend on whether these are filled in.
            cx.subscribe(&reason, |_: &mut Self, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            }),
            cx.subscribe_in(
                &connection_select,
                window,
                |this: &mut Self, select, event: &SelectEvent<Vec<String>>, window, cx| {
                    let SelectEvent::Confirm(_) = event;
                    let row = select.read(cx).selected_index(cx).map(|ix| ix.row);
                    let chosen = row.and_then(|row| this.connections.get(row)).cloned();
                    this.choose_connection(chosen, window, cx);
                },
            ),
            // Grid headings are built once, so build them again.
            cx.observe_global::<crate::localization::LocalizationChanged>(|this, cx| {
                this.rebuild_grid(cx);
            }),
        ];

        // Tests must not depend on the rules saved on the machine.
        #[cfg(test)]
        let rules = RulesSource::These(MaskingRules::default());
        #[cfg(not(test))]
        let rules = RulesSource::File(crate::preferences::masking_rules_path());
        let mut view = Self {
            frame: DialogFrame::new(Theme::scaled(980.0), Theme::scaled(740.0))
                .with_min_size(Theme::scaled(620.0), Theme::scaled(420.0)),
            focus_handle: cx.focus_handle(),
            page: Page::Change,
            store,
            connections,
            profile: None,
            saved: false,
            connection_select,
            policy_block: None,
            sql,
            reason,
            work_item,
            accept_unseen: false,
            reason_used: false,
            clear_reason: false,
            scroll_key: 0,
            comment,
            my_name,
            person_name,
            person_key,
            second_person: None,
            crew: None,
            crew_error: None,
            known_rules: rules.load(),
            rules,
            masks_seen: SavedMasks::default(),
            next_ticket: 0,
            busy: None,
            draft: None,
            opened: None,
            assess_token: 0,
            show_all: false,
            grid: None,
            review: None,
            notice: None,
            finished: None,
            history: None,
            history_token: 0,
            history_limit: HISTORY_PAGE,
            expanded: None,
            _subscriptions: subscriptions,
        };
        view.choose_connection(profile, window, cx);
        view.load_crew(window, cx);
        view
    }

    /// Whether a change is being run and has not reported yet.
    pub(crate) fn is_running(&self) -> bool {
        self.busy
            .as_ref()
            .is_some_and(|b| b.task == Task::Run && b.started)
    }

    /// The chosen connection with the settings it has at this moment. `None`
    /// when it was deleted since it was picked.
    pub(crate) fn current_profile(&self) -> Option<ConnectionProfile> {
        let held = self.profile.as_ref()?;
        match ConnectionStore::global().get(held.id.0) {
            Some(mut now) => {
                now.database = held.database.clone();
                Some(with_tunnel(now))
            }
            None if self.saved => None,
            None => Some(held.clone()),
        }
    }

    fn is_production(&self) -> bool {
        self.current_profile().is_some_and(|p| {
            SafetyFeatures::effective_for_profile(&p, ConnectionStore::global()).is_production
        })
    }

    /// Whether the connection's settings demand a second person.
    fn approval_forced(&self) -> bool {
        self.current_profile()
            .is_none_or(|p| requires_approved_changes(&p))
    }

    fn needs_second_person(&self) -> bool {
        self.approval_forced() || self.second_person.unwrap_or_else(|| self.is_production())
    }

    fn choose_connection(
        &mut self,
        profile: Option<ConnectionProfile>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_running() {
            return;
        }
        self.saved = profile
            .as_ref()
            .is_some_and(|p| ConnectionStore::global().get(p.id.0).is_some());
        if let Some(profile) = &profile
            && !self.connections.iter().any(|p| p.id == profile.id)
        {
            self.connections.push(profile.clone());
            let names = self.connections.iter().map(|p| p.name.clone()).collect();
            self.connection_select
                .update(cx, |select, cx| select.set_items(names, window, cx));
        }
        let row = profile
            .as_ref()
            .and_then(|p| self.connections.iter().position(|c| c.id == p.id));
        self.connection_select.update(cx, |select, cx| {
            select.set_selected_index(row.map(IndexPath::new), window, cx)
        });
        self.profile = profile;
        self.second_person = None;
        self.policy_block = None;
        self.drop_draft();
        self.adopt_database();
        self.assess(cx);
        self.rebuild_grid(cx);
        cx.emit(DataChangeEvent::PolicyNeeded);
        cx.notify();
    }

    /// An opened request names its database; use it on the same kind of server.
    fn adopt_database(&mut self) {
        let Some(opened) = &self.opened else { return };
        let target = &opened.request.body.target;
        if let Some(profile) = &mut self.profile
            && profile.database_type == target.engine
            && !is_file_engine(target.engine)
            && !target.database.chars().any(service::statement::hides_text)
        {
            profile.database = Some(target.database.clone());
        }
    }

    pub(crate) fn set_policy_block(
        &mut self,
        block: Option<DisplayMessage>,
        cx: &mut Context<Self>,
    ) {
        if self.policy_block != block {
            self.policy_block = block;
            cx.notify();
        }
    }

    /// Starts over with a statement from the editor.
    pub(crate) fn use_statement(
        &mut self,
        sql: &str,
        profile: Option<ConnectionProfile>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_running() {
            self.page = Page::Change;
            self.say_still_running(cx);
            return;
        }
        self.close_request(cx);
        self.forget_reason();
        self.choose_connection(profile, window, cx);
        self.sql
            .update(cx, |state, cx| state.set_value(sql.to_string(), window, cx));
        self.page = Page::Change;
        cx.notify();
    }

    fn statement_edited(&mut self, cx: &mut Context<Self>) {
        if self.is_running() || self.opened.is_some() {
            return;
        }
        self.drop_draft();
        self.forget_reason();
        cx.notify();
    }

    /// Another change needs its own reason: the last one's would be a false
    /// record.
    fn forget_reason(&mut self) {
        self.clear_reason |= std::mem::take(&mut self.reason_used);
    }

    fn scroll_up(&mut self) {
        self.scroll_key += 1;
    }

    /// Forgets a preview, and whatever is still reading one.
    fn drop_draft(&mut self) {
        if let Some(busy) = self.busy.take() {
            busy.cancel.cancel();
        }
        self.draft = None;
        self.review = None;
        self.notice = None;
        self.finished = None;
        if self.opened.is_none() {
            self.grid = None;
        }
    }

    fn close_request(&mut self, cx: &mut Context<Self>) {
        if self.is_running() {
            return;
        }
        self.opened = None;
        self.drop_draft();
        self.rebuild_grid(cx);
        cx.notify();
    }

    /// Reserves the window for `task`. `None` while something else runs.
    fn start(&mut self, task: Task, started: bool) -> Option<(u64, CancellationToken)> {
        if self.busy.is_some() {
            return None;
        }
        self.next_ticket += 1;
        let cancel = CancellationToken::new();
        self.busy = Some(Busy {
            ticket: self.next_ticket,
            task,
            started,
            stopping: false,
            cancel: cancel.clone(),
        });
        self.notice = None;
        self.review = None;
        Some((self.next_ticket, cancel))
    }

    /// Whether the answer quoting `ticket` is still wanted; ends the task.
    fn finish(&mut self, ticket: u64) -> bool {
        if self.busy.as_ref().is_none_or(|b| b.ticket != ticket) {
            return false;
        }
        self.busy = None;
        self.review = None;
        true
    }

    /// The task waiting for the workbench under `ticket`.
    pub(crate) fn waiting(&self, ticket: u64) -> Option<Task> {
        self.busy
            .as_ref()
            .filter(|b| b.ticket == ticket && !b.started)
            .map(|b| b.task)
    }

    fn want(&mut self, task: Task, cx: &mut Context<Self>) {
        if let Some((ticket, _)) = self.start(task, false) {
            cx.emit(DataChangeEvent::Wanted { task, ticket });
            cx.notify();
        }
    }

    pub(crate) fn preview(&mut self, cx: &mut Context<Self>) {
        if self.opened.is_none() && self.profile.is_some() {
            self.draft = None;
            self.finished = None;
            self.grid = None;
            self.want(Task::Preview, cx);
        }
    }

    pub(crate) fn undo(&mut self, run: Uuid, cx: &mut Context<Self>) {
        self.want(Task::Undo(run), cx);
    }

    pub(crate) fn settle(&mut self, run: Uuid, cx: &mut Context<Self>) {
        self.want(Task::Settle(run), cx);
    }

    /// Asks the workbench to run the opened request.
    pub(crate) fn run(&mut self, cx: &mut Context<Self>) {
        if self.run_refusal().is_none() {
            self.finished = None;
            self.want(Task::Run, cx);
        }
    }

    /// The text the workbench's gates judge for the pending run.
    pub(crate) fn run_sql(&self) -> Option<String> {
        self.shown_body().map(|body| gate_sql(&body))
    }

    /// The opened request without what this person's masks cover.
    pub(crate) fn shown_body(&self) -> Option<service::RequestBody> {
        let mut body = self.opened.as_ref()?.request.body.clone();
        self.masks().cover(&mut body);
        self.masks_for(&body.target).cover(&mut body);
        Some(body)
    }

    /// The masks of the chosen connection, as saved now.
    fn masks(&self) -> Masks {
        let rules = match &self.known_rules {
            Ok(rules) => rules.clone(),
            Err(why) => return Masks::everything(why.clone()),
        };
        let Some(mut profile) = self.profile.clone() else {
            return app_masks(Masks::from(rules));
        };
        if let Some(saved) = ConnectionStore::global().last_masking(profile.id.0) {
            profile.masking = saved;
        }
        app_masks(Masks::new(rules, &profile))
    }

    /// The masks of the saved connections to `target`, which may be others
    /// than the chosen one.
    fn masks_for(&self, target: &service::Target) -> Masks {
        match (self.known_rules.clone(), saved_connections()) {
            (Ok(rules), Ok(saved)) => app_masks(Masks::for_target(rules, &saved, target)),
            (Err(why), _) | (_, Err(why)) => Masks::everything(why),
        }
    }

    fn saved_masks(&self) -> SavedMasks {
        let saved = ConnectionStore::global().list();
        crate::tool_dialog::saved_masks(saved.iter().chain(&self.profile))
    }

    /// Reads the masking rules again and draws the rows by what is saved now.
    fn current_rules(&mut self, cx: &mut Context<Self>) -> ChangeResult<MaskingRules> {
        let (rules, seen) = (self.rules.load(), self.saved_masks());
        if rules != self.known_rules || seen != self.masks_seen {
            self.known_rules = rules.clone();
            self.masks_seen = seen;
            self.rebuild_grid(cx);
        }
        rules
    }

    /// Hides at once what a rule or a connection's mask covers since the rows
    /// were drawn.
    pub(crate) fn sync_masks(&mut self, cx: &mut Context<Self>) {
        if self.saved_masks() != self.masks_seen {
            self.current_rules(cx).ok();
        }
    }

    /// Why the Run button is off, if it is.
    fn run_refusal(&self) -> Option<String> {
        let Some(opened) = &self.opened else {
            self.draft.as_ref()?;
            return self
                .needs_second_person()
                .then(|| crate::localization::text("data_change.change.run_needs_approval"));
        };
        match &opened.state {
            None => return Some(crate::localization::text("data_change.request.checking")),
            Some(Err(error)) => {
                return Some(text::refusal(error, &opened.request, self.crew.as_ref()));
            }
            Some(Ok(_)) => {}
        }
        if self
            .finished
            .as_ref()
            .is_some_and(|f| matches!(f.outcome, RunOutcome::Committed | RunOutcome::Unknown))
        {
            return Some(crate::localization::text("data_change.request.already_run"));
        }
        if self.profile.is_none() {
            return Some(crate::localization::text(
                "data_change.request.choose_connection",
            ));
        }
        self.policy_block.as_ref().map(crate::localization::message)
    }

    pub(crate) fn refuse(&mut self, ticket: u64, message: DisplayMessage, cx: &mut Context<Self>) {
        if self.waiting(ticket).is_some() && self.finish(ticket) {
            self.tell(true, message, cx);
        }
    }

    /// Shows the confirmation step.
    pub(crate) fn ask(&mut self, ticket: u64, ask: Ask, cx: &mut Context<Self>) {
        if self.waiting(ticket) != Some(Task::Run) {
            return;
        }
        let ai = if ask.ai_required {
            AiReview::Reading
        } else {
            AiReview::NotNeeded
        };
        self.review = Some(Review { ticket, ask, ai });
        cx.notify();
    }

    /// The AI review arrived. Without one the change does not run.
    pub(crate) fn ai_answered(
        &mut self,
        ticket: u64,
        result: Result<String, String>,
        cx: &mut Context<Self>,
    ) {
        let Some(review) = self.review.as_mut().filter(|r| r.ticket == ticket) else {
            return;
        };
        match result {
            Ok(text) => {
                review.ai = AiReview::Ready(text);
                cx.notify();
            }
            Err(error) => self.refuse(
                ticket,
                deferred("data_change.review.ai_failed", &[("error", &error)]),
                cx,
            ),
        }
    }

    /// Whether the person already confirmed at least what `ask` says.
    pub(crate) fn confirmation_covers(&self, ticket: u64, ask: &Ask) -> bool {
        self.review.as_ref().is_some_and(|review| {
            review.ticket == ticket
                && review.ask.bottom_line == ask.bottom_line
                && (review.ask.production || !ask.production)
                && (review.ask.unbounded || !ask.unbounded)
                && (!ask.ai_required || matches!(review.ai, AiReview::Ready(_)))
        })
    }

    fn confirm(&mut self, cx: &mut Context<Self>) {
        if let Some(review) = &self.review
            && review.ai != AiReview::Reading
        {
            cx.emit(DataChangeEvent::Confirmed {
                ticket: review.ticket,
            });
        }
    }

    pub(crate) fn cancel(&mut self, cx: &mut Context<Self>) {
        let Some(busy) = &mut self.busy else { return };
        busy.cancel.cancel();
        if busy.task == Task::Run && busy.started {
            // The run says itself how it ended.
            busy.stopping = true;
        } else {
            self.busy = None;
            self.review = None;
        }
        cx.notify();
    }

    fn close(&mut self, cx: &mut Context<Self>) {
        if self.is_running() {
            self.say_still_running(cx);
            return;
        }
        if let Some(busy) = self.busy.take() {
            busy.cancel.cancel();
        }
        cx.emit(DataChangeEvent::Close);
    }

    fn say_still_running(&mut self, cx: &mut Context<Self>) {
        self.tell(false, deferred_text("data_change.window.still_running"), cx);
    }

    fn tell(&mut self, error: bool, message: DisplayMessage, cx: &mut Context<Self>) {
        if message.key() == Some("services.data_change.errors.no_name") {
            self.page = Page::People;
        }
        self.notice = Some(Notice { error, message });
        cx.notify();
    }

    fn show_page(&mut self, page: Page, cx: &mut Context<Self>) {
        self.page = page;
        self.notice = None;
        self.scroll_up();
        if page == Page::History {
            self.load_history(cx);
        }
        cx.notify();
    }

    /// Judges the opened request again, from what is known on this computer.
    fn assess(&mut self, cx: &mut Context<Self>) {
        self.assess_token += 1;
        let token = self.assess_token;
        let forced = self.profile.is_some() && self.approval_forced();
        let crew = self.crew.clone().unwrap_or_default();
        let Some(opened) = &mut self.opened else {
            return;
        };
        opened.state = None;
        let request = opened.request.clone();
        run_async_service(
            cx,
            async move { request.check_runnable(forced, &crew.people, crew.me.as_ref()) },
            move |this, state, cx| {
                if this.assess_token == token
                    && let Some(opened) = &mut this.opened
                {
                    opened.state = Some(state);
                    cx.notify();
                }
            },
        );
    }

    fn show_request(
        &mut self,
        request: ChangeRequest,
        path: Option<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        self.opened = Some(Opened {
            request,
            path,
            state: None,
        });
        self.page = Page::Change;
        self.scroll_up();
        self.show_all = false;
        self.accept_unseen = false;
        self.adopt_database();
        self.assess(cx);
        self.rebuild_grid(cx);
        cx.emit(DataChangeEvent::PolicyNeeded);
        cx.notify();
    }

    fn rebuild_grid(&mut self, cx: &mut Context<Self>) {
        self.grid = self
            .grid_rows()
            .and_then(|set| crate::tool_dialog::build_result_grid(&set, cx));
        cx.notify();
    }
}

/// What the workbench's tests can see of the window.
#[cfg(test)]
pub(crate) struct Probe {
    pub busy: bool,
    pub page: Page,
    /// Rows and columns of the grid.
    pub grid: Option<(usize, usize)>,
    /// Another one means that the rows were drawn again.
    pub grid_id: Option<gpui::EntityId>,
    pub cells: Vec<Vec<sqlly_core::CellValue>>,
    pub previewed: bool,
    pub request: Option<ChangeRequest>,
    /// What the window writes about the request.
    pub labels: Vec<String>,
    pub checked: bool,
    pub refusal: Option<String>,
    pub notice: Option<DisplayMessage>,
    pub reviewing: bool,
    pub outcome: Option<RunOutcome>,
    pub second_person: (bool, bool),
    pub history: Vec<service::HistoryEntry>,
}

#[cfg(test)]
impl DataChangeView {
    pub(crate) fn probe(&self) -> Probe {
        let set = self.grid.as_ref().and_then(|_| self.grid_rows());
        Probe {
            busy: self.busy.is_some() || self.crew.is_none(),
            page: self.page,
            grid: set.as_ref().map(|s| (s.rows.len(), s.columns.len())),
            grid_id: self.grid.as_ref().map(|grid| grid.entity_id()),
            cells: set.map(|s| s.rows).unwrap_or_default(),
            previewed: self.draft.is_some(),
            request: self.opened.as_ref().map(|o| o.request.clone()),
            labels: self.opened.as_ref().map_or_else(Vec::new, |o| {
                let body = &o.request.body;
                let warnings = body
                    .effect
                    .warnings
                    .iter()
                    .map(|w| text::warning(w, body.target.engine));
                let effect = &body.effect;
                let mut labels = vec![
                    text::gate_sql(body),
                    text::table(&body.target),
                    text::place(&body.target),
                    text::row_count(effect.kind, effect.row_count),
                ];
                labels.extend(warnings);
                labels
            }),
            checked: self.opened.as_ref().is_some_and(|o| o.state.is_some()),
            refusal: self.run_refusal(),
            notice: self.notice.as_ref().map(|n| n.message.clone()),
            reviewing: self.review.is_some(),
            outcome: self.finished.as_ref().map(|f| f.outcome.clone()),
            second_person: (self.needs_second_person(), self.approval_forced()),
            history: match &self.history {
                Some(Ok(rows)) => rows.iter().map(|r| r.record.last.clone()).collect(),
                _ => Vec::new(),
            },
        }
    }

    pub(crate) fn statement_text(&self, cx: &gpui::App) -> String {
        self.sql.read(cx).value().to_string()
    }

    pub(crate) fn fill(
        &mut self,
        sql: Option<&str>,
        reason: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(sql) = sql {
            self.sql
                .update(cx, |s, cx| s.set_value(sql.to_string(), window, cx));
        }
        self.reason
            .update(cx, |s, cx| s.set_value(reason.to_string(), window, cx));
    }

    pub(crate) fn focus_statement(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.sql.update(cx, |s, cx| s.focus(window, cx));
    }

    pub(crate) fn reason_text(&self, cx: &gpui::App) -> String {
        self.reason.read(cx).value().to_string()
    }

    pub(crate) fn close_opened(&mut self, cx: &mut Context<Self>) {
        self.close_request(cx);
    }

    pub(crate) fn press_confirm(&mut self, cx: &mut Context<Self>) {
        self.confirm(cx);
    }

    pub(crate) fn ask_second_person(&mut self, wanted: bool) {
        self.second_person = Some(wanted);
    }

    /// Changes the held connection's settings behind the window's back.
    pub(crate) fn change_profile(&mut self, change: impl FnOnce(&mut ConnectionProfile)) {
        change(self.profile.as_mut().expect("a connection"));
    }
}
