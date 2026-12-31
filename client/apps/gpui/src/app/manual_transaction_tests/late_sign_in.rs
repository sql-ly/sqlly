//! Runs whose sign-in has to be renewed first: what happens to them until the
//! token is there, in both commit modes.

use std::sync::atomic::Ordering::SeqCst;

use sqlly_services::notebook_security::audit::AuditOutcome;

use super::notebook::{DELETE, Notebook, asks_first, cancel, settle};
use super::*;
use crate::notebook::doc_adapter::RunScope;
use crate::notebook::view::CellStatus;

pub(super) const EXPIRED: &str = "Your sign-in has expired";

/// How many sign-ins are on their way.
pub(super) fn waiting(tab: &mut Tab<'_>) -> usize {
    tab.with(|app, _| app.late_sign_ins.as_ref().map_or(0, Vec::len))
}

/// Ends the first one, with a token or an error, and lets it all arrive.
pub(super) fn end_sign_in(tab: &mut Tab<'_>, error: Option<&'static str>) {
    tab.with(|app, cx| {
        let end = app.late_sign_ins.as_mut().expect("held back").remove(0);
        end(app, error, cx);
    });
    settle(tab);
}

pub(super) fn executed(server: &Server) -> Vec<String> {
    let mut log = server.log();
    log.retain(|entry| entry.starts_with("execute"));
    log
}

/// A query tab in the given mode, with every sign-in held back.
fn query_tab<'a>(cx: &'a mut TestAppContext, manual: bool, sql: &str) -> (Tab<'a>, usize) {
    let mut tab = Tab::open(cx);
    tab.server.takes_statements.store(true, SeqCst);
    let sql = sql.to_string();
    let index = tab.with(|app, cx| {
        app.late_sign_ins = Some(Vec::new());
        app.new_tab(cx, Some(sql));
        if manual {
            app.toggle_transaction_mode(app.active_tab, cx);
        }
        app.active_tab
    });
    (tab, index)
}

/// A model signs in with Entra, so its runs wait like any other.
#[gpui::test]
fn cancel_reaches_a_query_of_a_model(cx: &mut TestAppContext) {
    const DAX: &str = "EVALUATE ROW(\"x\", 1)";
    let _files = files();
    let (mut tab, index) = query_tab(cx, false, DAX);
    let server = tab.server.clone();
    tab.with(|app, _| {
        let profile = app.active_profile.as_mut().expect("connected");
        profile.database_type = sqlly_core::DatabaseType::AnalysisServices;
    });
    for cancelled in [true, false] {
        tab.with(|app, cx| app.execute_query(index, cx));
        assert_eq!(waiting(&mut tab), 1);
        tab.with(|app, _| assert!(app.tabs[index].can_cancel()));
        if cancelled {
            tab.with(cancel);
        }
        end_sign_in(&mut tab, None);
        let sent: &[String] = if cancelled {
            &[]
        } else {
            &[format!("execute {DAX}")]
        };
        assert_eq!(executed(&server), sent, "cancelled: {cancelled}");
    }
    server.running.lock().unwrap().clear();
    settle(&mut tab);
}

fn cell_in<'a>(cx: &'a mut TestAppContext, manual: bool, cells: usize) -> Notebook<'a> {
    let mut nb = Notebook::open(cx, cells);
    let index = nb.index;
    nb.tab.with(|app, cx| {
        app.late_sign_ins = Some(Vec::new());
        if !manual {
            app.toggle_transaction_mode(index, cx);
        }
    });
    nb
}

fn files() -> SessionFileGuard {
    SessionFileGuard::with(&crate::workspace_session::WorkspaceSession::new())
}

