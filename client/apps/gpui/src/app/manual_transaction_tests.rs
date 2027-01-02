//! A tab's manual transaction: no statement may run outside it by accident,
//! and the user hears what became of it.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gpui::TestAppContext;
use sqlly_core::{ConnectionProfile, SecretRef, StudioError, StudioResult};
use sqlly_services::query::{ManualTxState, TransactionEnd, TransactionEnded};
use sqlly_services::{QueryEvent, QueryExecutor, QueryHandle};

use super::session_restore_tests::{SessionFileGuard, open_app};
use super::*;
use crate::quit_question::{Question, Work};

mod actual_plan;
mod agent_claim;
mod agent_tabs;
mod agent_write;
mod diagram_read;
mod held_shortcut;
mod late_sign_in;
mod notebook;
mod own_connection;
mod page_sign_in;
mod panel_tools;
mod production_unlock;
mod row_saves;
mod saved_plan_options;
mod spend_check;
mod staged_edits;

/// A statement that waits for its answer, and since when.
struct Running {
    since: Instant,
    events: tokio::sync::mpsc::Sender<QueryEvent>,
}

impl Running {
    /// The app gives up on some of its own reads after five seconds, which a
    /// slow machine can need for a test. Anything else must still be waiting.
    #[track_caller]
    fn tell(&self, event: QueryEvent) {
        use tokio::sync::mpsc::error::TrySendError;
        match self.events.try_send(event) {
            Err(TrySendError::Closed(_)) if self.since.elapsed() > Duration::from_secs(4) => {}
            sent => sent.expect("room"),
        }
    }
}

#[test]
fn an_answer_only_misses_a_statement_the_app_gave_up_on() {
    let (events, app) = tokio::sync::mpsc::channel(1);
    let now = Instant::now();
    let mut statement = Running { since: now, events };
    drop(app);
    let tell = |statement: &Running| {
        let answer = QueryEvent::Completed { elapsed_ms: 1 };
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| statement.tell(answer))).is_ok()
    };
    assert!(!tell(&statement), "a run that is lost must be noticed");
    statement.since = now.checked_sub(Duration::from_secs(5)).unwrap();
    assert!(tell(&statement));
}

/// Lets the thread of a test use the runtime, as on the main thread of the
/// app: until the end, because the last tasks run after the test's own values
/// are gone.
fn enter_runtime() {
    std::mem::forget(Box::leak(Box::new(crate::tokio_handle())).enter());
}

/// The transactions of a pretend server, by database and tab.
#[derive(Default)]
struct Server {
    open: Mutex<HashMap<(String, String), ManualTxState>>,
    after_cancel: Mutex<Option<ManualTxState>>,
    ends_as: Mutex<Option<TransactionEnded>>,
    notes: Mutex<sqlly_services::query::ManualTxNotes>,
    never_answers: std::sync::atomic::AtomicBool,
    starts_slowly: std::sync::atomic::AtomicBool,
    begins_slowly: std::sync::atomic::AtomicBool,
    /// Why no transaction can begin.
    refuses_to_begin: Mutex<Option<String>>,
    /// Statements are taken and run until [`Server::finish`].
    takes_statements: std::sync::atomic::AtomicBool,
    running: Mutex<Vec<Running>>,
    /// [`Server::finish`] came before the statement it is meant for.
    finish_next: std::sync::atomic::AtomicBool,
    /// What is known about a statement that failed.
    failure: Mutex<Option<sqlly_services::RunFailure>>,
    leaves_open: std::sync::atomic::AtomicBool,
    stopped: Mutex<Vec<String>>,
    log: Mutex<Vec<String>>,
    /// The Snowflake role each statement was sent with.
    roles: Mutex<Vec<Option<String>>>,
    /// Whether each statement was to be rolled back.
    wrapped: Mutex<Vec<bool>>,
    /// What the rules of the connection would refuse in the driver.
    against_rules: Mutex<Vec<String>>,
    /// Each statement with the connection and database it was sent to.
    sent_to: Mutex<Vec<(String, uuid::Uuid, Option<String>)>>,
    /// Whether each of them was sent read only.
    select_only: Mutex<Vec<bool>>,
    /// The statements that are rolled back again.
    rolled_back: Mutex<Vec<String>>,
}

fn role_of(profile: &ConnectionProfile) -> Option<String> {
    match &profile.warehouse {
        Some(sqlly_core::WarehouseSettings::Snowflake(own)) => own.role.clone(),
        _ => None,
    }
}

impl Server {
    fn key(profile: &ConnectionProfile, session: &str) -> (String, String) {
        (
            profile.database.clone().unwrap_or_default(),
            session.to_string(),
        )
    }

    fn log(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }

    /// The running statements end well, or else the next one does.
    fn finish(&self) {
        let mut running = self.running.lock().unwrap();
        if running.is_empty() {
            self.finish_next
                .store(true, std::sync::atomic::Ordering::SeqCst);
            return;
        }
        self.count(|statements| ManualTxState::Open {
            statements: statements + 1,
        });
        for statement in running.drain(..) {
            statement.tell(QueryEvent::Completed { elapsed_ms: 1 });
        }
    }

    /// The database answers the running statements with an error.
    fn fail(&self, message: &str) {
        self.fail_as(Some(sqlly_services::RunFailure::Answered), message);
    }

    fn fail_as(&self, failure: Option<sqlly_services::RunFailure>, message: &str) {
        *self.failure.lock().unwrap() = failure;
        self.count(|statements| ManualTxState::Open { statements });
        for statement in self.running.lock().unwrap().drain(..) {
            statement.tell(QueryEvent::Error {
                message: message.into(),
            });
        }
    }

    /// Every transaction goes on with the statements it has.
    fn count(&self, state: impl Fn(u32) -> ManualTxState) {
        for tx in self.open.lock().unwrap().values_mut() {
            *tx = match *tx {
                ManualTxState::Open { statements } | ManualTxState::Busy { statements } => {
                    state(statements)
                }
                ManualTxState::Lost => state(0),
            };
        }
    }

    fn set_all(&self, state: ManualTxState) {
        self.open
            .lock()
            .unwrap()
            .values_mut()
            .for_each(|s| *s = state);
    }
}

#[async_trait::async_trait]
impl QueryExecutor for Server {
    fn leaves_transaction_open(&self, _: &ConnectionProfile, _: &str) -> bool {
        self.leaves_open.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn run_failure(&self, _: &str) -> Option<sqlly_services::RunFailure> {
        *self.failure.lock().unwrap()
    }

    async fn execute(
        &self,
        profile: &ConnectionProfile,
        sql: &str,
        _: usize,
    ) -> StudioResult<QueryHandle> {
        self.roles.lock().unwrap().push(role_of(profile));
        let wrapped = profile.auto_wrap_rollback;
        self.wrapped.lock().unwrap().push(wrapped);
        if let Err(error) = sqlly_intel::query::safety::apply_connection_policy_for(profile, sql) {
            let refused = format!("{sql}: {error}");
            self.against_rules.lock().unwrap().push(refused);
        }
        let sent = (sql.to_string(), profile.id.0, profile.database.clone());
        self.sent_to.lock().unwrap().push(sent);
        let read_only = profile.block_all_but_select;
        self.select_only.lock().unwrap().push(read_only);
        if profile.auto_wrap_rollback {
            self.rolled_back.lock().unwrap().push(sql.to_string());
        }
        while self.starts_slowly.load(std::sync::atomic::Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let entry = format!("execute {sql}");
        if !self
            .takes_statements
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            self.log.lock().unwrap().push(entry);
            return Err(StudioError::Other("not used".into()));
        }
        let (tx, events) = tokio::sync::mpsc::channel(4);
        {
            // Whoever sees the log entry can finish the statement.
            let mut running = self.running.lock().unwrap();
            running.push(Running {
                since: Instant::now(),
                events: tx,
            });
            self.count(|statements| ManualTxState::Busy { statements });
            self.log.lock().unwrap().push(entry);
        }
        if self
            .finish_next
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            self.finish();
        }
        Ok(QueryHandle {
            task_id: "statement".into(),
            events,
        })
    }

    async fn cancel(&self, id: &str) -> StudioResult<()> {
        self.stopped.lock().unwrap().push(id.into());
        if let Some(state) = *self.after_cancel.lock().unwrap() {
            self.set_all(state);
        }
        Ok(())
    }

