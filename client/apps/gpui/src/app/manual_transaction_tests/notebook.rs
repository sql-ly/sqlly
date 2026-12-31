//! Cells of a notebook in manual mode, from the first one on: the transaction
//! begins on the server before its statement is sent.

use std::sync::atomic::Ordering::SeqCst;

use sqlly_services::notebook::{Cell, CellKind, ConnectionRef, ExecutionPolicy, NotebookDoc};
use sqlly_services::notebook_security::audit::AuditOutcome;

use super::*;
use crate::app::session_restore_tests::NotebookAutosaveGuard;
use crate::notebook::doc_adapter::RunScope;
use crate::notebook::view::{CellStatus, NotebookView};

pub(super) struct Notebook<'a> {
    pub(super) tab: Tab<'a>,
    pub(super) index: usize,
    pub(super) view: gpui::Entity<NotebookView>,
    _files: (NotebookAutosaveGuard, SessionFileGuard),
}

impl<'a> Notebook<'a> {
    /// Cells `1`, `2`, … with a statement each, on the tab's connection.
    pub(super) fn open(cx: &'a mut TestAppContext, cells: usize) -> Self {
        let cells = (1..=cells).map(|n| (n.to_string(), format!("SELECT {n}"), None));
        Self::with(cx, cells.collect(), false)
    }

    /// Cells as (id, statement, other connection).
    pub(super) fn with(
        cx: &'a mut TestAppContext,
        cells: Vec<(String, String, Option<&ConnectionProfile>)>,
        read_only: bool,
    ) -> Self {
        let files = (
            NotebookAutosaveGuard::new(),
            SessionFileGuard::with(&crate::workspace_session::WorkspaceSession::new()),
        );
        let mut tab = Tab::open(cx);
        tab.server.takes_statements.store(true, SeqCst);
        let mut model = NotebookDoc::empty("nb_manual", "Manual");
        for (id, source, other) in cells {
            let policy = ExecutionPolicy {
                read_only,
                ..ExecutionPolicy::default()
            };
            let mut cell = Cell::new(id.clone(), CellKind::Sql, policy);
            cell.name = Some(id);
            cell.source = source;
            if let Some(other) = other {
                // The first connection is the default of every cell.
                crate::connection::ConnectionStore::global().add(tab.profile.clone());
                for (id, profile) in [("tab", &tab.profile), ("other", other)] {
                    model.connection_refs.push(ConnectionRef {
                        id: id.into(),
                        profile_id: Some(profile.id.0.to_string()),
                        label: profile.name.clone(),
                        database: None,
                        extra: Default::default(),
                    });
                }
                cell.connection_ref = Some("other".into());
            }
            model.cells.push(cell);
        }
        let (index, view) = tab.with(|app, cx| {
            let index = app.new_notebook_tab(model, None, cx);
            app.toggle_transaction_mode(index, cx);
            let tab = &app.tabs[index];
            assert!(tab.transaction_mode == crate::tabs::TransactionMode::Manual);
            (index, tab.notebook.clone().expect("a notebook"))
        });
        Self {
            tab,
            index,
            view,
            _files: files,
        }
    }

    pub(super) fn run(&mut self, scope: RunScope, anchor: Option<&str>) {
        let view = self.view.clone();
        let anchor = anchor.map(str::to_string);
        self.tab
            .with(|_, cx| view.update(cx, |nb, cx| nb.run_scope(scope, anchor, cx)));
        self.tab.cx.run_until_parked();
    }

    pub(super) fn status(&mut self, id: &str) -> CellStatus {
        let view = self.view.clone();
        self.tab.with(|_, cx| view.read(cx).cell_state(id))
    }

    /// Waits for the last entry in the server's log.
    pub(super) fn sent(&mut self, entry: &str) {
        let server = self.tab.server.clone();
        let seen = self
            .tab
            .until(|_| server.log().last().is_some_and(|last| last == entry));
        assert!(seen, "{entry}: {:?}", self.tab.server.log());
    }

