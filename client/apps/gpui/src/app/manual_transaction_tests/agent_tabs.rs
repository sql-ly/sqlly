//! An agent's request on another server or database gets a tab of its own. The
//! tab the person works in stays where it was.

use std::sync::atomic::Ordering::SeqCst;

use sqlly_services::mcp::proposals::{ProposalKind, new_proposal};

use super::late_sign_in::{EXPIRED, end_sign_in, executed, waiting};
use super::notebook::settle;
use super::*;
use crate::connection::{ConnectionStore, TestStoreGuard};

const WAYS: [&str; 3] = ["open", "results", "write"];

pub(super) struct Desk<'a> {
    pub(super) tab: Tab<'a>,
    pub(super) other: ConnectionProfile,
    _store: TestStoreGuard,
    _files: SessionFileGuard,
    _proposals: mcp_files::TestFiles,
    _dir: tempfile::TempDir,
}

pub(super) type Pin = Option<(uuid::Uuid, Option<String>)>;

pub(super) fn pin(profile: &ConnectionProfile) -> Pin {
    Some((profile.id.0, profile.database.clone()))
}

impl<'a> Desk<'a> {
    /// The person's tab in front, on database `sales` in automatic mode, and a
    /// second server that only the agent asks for.
    pub(super) fn open(cx: &'a mut TestAppContext) -> Self {
        let files = SessionFileGuard::with(&crate::workspace_session::WorkspaceSession::new());
        let dir = tempfile::tempdir().unwrap();
        let store = TestStoreGuard::with(ConnectionStore::from_path(
            dir.path().join("connections.json"),
        ));
        let mut tab = Tab::open(cx);
        let mut other =
            ConnectionProfile::sql_login("Live", "live.example", "u", SecretRef::empty_in_memory());
        other.database = Some("orders".into());
        for profile in [&tab.profile, &other] {
            ConnectionStore::global().change_in_memory(profile.id.0, Some(profile.clone()));
        }
        tab.server.takes_statements.store(true, SeqCst);
        tab.with(|app, _| {
            app.tabs[0].transaction_mode = crate::tabs::TransactionMode::Auto;
            app.stamp_active_tab_connection();
            app.mcp_write_ends = Some(Vec::new());
        });
        // An agent's change is looked at in the background.
        enter_runtime();
        Self {
            tab,
            other,
            _store: store,
            _files: files,
            _proposals: mcp_files::TestFiles::new(),
            _dir: dir,
        }
    }

    pub(super) fn ask(&mut self, way: &str, profile: &ConnectionProfile) {
        let profile = profile.clone();
        let sql = "UPDATE t SET a = 1 WHERE id = 2".to_string();
        let kind = if way == "open" {
            ProposalKind::Open
        } else {
            ProposalKind::Results
        };
        let read = Some("SELECT 1".to_string());
        let proposal = new_proposal(kind, profile.id.0, profile.database.clone(), read);
        let stored = super::agent_write::stored(&profile, &sql);
        self.tab.with(|app, cx| match way {
            "open" => app.open_mcp_tab(profile, proposal, cx),
            "results" => app.present_mcp_result(profile, proposal, cx),
            // Approved by the person or by an active session: the same call.
            _ => app.execute_mcp_write_proposal(profile, sql, stored, None, cx),
        });
        settle(&mut self.tab);
    }

    pub(super) fn pin(&mut self, index: usize) -> Pin {
        self.tab.with(|app, _| {
            let target = app.tabs[index].connection_target.as_ref();
            target.map(|t| (t.profile_id, t.database.clone()))
        })
    }

    pub(super) fn active(&mut self) -> Pin {
        self.tab
            .with(|app, _| app.active_profile.as_ref().and_then(pin))
    }

    pub(super) fn front(&mut self) -> usize {
        self.tab.with(|app, _| app.active_tab)
    }

    pub(super) fn select(&mut self, index: usize) {
        self.tab.with(|app, cx| app.select_tab(index, cx));
        settle(&mut self.tab);
    }