fn cancel_reaches_a_reviewed_query(cx: &mut TestAppContext, manual: bool) {
    let _files = files();
    let (mut tab, index) = query_tab(cx, manual, DELETE);
    let server = tab.server.clone();
    tab.with(|app, _| asks_first(app));
    for when in ["before", "during", "after", "never"] {
        server.log.lock().unwrap().clear();
        server.stopped.lock().unwrap().clear();
        tab.with(|app, cx| {
            app.execute_query(index, cx);
            assert!(app.pending.mutation_review.is_some(), "{when}");
        });
        assert_eq!(waiting(&mut tab), 0, "{when}");
        if when == "before" {
            tab.with(cancel);
            settle(&mut tab);
            assert_eq!(waiting(&mut tab), 0);
        } else {
            tab.with(|app, cx| app.confirm_mutation(cx));
            assert_eq!(waiting(&mut tab), 1, "{when}");
            if when == "during" {
                tab.with(cancel);
            }
            end_sign_in(&mut tab, None);
        }
        let sent = matches!(when, "after" | "never");
        let expected = if sent {
            vec![format!("execute {DELETE}")]
        } else {
            vec![]
        };
        assert_eq!(executed(&server), expected, "{when}");
        if when == "after" {
            tab.with(cancel);
            settle(&mut tab);
            assert_eq!(server.stopped.lock().unwrap().len(), 1);
        }
        server.running.lock().unwrap().clear();
        settle(&mut tab);
        tab.with(|app, _| {
            assert!(app.pending.mutation_review.is_none(), "{when}");
            assert!(!app.tabs[index].can_cancel(), "{when}");
        });
    }
}

#[gpui::test]
fn cancel_reaches_a_reviewed_query_in_auto(cx: &mut TestAppContext) {
    cancel_reaches_a_reviewed_query(cx, false);
}

#[gpui::test]
fn cancel_reaches_a_reviewed_query_in_manual(cx: &mut TestAppContext) {
    cancel_reaches_a_reviewed_query(cx, true);
}

fn cancel_reaches_a_cell(cx: &mut TestAppContext, manual: bool, reviewed: bool) {
    let mut nb = cell_in(cx, manual, 1);
    if reviewed {
        nb.tab.with(|app, _| asks_first(app));
        let view = nb.view.clone();
        nb.tab.with(|_, cx| {
            view.update(cx, |nb, cx| {
                let writes = |doc: &mut sqlly_services::notebook::NotebookDoc| {
                    doc.cells[0].source = DELETE.into();
                };
                nb.change_doc("notebook.editing.step.cut", writes, cx)
            })
        });
    }
    let start = |nb: &mut Notebook<'_>| {
        nb.run(RunScope::Cell, Some("1"));
        if reviewed {
            assert_eq!(nb.status("1"), CellStatus::AwaitingApproval);
            nb.tab.with(|app, cx| app.confirm_mutation(cx));
        }
        assert_eq!(waiting(&mut nb.tab), 1);
    };
    start(&mut nb);
    nb.tab.with(cancel);
    nb.stop();
    end_sign_in(&mut nb.tab, None);
    assert_eq!(nb.tab.server.log(), [] as [&str; 0]);
    assert_eq!(nb.status("1"), CellStatus::Canceled);
    assert_eq!(nb.audited("1"), [AuditOutcome::Canceled]);
    assert!(nb.is_over());

    start(&mut nb);
    assert_eq!(nb.status("1"), CellStatus::Running);
    end_sign_in(&mut nb.tab, None);
    assert_eq!(executed(&nb.tab.server).len(), 1);
    assert_eq!(nb.status("1"), CellStatus::Running);
    nb.tab.server.finish();
    nb.becomes("1", CellStatus::Fresh);
    let both = [AuditOutcome::Canceled, AuditOutcome::Completed];
    assert_eq!(nb.audited("1"), both);
}

#[gpui::test]
fn cancel_reaches_a_cell_in_auto(cx: &mut TestAppContext) {
    cancel_reaches_a_cell(cx, false, false);
}

#[gpui::test]
fn cancel_reaches_a_cell_in_manual(cx: &mut TestAppContext) {
    cancel_reaches_a_cell(cx, true, false);
}

#[gpui::test]
fn cancel_reaches_a_reviewed_cell_in_auto(cx: &mut TestAppContext) {
    cancel_reaches_a_cell(cx, false, true);
}

#[gpui::test]
fn cancel_reaches_a_reviewed_cell_in_manual(cx: &mut TestAppContext) {
    cancel_reaches_a_cell(cx, true, true);
}

fn a_failed_sign_in_sends_nothing(cx: &mut TestAppContext, manual: bool) {
    let mut nb = cell_in(cx, manual, 1);
    nb.run(RunScope::Cell, Some("1"));
    end_sign_in(&mut nb.tab, Some(EXPIRED));
    assert_eq!(nb.status("1"), CellStatus::Failed);
    assert_eq!(nb.says("1"), EXPIRED);
    assert_eq!(nb.audited("1"), [AuditOutcome::Failed]);
    assert!(nb.is_over());

    let index = nb.tab.with(|app, cx| {
        asks_first(app);
        app.new_tab(cx, Some(DELETE.into()));
        if manual {
            app.toggle_transaction_mode(app.active_tab, cx);
        }
        app.execute_query(app.active_tab, cx);
        app.confirm_mutation(cx);
        app.active_tab
    });
    end_sign_in(&mut nb.tab, Some(EXPIRED));
    assert_eq!(nb.tab.status(), EXPIRED);
    nb.tab.with(|app, _| {
        assert!(app.pending.mutation_review.is_none());
        assert!(!app.tabs[index].can_cancel());
    });
    assert_eq!(nb.tab.server.log(), [] as [&str; 0]);
}