    async fn begin_manual_transaction(
        &self,
        profile: &ConnectionProfile,
        session: &str,
    ) -> StudioResult<ManualTxState> {
        let state = ManualTxState::Open { statements: 0 };
        let key = Self::key(profile, session);
        self.log.lock().unwrap().push(format!("begin {}", key.0));
        while self.begins_slowly.load(std::sync::atomic::Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        if let Some(reason) = self.refuses_to_begin.lock().unwrap().clone() {
            return Err(StudioError::Connection(reason));
        }
        self.open.lock().unwrap().insert(key, state);
        Ok(state)
    }

    async fn end_manual_transaction(
        &self,
        profile: &ConnectionProfile,
        session: &str,
        end: TransactionEnd,
    ) -> StudioResult<TransactionEnded> {
        let key = Self::key(profile, session);
        self.log.lock().unwrap().push(format!("{end:?} {}", key.0));
        if self.never_answers.load(std::sync::atomic::Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        match self.open.lock().unwrap().remove(&key) {
            Some(ManualTxState::Lost) | None if end == TransactionEnd::Commit => {
                Err(StudioError::QueryExecution("nothing was committed".into()))
            }
            _ => Ok(self
                .ends_as
                .lock()
                .unwrap()
                .unwrap_or(TransactionEnded::Whole)),
        }
    }

    fn abandon_manual_transaction(&self, profile: &ConnectionProfile, session: &str) {
        let key = Self::key(profile, session);
        self.log.lock().unwrap().push(format!("abandon {}", key.0));
        self.open.lock().unwrap().remove(&key);
    }

    fn manual_transaction_state(
        &self,
        profile: &ConnectionProfile,
        session: &str,
    ) -> Option<ManualTxState> {
        let open = self.open.lock().unwrap();
        open.get(&Self::key(profile, session)).copied()
    }

    fn manual_transaction_notes(
        &self,
        _: &ConnectionProfile,
        _: &str,
    ) -> sqlly_services::query::ManualTxNotes {
        *self.notes.lock().unwrap()
    }
}

struct Tab<'a> {
    app: gpui::Entity<AppView>,
    cx: &'a mut gpui::VisualTestContext,
    server: Arc<Server>,
    profile: ConnectionProfile,
}

fn database(name: &str, base: &ConnectionProfile) -> ConnectionProfile {
    let mut profile = base.clone();
    profile.database = Some(name.into());
    profile
}

impl<'a> Tab<'a> {
    /// A tab in manual mode on database `sales`.
    fn open(cx: &'a mut TestAppContext) -> Self {
        let (app, cx) = open_app(cx);
        cx.run_until_parked();
        let server = Arc::new(Server::default());
        let mut profile =
            ConnectionProfile::sql_login("Shop", "db.example", "u", SecretRef::empty_in_memory());
        profile.database = Some("sales".into());
        cx.update(|_, cx| {
            app.update(cx, |this, cx| {
                let mut services = sqlly_services::remote::unavailable_services("test");
                services.queries = server.clone();
                // The explorer too: an answer from the network, however late,
                // would replace what the status bar says.
                let explorer = services.clone();
                this.service_router = crate::service_router::ServiceRouter::new(services);
                let router = this.service_router.clone();
                this.sidebar.update(cx, |sidebar, cx| {
                    sidebar.set_services(explorer, cx);
                    sidebar.set_router(router, cx);
                });
                if this.tabs.is_empty() {
                    this.new_tab(cx, None);
                }
                this.active_profile = Some(profile.clone());
                this.ai_panel
                    .update(cx, |p, cx| p.set_profile(Some(profile.clone()), cx));
                this.tabs[0].transaction_mode = crate::tabs::TransactionMode::Manual;
            })
        });
        Self {
            app,
            cx,
            server,
            profile,
        }
    }

    fn with<R>(&mut self, act: impl FnOnce(&mut AppView, &mut Context<AppView>) -> R) -> R {
        self.cx.update(|_, cx| self.app.update(cx, act))
    }