    /// Runs `sql` in the person's tab and says which connection it went to.
    fn runs_on(&mut self, sql: &str) -> Pin {
        self.tab.with(|app, cx| {
            let editor = app.tabs[0].editor.clone();
            editor.update(cx, |editor, cx| editor.set_text(sql, cx));
            app.execute_query(0, cx);
        });
        settle(&mut self.tab);
        let sent = self.tab.server.sent_to.lock().unwrap().clone();
        let (_, id, database) = sent.iter().rev().find(|(text, ..)| text == sql)?.clone();
        Some((id, database))
    }
}

#[gpui::test]
fn an_agents_request_leaves_the_tab_in_front_on_its_server(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let (own, other) = (pin(&desk.tab.profile), pin(&desk.other));
    for way in WAYS {
        let target = desk.other.clone();
        desk.ask(way, &target);
        let new = desk.front();
        assert_ne!(new, 0, "{way}: a tab of its own");
        assert_eq!(desk.pin(0), own, "{way}");
        assert_eq!(desk.pin(new), other, "{way}");
        assert_eq!(desk.active(), other, "{way}");
        desk.tab.server.finish();
        settle(&mut desk.tab);

        desk.select(0);
        assert_eq!(desk.active(), own, "{way}: back on its own server");
        assert_eq!(desk.pin(new), other, "{way}");
        assert_eq!(desk.runs_on(&format!("SELECT '{way}'")), own, "{way}");
        desk.tab.server.finish();
        settle(&mut desk.tab);
    }
}

#[gpui::test]
fn an_agents_request_leaves_the_tab_in_front_on_its_database(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let own = pin(&desk.tab.profile);
    let hr = database("hr", &desk.tab.profile);
    for way in ["open", "results"] {
        desk.ask(way, &hr);
        let new = desk.front();
        assert_eq!(desk.pin(0), own, "{way}");
        assert_eq!(desk.pin(new), pin(&hr), "{way}");
        desk.select(0);
        assert_eq!(desk.active(), own, "{way}");
        assert_eq!(desk.runs_on(&format!("SELECT '{way}'")), own, "{way}");
        desk.tab.server.finish();
        settle(&mut desk.tab);
    }
    // A change for another database is refused, as before.
    desk.tab.server.log.lock().unwrap().clear();
    desk.ask("write", &hr);
    assert_eq!(desk.pin(0), own);
    assert_eq!(executed(&desk.tab.server), [] as [&str; 0]);
}

/// Its database is chosen in the text, so going back must not leave it on the
/// agent's.
#[gpui::test]
fn a_tab_without_a_database_goes_back_to_none(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let mut own = desk.tab.profile.clone();
    let hr = database("hr", &own);
    own.database = None;
    ConnectionStore::global().change_in_memory(own.id.0, Some(own.clone()));
    let active = own.clone();
    desk.tab.with(|app, _| {
        app.active_profile = Some(active);
        app.stamp_active_tab_connection();
    });
    desk.ask("open", &hr);
    desk.select(0);
    assert_eq!(desk.active(), pin(&own));
    assert_eq!(desk.runs_on("SELECT 1"), pin(&own));
}

#[gpui::test]
fn tabs_that_follow_the_window_stay_on_its_server_too(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let own = pin(&desk.tab.profile);
    desk.tab.with(|app, cx| {
        app.new_tab(cx, None);
        app.tabs[0].connection_target = None;
        app.tabs[1].connection_target = None;
    });
    let target = desk.other.clone();
    desk.ask("open", &target);
    assert_eq!((desk.pin(0), desk.pin(1)), (own.clone(), own.clone()));
    desk.select(0);
    assert_eq!(desk.active(), own);
}