#[gpui::test]
fn a_failed_sign_in_sends_nothing_in_auto(cx: &mut TestAppContext) {
    a_failed_sign_in_sends_nothing(cx, false);
}

#[gpui::test]
fn a_failed_sign_in_sends_nothing_in_manual(cx: &mut TestAppContext) {
    a_failed_sign_in_sends_nothing(cx, true);
}

/// Without a review, and whatever ends the wait.
fn a_query_nobody_waits_for_is_not_sent(cx: &mut TestAppContext, manual: bool) {
    let _files = files();
    let (mut tab, index) = query_tab(cx, manual, "SELECT 1");
    let id = tab.profile.id.0;
    let profile = tab.profile.clone();
    for way in ["stop", "disconnect", "close"] {
        let profile = profile.clone();
        tab.with(|app, cx| app.execute_query(index, cx));
        assert_eq!(waiting(&mut tab), 1, "{way}");
        tab.with(|app, cx| match way {
            "stop" => app.cancel_query_no_window(cx),
            "disconnect" => {
                app.disconnect_profile(id, cx);
                app.active_profile = Some(profile);
            }
            _ => app.close_tab(index, cx),
        });
        end_sign_in(&mut tab, None);
        assert_eq!(tab.server.log(), [] as [&str; 0], "{way}");
    }
}

#[gpui::test]
fn a_query_nobody_waits_for_is_not_sent_in_auto(cx: &mut TestAppContext) {
    a_query_nobody_waits_for_is_not_sent(cx, false);
}

#[gpui::test]
fn a_query_nobody_waits_for_is_not_sent_in_manual(cx: &mut TestAppContext) {
    a_query_nobody_waits_for_is_not_sent(cx, true);
}

#[gpui::test]
fn a_cell_that_is_gone_when_its_token_arrives_is_not_sent(cx: &mut TestAppContext) {
    let mut nb = cell_in(cx, false, 1);
    for reloads in [true, false] {
        nb.run(RunScope::Cell, Some("1"));
        if reloads {
            nb.reload();
        } else {
            nb.delete("1");
            let cancelled = crate::localization::text("shell.execute.query_cancelled");
            assert_eq!(nb.tab.status(), cancelled);
        }
        end_sign_in(&mut nb.tab, None);
        assert_eq!(nb.tab.server.log(), [] as [&str; 0], "reloads: {reloads}");
    }
}

fn a_second_execute_replaces_the_first(cx: &mut TestAppContext, manual: bool) {
    let _files = files();
    let (mut tab, index) = query_tab(cx, manual, "SELECT 1");
    tab.with(|app, cx| app.execute_query(index, cx));
    tab.with(|app, cx| app.execute_query(index, cx));
    assert_eq!(waiting(&mut tab), 2);
    end_sign_in(&mut tab, None);
    end_sign_in(&mut tab, None);
    assert_eq!(executed(&tab.server), ["execute SELECT 1"]);
}

#[gpui::test]
fn a_second_execute_replaces_the_first_in_auto(cx: &mut TestAppContext) {
    a_second_execute_replaces_the_first(cx, false);
}

#[gpui::test]
fn a_second_execute_replaces_the_first_in_manual(cx: &mut TestAppContext) {
    a_second_execute_replaces_the_first(cx, true);
}

#[gpui::test]
fn tabs_and_cells_wait_each_for_itself(cx: &mut TestAppContext) {
    let _files = files();
    let (mut tab, first) = query_tab(cx, false, "SELECT 1");
    tab.with(|app, cx| {
        app.execute_query(first, cx);
        app.new_tab(cx, Some("SELECT 2".into()));
        app.execute_query(app.active_tab, cx);
        app.active_tab = first;
        app.cancel_query_no_window(cx);
    });
    end_sign_in(&mut tab, None);
    end_sign_in(&mut tab, None);
    assert_eq!(executed(&tab.server), ["execute SELECT 2"]);
}