    /// Lets the runtime and the app work until `done`.
    fn until(&mut self, done: impl Fn(&AppView) -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            self.cx.executor().advance_clock(Duration::from_millis(50));
            self.cx.run_until_parked();
            if self.with(|app, _| done(app)) {
                return true;
            }
            if Instant::now() > deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Whether a statement on `profile` was let through.
    fn run(&mut self, profile: ConnectionProfile) -> bool {
        let ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let set = ran.clone();
        self.with(|app, cx| {
            app.status_message.clear();
            let results = app.tabs[0].results.clone();
            app.run_with_manual_transaction_if_needed(
                0,
                profile,
                &results,
                true,
                cx,
                move |_, _, _| {
                    set.store(true, std::sync::atomic::Ordering::SeqCst);
                },
            )
        });
        let seen = ran.clone();
        self.until(move |app| {
            seen.load(std::sync::atomic::Ordering::SeqCst) || !app.status_message.is_empty()
        });
        ran.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn status(&mut self) -> String {
        self.with(|app, _| app.status_message.to_string())
    }
}

#[gpui::test]
fn a_statement_never_runs_beside_a_transaction_that_is_gone(cx: &mut TestAppContext) {
    let _guard = SessionFileGuard::with(&crate::workspace_session::WorkspaceSession::new());
    let mut tab = Tab::open(cx);
    let sales = tab.profile.clone();
    assert!(tab.run(sales.clone()));
    assert!(tab.run(sales.clone()), "the open transaction is used again");
    assert_eq!(tab.server.log(), ["begin sales"]);

    tab.server.set_all(ManualTxState::Open { statements: 1 });
    assert!(tab.run(sales.clone()));
    tab.server.set_all(ManualTxState::Lost);
    assert!(!tab.run(sales.clone()), "the user must hear of it first");
    assert!(
        tab.status().contains("uncommitted changes"),
        "{}",
        tab.status()
    );
    assert!(tab.run(sales.clone()));
    assert_eq!(
        tab.server.log(),
        ["begin sales", "abandon sales", "begin sales"]
    );

    // The services forgot it altogether, as after the connection was edited.
    tab.server.set_all(ManualTxState::Open { statements: 1 });
    assert!(tab.run(sales.clone()));
    tab.server.open.lock().unwrap().clear();
    assert!(!tab.run(sales.clone()));
    assert!(tab.run(sales));
    assert_eq!(tab.server.log().len(), 5);
}

/// The host of a proxied connection dials directly, so nothing else tells such
/// a profile from one that can keep a transaction open.
#[gpui::test]
fn a_proxied_connection_has_no_manual_mode(cx: &mut TestAppContext) {
    let _guard = SessionFileGuard::with(&crate::workspace_session::WorkspaceSession::new());
    let mut tab = Tab::open(cx);
    let mut proxied = tab.profile.clone();
    proxied.provenance = sqlly_core::connection::ConnectionProvenance::Proxied;
    assert_eq!(
        proxied.route,
        sqlly_core::connection::ConnectionRoute::Direct
    );
    let reason = crate::localization::text("shell.transactions.manual_browser_unavailable");

    // The tab still shows M from a connection that had it.
    assert!(
        !tab.run(proxied.clone()),
        "the statement would be saved at once"
    );
    assert_eq!(tab.status(), reason);
    assert!(tab.server.log().is_empty(), "{:?}", tab.server.log());

    tab.with(|app, cx| {
        app.active_profile = Some(proxied);
        let refusal = app.manual_mode_availability(0).reason();
        assert_eq!(refusal.as_deref(), Some(reason.as_str()));
        app.tabs[0].transaction_mode = crate::tabs::TransactionMode::Auto;
        app.status_message.clear();
        app.toggle_transaction_mode(0, cx);
        assert!(app.tabs[0].transaction_mode == crate::tabs::TransactionMode::Auto);
    });
    assert_eq!(tab.status(), reason);
}

#[gpui::test]
fn a_transaction_is_ended_where_it_was_begun(cx: &mut TestAppContext) {
    let _guard = SessionFileGuard::with(&crate::workspace_session::WorkspaceSession::new());
    let mut tab = Tab::open(cx);
    let sales = tab.profile.clone();
    let stock = database("stock", &sales);
    assert!(tab.run(sales));
    tab.with(|app, _| app.active_profile = Some(stock.clone()));
    assert!(!tab.run(stock.clone()), "it would be committed at once");
    assert!(tab.status().contains("Shop / sales"), "{}", tab.status());

    tab.with(|app, cx| app.commit_transaction(0, cx));
    assert!(tab.until(|app| app.tabs[0].manual_tx.is_none()));
    assert!(tab.run(stock));
    assert_eq!(
        tab.server.log(),
        ["begin sales", "Commit sales", "begin stock"]
    );
}

#[gpui::test]
fn a_cancel_says_what_became_of_the_transaction(cx: &mut TestAppContext) {
    let _guard = SessionFileGuard::with(&crate::workspace_session::WorkspaceSession::new());
    let mut tab = Tab::open(cx);
    let sales = tab.profile.clone();
    for (after, lost, says) in [
        (ManualTxState::Open { statements: 2 }, false, "still open"),
        (ManualTxState::Lost, true, "uncommitted changes are gone"),
    ] {
        assert!(tab.run(sales.clone()));
        tab.server.set_all(ManualTxState::Busy { statements: 1 });
        *tab.server.after_cancel.lock().unwrap() = Some(after);
        tab.with(|app, cx| {
            app.tabs[0].active_query_id = Some("task".into());
            assert!(app.cancel_tab_query(0, cx));
        });
        assert!(
            tab.until(|app| app.status_message.contains(says)),
            "{}",
            tab.status()
        );
        assert_eq!(
            tab.with(|app, _| app.tabs[0].manual_tx.as_ref().map(|tx| tx.lost)),
            Some(lost)
        );
    }
    // Commit has nothing to commit, and the tab does not claim otherwise.
    tab.with(|app, cx| app.commit_transaction(0, cx));
    assert!(tab.until(|app| app.tabs[0].manual_tx.is_none()));
    assert!(
        tab.status().contains("nothing was committed"),
        "{}",
        tab.status()
    );
}

#[gpui::test]
fn what_commits_on_its_own_is_refused_in_manual_mode(cx: &mut TestAppContext) {
    let _guard = SessionFileGuard::with(&crate::workspace_session::WorkspaceSession::new());
    let mut tab = Tab::open(cx);
    tab.with(|app, cx| {
        app.active_tab = 0;
        let editor = app.tabs[0].editor.clone();
        editor.update(cx, |editor, cx| {
            editor.set_text("UPDATE notes SET id = 2", cx)
        });
        app.explain_active_query(cx);
    });
    assert!(tab.status().contains("Nothing was run"), "{}", tab.status());

    tab.with(|app, cx| {
        let results = app.tabs[0].results.clone();
        let run = results.read(cx).run_generation();
        app.open_row_editor_dialog(
            (results, run),
            0,
            Vec::new(),
            Vec::new(),
            "SELECT * FROM notes".into(),
            crate::row_editor::RowEditorIntent::Edit,
            crate::row_editor::RowEditorMode::Commit,
            cx,
        );
        assert!(app.overlays.row_editor.is_none());
    });
    assert!(
        tab.status().contains("Nothing was saved"),
        "{}",
        tab.status()
    );
    assert!(tab.server.log().is_empty(), "{:?}", tab.server.log());

    // In auto mode both are what the user asked for.
    tab.with(|app, _| {
        app.tabs[0].transaction_mode = crate::tabs::TransactionMode::Auto;
        let results = app.tabs[0].results.clone();
        assert_eq!(
            app.outside_transaction_reason(Some(&results), "shell.transactions.plan_outside"),
            None
        );
    });
}

#[gpui::test]
fn disconnecting_ends_a_transaction_the_tab_has_moved_away_from(cx: &mut TestAppContext) {
    let _guard = SessionFileGuard::with(&crate::workspace_session::WorkspaceSession::new());
    let mut tab = Tab::open(cx);
    let sales = tab.profile.clone();
    assert!(tab.run(sales.clone()));
    let mut other = sales.clone();
    other.id = sqlly_core::ConnectionId::new();
    tab.with(|app, cx| {
        app.tabs[0].connection_target = None;
        app.active_profile = Some(other);
        app.rollback_all_for_profile(sales.id.0, cx);
    });
    let server = tab.server.clone();
    assert!(tab.until(move |_| server.log().len() == 2));
    assert_eq!(tab.server.log(), ["begin sales", "Rollback sales"]);
}

#[test]
fn own_transaction_statements_are_told_from_others() {
    use super::transactions::is_transaction_control;
    for sql in ["COMMIT", "-- done\n rollback;", "/* x */ Begin", "END"] {
        assert!(is_transaction_control(sql), "{sql}");
    }
    for sql in ["CREATE TABLE t (a int)", "", "commits"] {
        assert!(!is_transaction_control(sql), "{sql}");
    }
}

#[gpui::test]
fn closing_a_tab_waits_for_its_statement_and_lets_go_of_a_lost_transaction(
    cx: &mut TestAppContext,
) {
    let _guard = SessionFileGuard::with(&crate::workspace_session::WorkspaceSession::new());
    let mut tab = Tab::open(cx);
    let sales = tab.profile.clone();
    assert!(tab.run(sales));
    tab.server.set_all(ManualTxState::Busy { statements: 0 });
    tab.with(|app, cx| {
        app.tabs[0].active_query_id = Some("task".into());
        app.toggle_transaction_mode(0, cx);
        assert!(
            app.tabs[0].manual_tx.is_some(),
            "not while a statement runs"
        );
        app.close_tab(0, cx);
        assert!(app.tabs[0].manual_tx.is_some(), "closing waits as well");
    });
    assert_eq!(tab.server.log(), ["begin sales"]);
    // Stopped, and the transaction went with it.
    tab.server.set_all(ManualTxState::Lost);
    tab.with(|app, cx| {
        app.tabs[0].active_query_id = None;
        app.refresh_manual_tx(0, false, cx);
        app.close_tab(0, cx);
    });
    assert_eq!(tab.server.log(), ["begin sales", "abandon sales"]);
}

#[gpui::test]
fn a_second_run_waits_while_the_transaction_begins_or_ends(cx: &mut TestAppContext) {
    let _guard = SessionFileGuard::with(&crate::workspace_session::WorkspaceSession::new());
    let mut tab = Tab::open(cx);
    let sales = tab.profile.clone();
    let runs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let start = |app: &mut AppView, cx: &mut Context<AppView>| {
        let runs = runs.clone();
        let results = app.tabs[0].results.clone();
        let profile = sales.clone();
        app.run_with_manual_transaction_if_needed(
            0,
            profile,
            &results,
            true,
            cx,
            move |_, _, _| {
                runs.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            },
        );
    };
    tab.with(|app, cx| {
        start(app, cx);
        start(app, cx);
    });
    assert!(tab.until(|app| app.tabs[0].manual_tx.is_some()));
    assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 1);

    tab.with(|app, cx| {
        app.commit_transaction(0, cx);
        start(app, cx);
    });
    assert!(tab.until(|app| app.tabs[0].manual_tx.is_none()));
    assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(tab.server.log(), ["begin sales", "Commit sales"]);
}

#[gpui::test]
fn pending_changes_hold_back_quitting_closing_and_another_workspace(cx: &mut TestAppContext) {
    let _guard = SessionFileGuard::with(&crate::workspace_session::WorkspaceSession::new());
    let mut tab = Tab::open(cx);
    let sales = tab.profile.clone();
    assert!(tab.run(sales));
    assert!(!tab.with(|app, _| app.has_pending_transactions()));

    // Counted by the services, as after a run of a notebook cell.
    tab.server.set_all(ManualTxState::Open { statements: 2 });
    for _ in 0..3 {
        tab.cx.executor().advance_clock(Duration::from_secs(1));
        tab.cx.run_until_parked();
    }
    assert!(tab.with(|app, _| app.has_pending_transactions()));
    let title = |cx: &gpui::App| crate::quit_question::questions(cx).first().copied();
    assert_eq!(
        tab.cx.update(|_, cx| title(cx)),
        Some(Question::Work(Work::OpenTransaction))
    );
    assert_eq!(tab.cx.update(|_, cx| crate::quit_question::running(cx)), 0);
    assert!(!tab.cx.update(AppView::window_may_close));
    assert_eq!(tab.server.log(), ["begin sales"]);

    tab.with(|app, cx| app.silent_rollback_all_tabs(cx));
    assert_eq!(tab.cx.update(|_, cx| title(cx)), None);
    let server = tab.server.clone();
    assert!(tab.until(move |_| server.log().len() == 2));
    assert_eq!(tab.server.log(), ["begin sales", "Rollback sales"]);
}

#[gpui::test]
fn a_tab_without_its_transaction_never_gets_the_ordinary_session(cx: &mut TestAppContext) {
    let _guard = SessionFileGuard::with(&crate::workspace_session::WorkspaceSession::new());
    let mut tab = Tab::open(cx);
    let sales = tab.profile.clone();
    let id = tab.with(|app, _| app.tabs[0].id.clone());
    assert_ne!(tab.with(|app, _| AppView::tab_session(&app.tabs[0])), id);
    assert!(tab.run(sales));
    let begun = tab.with(|app, _| AppView::tab_session(&app.tabs[0]));
    let known = tab.server.open.lock().unwrap().keys().next().cloned();
    assert_eq!(known.map(|key| key.1), Some(begun));
    tab.with(|app, _| app.tabs[0].transaction_mode = crate::tabs::TransactionMode::Auto);
    assert_eq!(tab.with(|app, _| AppView::tab_session(&app.tabs[0])), id);
}

#[gpui::test]
fn commit_counts_only_what_the_server_had_open(cx: &mut TestAppContext) {
    let _guard = SessionFileGuard::with(&crate::workspace_session::WorkspaceSession::new());
    let mut tab = Tab::open(cx);
    let profile = tab.profile.clone();
    for (outcome, end, says) in [
        (
            TransactionEnded::Whole,
            TransactionEnd::Commit,
            "Committed 3 statement(s)",
        ),
        (
            TransactionEnded::Whole,
            TransactionEnd::Rollback,
            "Rolled back",
        ),
        (
            TransactionEnded::NothingOpen,
            TransactionEnd::Commit,
            "No transaction was open",
        ),
        (
            TransactionEnded::NothingOpen,
            TransactionEnd::Rollback,
            "No transaction was open",
        ),
        (
            TransactionEnded::InDoubt,
            TransactionEnd::Commit,
            "Committed what was still open",
        ),
        (
            TransactionEnded::InDoubt,
            TransactionEnd::Rollback,
            "Rolled back what was still open",
        ),
        (
            TransactionEnded::Unknown,
            TransactionEnd::Rollback,
            "can't tell whether",
        ),
    ] {
        assert!(tab.run(profile.clone()));
        tab.server.set_all(ManualTxState::Open { statements: 3 });
        *tab.server.ends_as.lock().unwrap() = Some(outcome);
        tab.with(|app, cx| {
            app.tabs[0].manual_tx.as_mut().expect("open").statements = 3;
            app.status_message.clear();
            app.end_manual_transaction(0, end, None, cx);
        });
        assert!(tab.until(|app| !app.status_message.is_empty()));
        let status = tab.status();
        assert!(status.contains(says), "{outcome:?} {end:?}: {status}");
    }
}

/// A server that waits for a standby may never answer a COMMIT.
#[gpui::test]
fn a_commit_without_an_answer_does_not_keep_the_window_open(cx: &mut TestAppContext) {
    let _guard = SessionFileGuard::with(&crate::workspace_session::WorkspaceSession::new());
    let mut tab = Tab::open(cx);
    let profile = tab.profile.clone();
    assert!(tab.run(profile));
    tab.server.set_all(ManualTxState::Open { statements: 1 });
    tab.with(|app, cx| app.refresh_manual_tx(0, false, cx));
    let asks = |tab: &mut Tab| tab.cx.update(|_, cx| crate::quit_question::questions(cx));
    assert_eq!(asks(&mut tab), [Question::Work(Work::OpenTransaction)]);

    tab.server
        .never_answers
        .store(true, std::sync::atomic::Ordering::SeqCst);
    tab.with(|app, cx| app.commit_transaction(0, cx));
    // Quit no longer promises a rollback.
    assert_eq!(asks(&mut tab), [Question::Work(Work::UnansweredCommit)]);
    let may_close = |tab: &mut Tab| {
        tab.cx
            .update(|window, cx| AppView::window_may_close_when(false, window, cx))
    };
    assert!(!may_close(&mut tab));
    assert!(!asked(&mut tab), "it may be answered in a moment");
    tab.with(|app, _| {
        let long_ago = Instant::now().checked_sub(Duration::from_secs(60));
        app.tabs[0].manual_tx_ending = long_ago.map(|since| (TransactionEnd::Commit, since));
    });
    assert!(!may_close(&mut tab));
    assert!(asked(&mut tab));
}

#[gpui::test]
fn a_rollback_without_an_answer_is_given_up(cx: &mut TestAppContext) {
    let _guard = SessionFileGuard::with(&crate::workspace_session::WorkspaceSession::new());
    let mut tab = Tab::open(cx);
    let profile = tab.profile.clone();
    assert!(tab.run(profile));
    tab.server.set_all(ManualTxState::Open { statements: 1 });
    tab.with(|app, cx| app.refresh_manual_tx(0, false, cx));
    tab.server
        .never_answers
        .store(true, std::sync::atomic::Ordering::SeqCst);
    tab.with(|app, cx| app.rollback_transaction(0, cx));
    assert!(
        tab.cx
            .update(|_, cx| crate::quit_question::questions(cx).is_empty())
    );
    assert!(
        tab.cx
            .update(|window, cx| AppView::window_may_close_when(false, window, cx))
    );
}

/// Whether a question is on screen.
fn asked(tab: &mut Tab) -> bool {
    tab.cx.run_until_parked();
    tab.cx
        .update(|_, cx| crate::quit_question::already_asked(cx).is_some())
}

#[gpui::test]
fn the_last_window_asks_like_quit_where_the_app_ends_with_it(cx: &mut TestAppContext) {
    use crate::quit_question::begin;
    let _guard = SessionFileGuard::with(&crate::workspace_session::WorkspaceSession::new());
    let mut tab = Tab::open(cx);
    let may_close = |tab: &mut Tab, quits: bool| {
        tab.cx
            .update(|window, cx| AppView::window_may_close_when(quits, window, cx))
    };
    assert!(may_close(&mut tab, true), "nothing is running");

    let other = tab.cx.update(|_, cx| {
        cx.open_window(gpui::WindowOptions::default(), |_, cx| {
            cx.new(|_| gpui::Empty)
        })
        .expect("a tool window")
    });
    for work in [Work::DataChange, Work::MaskedCopy, Work::MaskedScript] {
        let running = tab.cx.update(|_, cx| begin(work, cx));
        assert!(may_close(&mut tab, false), "macOS: the app goes on");
        assert!(may_close(&mut tab, true), "a tool window keeps the app");
        drop(running);
    }
    let _ = other.update(tab.cx, |_, window, _| window.remove_window());
    tab.cx.run_until_parked();

    let running = tab.cx.update(|_, cx| begin(Work::DataChange, cx));
    assert!(may_close(&mut tab, false), "macOS: the app goes on");
    assert!(!asked(&mut tab));
    assert!(!may_close(&mut tab, true), "the last window asks");
    assert!(asked(&mut tab));
    assert!(!may_close(&mut tab, true), "and does not ask twice");
    drop(running);
}

/// Every tool that writes to a server is asked about, by name.
#[gpui::test]
fn quitting_names_the_tools_that_write_to_a_server(cx: &mut TestAppContext) {
    use crate::quit_question::{begin_job, job_names, questions, running};
    let _guard = SessionFileGuard::with(&crate::workspace_session::WorkspaceSession::new());
    let mut tab = Tab::open(cx);
    let titles = [
        "results.data_transfer.dialog_title",
        "tools.run_sql_file.dialog_title",
        "explorer.schema_deploy.title",
        "explorer.backup_restore.restore_tab",
        "report_servers.tab_title",
        "explorer.dacpac.title",
    ];
    tab.cx.update(|_, cx| {
        for title in titles {
            let first = begin_job(title, cx);
            let second = begin_job(title, cx);
            assert_eq!(questions(cx), [Question::Work(Work::ServerJob)]);
            assert_eq!(running(cx), 2);
            let name = crate::localization::text(title);
            assert_ne!(name, title);
            assert_eq!(job_names(cx), name, "named once");
            assert!(
                Question::Work(Work::ServerJob)
                    .description(&name)
                    .contains(&name)
            );
            drop(first);
            assert_eq!(job_names(cx), name);
            drop(second);
            assert!(questions(cx).is_empty() && job_names(cx).is_empty());
        }
    });
    let transfer = tab.cx.update(|_, cx| begin_job(titles[0], cx));
    let closes = tab
        .cx
        .update(|window, cx| AppView::window_may_close_when(true, window, cx));
    assert!(!closes);
    assert!(asked(&mut tab));
    drop(transfer);
}

#[gpui::test]
fn a_tool_window_that_closes_last_brings_the_question_back(cx: &mut TestAppContext) {
    use crate::quit_question::{Work, already_asked, begin};
    let _guard = SessionFileGuard::with(&crate::workspace_session::WorkspaceSession::new());
    let tab = Tab::open(cx);
    let cx = tab.cx;
    let services = sqlly_services::remote::unavailable_services("test");
    let running = cx.update(|_, cx| begin(Work::DataChange, cx));
    cx.update(|window, _| window.remove_window());
    cx.run_until_parked();
    let app: &mut TestAppContext = cx;
    app.update(|cx| {
        assert!(cx.windows().is_empty());
        AppView::window_has_closed(false, &services, cx);
    });
    app.run_until_parked();
    app.update(|cx| assert!(cx.windows().is_empty(), "macOS: nothing opens"));

    app.update(|cx| AppView::window_has_closed(true, &services, cx));
    app.run_until_parked();
    app.update(|cx| {
        assert_eq!(cx.windows().len(), 1);
        assert!(already_asked(cx).is_some());
    });
    drop(running);
}

/// After the user's own COMMIT the new transaction is empty.
#[test]
fn an_empty_transaction_after_an_own_commit_is_not_counted() {
    use super::transactions::end_message;
    for end in [TransactionEnd::Commit, TransactionEnd::Rollback] {
        let (_, after_own) = end_message(end, TransactionEnded::Whole, Some(0), true);
        assert!(after_own.contains("No transaction was open"), "{after_own}");
        let (_, counted) = end_message(end, TransactionEnded::Whole, Some(2), true);
        assert!(!counted.contains("No transaction was open"), "{counted}");
    }
}

#[gpui::test]
fn a_commit_after_a_failed_statement_names_no_number(cx: &mut TestAppContext) {
    let _guard = SessionFileGuard::with(&crate::workspace_session::WorkspaceSession::new());
    let mut tab = Tab::open(cx);
    let profile = tab.profile.clone();
    assert!(tab.run(profile));
    tab.server.set_all(ManualTxState::Open { statements: 2 });
    tab.server.notes.lock().unwrap().uncounted = true;
    tab.with(|app, cx| {
        app.refresh_manual_tx(0, true, cx);
        assert!(
            app.has_pending_transactions(),
            "it may have changed something"
        );
        app.status_message.clear();
        app.commit_transaction(0, cx);
    });
    assert!(tab.until(|app| !app.status_message.is_empty()));
    assert_eq!(tab.status(), "Committed");
}

#[gpui::test]
fn the_tab_says_that_a_commit_is_on_its_way(cx: &mut TestAppContext) {
    let _guard = SessionFileGuard::with(&crate::workspace_session::WorkspaceSession::new());
    let mut tab = Tab::open(cx);
    let profile = tab.profile.clone();
    assert!(tab.run(profile));
    tab.server.set_all(ManualTxState::Open { statements: 1 });
    let server = tab.server.clone();
    server
        .never_answers
        .store(true, std::sync::atomic::Ordering::SeqCst);
    assert!(!tab.with(|app, _| app.tabs[0].is_committing()));
    tab.with(|app, cx| app.commit_transaction(0, cx));
    assert!(tab.with(|app, _| app.tabs[0].is_committing() && app.tabs[0].manual_tx_changing));
}

#[test]
fn only_mysql_is_told_about_mysql() {
    use sqlly_core::DatabaseType;
    for engine in [DatabaseType::MySql, DatabaseType::MariaDb] {
        assert!(super::transactions::ended_by_run(engine).contains("MariaDB"));
    }
    for engine in [DatabaseType::SqlServer, DatabaseType::Postgres] {
        let told = super::transactions::ended_by_run(engine);
        assert!(!told.contains("MySQL"), "{told}");
        assert!(told.contains("Check the data"), "{told}");
    }
}

#[gpui::test]
fn escape_answers_the_question_about_an_open_transaction(cx: &mut TestAppContext) {
    let _guard = SessionFileGuard::with(&crate::workspace_session::WorkspaceSession::new());
    let mut tab = Tab::open(cx);
    let profile = tab.profile.clone();
    assert!(tab.run(profile));
    tab.server.set_all(ManualTxState::Open { statements: 1 });
    tab.with(|app, cx| {
        app.refresh_manual_tx(0, true, cx);
        app.toggle_transaction_mode(0, cx);
        assert!(app.pending.transaction_close.is_some());
        assert!(app.cancel_tab_switcher(cx));
        assert!(app.pending.transaction_close.is_none());
        assert!(app.has_pending_transactions(), "nothing else happens");
    });
    assert_eq!(tab.server.log(), ["begin sales"]);
}

#[test]
fn a_new_name_needs_no_new_connection() {
    use crate::connection_editor::needs_new_connection;
    let before =
        ConnectionProfile::sql_login("Shop", "db.example", "u", SecretRef::empty_in_memory());
    let mut after = before.clone();
    after.name = "Shop (old)".into();
    after.notes = Some("ask first".into());
    after.favorite = !before.favorite;
    assert!(!needs_new_connection(&before, &after));
    // The editor writes out what the switches of an older profile stand for.
    assert_eq!(before.tls_mode, sqlly_core::TlsMode::Legacy);
    after.tls_mode = before.effective_tls_mode();
    assert!(!needs_new_connection(&before, &after));

    // Without encryption SQL Server's login still checks the certificate.
    for (engine, asks) in [
        (sqlly_core::DatabaseType::SqlServer, true),
        (sqlly_core::DatabaseType::AzureSqlDatabase, true),
        (sqlly_core::DatabaseType::Postgres, false),
    ] {
        let mut plain = before.clone();
        plain.database_type = engine;
        plain.encrypt = false;
        plain.trust_server_certificate = true;
        for mode in [sqlly_core::TlsMode::Legacy, sqlly_core::TlsMode::Disable] {
            plain.tls_mode = mode;
            let mut checked = plain.clone();
            checked.trust_server_certificate = false;
            assert_eq!(
                needs_new_connection(&plain, &checked),
                asks,
                "{engine:?} {mode:?}"
            );
        }
    }

    type Change = fn(&mut ConnectionProfile);
    let changes: [(&str, Change); 10] = [
        ("server", |p| p.server = "db2.example".into()),
        ("port", |p| p.port += 1),
        ("database", |p| p.database = Some("archive".into())),
        ("login", |p| {
            p.authentication =
                ConnectionProfile::sql_login("", "", "someone else", SecretRef::empty_in_memory())
                    .authentication;
        }),
        ("tunnel", |p| {
            p.tunnel_profile = Some(uuid::Uuid::new_v4());
        }),
        ("encryption", |p| p.tls_mode = sqlly_core::TlsMode::Disable),
        ("read-only", |p| {
            p.block_all_but_select = !p.block_all_but_select;
        }),
        ("read-only session", |p| {
            p.enforce_read_only = !p.enforce_read_only;
        }),
        ("masks", |p| {
            crate::connection::override_masking(&mut p.masking, "email", true);
        }),
        ("files for AI", |p| {
            p.ai_may_read_files = !p.ai_may_read_files;
        }),
    ];
    for (what, change) in changes {
        let mut changed = after.clone();
        change(&mut changed);
        assert!(needs_new_connection(&before, &changed), "{what}");
    }
}

/// Through the editor, as a person does it.
#[gpui::test]
fn only_a_real_change_asks_about_the_open_transaction(cx: &mut TestAppContext) {
    use crate::connection::ConnectionStore;
    keyring::mock::install();
    let _guard = SessionFileGuard::with(&crate::workspace_session::WorkspaceSession::new());
    let folder = tempfile::tempdir().expect("a folder");
    let _store = crate::connection::TestStoreGuard::with(ConnectionStore::from_path(
        folder.path().join("connections.json"),
    ));
    let mut tab = Tab::open(cx);
    let profile = tab.profile.clone();
    let id = profile.id.0;
    let store = ConnectionStore::global();
    store.add(profile.clone());
    assert!(tab.run(profile));
    tab.server.set_all(ManualTxState::Open { statements: 1 });
    tab.with(|app, cx| app.refresh_manual_tx(0, true, cx));

    let save = |tab: &mut Tab, field: &str, duplicate: bool| {
        let app = tab.app.clone();
        tab.cx.update(|window, cx| {
            app.update(cx, |app, cx| {
                match duplicate {
                    true => app.open_duplicate_connection_editor(id, window, cx),
                    false => app.open_connection_editor(id, window, cx),
                }
                let editor = app.overlays.connection_editor.clone().expect("the editor");
                editor.update(cx, |editor, cx| editor.save_with(field, window, cx));
            })
        });
        tab.cx.run_until_parked();
    };
    let saved = store.get(id).expect("the connection");
    for field in ["server", "database", "login", "read-only", "password"] {
        save(&mut tab, field, false);
        tab.with(|app, cx| {
            assert!(app.pending.transaction_close.is_some(), "{field}");
            app.cancel_transaction_close(cx);
            assert!(app.has_pending_transactions(), "{field}");
            app.overlays.connection_editor = None;
        });
        assert!(store.get(id).expect("the connection") == saved, "{field}");
    }

    save(&mut tab, "name", false);
    tab.with(|app, _| {
        assert!(app.pending.transaction_close.is_none(), "for a new name");
        assert!(app.overlays.connection_editor.is_none(), "saved");
        assert!(app.has_pending_transactions());
    });
    let renamed = store.get(id).expect("the connection");
    assert_eq!(renamed.name, "Renamed");
    assert!(tab.run(renamed.clone()), "in the same transaction");

    save(&mut tab, "server", true);
    tab.with(|app, _| {
        assert!(app.pending.transaction_close.is_none(), "for a duplicate");
        assert!(app.overlays.connection_editor.is_none(), "saved");
        assert!(app.has_pending_transactions());
    });
    assert_eq!(store.list().len(), 2);
    assert!(store.get(id).expect("the original") == renamed);
    assert!(tab.run(renamed), "still in the same transaction");
    assert_eq!(tab.server.log(), ["begin sales"]);
}

#[gpui::test]
fn saving_a_connection_asks_about_its_open_transaction_first(cx: &mut TestAppContext) {
    let _guard = SessionFileGuard::with(&crate::workspace_session::WorkspaceSession::new());
    let mut tab = Tab::open(cx);
    let profile = tab.profile.clone();
    let id = profile.id.0;
    crate::connection::ConnectionStore::global().add(profile.clone());
    assert!(tab.run(profile));
    tab.server.set_all(ManualTxState::Open { statements: 1 });
    let app = tab.app.clone();
    tab.cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            app.refresh_manual_tx(0, true, cx);
            app.open_connection_editor(id, window, cx);
            assert!(app.overlays.connection_editor.is_some());
            app.save_edited_connection(id, cx);
            assert!(app.pending.transaction_close.is_some());
            app.cancel_transaction_close(cx);
            assert!(app.has_pending_transactions());
            assert!(app.overlays.connection_editor.is_some(), "still editing");
            app.save_edited_connection(id, cx);
            app.confirm_transaction_close_rollback(cx);
        })
    });
    assert!(tab.until(|app| app.overlays.connection_editor.is_none()));
    assert_eq!(tab.server.log(), ["begin sales", "Rollback sales"]);
    crate::connection::ConnectionStore::global().remove(id);
}

