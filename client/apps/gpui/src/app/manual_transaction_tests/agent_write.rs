//! What an agent is told about a change that was approved for it: how it
//! ended, and that only once.

use std::sync::atomic::Ordering::SeqCst;

use super::late_sign_in::{EXPIRED, end_sign_in, executed, waiting};
use super::notebook::{DELETE, asks_first, settle};
use super::*;

/// A change that an agent proposed.
pub(super) fn stored(profile: &ConnectionProfile, sql: &str) -> uuid::Uuid {
    use sqlly_services::mcp::proposals::{ProposalKind, new_proposal, write_proposal_in};
    let proposal = new_proposal(ProposalKind::Write, profile.id.0, None, Some(sql.into()));
    write_proposal_in(&mcp_files::dir(), &proposal).expect("written");
    proposal.id
}

/// An approved change in a tab of its own, and how it ended so far.
fn approved(tab: &mut Tab<'_>, profile: ConnectionProfile) -> usize {
    tab.server.takes_statements.store(true, SeqCst);
    let id = stored(&profile, DELETE);
    tab.with(|app, cx| {
        app.mcp_write_ends = Some(Vec::new());
        app.execute_mcp_write_proposal(profile, DELETE.into(), id, None, cx);
        app.active_tab
    })
}

fn told(tab: &mut Tab<'_>) -> Vec<(bool, String)> {
    tab.with(|app, _| app.mcp_write_ends.clone().expect("recorded"))
}

fn files() -> (SessionFileGuard, mcp_files::TestFiles) {
    let session = SessionFileGuard::with(&crate::workspace_session::WorkspaceSession::new());
    (session, mcp_files::TestFiles::new())
}

/// Confirmed in SQLly too, and stopped while its sign-in is renewed.
#[gpui::test]
fn an_agent_is_told_when_its_change_is_stopped_before_it_is_sent(cx: &mut TestAppContext) {
    let _files = files();
    let mut tab = Tab::open(cx);
    tab.with(|app, _| {
        asks_first(app);
        app.late_sign_ins = Some(Vec::new());
    });
    for way in ["cancel", "expired", "run again"] {
        let profile = tab.with(|app, _| app.active_profile.clone().expect("connected"));
        let index = approved(&mut tab, profile);
        tab.with(|app, cx| {
            assert!(app.pending.mutation_review.is_some(), "{way}");
            app.confirm_mutation(cx);
        });
        assert_eq!(waiting(&mut tab), 1, "{way}");
        assert_eq!(told(&mut tab), [], "{way}");
        let run_own = |tab: &mut Tab<'_>| {
            tab.with(|app, cx| {
                let editor = app.tabs[index].editor.clone();
                editor.update(cx, |editor, cx| editor.set_text("SELECT 7", cx));
                app.execute_query(index, cx);
            })
        };
        let why = match way {
            "cancel" => {
                tab.with(|app, cx| app.cancel_query_no_window(cx));
                "user declined"
            }
            "expired" => {
                end_sign_in(&mut tab, Some(EXPIRED));
                EXPIRED
            }
            _ => {
                run_own(&mut tab);
                "replaced by another run in its tab"
            }
        };
        let expected = [(false, why.to_string())];
        assert_eq!(told(&mut tab), expected, "{way}");

        // A query of the user's own in that tab is not the agent's.
        if way != "run again" {
            run_own(&mut tab);
        }
        while waiting(&mut tab) > 0 {
            end_sign_in(&mut tab, None);
        }
        tab.server.finish();
        settle(&mut tab);
        assert_eq!(executed(&tab.server), ["execute SELECT 7"], "{way}");
        assert_eq!(told(&mut tab), expected, "{way}");
        tab.server.log.lock().unwrap().clear();
    }
}

/// Not confirmed once more, and waiting for its sign-in.
#[gpui::test]
fn an_agent_hears_only_once_about_a_change_that_waits(cx: &mut TestAppContext) {
    let _files = files();
    let mut tab = Tab::open(cx);
    tab.with(|app, _| app.late_sign_ins = Some(Vec::new()));
    for cancelled in [true, false] {
        let profile = tab.profile.clone();
        let index = approved(&mut tab, profile);
        settle(&mut tab);
        assert_eq!(waiting(&mut tab), 1);
        if cancelled {
            tab.with(|app, cx| {
                app.cancel_query_no_window(cx);
                let editor = app.tabs[index].editor.clone();
                editor.update(cx, |editor, cx| editor.set_text("SELECT 7", cx));
                app.execute_query(index, cx);
            });
        }
        while waiting(&mut tab) > 0 {
            end_sign_in(&mut tab, None);
        }
        tab.server.finish();
        settle(&mut tab);
        let ends = told(&mut tab);
        assert_eq!(ends.len(), 1, "{ends:?}");
        let sent = if cancelled {
            assert!(!ends[0].0, "{ends:?}");
            "execute SELECT 7".to_string()
        } else {
            eprintln!("run after its sign-in, told: {ends:?}");
            format!("execute {DELETE}")
        };
        assert_eq!(executed(&tab.server), [sent]);
        tab.server.log.lock().unwrap().clear();
    }
}