#[gpui::test]
fn two_cells_wait_for_the_same_token(cx: &mut TestAppContext) {
    let cells = ["1", "2"].map(|id| (id.to_string(), format!("SELECT {id}"), None));
    let mut nb = Notebook::with(cx, cells.to_vec(), true);
    let index = nb.index;
    nb.tab.with(|app, cx| {
        app.late_sign_ins = Some(Vec::new());
        app.toggle_transaction_mode(index, cx);
    });
    nb.run(RunScope::All, None);
    assert_eq!(waiting(&mut nb.tab), 2);
    end_sign_in(&mut nb.tab, None);
    end_sign_in(&mut nb.tab, None);
    let sent = executed(&nb.tab.server);
    assert_eq!(sent, ["execute SELECT 1", "execute SELECT 2"]);
}

/// A sign-in in the browser that never ends.
#[gpui::test]
fn a_tab_is_usable_after_cancel_while_the_sign_in_goes_on(cx: &mut TestAppContext) {
    let _files = files();
    let (mut tab, index) = query_tab(cx, false, "SELECT 1");
    tab.with(|app, cx| app.execute_query(index, cx));
    settle(&mut tab);
    tab.with(|app, cx| {
        assert!(app.tabs[index].can_cancel());
        app.cancel_query_no_window(cx);
        assert!(!app.tabs[index].can_cancel());
        app.execute_query(index, cx);
        let newest = app.late_sign_ins.as_mut().unwrap().pop().unwrap();
        newest(app, None, cx);
    });
    settle(&mut tab);
    assert_eq!(executed(&tab.server), ["execute SELECT 1"]);
    tab.with(|app, _| assert!(app.tabs[index].can_cancel()));
}

/// Switched to auto, the change would be committed as soon as it is sent.
#[gpui::test]
fn the_commit_mode_stays_while_a_run_waits(cx: &mut TestAppContext) {
    let _files = files();
    let (mut tab, index) = query_tab(cx, true, DELETE);
    let server = tab.server.clone();
    server.begins_slowly.store(true, SeqCst);
    let refused = |tab: &mut Tab<'_>, when: &str| {
        tab.with(|app, cx| app.toggle_transaction_mode(index, cx));
        assert_eq!(tab.status(), wait_text(), "{when}");
        let mode = tab.with(|app, _| app.tabs[index].transaction_mode);
        assert!(mode == crate::tabs::TransactionMode::Manual, "{when}");
    };
    tab.with(|app, cx| app.execute_query(index, cx));
    refused(&mut tab, "sign-in");
    end_sign_in(&mut tab, None);
    refused(&mut tab, "BEGIN");
    server.begins_slowly.store(false, SeqCst);
    settle(&mut tab);
    let sent = ["begin sales".to_string(), format!("execute {DELETE}")];
    assert_eq!(server.log(), sent);
}

/// The tab gets another connection while a cell waits. The cells run where
/// the notebook was started.
#[gpui::test]
fn a_cell_waits_for_its_own_connection(cx: &mut TestAppContext) {
    let mut nb = cell_in(cx, false, 1);
    let index = nb.index;
    let own = nb.tab.profile.id.0;
    let mut other =
        ConnectionProfile::sql_login("Live", "live.example", "u", SecretRef::empty_in_memory());
    other.database = Some("orders".into());
    nb.run(RunScope::Cell, Some("1"));
    assert_eq!(waiting(&mut nb.tab), 1);
    nb.tab.with(|app, cx| {
        let before = app.connection_choice(index);
        app.connect_profile(other, cx);
        assert_ne!(app.connection_choice(index), before);
    });
    end_sign_in(&mut nb.tab, None);
    let sent = nb.tab.server.sent_to.lock().unwrap().clone();
    let cell = sent.iter().find(|(sql, ..)| sql == "SELECT 1");
    assert_eq!(cell.map(|(_, id, _)| *id), Some(own), "{}", nb.says("1"));
    nb.tab.server.finish();
    nb.becomes("1", CellStatus::Fresh);
}