/// Runs `sql` in the tab and waits for the server or a message.
fn run_as(tab: &mut Tab, origin: super::execute::ExecuteOrigin) {
    let before = tab.server.log().len();
    tab.with(|app, cx| {
        app.status_message.clear();
        app.execute_query_with_origin(0, origin, cx);
    });
    let server = tab.server.clone();
    tab.until(move |app| server.log().len() > before || !app.status_message.is_empty());
    tab.until(|app| !app.tabs[0].query_running());
}

/// What would end the open transaction of a tab.
const ENDINGS: [&str; 5] = ["auto", "close", "disconnect", "save", "quit"];

/// Tries `ending` and says what the user is told: "asks", or a refusal.
fn told_before(tab: &mut Tab, tab_idx: usize, ending: &str) -> String {
    let id = tab.profile.id.0;
    let app = tab.app.clone();
    let told = tab.cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            app.status_message.clear();
            match ending {
                "auto" => app.toggle_transaction_mode(tab_idx, cx),
                "close" => app.close_tab(tab_idx, cx),
                "disconnect" => app.disconnect_profile(id, cx),
                "save" => {
                    app.open_connection_editor(id, window, cx);
                    app.save_edited_connection(id, cx);
                    let editor = app.overlays.connection_editor.take().expect("not saved");
                    if let Some(error) = editor.read(cx).error_for_test() {
                        return error.to_string();
                    }
                }
                _ if app.has_pending_transactions() => return "asks".into(),
                _ => return String::new(),
            }
            match app.pending.transaction_close.take() {
                Some(_) => "asks".into(),
                None => app.status_message.to_string(),
            }
        })
    });
    tab.cx.run_until_parked();
    told
}

