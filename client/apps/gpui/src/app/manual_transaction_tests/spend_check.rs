//! Runs held for the spend check before a warehouse statement: what Stop does
//! to them, and what a notebook hears when their sign-in comes last.

use std::sync::atomic::Ordering::SeqCst;

use sqlly_services::spend::SpendRules;

use super::late_sign_in::{end_sign_in, executed, waiting};
use super::notebook::{DELETE, Notebook, asks_first, settle};
use super::*;
use crate::app::execute::ExecuteOrigin;
use crate::notebook::doc_adapter::RunScope;
use crate::notebook::view::CellStatus;

#[gpui::test]
fn stop_during_the_spend_check_sends_nothing(cx: &mut TestAppContext) {
    let _files = SessionFileGuard::with(&crate::workspace_session::WorkspaceSession::new());
    let mut tab = Tab::open(cx);
    tab.server.takes_statements.store(true, SeqCst);
    let profile = tab.profile.clone();
    for stops in [true, false] {
        tab.with(|app, cx| {
            app.new_tab(cx, Some("SELECT 1".into()));
            let (index, origin) = (app.active_tab, ExecuteOrigin::UserRun);
            let rules = SpendRules::default();
            let (run, _) = app.hold_for_check(index, &profile, "SELECT 1", 0, &origin, rules, cx);
            assert!(app.tabs[index].can_cancel(), "Stop is offered");
            if stops {
                app.cancel_query_no_window(cx);
                assert!(!app.tabs[index].can_cancel());
            }
            app.start_held_run(run, cx);
        });
        settle(&mut tab);
        let sent = if stops {
            vec![]
        } else {
            vec!["execute SELECT 1".to_string()]
        };
        assert_eq!(executed(&tab.server), sent, "stops: {stops}");
    }
}

/// The saved connection keeps its id when somebody gives it another server.
#[gpui::test]
fn a_held_run_does_not_follow_an_edited_connection(cx: &mut TestAppContext) {
    let _files = SessionFileGuard::with(&crate::workspace_session::WorkspaceSession::new());
    let mut tab = Tab::open(cx);
    tab.server.takes_statements.store(true, SeqCst);
    let profile = tab.profile.clone();
    tab.with(|app, cx| {
        app.new_tab(cx, Some("SELECT 1".into()));
        let (index, origin) = (app.active_tab, ExecuteOrigin::UserRun);
        let rules = SpendRules::default();
        let (run, _) = app.hold_for_check(index, &profile, "SELECT 1", 0, &origin, rules, cx);
        app.active_profile.as_mut().expect("connected").server = "other.example".into();
        app.start_held_run(run, cx);
    });
    settle(&mut tab);
    assert_eq!(executed(&tab.server), [] as [&str; 0]);
}

/// An approval belongs to one tab. A run that ends in another leaves it.
#[gpui::test]
fn a_stopped_spend_check_takes_only_the_approval_of_its_tab(cx: &mut TestAppContext) {
    let _files = SessionFileGuard::with(&crate::workspace_session::WorkspaceSession::new());
    let mut tab = Tab::open(cx);
    let profile = tab.profile.clone();
    for own in [false, true] {
        tab.with(|app, cx| {
            app.new_tab(cx, Some(DELETE.into()));
            let index = app.active_tab;
            let origin = ExecuteOrigin::AgentGrant { sql: DELETE.into() };
            let rules = SpendRules::default();
            let (run, _) = app.hold_for_check(index, &profile, DELETE, 0, &origin, rules, cx);
            let of = if own {
                app.tabs[index].id.clone()
            } else {
                "another".into()
            };
            app.cancel_query_no_window(cx);
            let grant = crate::agent_grant::WriteGrant::new(DELETE, &profile);
            app.agent_write_grant = Some((of, grant));
            app.start_held_run(run, cx);
            assert_eq!(app.agent_write_grant.is_none(), own);
        });
        settle(&mut tab);
        assert_eq!(executed(&tab.server), [] as [&str; 0]);
    }
}

/// The explorer can still show a server that was just removed.
#[gpui::test]
fn a_rename_never_falls_back_to_another_server(cx: &mut TestAppContext) {
    let _files = SessionFileGuard::with(&crate::workspace_session::WorkspaceSession::new());
    let mut tab = Tab::open(cx);
    let active = tab.profile.id;
    for server in [Some(uuid::Uuid::new_v4()), None] {
        tab.with(|app, cx| {
            let table = ("dbo".into(), "orders".into(), None);
            app.rename_everywhere_from(server, None, table, "sales".into(), cx);
            let asked = crate::app::refactor::take_request(cx).map(|request| request.profile.id);
            assert_eq!(asked, server.is_none().then_some(active));
        });
    }
}

/// The check is over and the cell goes on, but its token has run out.
#[gpui::test]
fn a_cell_that_waits_for_its_sign_in_after_the_check_has_started(cx: &mut TestAppContext) {
    let cells = vec![("1".into(), DELETE.into(), None)];
    let mut nb = Notebook::with(cx, cells, false);
    let index = nb.index;
    nb.tab.with(|app, cx| {
        app.late_sign_ins = Some(Vec::new());
        app.toggle_transaction_mode(index, cx);
        asks_first(app);
    });
    nb.run(RunScope::Cell, Some("1"));
    assert_eq!(nb.status("1"), CellStatus::AwaitingApproval);
    nb.tab.with(|app, cx| {
        // From here the cell waits for the spend check instead of a review.
        let review = app.pending.mutation_review.take().expect("a review");
        let profile = app.active_profile.as_mut().expect("connected");
        profile.confirm_data_changes = false;
        let profile = profile.clone();
        let origin = ExecuteOrigin::NotebookCell {
            cell_id: "1".into(),
            sql: review.sql.clone(),
            target: review.notebook_target.expect("the target of the cell"),
        };
        let rules = SpendRules::default();
        let (run, _) = app.hold_for_check(index, &profile, &review.sql, 0, &origin, rules, cx);
        app.start_held_run(run, cx);
    });
    assert_eq!(waiting(&mut nb.tab), 1);
    assert_eq!(nb.status("1"), CellStatus::Running, "{}", nb.says("1"));
    assert_eq!(executed(&nb.tab.server), [] as [&str; 0]);

    end_sign_in(&mut nb.tab, None);
    assert_eq!(executed(&nb.tab.server), [format!("execute {DELETE}")]);
    nb.tab.server.finish();
    nb.becomes("1", CellStatus::Fresh);
}