    pub(super) fn becomes(&mut self, id: &str, status: CellStatus) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while self.status(id) != status {
            if Instant::now() > deadline {
                let (now, told) = (self.status(id), self.says(id));
                let (log, app) = (self.tab.server.log(), self.tab.status());
                panic!("cell {id} is {now:?} ({told}); {app}; {log:?}");
            }
            self.tab.until(|_| true);
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// What the cell says under its editor.
    pub(super) fn says(&mut self, id: &str) -> String {
        let view = self.view.clone();
        let text = |cx: &mut Context<AppView>| view.read(cx).cell_message(id);
        self.tab.with(|_, cx| text(cx)).unwrap_or_default()
    }

    pub(super) fn is_over(&mut self) -> bool {
        let view = self.view.clone();
        self.tab.with(|_, cx| !view.read(cx).is_running())
    }

    pub(super) fn delete(&mut self, id: &str) {
        let view = self.view.clone();
        self.tab.with(|_, cx| {
            view.update(cx, |nb, cx| {
                let cut = |doc: &mut NotebookDoc| doc.cells.retain(|cell| cell.id != id);
                nb.change_doc("notebook.editing.step.cut", cut, cx)
            })
        });
        self.tab.cx.run_until_parked();
    }

    /// Writes the notebook to a file and reads it again from there.
    pub(super) fn reload(&mut self) {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("manual.sqllynb").display().to_string();
        let (index, view) = (self.index, self.view.clone());
        self.tab.with(|app, cx| {
            let text = crate::notebook::files::file_text(&path, view.read(cx).model());
            crate::notebook::files::write_text(&path, &text).unwrap();
            app.tabs[index].notebook_path = Some(path.clone());
            view.update(cx, |_, cx| {
                cx.emit(crate::notebook::view::NotebookEvent::ReloadRequested)
            });
        });
        let shown = |app: &AppView| app.tabs[index].notebook.clone().expect("a notebook");
        self.view = self.tab.with(|app, _| shown(app));
        assert!(self.view != view, "not reloaded: {}", self.tab.status());
    }

    pub(super) fn stop(&mut self) {
        let view = self.view.clone();
        self.tab.with(|_, cx| view.update(cx, |nb, cx| nb.stop(cx)));
        self.tab.cx.run_until_parked();
    }

    pub(super) fn settle(&mut self) {
        settle(&mut self.tab);
    }

    /// How the runs of `id` ended, by the audit record.
    pub(super) fn audited(&self, id: &str) -> Vec<AuditOutcome> {
        let mut events = crate::notebook::trust::recent_audit(100);
        events.reverse();
        let of_cell = events
            .iter()
            .filter(|event| event.cell_id.as_deref() == Some(id));
        of_cell.filter_map(|event| event.outcome).collect()
    }
}

/// Lets everything that is on its way arrive.
pub(super) fn settle(tab: &mut Tab<'_>) {
    for _ in 0..20 {
        tab.until(|_| true);
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[gpui::test]
fn a_first_cell_runs_from_the_moment_it_is_started(cx: &mut TestAppContext) {
    let mut nb = Notebook::open(cx, 1);
    nb.tab.server.begins_slowly.store(true, SeqCst);
    nb.run(RunScope::Cell, Some("1"));
    nb.sent("begin sales");
    assert_eq!(nb.status("1"), CellStatus::Running);
    nb.tab.server.begins_slowly.store(false, SeqCst);
    nb.sent("execute SELECT 1");
    assert_eq!(nb.status("1"), CellStatus::Running);
    nb.tab.server.finish();
    nb.becomes("1", CellStatus::Fresh);
    assert_eq!(nb.audited("1"), [AuditOutcome::Completed]);
}

#[gpui::test]
fn all_cells_run_in_order_in_one_transaction(cx: &mut TestAppContext) {
    let mut nb = Notebook::open(cx, 3);
    nb.run(RunScope::All, None);
    for id in ["1", "2", "3"] {
        nb.sent(&format!("execute SELECT {id}"));
        assert_eq!(nb.status(id), CellStatus::Running);
        nb.tab.server.finish();
        nb.becomes(id, CellStatus::Fresh);
    }
    let statements = ["execute SELECT 1", "execute SELECT 2", "execute SELECT 3"];
    let log = nb.tab.server.log();
    assert_eq!(log[0], "begin sales");
    assert_eq!(log[1..], statements);

    // Counted, the first one too.
    let index = nb.index;
    let pending = |app: &AppView| app.tabs[index].manual_tx.as_ref().map(|tx| tx.statements);
    assert!(nb.tab.until(|app| pending(app) == Some(3)));
    nb.tab.with(|app, cx| app.commit_transaction(index, cx));
    nb.sent("Commit sales");
    assert!(nb.tab.until(|app| app.tabs[index].manual_tx.is_none()));
    let told = nb.tab.status();
    assert!(told.starts_with("Committed 3 statement"), "{told}");
}

/// Every way to start with it, each time in a new transaction.
#[gpui::test]
fn run_from_here_begins_with_that_cell(cx: &mut TestAppContext) {
    let mut nb = Notebook::open(cx, 3);
    nb.tab.server.begins_slowly.store(true, SeqCst);
    nb.run(RunScope::Below, Some("2"));
    nb.sent("begin sales");
    assert_eq!(nb.status("1"), CellStatus::Idle);
    assert_eq!(nb.status("2"), CellStatus::Running);
    assert_eq!(nb.status("3"), CellStatus::Queued);
    nb.tab.server.begins_slowly.store(false, SeqCst);
    for id in ["2", "3"] {
        nb.sent(&format!("execute SELECT {id}"));
        nb.tab.server.finish();
        nb.becomes(id, CellStatus::Fresh);
        assert_eq!(nb.audited(id), [AuditOutcome::Completed]);
    }
    assert!(nb.is_over());
}

/// The cells after it name the one that could not run.
#[gpui::test]
fn no_cell_waits_for_a_transaction_that_cannot_begin(cx: &mut TestAppContext) {
    let cell = |id: &str, sql: &str| (id.to_string(), sql.to_string(), None);
    let cells = vec![
        cell("a", "SELECT 1 AS x"),
        cell("b", "SELECT x FROM {{a}}"),
        cell("c", "SELECT 3"),
    ];
    let mut nb = Notebook::with(cx, cells, false);
    *nb.tab.server.refuses_to_begin.lock().unwrap() = Some("no room for you".into());
    nb.run(RunScope::All, None);
    nb.becomes("a", CellStatus::Failed);
    let told = nb.says("a");
    assert!(told.contains("no room for you"), "{told}");
    assert_eq!(nb.audited("a"), [AuditOutcome::Failed]);
    for id in ["b", "c"] {
        assert_eq!(nb.status(id), CellStatus::Blocked, "{id}");
        assert_eq!(nb.says(id), "Waiting on cell a, which cannot run", "{id}");
        assert_eq!(nb.audited(id), [], "{id}");
    }
    assert!(nb.is_over());
    assert_eq!(nb.tab.server.log(), ["begin sales"]);

    // The next run is not held up by it.
    *nb.tab.server.refuses_to_begin.lock().unwrap() = None;
    nb.run(RunScope::Cell, Some("c"));
    nb.sent("execute SELECT 3");
    nb.tab.server.finish();
    nb.becomes("c", CellStatus::Fresh);
}

#[gpui::test]
fn stop_reaches_a_cell_whose_transaction_is_beginning(cx: &mut TestAppContext) {
    let mut nb = Notebook::open(cx, 2);
    nb.tab.server.begins_slowly.store(true, SeqCst);
    nb.run(RunScope::All, None);
    nb.sent("begin sales");
    nb.stop();
    assert_eq!(nb.status("1"), CellStatus::Canceled);
    assert_eq!(nb.status("2"), CellStatus::Canceled);
    assert!(nb.is_over());
    // Told why it does not run yet.
    nb.run(RunScope::Cell, Some("2"));
    assert_eq!(nb.status("2"), CellStatus::Failed);
    assert_eq!(nb.says("2"), wait_text());

    nb.tab.server.begins_slowly.store(false, SeqCst);
    nb.sent("abandon sales");
    nb.settle();
    assert_eq!(nb.tab.server.log(), ["begin sales", "abandon sales"]);
    assert_eq!(nb.status("1"), CellStatus::Canceled);
    assert_eq!(nb.audited("1"), [AuditOutcome::Canceled]);
    let index = nb.index;
    nb.tab.with(|app, _| {
        assert!(app.tabs[index].manual_tx.is_none());
        assert!(!app.tabs[index].manual_tx_changing);
    });

    nb.run(RunScope::Cell, Some("1"));
    nb.sent("execute SELECT 1");
    nb.tab.server.finish();
    nb.becomes("1", CellStatus::Fresh);
}

#[gpui::test]
fn stop_between_two_cells_keeps_the_transaction(cx: &mut TestAppContext) {
    let mut nb = Notebook::open(cx, 2);
    nb.run(RunScope::All, None);
    nb.sent("execute SELECT 1");
    nb.tab.server.starts_slowly.store(true, SeqCst);
    nb.tab.server.finish();
    nb.becomes("2", CellStatus::Running);
    nb.stop();
    assert_eq!(nb.status("1"), CellStatus::Fresh);
    assert_eq!(nb.status("2"), CellStatus::Canceled);
    nb.tab.server.starts_slowly.store(false, SeqCst);
    let server = nb.tab.server.clone();
    let cancelled = |_: &AppView| !server.stopped.lock().unwrap().is_empty();
    assert!(nb.tab.until(cancelled), "{:?}", nb.tab.server.log());
    assert!(nb.is_over());
    assert_eq!(nb.audited("2"), [AuditOutcome::Canceled]);
    let index = nb.index;
    nb.tab
        .with(|app, _| assert!(app.tabs[index].manual_tx.is_some()));
}

/// Closing the notebook or its connection while the transaction begins.
#[gpui::test]
fn a_transaction_nobody_waits_for_is_let_go(cx: &mut TestAppContext) {
    let mut nb = Notebook::open(cx, 2);
    let id = nb.tab.profile.id.0;
    let index = nb.index;
    for closes in [false, true] {
        nb.tab.server.log.lock().unwrap().clear();
        nb.tab.server.begins_slowly.store(true, SeqCst);
        nb.run(RunScope::All, None);
        nb.sent("begin sales");
        let profile = nb.tab.profile.clone();
        nb.tab.with(|app, cx| {
            if closes {
                app.close_tab(index, cx);
            } else {
                app.disconnect_profile(id, cx);
                app.active_profile = Some(profile);
            }
        });
        nb.tab.cx.run_until_parked();
        assert_eq!(nb.status("1"), CellStatus::Canceled, "closed: {closes}");
        assert_eq!(nb.status("2"), CellStatus::Canceled, "closed: {closes}");
        assert!(nb.is_over());
        nb.tab.server.begins_slowly.store(false, SeqCst);
        nb.sent("abandon sales");
        nb.settle();
        let log = nb.tab.server.log();
        assert_eq!(log, ["begin sales", "abandon sales"], "closed: {closes}");
    }
}

pub(super) fn elsewhere() -> ConnectionProfile {
    let mut other = ConnectionProfile::sql_login(
        "Elsewhere",
        "db2.example",
        "u",
        SecretRef::empty_in_memory(),
    );
    other.database = Some("stock".into());
    crate::connection::ConnectionStore::global().add(other.clone());
    other
}

/// The transaction is on one connection, so a cell for another one is not
/// run beside it, and says so.
#[gpui::test]
fn a_cell_for_another_connection_is_refused_with_the_reason(cx: &mut TestAppContext) {
    let other = elsewhere();
    let cell = |id: &str| (id.to_string(), format!("SELECT {id}"), None);
    let cells = vec![
        cell("1"),
        ("2".into(), "SELECT 2".into(), Some(&other)),
        cell("3"),
    ];
    let mut nb = Notebook::with(cx, cells, false);
    nb.tab.server.begins_slowly.store(true, SeqCst);
    nb.run(RunScope::All, None);
    nb.sent("begin sales");
    assert_eq!(nb.status("2"), CellStatus::Queued);
    nb.tab.server.begins_slowly.store(false, SeqCst);
    nb.sent("execute SELECT 1");
    nb.tab.server.finish();
    nb.becomes("2", CellStatus::Failed);
    let told = nb.says("2");
    assert!(told.contains("sales"), "{told}");
    nb.sent("execute SELECT 3");
    nb.tab.server.finish();
    nb.becomes("3", CellStatus::Fresh);
    assert!(nb.is_over());
    for id in [other.id.0, nb.tab.profile.id.0] {
        crate::connection::ConnectionStore::global().remove(id);
    }
}

/// The same with the transaction open already, where nothing has changed.
#[gpui::test]
fn an_open_transaction_refuses_a_cell_for_another_connection(cx: &mut TestAppContext) {
    let other = elsewhere();
    let cells = vec![
        ("1".into(), "SELECT 1".into(), None),
        ("2".into(), "SELECT 2".into(), Some(&other)),
    ];
    let mut nb = Notebook::with(cx, cells, false);
    nb.run(RunScope::Cell, Some("1"));
    nb.sent("execute SELECT 1");
    nb.tab.server.finish();
    nb.becomes("1", CellStatus::Fresh);
    nb.run(RunScope::Cell, Some("2"));
    nb.becomes("2", CellStatus::Failed);
    let told = nb.says("2");
    assert!(told.contains("sales"), "{told}");
    assert_eq!(nb.audited("2"), [AuditOutcome::Failed]);
    assert_eq!(nb.tab.server.log(), ["begin sales", "execute SELECT 1"]);
    for id in [other.id.0, nb.tab.profile.id.0] {
        crate::connection::ConnectionStore::global().remove(id);
    }
}

const OLDER: &str = "an older error";

/// After Execute in the change review: why it is not run, and never an
/// error that was in the status line before.
#[gpui::test]
fn a_confirmed_cell_never_shows_an_older_error(cx: &mut TestAppContext) {
    let mut nb = Notebook::open(cx, 1);
    let index = nb.index;
    let confirm = |app: &mut AppView, sql: &str, cx: &mut Context<AppView>| {
        app.pending.mutation_review = Some(crate::app::pending_dialogs::PendingMutationReview {
            sql: sql.into(),
            tab_id: app.tabs[index].id.clone(),
            bottom_line: String::new(),
            has_unbounded: false,
            ai_review_required: false,
            production: false,
            ai_explanation: None,
            ai_generation: 0,
            agents: false,
            notebook_cell: Some("1".into()),
            notebook_target: None,
            run_on: None,
            places: Vec::new(),
            debugger: false,
            multi_targets: None,
            redis_wholesale: false,
            skip_flush: false,
            profile_id: None,
        });
        app.set_status(StatusLevel::Error, OLDER);
        app.confirm_mutation(cx);
    };
    // Nothing to run, and nothing is said about it.
    nb.tab.with(|app, cx| confirm(app, " ", cx));
    assert_eq!(nb.says("1"), "");
    assert_eq!(nb.status("1"), CellStatus::Idle);
    assert_eq!(nb.tab.status(), OLDER);

    nb.tab.with(|app, cx| {
        app.tabs[index].manual_tx_changing = true;
        confirm(app, "DELETE FROM t WHERE id = 1", cx);
    });
    assert_eq!(nb.says("1"), wait_text());
    assert_eq!(nb.status("1"), CellStatus::Failed);
    // Execute there would run it outside the notebook's run.
    nb.tab
        .with(|app, _| assert!(app.pending.mutation_review.is_none()));

    // Refused before the run could use up the bypass.
    nb.tab.with(|app, cx| {
        app.active_profile = None;
        app.execute_rollback_bypass_once = true;
        confirm(app, DELETE, cx);
        assert!(app.pending.mutation_review.is_none());
        assert!(!app.execute_rollback_bypass_once);
    });
}

/// A cell that writes, on a connection that asks before it changes data.
fn reviewed(cx: &mut TestAppContext) -> Notebook<'_> {
    let cells = vec![("1".into(), DELETE.into(), None)];
    let mut nb = Notebook::with(cx, cells, false);
    nb.tab.with(|app, _| asks_first(app));
    nb.run(RunScope::Cell, Some("1"));
    assert_eq!(nb.status("1"), CellStatus::AwaitingApproval);
    nb
}

pub(super) const DELETE: &str = "DELETE FROM t WHERE id = 1";

pub(super) fn asks_first(app: &mut AppView) {
    let profile = app.active_profile.as_mut().expect("connected");
    profile.confirm_data_changes = true;
}

/// Cancel in the review if it is still open, or else Stop.
pub(super) fn cancel(app: &mut AppView, cx: &mut Context<AppView>) {
    if app.pending.mutation_review.is_some() {
        app.cancel_mutation(cx);
    } else {
        assert!(app.tabs[app.active_tab].can_cancel());
        app.cancel_query_no_window(cx);
    }
}

#[gpui::test]
fn a_confirmed_cell_can_be_cancelled_while_its_transaction_begins(cx: &mut TestAppContext) {
    let mut nb = reviewed(cx);
    nb.tab.server.begins_slowly.store(true, SeqCst);
    nb.tab.with(|app, cx| app.confirm_mutation(cx));
    nb.sent("begin sales");
    assert_eq!(nb.status("1"), CellStatus::Running);
    nb.tab.with(cancel);
    nb.tab.server.begins_slowly.store(false, SeqCst);
    nb.sent("abandon sales");
    nb.settle();
    assert_eq!(nb.tab.server.log(), ["begin sales", "abandon sales"]);
    assert_eq!(nb.status("1"), CellStatus::Canceled);
    assert_eq!(nb.audited("1"), [AuditOutcome::Canceled]);
}

#[gpui::test]
fn a_confirmed_query_can_be_cancelled_while_its_transaction_begins(cx: &mut TestAppContext) {
    let _files = SessionFileGuard::with(&crate::workspace_session::WorkspaceSession::new());
    let mut tab = Tab::open(cx);
    let server = tab.server.clone();
    server.takes_statements.store(true, SeqCst);
    let index = tab.with(|app, cx| {
        asks_first(app);
        app.new_tab(cx, Some(DELETE.into()));
        app.toggle_transaction_mode(app.active_tab, cx);
        app.active_tab
    });
    for cancels in [true, false] {
        server.log.lock().unwrap().clear();
        server.begins_slowly.store(true, SeqCst);
        tab.with(|app, cx| {
            app.execute_query(index, cx);
            assert!(app.pending.mutation_review.is_some());
            app.confirm_mutation(cx);
        });
        assert!(tab.until(|_| !server.log().is_empty()));
        if cancels {
            tab.with(cancel);
        }
        server.begins_slowly.store(false, SeqCst);
        assert!(tab.until(|_| server.log().len() > 1), "{:?}", server.log());
        settle(&mut tab);
        let then = if cancels {
            "abandon sales".to_string()
        } else {
            format!("execute {DELETE}")
        };
        assert_eq!(server.log(), ["begin sales".to_string(), then]);
        tab.with(|app, _| assert!(app.pending.mutation_review.is_none()));
    }
}

#[gpui::test]
fn no_review_stays_open_for_a_transaction_that_cannot_begin(cx: &mut TestAppContext) {
    let mut nb = reviewed(cx);
    *nb.tab.server.refuses_to_begin.lock().unwrap() = Some("no room for you".into());
    nb.tab.with(|app, cx| app.confirm_mutation(cx));
    nb.becomes("1", CellStatus::Failed);
    assert!(nb.says("1").contains("no room for you"));
    assert_eq!(nb.audited("1"), [AuditOutcome::Failed]);
    assert!(nb.is_over());
    nb.tab
        .with(|app, _| assert!(app.pending.mutation_review.is_none()));
    assert_eq!(nb.tab.server.log(), ["begin sales"]);
}

#[gpui::test]
fn a_cell_that_is_gone_when_its_transaction_begins_is_not_sent(cx: &mut TestAppContext) {
    let mut nb = Notebook::open(cx, 1);
    for reloads in [true, false] {
        nb.tab.server.log.lock().unwrap().clear();
        nb.tab.server.begins_slowly.store(true, SeqCst);
        nb.run(RunScope::Cell, Some("1"));
        nb.sent("begin sales");
        if reloads {
            nb.reload();
        } else {
            nb.delete("1");
        }
        nb.tab.server.begins_slowly.store(false, SeqCst);
        nb.sent("abandon sales");
        nb.settle();
        assert_eq!(nb.tab.server.log(), ["begin sales", "abandon sales"]);
    }
}

fn click_run(tab: &mut Tab<'_>) {
    tab.cx.update(|window, _| window.refresh());
    tab.cx.run_until_parked();
    let button = tab.cx.debug_bounds("qbar-run").expect("the Run button");
    tab.cx
        .simulate_click(button.center(), gpui::Modifiers::default());
}

/// A query tab with one statement, in manual mode or not.
pub(super) fn query_tab(cx: &mut TestAppContext, manual: bool) -> (Tab<'_>, usize) {
    let mut tab = Tab::open(cx);
    tab.server.takes_statements.store(true, SeqCst);
    let index = tab.with(|app, cx| {
        app.new_tab(cx, Some("SELECT 1".into()));
        if manual {
            app.toggle_transaction_mode(app.active_tab, cx);
        }
        app.active_tab
    });
    (tab, index)
}

/// The button, its shortcut and the command palette, while BEGIN is on its way.
#[gpui::test]
fn every_way_to_cancel_stops_a_beginning_transaction(cx: &mut TestAppContext) {
    let _files = SessionFileGuard::with(&crate::workspace_session::WorkspaceSession::new());
    let (mut tab, index) = query_tab(cx, true);
    let server = tab.server.clone();
    for way in ["button", "shortcut", "palette"] {
        server.log.lock().unwrap().clear();
        server.begins_slowly.store(true, SeqCst);
        tab.with(|app, cx| app.execute_query(index, cx));
        assert!(tab.until(|_| !server.log().is_empty()));
        match way {
            "button" => click_run(&mut tab),
            "shortcut" => {
                let app = tab.app.clone();
                tab.cx.update(|window, cx| {
                    let action = crate::app::CancelActiveQuery;
                    app.update(cx, |app, cx| {
                        app.handle_cancel_active_query(&action, window, cx)
                    })
                });
            }
            _ => {
                let app = tab.app.clone();
                tab.cx.update(|window, cx| {
                    app.update(cx, |app, cx| {
                        app.execute_command("query.cancel", window, cx)
                    })
                });
            }
        }
        let cancelled = crate::localization::text("shell.execute.query_cancelled");
        assert_eq!(tab.status(), cancelled, "{way}");
        server.begins_slowly.store(false, SeqCst);
        assert!(tab.until(|_| server.log().len() > 1), "{way}");
        settle(&mut tab);
        assert_eq!(server.log(), ["begin sales", "abandon sales"], "{way}");
        tab.with(|app, _| assert!(!app.tabs[index].can_cancel(), "{way}"));
    }
}

/// The second click finds Cancel, in either mode.
#[gpui::test]
fn a_double_click_on_run_does_the_same_in_both_modes(cx: &mut TestAppContext) {
    let _files = SessionFileGuard::with(&crate::workspace_session::WorkspaceSession::new());
    let (mut tab, index) = query_tab(cx, false);
    let server = tab.server.clone();
    click_run(&mut tab);
    assert!(tab.until(|app| app.tabs[index].can_cancel()));
    click_run(&mut tab);
    assert!(tab.until(|_| !server.stopped.lock().unwrap().is_empty()));
    assert_eq!(server.log(), ["execute SELECT 1"]);
    let auto = tab.status();
    tab.with(|app, _| assert!(!app.tabs[index].can_cancel()));

    server.log.lock().unwrap().clear();
    tab.with(|app, cx| app.toggle_transaction_mode(index, cx));
    server.begins_slowly.store(true, SeqCst);
    click_run(&mut tab);
    assert!(tab.until(|app| app.tabs[index].can_cancel()));
    click_run(&mut tab);
    assert_eq!(tab.status(), auto);
    server.begins_slowly.store(false, SeqCst);
    settle(&mut tab);
    assert_eq!(server.log(), ["begin sales", "abandon sales"]);
    tab.with(|app, _| assert!(!app.tabs[index].can_cancel()));
}

/// Only a transaction this cell was to open is let go of, never one with
/// changes in it.
#[gpui::test]
fn deleting_a_cell_leaves_an_open_transaction_alone(cx: &mut TestAppContext) {
    let mut nb = Notebook::open(cx, 2);
    nb.run(RunScope::Cell, Some("1"));
    nb.sent("execute SELECT 1");
    nb.tab.server.finish();
    nb.becomes("1", CellStatus::Fresh);
    nb.tab.server.starts_slowly.store(true, SeqCst);
    nb.run(RunScope::Cell, Some("2"));
    assert_eq!(nb.status("2"), CellStatus::Running);
    nb.delete("2");
    nb.tab.server.starts_slowly.store(false, SeqCst);
    nb.settle();
    let log = nb.tab.server.log();
    assert!(
        !log.iter().any(|entry| entry.starts_with("abandon")),
        "{log:?}"
    );
    let index = nb.index;
    let open = |app: &AppView| app.tabs[index].manual_tx.as_ref().map(|tx| tx.statements);
    let left = nb.tab.with(|app, _| open(app));
    assert!(left.is_some_and(|statements| statements >= 1), "{left:?}");
}