/// Nothing may end the transaction without a word.
fn all_endings_are_noticed(tab: &mut Tab, tab_idx: usize, expected: &str, case: &str) {
    let log = tab.server.log();
    for ending in ENDINGS {
        let expected = if ending == "quit" { "asks" } else { expected };
        assert_eq!(
            told_before(tab, tab_idx, ending),
            expected,
            "{case}: {ending}"
        );
        assert_eq!(tab.server.log(), log, "{case}: {ending}");
        let open = tab.with(|app, _| app.tabs[tab_idx].manual_tx.is_some());
        assert!(open, "{case}: {ending}");
    }
}

fn start(tab: &mut Tab) {
    tab.with(|app, cx| {
        app.tabs[0]
            .editor
            .update(cx, |editor, cx| editor.set_text("SELECT 1", cx));
        app.execute_query_with_origin(0, super::execute::ExecuteOrigin::UserRun, cx);
    });
    let started = |app: &AppView| {
        let tab = &app.tabs[0];
        !tab.starting_runs.is_empty() || tab.active_query_id.is_some()
    };
    assert!(tab.until(started), "started");
}

fn wait_text() -> String {
    crate::localization::text("shell.transactions.wait_for_statement")
}

/// A run has no query id until the services have taken it, and its changes
/// are not counted before it is over.
#[gpui::test]
fn a_first_statement_is_noticed_from_its_start_to_its_end(cx: &mut TestAppContext) {
    use std::sync::atomic::Ordering::SeqCst;
    let _guard = SessionFileGuard::with(&crate::workspace_session::WorkspaceSession::new());
    let mut tab = Tab::open(cx);
    let id = tab.profile.id.0;
    crate::connection::ConnectionStore::global().add(tab.profile.clone());
    tab.server.takes_statements.store(true, SeqCst);
    tab.server.starts_slowly.store(true, SeqCst);
    start(&mut tab);
    let wait = wait_text();
    all_endings_are_noticed(&mut tab, 0, &wait, "on its way");
    tab.with(|app, cx| {
        assert!(app.tabs[0].active_query_id.is_none());
        app.status_message.clear();
        app.end_manual_transaction(0, TransactionEnd::Commit, None, cx);
        assert_eq!(app.status_message, wait_text(), "committing");
        app.status_message.clear();
        app.execute_query_with_origin(0, super::execute::ExecuteOrigin::UserRun, cx);
        assert_eq!(app.status_message, wait_text(), "a second run");
    });
    assert_eq!(tab.server.log(), ["begin sales"]);

    tab.server.starts_slowly.store(false, SeqCst);
    assert!(tab.until(|app| app.tabs[0].active_query_id.is_some()));
    all_endings_are_noticed(&mut tab, 0, &wait, "running");

    tab.server.finish();
    assert!(tab.until(|app| !app.tabs[0].query_running()));
    all_endings_are_noticed(&mut tab, 0, "asks", "over");
    assert_eq!(tab.server.log().len(), 2, "{:?}", tab.server.log());
    crate::connection::ConnectionStore::global().remove(id);
}