/// Restored with a pin that waits for the person, who then connected. One whose
/// connection is not there any more is not given another.
#[gpui::test]
fn a_restored_tab_in_front_goes_back_to_its_own(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let target = desk.other.clone();
    let idle = uuid::Uuid::new_v4();
    desk.tab.with(|app, _| {
        app.tabs[0].connection_target = Some(crate::tabs::TabConnectionTarget {
            profile_id: idle,
            database: None,
        });
        app.tabs[0].restored_connection_inert = true;
    });
    desk.ask("open", &target);
    desk.select(0);
    assert_eq!(desk.pin(0), Some((idle, None)));
    assert_eq!(desk.runs_on("SELECT a0"), None);
    let status = desk.tab.status();
    assert!(status.contains("no longer exists"), "{status}");

    // Nothing was connected: it keeps its own pin and waits for the person.
    let new = desk.front();
    let shop = desk.tab.profile.clone();
    desk.tab.with(|app, _| {
        app.active_profile = None;
        app.tabs[new].connection_target = Some(crate::tabs::TabConnectionTarget::of(&shop));
        app.tabs[new].restored_connection_inert = true;
    });
    desk.ask("open", &target);
    assert_eq!(desk.pin(0), pin(&shop));
    desk.select(0);
    assert_eq!(desk.active(), pin(&target), "selecting it never connects");
    assert_eq!(desk.runs_on("SELECT a1"), None);
    assert_eq!(desk.active(), pin(&shop), "Run does");
    assert_eq!(desk.runs_on("SELECT a1"), pin(&shop), "the next one runs");
}

#[gpui::test]
fn an_open_transaction_in_front_is_not_touched(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let sales = desk.tab.profile.clone();
    let own = pin(&sales);
    desk.tab
        .with(|app, _| app.tabs[0].transaction_mode = crate::tabs::TransactionMode::Manual);
    assert!(desk.tab.run(sales));
    let open = ManualTxState::Open { statements: 1 };
    desk.tab.server.set_all(open);
    for way in WAYS {
        let target = desk.other.clone();
        desk.ask(way, &target);
        assert_eq!(desk.pin(0), own, "{way}");
        desk.tab.with(|app, _| {
            assert!(app.tabs[0].manual_tx.is_some(), "{way}");
            let mode = app.tabs[0].transaction_mode;
            assert!(mode == crate::tabs::TransactionMode::Manual, "{way}");
        });
        desk.tab.server.finish();
        settle(&mut desk.tab);
        desk.tab.server.set_all(open);
        desk.select(0);
        assert_eq!(desk.active(), own, "{way}");
    }
    let mut log = desk.tab.server.log();
    log.retain(|entry| !entry.starts_with("execute"));
    assert_eq!(log, ["begin sales"], "neither committed nor rolled back");

    // The next run is part of it, and Commit ends it on its own server.
    assert_eq!(desk.runs_on("SELECT 9"), own);
    desk.tab.server.finish();
    settle(&mut desk.tab);
    desk.tab.with(|app, cx| app.commit_transaction(0, cx));
    settle(&mut desk.tab);
    let log = desk.tab.server.log();
    assert_eq!(log.last().map(String::as_str), Some("Commit sales"));
    assert_eq!((desk.pin(0), desk.active()), (own.clone(), own));
}

#[gpui::test]
fn a_statement_that_runs_in_front_goes_on(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let own = pin(&desk.tab.profile);
    assert_eq!(desk.runs_on("SELECT 5"), own);
    let target = desk.other.clone();
    desk.ask("open", &target);
    assert_eq!(desk.pin(0), own);
    desk.tab
        .with(|app, _| assert!(app.tabs[0].active_query_id.is_some(), "still running"));
    assert!(desk.tab.server.stopped.lock().unwrap().is_empty());
    desk.tab.server.finish();
    settle(&mut desk.tab);
    desk.tab
        .with(|app, _| assert!(app.tabs[0].active_query_id.is_none()));
}