/// Sent at once: the agent hears about the end when there is one.
#[gpui::test]
fn an_agent_is_told_the_result_when_its_change_has_run(cx: &mut TestAppContext) {
    let _files = files();
    let mut tab = Tab::open(cx);
    let profile = tab.profile.clone();
    approved(&mut tab, profile);
    settle(&mut tab);
    assert_eq!(executed(&tab.server), [format!("execute {DELETE}")]);
    assert_eq!(told(&mut tab), []);
    tab.server.finish();
    settle(&mut tab);
    assert_eq!(told(&mut tab), [(true, String::new())]);
}

/// The note goes to the agent, into the file of the proposal and into the
/// audit log. The person still sees the whole error in the tab.
#[gpui::test]
fn an_agent_is_not_told_masked_values_when_its_change_fails(cx: &mut TestAppContext) {
    use sqlly_core::DatabaseType;
    use sqlly_services::mcp::{audit, proposals};

    let _files = files();
    let mut tab = Tab::open(cx);
    tab.with(|app, _| {
        asks_first(app);
    });
    for (engine, message, stays) in [
        (
            DatabaseType::Postgres,
            "duplicate key value violates unique constraint \"uq_people\"\nDETAIL: Key (api_token)=(zebrafinch-tok-1) already exists.",
            "uq_people",
        ),
        (
            DatabaseType::Postgres,
            "invalid input syntax for type integer: \"zebrafinch-tok-1\"",
            "invalid input syntax for type integer",
        ),
        (
            DatabaseType::SqlServer,
            "Violation of UNIQUE KEY constraint 'UQ_people'. Cannot insert duplicate key in object 'dbo.people'. The duplicate key value is (zebrafinch-tok-1).",
            "UQ_people",
        ),
        (
            DatabaseType::SqlServer,
            "Conversion failed when converting the nvarchar value 'zebrafinch-tok-1' to data type int.",
            "Conversion failed",
        ),
    ] {
        let mut profile = tab.with(|app, _| app.active_profile.clone().expect("connected"));
        profile.database_type = engine;
        let sql = "UPDATE ar_mask_users SET n = CAST(api_token AS int)";
        let id = stored(&profile, sql);
        tab.server.takes_statements.store(true, SeqCst);
        tab.with(|app, cx| {
            app.active_profile = Some(profile.clone());
            app.mcp_write_ends = Some(Vec::new());
            app.execute_mcp_write_proposal(profile, sql.into(), id, None, cx);
            app.confirm_mutation(cx);
        });
        settle(&mut tab);
        assert_eq!(executed(&tab.server), [format!("execute {sql}")]);
        tab.server.fail(message);
        settle(&mut tab);

        let ends = told(&mut tab);
        assert_eq!(ends.len(), 1, "{ends:?}");
        let proposal = proposals::read_proposal_in(&mcp_files::dir(), id).unwrap();
        let logged = audit::read_recent_in(&mcp_files::audit_dir(), 1)
            .unwrap()
            .remove(0);
        assert_eq!(logged.proposal_id, Some(id));
        for note in [
            ends[0].1.clone(),
            proposal.expect("kept").note.unwrap_or_default(),
            logged.note.unwrap_or_default(),
        ] {
            assert!(note.starts_with("failed: "), "{note}");
            assert!(note.contains(stays), "{note}");
            assert!(!note.contains("zebrafinch"), "{note}");
        }
        let own = tab.with(|app, _| app.last_query_error.as_ref().map(|own| own.error.clone()));
        assert_eq!(own.as_deref(), Some(message));
        tab.server.log.lock().unwrap().clear();
    }
}