/// Runs a cell of a new notebook in manual mode.
fn start_notebook(tab: &mut Tab) -> usize {
    tab.with(|app, cx| {
        let doc = crate::notebook::files::new_document();
        let index = app.new_notebook_tab(doc, None, cx);
        app.tabs[index].transaction_mode = crate::tabs::TransactionMode::Manual;
        let nb = app.tabs[index].notebook.clone().expect("a notebook");
        let results = cx.new(ResultsView::new);
        nb.update(cx, |nb, cx| nb.attach_results("c1", results, cx));
        app.execute_query_with_origin(index, cell(false), cx);
        index
    })
}

/// The idle limit is for a transaction nobody works in.
#[gpui::test]
fn the_idle_limit_waits_for_a_cell_on_its_way(cx: &mut TestAppContext) {
    use std::sync::atomic::Ordering::SeqCst;
    let _autosave = super::session_restore_tests::NotebookAutosaveGuard::new();
    let _guard = SessionFileGuard::with(&crate::workspace_session::WorkspaceSession::new());
    let mut tab = Tab::open(cx);
    tab.server.takes_statements.store(true, SeqCst);
    let index = start_notebook(&mut tab);
    let server = tab.server.clone();
    assert!(tab.until(move |_| server.log().len() == 2));
    tab.server.finish();
    let counted = move |app: &AppView| {
        let tx = app.tabs[index].manual_tx.as_ref();
        tx.is_some_and(|tx| tx.dirty())
    };
    assert!(tab.until(counted));

    let long_idle = |app: &mut AppView, cx: &mut Context<AppView>| {
        let limit = Duration::from_secs(app.transaction_prefs.idle_rollback_secs());
        let tx = app.tabs[index].manual_tx.as_mut().expect("open");
        tx.last_activity = Instant::now()
            .checked_sub(limit + Duration::from_secs(1))
            .expect("a time in the past");
        app.poll_manual_transactions(cx);
    };
    tab.server.starts_slowly.store(true, SeqCst);
    tab.with(|app, cx| app.execute_query_with_origin(index, cell(false), cx));
    assert!(tab.until(move |app| !app.tabs[index].starting_runs.is_empty()));
    tab.with(long_idle);
    tab.with(|app, _| assert!(app.tabs[index].manual_tx_ending.is_none()));
    assert_eq!(tab.server.log().len(), 2, "{:?}", tab.server.log());

    // Nothing runs any more: now it counts.
    tab.server.starts_slowly.store(false, SeqCst);
    let server = tab.server.clone();
    assert!(tab.until(move |_| server.log().len() == 3));
    tab.server.finish();
    assert!(tab.until(move |app| app.tabs[index].starting_runs.is_empty()));
    tab.with(long_idle);
    let server = tab.server.clone();
    assert!(tab.until(move |_| server.log().last().is_some_and(|l| l == "Rollback sales")));
}