/// The sign-in takes a while, and the person goes to another tab meanwhile.
#[gpui::test]
fn a_slow_sign_in_moves_none_of_the_persons_tabs(cx: &mut TestAppContext) {
    for way in WAYS {
        let mut desk = Desk::open(&mut *cx);
        let own = pin(&desk.tab.profile);
        let hr = database("hr", &desk.tab.profile);
        let second = desk.tab.with(|app, cx| {
            app.new_tab(cx, None);
            let second = app.active_tab;
            app.select_tab(0, cx);
            app.late_sign_ins = Some(Vec::new());
            second
        });
        let target = desk.other.clone();
        desk.ask(way, &target);
        assert_eq!(waiting(&mut desk.tab), 1, "{way}");
        assert_eq!((desk.front(), desk.active()), (0, own.clone()), "{way}");
        // To another tab, and there to another database.
        let chosen = hr.clone();
        desk.tab.with(|app, cx| {
            app.select_tab(second, cx);
            app.active_profile = Some(chosen);
            app.stamp_active_tab_connection();
        });
        end_sign_in(&mut desk.tab, None);
        let new = desk.front();
        assert!(new > second, "{way}");
        assert_eq!(desk.pin(0), own, "{way}");
        assert_eq!(desk.pin(second), pin(&hr), "{way}: what the person chose");
        assert_eq!(desk.pin(new), pin(&target), "{way}");
    }
}

/// The agent asked for another database of the same server, and the person is
/// back in their tab before the sign-in for it has ended.
#[gpui::test]
fn a_late_sign_in_does_not_bring_the_agents_database_back(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let own = pin(&desk.tab.profile);
    let hr = database("hr", &desk.tab.profile);
    desk.tab.with(|app, _| app.late_sign_ins = Some(Vec::new()));
    desk.ask("open", &hr);
    desk.select(0);
    assert_eq!(desk.active(), own);
    while waiting(&mut desk.tab) > 0 {
        end_sign_in(&mut desk.tab, None);
        assert_eq!((desk.pin(0), desk.active()), (own.clone(), own.clone()));
    }
}

/// Over a relay whose session is open already.
#[gpui::test]
fn a_relayed_server_leaves_the_tab_in_front_alone_too(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let own = pin(&desk.tab.profile);
    let mut target = desk.other.clone();
    target.route = sqlly_core::connection::ConnectionRoute::ViaRelay {
        relay_device_id: "dev".into(),
        pair_id: "pair".into(),
        relay_hint: None,
    };
    ConnectionStore::global().change_in_memory(target.id.0, Some(target.clone()));
    let session = target.clone();
    let mut services = sqlly_services::remote::unavailable_services("test");
    services.queries = desk.tab.server.clone();
    desk.tab
        .with(|app, _| app.service_router.install(&session, services));
    for way in WAYS {
        desk.ask(way, &target);
        let new = desk.front();
        assert_eq!(desk.pin(0), own, "{way}");
        assert_eq!(desk.pin(new), pin(&target), "{way}");
        desk.tab.server.finish();
        settle(&mut desk.tab);
        desk.select(0);
        assert_eq!(desk.active(), own, "{way}");
    }
}

/// Restored behind the tab in front and not looked at yet: it keeps the
/// connection it is labelled with.
#[gpui::test]
fn a_restored_tab_behind_keeps_its_own_connection(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let hr = database("hr", &desk.tab.profile);
    desk.tab.with(|app, cx| {
        app.new_tab(cx, None);
        app.tabs[1].connection_target = Some(crate::tabs::TabConnectionTarget {
            profile_id: hr.id.0,
            database: hr.database.clone(),
        });
        app.tabs[1].restored_connection_inert = true;
        app.select_tab(0, cx);
    });
    let target = desk.other.clone();
    desk.ask("open", &target);
    assert_eq!(desk.pin(1), pin(&hr));
    desk.select(1);
    assert_eq!(desk.active(), pin(&target), "selecting it never connects");
}

#[gpui::test]
fn a_failed_sign_in_changes_nothing(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let own = pin(&desk.tab.profile);
    desk.tab.with(|app, _| {
        app.late_sign_ins = Some(Vec::new());
        app.tabs[0].connection_target = None;
    });
    for way in WAYS {
        let tabs = desk.tab.with(|app, _| app.tabs.len());
        let target = desk.other.clone();
        desk.ask(way, &target);
        end_sign_in(&mut desk.tab, Some(EXPIRED));
        assert_eq!(desk.tab.with(|app, _| app.tabs.len()), tabs, "{way}");
        assert_eq!((desk.front(), desk.pin(0)), (0, None), "{way}");
        assert_eq!(desk.active(), own, "{way}");
    }
    // What a change would do is looked up in the background anyway.
    let mut sent = executed(&desk.tab.server);
    sent.retain(|sql| {
        ["execute UPDATE", "execute SELECT 1"]
            .iter()
            .any(|s| sql.starts_with(s))
    });
    assert_eq!(sent, [] as [&str; 0]);
}