/// Before anyone has approved it, such a change is not sent at all. Approved,
/// it is sent once.
#[gpui::test]
fn a_change_without_a_trial_run_is_sent_only_when_approved(cx: &mut TestAppContext) {
    use sqlly_core::DatabaseType;
    use sqlly_services::mcp::proposals;

    let _files = files();
    let mut tab = Tab::open(cx);
    // As on the main thread of the app.
    let _runtime = crate::tokio_handle().enter();
    for (engine, sql) in [
        (DatabaseType::MySql, "UPDATE t SET a = 1 WHERE id = 2"),
        (DatabaseType::MariaDb, "DELETE FROM t WHERE id = 2"),
        (DatabaseType::SqlServer, "INSERT INTO t EXEC some_procedure"),
    ] {
        tab.server.takes_statements.store(false, SeqCst);
        tab.server.log.lock().unwrap().clear();
        let mut profile = tab.profile.clone();
        profile.database_type = engine;
        ConnectionStore::global().change_in_memory(profile.id.0, Some(profile.clone()));
        let id = stored(&profile, sql);
        let proposal = proposals::read_proposal_in(&mcp_files::dir(), id)
            .unwrap()
            .expect("stored");
        let opened = profile.clone();
        tab.cx.update(|window, cx| {
            tab.app.update(cx, |app, cx| {
                app.open_mcp_approval_modal(proposal, opened, window, cx);
            });
        });
        settle(&mut tab);
        // The estimate only asks for a count and a plan.
        let trials: Vec<_> = executed(&tab.server)
            .into_iter()
            .filter(|sent| sent.contains("ROLLBACK") || *sent == format!("execute {sql}"))
            .collect();
        assert!(trials.is_empty(), "{engine:?}: {trials:?}");
        let shown = tab.with(|app, cx| {
            let modal = app.mcp_approval_modal.take().expect("open");
            modal.read(cx).simulation_shown()
        });
        let why = crate::localization::text("mcp.approval.simulation_unsupported").to_string();
        assert_eq!(shown, Some(vec![why]), "{engine:?}");

        tab.server.log.lock().unwrap().clear();
        tab.server.takes_statements.store(true, SeqCst);
        tab.with(|app, cx| {
            app.active_profile = Some(profile.clone());
            app.mcp_write_ends = Some(Vec::new());
            app.execute_mcp_write_proposal(profile, sql.into(), id, None, cx);
            if app.pending.mutation_review.is_some() {
                app.confirm_mutation(cx);
            }
        });
        settle(&mut tab);
        tab.server.finish();
        settle(&mut tab);
        assert_eq!(
            executed(&tab.server),
            [format!("execute {sql}")],
            "{engine:?}"
        );
    }
}

/// Its connection gets another server, or a rule, while the change waits.
#[gpui::test]
fn an_approved_change_is_not_sent_with_old_settings(cx: &mut TestAppContext) {
    let _files = files();
    for moves in [true, false] {
        let mut tab = Tab::open(&mut *cx);
        let mut saved = tab.with(|app, _| {
            asks_first(app);
            app.late_sign_ins = Some(Vec::new());
            app.active_profile.clone().expect("connected")
        });
        let store = crate::connection::ConnectionStore::global();
        store.change_in_memory(saved.id.0, Some(saved.clone()));
        approved(&mut tab, saved.clone());
        tab.with(|app, cx| app.confirm_mutation(cx));
        assert_eq!(waiting(&mut tab), 1);
        if moves {
            saved.server = "moved.example".into();
        } else {
            saved.block_all_but_select = true;
        }
        store.change_in_memory(saved.id.0, Some(saved));
        while waiting(&mut tab) > 0 {
            end_sign_in(&mut tab, None);
        }
        assert_eq!(executed(&tab.server), [] as [&str; 0], "{moves}");
        let why =
            "SQLly did not send the change. The settings of its connection were changed meanwhile.";
        assert_eq!(told(&mut tab), [(false, why.to_string())], "{moves}");
    }
}

/// Without a question it waits for its sign-in too, and that is no end.
#[gpui::test]
fn a_change_that_waits_for_its_sign_in_is_sent_after_it(cx: &mut TestAppContext) {
    let _files = files();
    let mut tab = Tab::open(cx);
    let profile = tab.with(|app, _| {
        app.late_sign_ins = Some(Vec::new());
        app.active_profile.clone().expect("connected")
    });
    approved(&mut tab, profile);
    assert!(tab.with(|app, _| app.pending.mutation_review.is_none()));
    assert_eq!(waiting(&mut tab), 1);
    for _ in 0..3 {
        tab.with(|app, cx| app.tend_agent_writes(cx));
    }
    assert_eq!(told(&mut tab), []);
    end_sign_in(&mut tab, None);
    assert_eq!(executed(&tab.server), [format!("execute {DELETE}")]);
}

/// The window's connection leads elsewhere by the time the person confirms.
#[gpui::test]
fn a_change_refused_after_its_question_makes_way_for_the_next(cx: &mut TestAppContext) {
    let _files = files();
    let mut tab = Tab::open(cx);
    let profile = tab.with(|app, _| {
        asks_first(app);
        app.active_profile.clone().expect("connected")
    });
    approved(&mut tab, profile.clone());
    tab.with(|app, cx| {
        assert!(app.pending.mutation_review.is_some());
        let active = app.active_profile.as_mut().expect("connected");
        active.server = "moved.example".into();
        app.confirm_mutation(cx);
    });
    settle(&mut tab);
    assert_eq!(executed(&tab.server), [] as [&str; 0]);
    let ends = told(&mut tab);
    assert_eq!(ends.len(), 1, "{ends:?}");
    assert!(!ends[0].0 && ends[0].1.starts_with("SQLly did not send the change."));

    tab.with(|app, _| app.active_profile = Some(profile.clone()));
    approved(&mut tab, profile);
    tab.with(|app, cx| app.confirm_mutation(cx));
    settle(&mut tab);
    assert_eq!(executed(&tab.server), [format!("execute {DELETE}")]);
}