/// The query of a cell is the notebook's, not the tab's.
#[gpui::test]
fn a_notebook_cell_in_the_transaction_is_noticed(cx: &mut TestAppContext) {
    use std::sync::atomic::Ordering::SeqCst;
    let _autosave = super::session_restore_tests::NotebookAutosaveGuard::new();
    let _guard = SessionFileGuard::with(&crate::workspace_session::WorkspaceSession::new());
    let mut tab = Tab::open(cx);
    let id = tab.profile.id.0;
    crate::connection::ConnectionStore::global().add(tab.profile.clone());
    tab.server.takes_statements.store(true, SeqCst);
    tab.server.starts_slowly.store(true, SeqCst);
    let index = start_notebook(&mut tab);
    assert!(tab.until(move |app| !app.tabs[index].starting_runs.is_empty()));
    let wait = wait_text();
    all_endings_are_noticed(&mut tab, index, &wait, "on its way");

    tab.server.starts_slowly.store(false, SeqCst);
    assert!(tab.until(move |app| app.tabs[index].starting_runs.is_empty()));
    tab.with(|app, _| assert!(app.tabs[index].active_query_id.is_none()));
    all_endings_are_noticed(&mut tab, index, &wait, "running");

    tab.server.finish();
    assert!(tab.until(move |app| {
        let tx = app.tabs[index].manual_tx.as_ref();
        tx.is_some_and(|tx| tx.dirty())
    }));
    all_endings_are_noticed(&mut tab, index, "asks", "over");
    crate::connection::ConnectionStore::global().remove(id);
}

#[gpui::test]
fn a_failed_start_leaves_the_tab_free(cx: &mut TestAppContext) {
    let _guard = SessionFileGuard::with(&crate::workspace_session::WorkspaceSession::new());
    let mut tab = Tab::open(cx);
    let slowly = std::sync::atomic::Ordering::SeqCst;
    tab.server.starts_slowly.store(true, slowly);
    start(&mut tab);
    tab.server.starts_slowly.store(false, slowly);
    assert!(tab.until(|app| !app.tabs[0].query_running()));
    let log = tab.server.log();
    assert_eq!(log.len(), 2, "{log:?}");
    tab.with(|app, cx| {
        assert!(app.tabs[0].starting_runs.is_empty());
        assert!(!app.has_pending_transactions());
        app.end_manual_transaction(0, TransactionEnd::Commit, None, cx);
    });
    let server = tab.server.clone();
    assert!(tab.until(move |_| server.log().len() == 3));
    assert_eq!(tab.server.log()[2], "Commit sales");
}

/// Stop, and closing a tab in automatic mode, reach a statement that has no
/// query id yet.
#[gpui::test]
fn a_statement_stopped_on_its_way_is_cancelled(cx: &mut TestAppContext) {
    use std::sync::atomic::Ordering::SeqCst;
    let _guard = SessionFileGuard::with(&crate::workspace_session::WorkspaceSession::new());
    let mut tab = Tab::open(cx);
    tab.server.takes_statements.store(true, SeqCst);
    for closes in [false, true] {
        tab.server.stopped.lock().unwrap().clear();
        tab.server.starts_slowly.store(true, SeqCst);
        if closes {
            tab.with(|app, cx| {
                app.new_tab(cx, None);
                app.tabs[0].transaction_mode = crate::tabs::TransactionMode::Auto;
                app.tabs[0].manual_tx = None;
            });
        }
        start(&mut tab);
        tab.with(|app, cx| {
            if closes {
                app.close_tab(0, cx);
            } else {
                assert!(app.cancel_tab_query(0, cx), "there is something to stop");
                assert!(!app.tabs[0].query_running());
            }
        });
        assert!(tab.server.stopped.lock().unwrap().is_empty());
        tab.server.starts_slowly.store(false, SeqCst);
        let server = tab.server.clone();
        let stopped = tab.until(move |_| !server.stopped.lock().unwrap().is_empty());
        assert!(stopped, "closed: {closes}");
        assert_eq!(*tab.server.stopped.lock().unwrap(), ["statement"]);
        tab.with(|app, _| assert!(app.tabs[0].active_query_id.is_none()));
        tab.server.running.lock().unwrap().clear();
    }
}

fn cell(read_only: bool) -> super::execute::ExecuteOrigin {
    super::execute::ExecuteOrigin::NotebookCell {
        cell_id: "c1".into(),
        sql: "SELECT 1".into(),
        target: crate::notebook::connection::CellRunTarget {
            profile_id: None,
            read_only,
            timeout_seconds: Some(7),
            local: false,
        },
    }
}

#[gpui::test]
fn a_run_leaves_the_connection_as_it_was(cx: &mut TestAppContext) {
    let _guard = SessionFileGuard::with(&crate::workspace_session::WorkspaceSession::new());
    let mut tab = Tab::open(cx);
    for only_reads in [false, true] {
        let mut connection = tab.profile.clone();
        connection.block_all_but_select = only_reads;
        tab.with(|app, cx| {
            app.tabs[0].transaction_mode = crate::tabs::TransactionMode::Auto;
            app.active_profile = Some(connection.clone());
            app.tabs[0]
                .editor
                .update(cx, |editor, cx| editor.set_text("SELECT 1", cx));
        });
        for origin in [cell(true), super::execute::ExecuteOrigin::AgentRead] {
            let runs = tab.server.log().len();
            run_as(&mut tab, origin);
            let status = tab.status();
            assert!(tab.server.log().len() > runs, "not run: {status}");
            let after = tab.with(|app, _| app.active_profile.clone().unwrap());
            assert_eq!(after, connection);
        }
    }
}