#[gpui::test]
fn two_requests_in_a_row_each_get_their_server(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let own = pin(&desk.tab.profile);
    let first = desk.other.clone();
    let mut second = first.clone();
    second.id = sqlly_core::ConnectionId::new();
    second.database = Some("stock".into());
    desk.tab.with(|app, _| app.late_sign_ins = Some(Vec::new()));
    desk.ask("open", &first);
    desk.ask("open", &second);
    assert_eq!(waiting(&mut desk.tab), 2);
    let before = desk.tab.with(|app, _| app.tabs.len());
    end_sign_in(&mut desk.tab, None);
    end_sign_in(&mut desk.tab, None);
    assert_eq!(desk.pin(0), own);
    assert_eq!(desk.pin(before), pin(&first));
    assert_eq!(desk.pin(before + 1), pin(&second));
}

/// The diagram opens a tab of its own, a frame after the connection.
#[gpui::test]
fn a_diagram_leaves_the_tab_in_front_on_its_server(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let own = pin(&desk.tab.profile);
    let hr = database("hr", &desk.tab.profile);
    for target in [desk.other.clone(), hr] {
        let kind = ProposalKind::Diagram;
        let database = target.database.clone();
        let proposal = new_proposal(kind, target.id.0, database, None);
        desk.tab
            .with(|app, cx| app.take_mcp_window_request(target, proposal, cx));
        settle(&mut desk.tab);
        let new = desk.front();
        desk.tab
            .with(|app, _| assert!(app.tabs[new].diagram.is_some()));
        assert_eq!(desk.pin(0), own);
        desk.select(0);
        assert_eq!(desk.active(), own);
    }
}

/// Picker, welcome page, shortcut, and what the explorer and links call.
#[gpui::test]
fn a_connection_the_person_picks_still_moves_the_tab_in_front(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let own = desk.tab.profile.clone();
    desk.tab.with(|app, cx| {
        app.new_tab(cx, None);
        app.tabs[1].connection_target = None;
        app.select_tab(0, cx);
    });
    for way in ["picker", "welcome", "shortcut", "explorer and links"] {
        let other = desk.other.clone();
        desk.tab.with(|app, cx| {
            app.tabs[0].has_pending_resume_confirmation = true;
            let id = other.id.0.to_string();
            match way {
                "picker" => app.connect_profile(other, cx),
                "welcome" => app.connect_profile_id(&id, cx),
                "shortcut" => {
                    let profiles = ConnectionStore::global().list();
                    let nth = |n: &usize| {
                        crate::connect_picker::nth_connection_id(&profiles, *n).as_ref()
                            == Some(&id)
                    };
                    let n = (0..9).find(nth).expect("listed");
                    app.handle_quick_switch_connection(n, cx);
                }
                _ => app.connect_profile_then(other, cx, |_, _| {}),
            }
        });
        settle(&mut desk.tab);
        let other = pin(&desk.other);
        assert_eq!(
            (desk.pin(0), desk.active()),
            (other.clone(), other),
            "{way}"
        );
        assert_eq!(desk.pin(1), None, "{way}: follows the window as before");
        desk.tab
            .with(|app, _| assert!(!app.tabs[0].has_pending_resume_confirmation, "{way}"));
        let back = own.clone();
        desk.tab.with(|app, cx| app.connect_profile(back, cx));
        settle(&mut desk.tab);
        assert_eq!(desk.pin(0), pin(&own), "{way}");
    }
    desk.tab
        .with(|app, cx| app.select_database_by_name("hr".into(), cx));
    settle(&mut desk.tab);
    assert_eq!(desk.pin(0), pin(&database("hr", &own)));
    assert_eq!(desk.pin(1), None);
}