/// The connection of a cell gets another server while the cell waits.
#[gpui::test]
fn a_cell_is_not_sent_with_old_settings(cx: &mut TestAppContext) {
    let mut nb = cell_in(cx, false, 1);
    let mut saved = nb.tab.profile.clone();
    let store = crate::connection::ConnectionStore::global();
    store.change_in_memory(saved.id.0, Some(saved.clone()));
    nb.run(RunScope::Cell, Some("1"));
    assert_eq!(waiting(&mut nb.tab), 1);
    saved.server = "moved.example".into();
    store.change_in_memory(saved.id.0, Some(saved));
    end_sign_in(&mut nb.tab, None);
    assert_eq!(executed(&nb.tab.server), [] as [&str; 0]);
    assert_eq!(nb.status("1"), CellStatus::Failed);
    let why = crate::localization::text("shell.execute.connection_changed_before_run");
    assert_eq!(nb.says("1"), why);
    assert!(nb.is_over());
}

/// Before the first query on a Log Analytics workspace SQLLY reads what its
/// tables cost. The query counts as on its way until then.
#[gpui::test]
fn cancel_reaches_a_query_that_waits_for_the_table_plans(cx: &mut TestAppContext) {
    use sqlly_kusto::cost_warnings::{self, TableInfo, TablePlan, WorkspaceTables};
    let _files = files();
    let kql = "AppRequests | take 1";
    let (mut tab, index) = query_tab(cx, false, kql);
    let server = tab.server.clone();
    let id = "11111111-2222-3333-4444-555555555555";
    let (address, scope) = ("https://api.loganalytics.azure.com", Some(id));
    let workspace = cost_warnings::billed_workspace(address, scope).unwrap();
    let connection = tab.with(|app, _| {
        app.late_sign_ins = None;
        let profile = app.active_profile.as_mut().unwrap();
        profile.database_type = sqlly_core::DatabaseType::Kusto;
        profile.server = address.into();
        profile.database = Some(id.into());
        profile.id.0
    });
    let changed = crate::localization::text("shell.execute.connection_changed_before_run");
    let cases = [
        "cancel",
        "disconnect",
        "another run",
        "another choice",
        "never",
    ];
    for when in cases {
        server.log.lock().unwrap().clear();
        // As if an earlier query had asked for them: nothing goes to Azure.
        let ticket = cost_warnings::begin(connection, workspace.clone());
        tab.with(|app, cx| {
            app.execute_query(index, cx);
            assert!(app.tabs[index].can_cancel(), "{when}");
        });
        settle(&mut tab);
        assert!(executed(&server).is_empty(), "{when}");
        tab.with(|app, cx| match when {
            "cancel" => cancel(app, cx),
            "disconnect" => app.rollback_all_for_profile(connection, cx),
            "another run" => {
                app.pending.run_statement_selection = Some((".show tables".into(), 0));
                app.execute_query(index, cx);
            }
            // The same connection, for example with another workspace.
            "another choice" => app.connection_changed(index, cx),
            _ => {}
        });
        let table = TableInfo {
            name: "AppRequests".into(),
            plan: TablePlan::Analytics,
            gb_per_day: None,
        };
        let tables = WorkspaceTables {
            tables: vec![table],
            scan_price: None,
        };
        tab.with(|_, cx| {
            cx.defer({
                let workspace = workspace.clone();
                move |cx| {
                    let tables = Some(tables);
                    let scan_cost = super::super::kusto_scan_cost::plans_are_read;
                    scan_cost(ticket, connection, &workspace, tables, cx);
                }
            })
        });
        settle(&mut tab);
        let expected: &[&str] = match when {
            "never" => &["execute AppRequests | take 1"],
            "another run" => &["execute .show tables"],
            _ => &[],
        };
        assert_eq!(executed(&server), expected, "{when}");
        if when == "another choice" {
            assert_eq!(tab.status(), changed);
        }
        server.running.lock().unwrap().clear();
        settle(&mut tab);
    }
}

/// Nothing is loaded for a server whose databases are listed already, so
/// nothing later would end "Connecting to…".
#[gpui::test]
fn choosing_the_connection_in_use_again_does_not_stay_on_connecting(cx: &mut TestAppContext) {
    let _files = files();
    let mut tab = Tab::open(cx);
    let profile = tab.profile.clone();
    for listed in [false, true] {
        let chosen = profile.clone();
        let level = tab.with(move |app, cx| {
            app.sidebar
                .update(cx, |s, cx| s.set_server_for_test(&chosen, listed, cx));
            app.connect_profile(chosen, cx);
            app.status_level
        });
        assert_eq!(level == StatusLevel::Busy, !listed, "listed: {listed}");
    }
    assert_eq!(tab.status(), "Connected to Shop");
}