#[test]
fn a_run_hands_back_its_sign_in_and_nothing_else() {
    use super::execute::keep_sign_in;
    let secret = |key: &str| SecretRef {
        provider: sqlly_core::SecretProvider::InMemory,
        key: key.into(),
    };
    let mut active = ConnectionProfile::sql_login("Shop", "db.example", "u", secret("old"));
    active.database = Some("sales".into());
    let mut run = active.clone();
    run.authentication =
        ConnectionProfile::sql_login("Shop", "db.example", "u", secret("new")).authentication;
    run.runtime_entra_access_token = Some("entra".into());
    run.runtime_cloud_iam_token = Some("iam".into());
    run.runtime_database_user = Some("IAM:u".into());
    let mut expected = active.clone();
    expected.authentication = run.authentication.clone();
    expected.runtime_entra_access_token = Some("entra".into());
    expected.runtime_cloud_iam_token = Some("iam".into());
    expected.runtime_database_user = Some("IAM:u".into());
    // What a run sets for itself.
    run.database = Some("archive".into());
    run.block_all_but_select = true;
    run.enforce_read_only = true;
    run.auto_wrap_rollback = !run.auto_wrap_rollback;
    run.statement_timeout_seconds = Some(7);
    keep_sign_in(&mut active, &run);
    assert_eq!(active, expected);

    // Nor does a run lift what the connection itself forbids.
    active.block_all_but_select = true;
    run.block_all_but_select = false;
    keep_sign_in(&mut active, &run);
    assert!(active.block_all_but_select);
}

#[gpui::test]
fn a_read_only_cell_never_touches_the_open_transaction(cx: &mut TestAppContext) {
    let _guard = SessionFileGuard::with(&crate::workspace_session::WorkspaceSession::new());
    let mut tab = Tab::open(cx);
    let profile = tab.profile.clone();
    assert!(tab.run(profile));
    let before = tab.server.log();
    run_as(&mut tab, cell(true));
    assert_eq!(tab.server.log(), before, "nothing was sent");
    let told = tab.status();
    assert!(told.starts_with("This cell is read-only"), "{told}");
    assert!(tab.with(|app, _| app.tabs[0].manual_tx.is_some()));
    run_as(&mut tab, cell(false));
    assert!(tab.server.log().len() > before.len(), "{}", tab.status());
}

/// Clear all data with a folder in place of the data of whoever runs this.
struct Clearing<'a> {
    tab: Tab<'a>,
    folder: tempfile::TempDir,
}

impl<'a> Clearing<'a> {
    fn open(cx: &'a mut TestAppContext) -> Self {
        let folder = tempfile::tempdir().expect("a folder");
        std::fs::create_dir(folder.path().join("SQLLY")).expect("a data folder");
        std::fs::write(folder.path().join("SQLLY/connections.json"), "[]").expect("a file");
        std::fs::write(folder.path().join("sign-in"), "token").expect("a sign-in");
        crate::app_data_reset::stand_in::set(folder.path());
        Self {
            tab: Tab::open(cx),
            folder,
        }
    }

    fn choose(&mut self) {
        let app = self.tab.app.clone();
        self.tab.cx.update(|window, cx| {
            app.update(cx, |app, cx| {
                app.handle_clear_all_data(&ClearAllData, window, cx);
            });
        });
        self.tab.cx.run_until_parked();
    }

    fn confirm(&mut self) {
        let confirm = crate::localization::text("shell.commands.delete_all_confirm");
        self.tab.cx.simulate_prompt_answer(&confirm);
        self.tab.cx.run_until_parked();
    }

    fn deleted(&self) -> [bool; 4] {
        let path = self.folder.path();
        let quits = |cx: &gpui::App| cx.has_global::<super::workspace::SessionDeleted>();
        [
            !path.join("sign-in").exists(),
            !path.join("SQLLY/connections.json").exists(),
            path.join("marker").exists(),
            self.tab.cx.read(quits),
        ]
    }

    fn refused(&mut self) -> bool {
        use gpui_component::WindowExt as _;
        self.tab
            .cx
            .update(|window, cx| window.has_active_dialog(cx))
    }
}

#[gpui::test]
fn clearing_all_data_deletes_everything_when_nothing_is_open(cx: &mut TestAppContext) {
    let _guard = SessionFileGuard::with(&crate::workspace_session::WorkspaceSession::new());
    let mut clearing = Clearing::open(cx);
    clearing.choose();
    assert!(clearing.tab.cx.has_pending_prompt());
    assert_eq!(clearing.deleted(), [false; 4], "not before the answer");
    clearing.confirm();
    assert!(!clearing.refused());
    assert_eq!(clearing.deleted(), [true; 4]);
}

#[gpui::test]
fn an_open_transaction_keeps_all_data(cx: &mut TestAppContext) {
    let _guard = SessionFileGuard::with(&crate::workspace_session::WorkspaceSession::new());
    let mut clearing = Clearing::open(cx);
    let profile = clearing.tab.profile.clone();
    assert!(clearing.tab.run(profile));
    let open = ManualTxState::Open { statements: 1 };
    clearing.tab.server.set_all(open);
    clearing
        .tab
        .with(|app, cx| app.refresh_manual_tx(0, false, cx));
    clearing.choose();
    assert!(!clearing.tab.cx.has_pending_prompt());
    assert!(clearing.refused());
    assert_eq!(clearing.deleted(), [false; 4]);
    assert_eq!(clearing.tab.server.log(), ["begin sales"]);
}

#[gpui::test]
fn a_statement_on_its_way_keeps_all_data(cx: &mut TestAppContext) {
    use std::sync::atomic::Ordering::SeqCst;
    let _guard = SessionFileGuard::with(&crate::workspace_session::WorkspaceSession::new());
    let mut clearing = Clearing::open(cx);
    clearing.tab.server.starts_slowly.store(true, SeqCst);
    start(&mut clearing.tab);
    clearing.choose();
    assert!(!clearing.tab.cx.has_pending_prompt());
    assert!(clearing.refused());
    assert_eq!(clearing.deleted(), [false; 4]);
    assert_eq!(clearing.tab.server.log(), ["begin sales"]);
    clearing.tab.server.starts_slowly.store(false, SeqCst);
    assert!(clearing.tab.until(|app| !app.tabs[0].query_running()));
}

#[gpui::test]
fn a_running_transfer_keeps_all_data(cx: &mut TestAppContext) {
    let _guard = SessionFileGuard::with(&crate::workspace_session::WorkspaceSession::new());
    let mut clearing = Clearing::open(cx);
    let title = "results.data_transfer.dialog_title";
    let transfer = clearing
        .tab
        .cx
        .update(|_, cx| crate::quit_question::begin_job(title, cx));
    clearing.choose();
    assert!(!clearing.tab.cx.has_pending_prompt());
    assert!(clearing.refused());
    assert_eq!(clearing.deleted(), [false; 4]);
    drop(transfer);
}

#[gpui::test]
fn work_that_starts_before_the_answer_keeps_all_data(cx: &mut TestAppContext) {
    let _guard = SessionFileGuard::with(&crate::workspace_session::WorkspaceSession::new());
    let mut clearing = Clearing::open(cx);
    clearing.choose();
    assert!(clearing.tab.cx.has_pending_prompt());
    let work = clearing
        .tab
        .cx
        .update(|_, cx| crate::quit_question::begin(Work::MaskedCopy, cx));
    clearing.confirm();
    assert!(clearing.refused());
    assert_eq!(clearing.deleted(), [false; 4]);
    drop(work);
}

/// The question on screen is the one to answer, not a second dialog.
#[gpui::test]
fn clearing_all_data_leaves_an_open_quit_question_alone(cx: &mut TestAppContext) {
    let _guard = SessionFileGuard::with(&crate::workspace_session::WorkspaceSession::new());
    let mut clearing = Clearing::open(cx);
    let work = clearing
        .tab
        .cx
        .update(|_, cx| crate::quit_question::begin(Work::DataChange, cx));
    let app = clearing.tab.app.clone();
    clearing.tab.cx.update(|window, cx| {
        app.update(cx, |app, cx| app.handle_quit(&Quit, window, cx));
    });
    assert!(asked(&mut clearing.tab));
    clearing.choose();
    assert!(!clearing.tab.cx.has_pending_prompt());
    assert_eq!(clearing.deleted(), [false; 4]);
    clearing.tab.cx.update(|window, cx| {
        use gpui_component::WindowExt as _;
        window.close_dialog(cx);
        assert!(!window.has_active_dialog(cx), "only one dialog");
    });
    drop(work);
}
