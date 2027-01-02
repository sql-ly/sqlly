//! An agent's change is sent at most once, whatever list, window, process or
//! click it comes from, and the agent hears how it ended.

use std::sync::atomic::Ordering::SeqCst;

use sqlly_services::mcp::proposals::{self, Proposal, ProposalKind, ProposalStatus, new_proposal};

use super::late_sign_in::{EXPIRED, end_sign_in, executed};
use super::notebook::{DELETE, asks_first, settle};
use super::*;
use crate::connection::{ConnectionStore, TestStoreGuard};
use crate::mcp_approval_modal::{McpApprovalModalEvent, McpApprovalModalView};

const UPDATE: &str = "UPDATE t SET a = 1 WHERE id = 2";

struct Files(mcp_files::TestFiles);

impl Files {
    fn new() -> Self {
        Self(mcp_files::TestFiles::new())
    }

    fn path(&self) -> std::path::PathBuf {
        self.0.0.path().into()
    }

    fn audit(&self) -> std::path::PathBuf {
        mcp_files::audit_dir()
    }
}

struct Desk<'a> {
    tab: Tab<'a>,
    files: Files,
    _store: TestStoreGuard,
    _session: SessionFileGuard,
    _dir: tempfile::TempDir,
}

impl<'a> Desk<'a> {
    fn open(cx: &'a mut TestAppContext) -> Self {
        let session = SessionFileGuard::with(&crate::workspace_session::WorkspaceSession::new());
        let dir = tempfile::tempdir().unwrap();
        let files = Files::new();
        let store = TestStoreGuard::with(ConnectionStore::from_path(
            dir.path().join("connections.json"),
        ));
        let mut tab = Tab::open(cx);
        let shop = tab.profile.clone();
        ConnectionStore::global().change_in_memory(shop.id.0, Some(shop));
        tab.server.takes_statements.store(true, SeqCst);
        tab.with(|app, _| app.tabs[0].transaction_mode = crate::tabs::TransactionMode::Auto);
        // The approval window looks at the change in the background.
        enter_runtime();
        Self {
            tab,
            files,
            _store: store,
            _session: session,
            _dir: dir,
        }
    }

    fn propose(&mut self, sql: &str) -> uuid::Uuid {
        let proposal = new_proposal(
            ProposalKind::Write,
            self.tab.profile.id.0,
            None,
            Some(sql.into()),
        );
        proposals::write_proposal_in(&self.files.path(), &proposal).unwrap();
        proposal.id
    }

    fn list(&self) -> Vec<Proposal> {
        let mut list = proposals::list_pending_in(&self.files.path()).unwrap();
        list.retain(|proposal| proposal.connection == self.tab.profile.id.0);
        list
    }

    fn poll(&mut self, list: Vec<Proposal>) {
        self.tab
            .with(|app, cx| app.apply_mcp_poll_snapshot(list, 0, 0, false, Vec::new(), cx));
        settle(&mut self.tab);
    }

    fn poll_now(&mut self) {
        let list = self.list();
        self.poll(list);
    }

    fn session(&mut self) {
        let now = chrono::Utc::now();
        let connection = self.tab.profile.id.0;
        proposals::grant_session_in(&self.files.path(), connection, None, 30, now).unwrap();
    }

    /// Approves it in a window that shows it, however old that window is.
    fn approve(&mut self, id: uuid::Uuid, sql: &str) {
        let app = self.tab.app.clone();
        self.tab.cx.update(|window, cx| {
            app.update(cx, |app, cx| {
                let shown = new_proposal(ProposalKind::Write, uuid::Uuid::nil(), None, None);
                let kind = sqlly_core::DatabaseType::SqlServer;
                let view = cx.new(|cx| {
                    McpApprovalModalView::new(&shown, "Shop".into(), kind, true, window, cx)
                });
                let event = McpApprovalModalEvent::ApproveOnce {
                    proposal_id: id,
                    sql: sql.into(),
                };
                app.handle_mcp_approval_event(view, &event, cx);
            })
        });
        settle(&mut self.tab);
    }

    fn finish(&mut self) {
        if !self.tab.server.running.lock().unwrap().is_empty() {
            self.tab.server.finish();
        }
        settle(&mut self.tab);
    }

    fn status(&self, id: uuid::Uuid) -> (ProposalStatus, String) {
        let proposal = proposals::read_proposal_in(&self.files.path(), id);
        let proposal = proposal.unwrap().expect("kept");
        (proposal.status, proposal.note.unwrap_or_default())
    }

    fn sent(&self, sql: &str) -> usize {
        let entry = format!("execute {sql}");
        let sent = executed(&self.tab.server);
        sent.iter().filter(|sent| **sent == entry).count()
    }

    fn offered(&mut self) -> bool {
        self.tab
            .with(|app, _| app.pending_mcp_approval.is_some() || app.mcp_approval_modal.is_some())
    }
}

/// The list was read before the change ended.
#[gpui::test]
fn an_old_list_does_not_bring_an_executed_change_back(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    desk.tab.with(|app, _| asks_first(app));
    let id = desk.propose(DELETE);
    let old = desk.list();
    desk.approve(id, DELETE);
    desk.tab.with(|app, cx| app.confirm_mutation(cx));
    settle(&mut desk.tab);
    desk.finish();
    assert_eq!(desk.status(id).0, ProposalStatus::Executed);
    desk.poll(old);
    assert!(!desk.offered(), "offered again");
    // In a window that was open all the time.
    desk.approve(id, DELETE);
    desk.tab.with(|app, cx| app.confirm_mutation(cx));
    settle(&mut desk.tab);
    desk.finish();
    assert_eq!(desk.sent(DELETE), 1);
    assert_eq!(desk.status(id).0, ProposalStatus::Executed);
}

#[gpui::test]
fn an_old_list_does_not_run_a_change_again_in_a_session(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    desk.session();
    desk.propose(UPDATE);
    let old = desk.list();
    desk.poll(old.clone());
    assert_eq!(desk.sent(UPDATE), 1);
    desk.poll(old.clone());
    assert_eq!(desk.sent(UPDATE), 1, "while it runs");
    desk.finish();
    desk.poll(old);
    assert_eq!(desk.sent(UPDATE), 1, "after its end");
}

/// Both are in the same list.
#[gpui::test]
fn several_changes_in_a_session_run_once_each_and_in_order(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    desk.tab.with(|app, _| asks_first(app));
    desk.session();
    let texts = ["DELETE FROM a WHERE x = 1", "DELETE FROM b WHERE x = 1"];
    let ids = texts.map(|sql| desk.propose(sql));
    for _ in 0..6 {
        desk.poll_now();
        desk.tab.with(|app, cx| {
            if app.pending.mutation_review.is_some() {
                app.confirm_mutation(cx);
            }
        });
        settle(&mut desk.tab);
        desk.finish();
    }
    for (id, sql) in ids.into_iter().zip(texts) {
        assert_eq!(desk.sent(sql), 1, "{sql}");
        assert_eq!(desk.status(id).0, ProposalStatus::Executed, "{sql}");
    }
}

#[gpui::test]
fn several_changes_without_a_question_run_once_each(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    desk.session();
    let texts = [
        "UPDATE a SET x = 1 WHERE y = 1",
        "UPDATE b SET x = 1 WHERE y = 1",
    ];
    let ids = texts.map(|sql| desk.propose(sql));
    let old = desk.list();
    desk.poll(old.clone());
    desk.poll(old.clone());
    assert_eq!(
        desk.sent(texts[0]) + desk.sent(texts[1]),
        1,
        "one at a time"
    );
    for _ in 0..4 {
        desk.finish();
        desk.poll(old.clone());
    }
    for (id, sql) in ids.into_iter().zip(texts) {
        assert_eq!(desk.sent(sql), 1, "{sql}");
        assert_eq!(desk.status(id).0, ProposalStatus::Executed, "{sql}");
    }
}

/// Two main windows of one app, or two apps: each has its own list.
#[gpui::test]
fn two_windows_send_a_change_once(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    desk.session();
    let id = desk.propose(UPDATE);
    let list = desk.list();
    let (server, shop) = (desk.tab.server.clone(), desk.tab.profile.clone());
    let second = desk.tab.cx.update(|window, cx| {
        cx.new(|cx| {
            let mut services = sqlly_services::remote::unavailable_services("test");
            services.queries = server;
            let mut app = AppView::new(services.clone(), window, cx);
            app.service_router = crate::service_router::ServiceRouter::new(services);
            app.active_profile = Some(shop);
            app
        })
    });
    desk.poll(list.clone());
    desk.tab.cx.update(|_, cx| {
        second.update(cx, |app, cx| {
            app.apply_mcp_poll_snapshot(list, 0, 0, false, Vec::new(), cx)
        })
    });
    settle(&mut desk.tab);
    desk.finish();
    assert_eq!(desk.sent(UPDATE), 1);
    assert_eq!(desk.status(id).0, ProposalStatus::Executed);
}

#[gpui::test]
fn what_ended_elsewhere_is_not_approved_any_more(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    for status in [
        ProposalStatus::Rejected,
        ProposalStatus::Expired,
        ProposalStatus::Executed,
    ] {
        let id = desk.propose(UPDATE);
        proposals::update_status_in(&desk.files.path(), id, status.clone(), None).unwrap();
        desk.approve(id, UPDATE);
        assert_eq!(desk.sent(UPDATE), 0, "{status:?}");
        assert_eq!(desk.status(id).0, status);
    }
}

#[gpui::test]
fn a_double_click_sends_a_change_once(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let id = desk.propose(UPDATE);
    desk.approve(id, UPDATE);
    desk.approve(id, UPDATE);
    desk.finish();
    desk.approve(id, UPDATE);
    desk.finish();
    assert_eq!(desk.sent(UPDATE), 1);
    // The same text once more is another change.
    let again = desk.propose(UPDATE);
    desk.approve(again, UPDATE);
    desk.finish();
    assert_eq!(desk.sent(UPDATE), 2);
    assert_eq!(desk.status(again).0, ProposalStatus::Executed);
}

/// The person can take the key away while its change waits: before the
/// approval, or while the approved change still asks its last question.
#[gpui::test]
fn a_change_of_a_withdrawn_key_is_not_sent(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    for asks in [false, true] {
        desk.tab.with(|app, _| {
            if asks {
                asks_first(app);
            }
        });
        let sql = if asks { DELETE } else { UPDATE };
        let id = desk.propose(sql);
        // No key has this number any more.
        let withdraw = |desk: &Desk| {
            let mut proposal = proposals::read_proposal_in(&desk.files.path(), id)
                .unwrap()
                .unwrap();
            proposal.agent_key = Some(uuid::Uuid::new_v4());
            proposals::write_proposal_in(&desk.files.path(), &proposal).unwrap();
        };
        let tabs = desk.tab.with(|app, _| app.tabs.len());
        if asks {
            desk.approve(id, sql);
            withdraw(&desk);
            desk.tab.with(|app, cx| {
                assert!(app.pending.mutation_review.is_some());
                app.confirm_mutation(cx);
            });
            settle(&mut desk.tab);
        } else {
            withdraw(&desk);
            desk.approve(id, sql);
            assert_eq!(desk.tab.with(|app, _| app.tabs.len()), tabs, "no tab");
        }
        assert_eq!(desk.sent(sql), 0, "asks: {asks}");
        let (status, note) = desk.status(id);
        assert_eq!(status, ProposalStatus::Rejected, "asks: {asks}");
        assert!(note.contains("agent key"), "{note}");
        desk.tab.with(|app, _| {
            assert!(app.mcp_pending_write.is_none());
            assert!(app.agent_write_grant.is_none());
        });
    }
}

/// Not sent, answered for good, and nothing of it is left to stop the next.
fn ends_unsent(cx: &mut TestAppContext, way: &str) {
    let mut desk = Desk::open(cx);
    let home = desk.tab.profile.clone();
    let mut other = home.clone();
    other.id = sqlly_core::ConnectionId::new();
    {
        let id = desk.propose(DELETE);
        desk.tab.with(|app, _| {
            app.active_profile = Some(home.clone());
            asks_first(app);
        });
        match way {
            "no connection" => {
                desk.tab.with(|app, _| {
                    app.active_profile = Some(other.clone());
                    app.late_sign_ins = Some(Vec::new());
                });
                desk.approve(id, DELETE);
                end_sign_in(&mut desk.tab, Some(EXPIRED));
            }
            "sign-in" => {
                desk.approve(id, DELETE);
                desk.tab.with(|app, cx| {
                    app.late_sign_ins = Some(Vec::new());
                    app.confirm_mutation(cx);
                });
                end_sign_in(&mut desk.tab, Some(EXPIRED));
            }
            _ => {
                desk.approve(id, DELETE);
                desk.tab.with(|app, cx| {
                    assert!(app.pending.mutation_review.is_some());
                    match way {
                        "declined" => app.cancel_mutation(cx),
                        _ => app.close_tab(app.active_tab, cx),
                    }
                });
            }
        }
        settle(&mut desk.tab);
        desk.tab.with(|app, cx| {
            app.late_sign_ins = None;
            app.tend_agent_writes(cx);
        });
        assert_eq!(desk.status(id).0, ProposalStatus::Rejected, "{way}");
        desk.approve(id, DELETE);
        assert_eq!(desk.sent(DELETE), 0, "{way}");
        desk.tab.with(|app, _| {
            assert!(app.mcp_pending_write.is_none(), "{way}");
            assert!(app.agent_write_grant.is_none(), "{way}");
            assert!(app.pending.mutation_review.is_none(), "{way}");
        });
    }
}

#[gpui::test]
fn a_declined_change_has_ended(cx: &mut TestAppContext) {
    ends_unsent(cx, "declined");
}

#[gpui::test]
fn a_change_whose_tab_is_closed_has_ended(cx: &mut TestAppContext) {
    ends_unsent(cx, "tab closed");
}

#[gpui::test]
fn a_change_without_a_connection_has_ended(cx: &mut TestAppContext) {
    ends_unsent(cx, "no connection");
}

#[gpui::test]
fn a_change_without_a_sign_in_has_ended(cx: &mut TestAppContext) {
    ends_unsent(cx, "sign-in");
}

#[cfg(unix)]
#[gpui::test]
fn nothing_is_sent_without_a_claim(cx: &mut TestAppContext) {
    use std::os::unix::fs::PermissionsExt;
    let mut desk = Desk::open(cx);
    let id = desk.propose(UPDATE);
    let folder = desk.files.path();
    let mode = |mode| std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(mode));
    mode(0o500).unwrap();
    desk.approve(id, UPDATE);
    let said = desk.tab.status();
    mode(0o700).unwrap();
    assert_eq!(desk.sent(UPDATE), 0);
    assert!(said.contains("did not send the change"), "{said}");
    desk.tab
        .with(|app, _| assert!(app.mcp_pending_write.is_none()));
    // Not by itself, but the person can approve it again.
    desk.session();
    desk.poll_now();
    assert_eq!(desk.sent(UPDATE), 0);
    desk.approve(id, UPDATE);
    assert_eq!(desk.sent(UPDATE), 1);
}

#[gpui::test]
fn an_agent_hears_how_its_change_ended(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let failed = "failed: no such table. This change, or part of it, may have been applied.";
    for (way, status, note) in [
        ("worked", ProposalStatus::Executed, ""),
        ("failed", ProposalStatus::Executed, failed),
        ("lost", ProposalStatus::Opened, proposals::WRITE_UNKNOWN),
    ] {
        let id = desk.propose(UPDATE);
        desk.approve(id, UPDATE);
        // For as long as it runs, and also if SQLly stops now.
        let started = (ProposalStatus::Opened, proposals::WRITE_STARTED.to_string());
        assert_eq!(desk.status(id), started, "{way}");
        assert!(desk.list().is_empty(), "{way}");
        proposals::sweep_expired_in(
            &desk.files.path(),
            chrono::Utc::now() + chrono::Duration::hours(2),
        );
        assert_eq!(desk.status(id), started, "{way}: a long run");
        match way {
            "worked" => desk.tab.server.finish(),
            "failed" => desk.tab.server.fail("no such table"),
            _ => desk.tab.server.running.lock().unwrap().clear(),
        }
        settle(&mut desk.tab);
        for _ in 0..3 {
            desk.tab.with(|app, cx| app.tend_agent_writes(cx));
        }
        assert_eq!(desk.status(id), (status, note.to_string()), "{way}");
        desk.tab
            .with(|app, _| assert!(app.mcp_pending_write.is_none(), "{way}"));
    }
}

/// However the one before it ends, the next change gets its turn.
#[gpui::test]
fn a_change_that_waits_gets_its_turn(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    desk.session();
    let shop = desk.tab.profile.clone();
    for way in ["cancelled", "tab closed", "lost", "disconnected"] {
        let first = desk.propose("UPDATE a SET x = 1 WHERE y = 1");
        desk.poll_now();
        let second = desk.propose(UPDATE);
        desk.poll_now();
        assert_eq!(desk.sent(UPDATE), 0, "{way}: waits");
        assert_eq!(desk.status(second).0, ProposalStatus::Pending);
        desk.tab.with(|app, cx| match way {
            "cancelled" => app.cancel_query_no_window(cx),
            "tab closed" => app.close_tab(app.active_tab, cx),
            "disconnected" => app.disconnect_profile(shop.id.0, cx),
            _ => {}
        });
        desk.tab.server.running.lock().unwrap().clear();
        settle(&mut desk.tab);
        for _ in 0..3 {
            desk.tab.with(|app, cx| app.tend_agent_writes(cx));
        }
        assert_ne!(desk.status(first).1, proposals::WRITE_STARTED, "{way}");
        let home = shop.clone();
        desk.tab.with(|app, _| app.active_profile = Some(home));
        desk.poll_now();
        assert_eq!(desk.sent(UPDATE), 1, "{way}");
        desk.finish();
        assert_eq!(desk.status(second).0, ProposalStatus::Executed, "{way}");
        desk.tab.server.log.lock().unwrap().clear();
    }
}

#[gpui::test]
fn a_change_that_expires_while_it_waits_was_not_sent(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    desk.session();
    let first = desk.propose("UPDATE a SET x = 1 WHERE y = 1");
    desk.poll_now();
    let second = desk.propose(UPDATE);
    let declined = desk.propose("UPDATE c SET x = 1 WHERE y = 1");
    let old = desk.list();
    let folder = desk.files.path();
    let no = Some("no".to_string());
    proposals::update_status_in(&folder, declined, ProposalStatus::Rejected, no).unwrap();
    proposals::sweep_expired_in(&folder, chrono::Utc::now() + chrono::Duration::minutes(11));
    let (status, note) = desk.status(second);
    assert_eq!(status, ProposalStatus::Expired);
    assert!(note.contains("did not send"), "{note}");
    desk.finish();
    assert_eq!(desk.status(first).0, ProposalStatus::Executed);
    desk.poll(old);
    assert_eq!(executed(&desk.tab.server).len(), 1);
}

/// It may have been sent by the app that ran then.
#[gpui::test]
fn a_change_from_before_this_app_started_needs_a_click(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    desk.session();
    let id = desk.propose(UPDATE);
    let mut old = desk.list().remove(0);
    old.created_at = (chrono::Utc::now() - chrono::Duration::hours(3)).to_rfc3339();
    proposals::write_proposal_in(&desk.files.path(), &old).unwrap();
    desk.poll_now();
    assert_eq!(desk.sent(UPDATE), 0);
    desk.approve(id, UPDATE);
    assert_eq!(desk.sent(UPDATE), 1);
}

/// The person's own runs in the agent's tab are not the agent's.
#[gpui::test]
fn a_run_of_the_person_in_that_tab_is_their_own(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let id = desk.propose(UPDATE);
    desk.approve(id, UPDATE);
    desk.finish();
    let own = |desk: &mut Desk<'_>, sql: &str| {
        desk.tab.with(|app, cx| {
            let editor = app.tabs[app.active_tab].editor.clone();
            editor.update(cx, |editor, cx| editor.set_text(sql, cx));
            app.execute_query(app.active_tab, cx);
        });
        settle(&mut desk.tab);
    };
    own(&mut desk, "SELECT 7");
    assert_eq!(desk.sent("SELECT 7"), 1, "not blocked by the used claim");
    desk.finish();

    let id = desk.propose(DELETE);
    desk.approve(id, DELETE);
    own(&mut desk, "SELECT 8");
    desk.finish();
    assert_eq!(desk.sent("SELECT 8"), 1);
    let unknown = proposals::WRITE_UNKNOWN.to_string();
    assert_eq!(desk.status(id), (ProposalStatus::Opened, unknown));
}

impl Desk<'_> {
    fn waits_to_connect(&mut self) -> usize {
        super::late_sign_in::waiting(&mut self.tab)
    }

    fn tabs(&mut self) -> usize {
        self.tab.with(|app, _| app.tabs.len())
    }

    /// How often the audit log says that this one was approved.
    fn approvals(&self, id: uuid::Uuid) -> usize {
        use sqlly_services::mcp::audit::{AuditApproval, read_recent_in};
        let log = read_recent_in(&self.files.audit(), 1000).unwrap();
        log.iter()
            .filter(|entry| entry.proposal_id == Some(id))
            .filter(|entry| entry.approval == Some(AuditApproval::Approved))
            .count()
    }

    /// Five changes in a session, and the window on another server.
    fn five_elsewhere(&mut self) -> Vec<(uuid::Uuid, String)> {
        self.session();
        let mut other = self.tab.profile.clone();
        other.id = sqlly_core::ConnectionId::new();
        self.tab.with(|app, _| {
            app.active_profile = Some(other);
            app.late_sign_ins = Some(Vec::new());
        });
        self.five()
    }

    fn five(&mut self) -> Vec<(uuid::Uuid, String)> {
        let texts = (1..=5).map(|n| format!("UPDATE t{n} SET a = 1 WHERE id = 2"));
        texts.map(|sql| (self.propose(&sql), sql)).collect()
    }
}

/// A relay or an Entra sign-in can take many polls.
#[gpui::test]
fn five_changes_that_wait_for_their_connection_are_sent_once_each(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let five = desk.five_elsewhere();
    let tabs = desk.tabs();
    for _ in 0..4 {
        desk.poll_now();
        assert_eq!(desk.waits_to_connect(), 1, "one connects, the others wait");
        assert_eq!(desk.tabs(), tabs);
    }
    for _ in 0..8 {
        while desk.waits_to_connect() > 0 {
            end_sign_in(&mut desk.tab, None);
        }
        desk.finish();
        desk.poll_now();
    }
    // Connecting looks at the server too.
    let mut sent = executed(&desk.tab.server);
    sent.retain(|sent| sent.contains("UPDATE"));
    let texts: Vec<_> = five
        .iter()
        .map(|(_, sql)| format!("execute {sql}"))
        .collect();
    assert_eq!(sent, texts, "once each and in order");
    assert_eq!(desk.tabs(), tabs + 5);
    for (id, sql) in five {
        assert_eq!(desk.status(id).0, ProposalStatus::Executed, "{sql}");
        assert_eq!(desk.approvals(id), 1, "{sql}");
    }
}

#[gpui::test]
fn five_changes_whose_connection_fails_are_answered_and_not_sent(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let five = desk.five_elsewhere();
    let tabs = desk.tabs();
    for _ in 0..8 {
        desk.poll_now();
        desk.poll_now();
        assert!(desk.waits_to_connect() <= 1);
        if desk.waits_to_connect() > 0 {
            end_sign_in(&mut desk.tab, Some(EXPIRED));
        }
        desk.tab.with(|app, cx| app.tend_agent_writes(cx));
    }
    assert!(executed(&desk.tab.server).is_empty());
    assert_eq!(desk.tabs(), tabs);
    for (id, sql) in five {
        let (status, note) = desk.status(id);
        assert_eq!(status, ProposalStatus::Rejected, "{sql}");
        assert!(note.contains("not sent"), "{note}");
        assert_eq!(desk.approvals(id), 0, "{sql}");
    }
}

/// However often the folder is read.
#[gpui::test]
fn five_changes_that_ask_open_one_question_and_one_tab(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    desk.session();
    desk.tab.with(|app, _| asks_first(app));
    let five = desk.five();
    let tabs = desk.tabs();
    for (count, (id, sql)) in five.iter().enumerate() {
        for _ in 0..4 {
            desk.poll_now();
        }
        assert_eq!(desk.tabs(), tabs + count + 1, "{sql}");
        assert_eq!(desk.approvals(*id), 1, "{sql}");
        desk.tab.with(|app, cx| {
            let review = app.pending.mutation_review.as_ref().expect("a question");
            assert_eq!(review.sql, *sql);
            app.confirm_mutation(cx);
        });
        settle(&mut desk.tab);
        desk.finish();
    }
    for (id, sql) in five {
        assert_eq!(desk.sent(&sql), 1);
        assert_eq!(desk.approvals(id), 1, "{sql}");
        assert_eq!(desk.status(id).0, ProposalStatus::Executed, "{sql}");
    }
}

/// Two runs of one proposal reach the sending step, each with its question
/// answered. One window has only one of them, so the other is in a second.
#[gpui::test]
fn of_two_confirmed_runs_of_one_change_only_one_sends(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    desk.tab.with(|app, _| asks_first(app));
    let id = desk.propose(DELETE);
    let server = desk.tab.server.clone();
    let shop = desk
        .tab
        .with(|app, _| app.active_profile.clone().expect("connected"));
    let second = desk.tab.cx.update(|window, cx| {
        cx.new(|cx| {
            let mut services = sqlly_services::remote::unavailable_services("test");
            services.queries = server;
            let mut app = AppView::new(services.clone(), window, cx);
            app.service_router = crate::service_router::ServiceRouter::new(services);
            app.active_profile = Some(shop.clone());
            app
        })
    });
    let first = desk.tab.app.clone();
    desk.tab.cx.update(|_, cx| {
        for app in [&first, &second] {
            app.update(cx, |app, cx| {
                app.execute_mcp_write_proposal(shop.clone(), DELETE.into(), id, None, cx);
                assert!(app.pending.mutation_review.is_some());
            });
        }
        for app in [&first, &second] {
            app.update(cx, |app, cx| app.confirm_mutation(cx));
        }
    });
    let said = desk
        .tab
        .cx
        .update(|_, cx| second.read(cx).status_message.to_string());
    settle(&mut desk.tab);
    desk.finish();
    assert_eq!(desk.sent(DELETE), 1);
    assert!(said.contains("already handled"), "{said}");
    assert_eq!(desk.status(id).0, ProposalStatus::Executed);
    desk.tab.cx.update(|_, cx| {
        let app = second.read(cx);
        assert!(app.mcp_pending_write.is_none() && app.pending.mutation_review.is_none());
    });
}

/// Whatever the editor makes of its text, it is the approved change.
#[gpui::test]
fn a_change_is_claimed_also_with_other_spaces_around_it(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    for asks in [false, true] {
        let sql = format!("\n  {DELETE} ;\n\n");
        let id = desk.propose(&sql);
        desk.tab.with(|app, _| {
            if asks {
                asks_first(app);
            }
        });
        desk.approve(id, &sql);
        if asks {
            desk.tab.with(|app, cx| app.confirm_mutation(cx));
            settle(&mut desk.tab);
        }
        assert_eq!(desk.status(id).1, proposals::WRITE_STARTED, "{asks}");
        desk.finish();
        assert_eq!(desk.status(id).0, ProposalStatus::Executed, "{asks}");
    }
}

/// The question about the agent's change is gone, and the person runs their
/// own in that tab.
#[gpui::test]
fn a_question_of_the_person_is_not_about_the_agents_change(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    desk.tab.with(|app, _| asks_first(app));
    let id = desk.propose(DELETE);
    desk.approve(id, DELETE);
    let own = "DELETE FROM own WHERE id = 3";
    desk.tab.with(|app, cx| {
        app.pending.mutation_review = None;
        app.agent_write_grant = None;
        let editor = app.tabs[app.active_tab].editor.clone();
        editor.update(cx, |editor, cx| editor.set_text(own, cx));
        app.execute_query(app.active_tab, cx);
        assert!(app.pending.mutation_review.is_some());
        app.confirm_mutation(cx);
    });
    settle(&mut desk.tab);
    desk.finish();
    assert_eq!(executed(&desk.tab.server), [format!("execute {own}")]);
    assert_eq!(desk.status(id).0, ProposalStatus::Rejected);
}

/// Nobody can confirm it any more, and it does not hold back the next one.
#[gpui::test]
fn a_change_that_expires_while_it_asks_or_connects_makes_room(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let home = desk.tab.profile.clone();
    let mut other = home.clone();
    other.id = sqlly_core::ConnectionId::new();
    for connects in [false, true] {
        let id = desk.propose(DELETE);
        desk.tab.with(|app, _| {
            asks_first(app);
            if connects {
                app.active_profile = Some(other.clone());
                app.late_sign_ins = Some(Vec::new());
            }
        });
        desk.approve(id, DELETE);
        let folder = desk.files.path();
        proposals::sweep_expired_in(&folder, chrono::Utc::now() + chrono::Duration::minutes(11));
        desk.tab.with(|app, cx| {
            app.tend_agent_writes(cx);
            assert!(app.mcp_pending_write.is_none(), "{connects}");
            assert!(app.pending.mutation_review.is_none(), "{connects}");
        });
        while connects && desk.waits_to_connect() > 0 {
            end_sign_in(&mut desk.tab, None);
        }
        settle(&mut desk.tab);
        assert_eq!(desk.sent(DELETE), 0, "{connects}");
        assert_eq!(desk.status(id).0, ProposalStatus::Expired, "{connects}");
    }
}

/// How a run fails decides what the agent reads: only the database's own
/// answer is a failure, and without proof it is never told to send again.
#[gpui::test]
fn an_agent_hears_whether_a_failed_change_may_have_been_applied(cx: &mut TestAppContext) {
    use sqlly_services::RunFailure;
    let mut desk = Desk::open(cx);
    let error = "Violation of UNIQUE KEY constraint 'UQ_people'. Cannot insert duplicate key in object 'dbo.people'. The duplicate key value is (zebrafinch-tok-1).";
    for (failure, status, begins) in [
        (
            Some(RunFailure::Answered),
            ProposalStatus::Executed,
            "failed: Violation",
        ),
        (
            Some(RunFailure::NotSent),
            ProposalStatus::Rejected,
            "SQLly did not send the change. Violation",
        ),
        (
            Some(RunFailure::Unknown),
            ProposalStatus::Opened,
            proposals::WRITE_UNKNOWN,
        ),
        // From another machine, or only a text.
        (None, ProposalStatus::Opened, proposals::WRITE_UNKNOWN),
    ] {
        let id = desk.propose(UPDATE);
        desk.approve(id, UPDATE);
        desk.tab.server.fail_as(failure, error);
        settle(&mut desk.tab);
        let (ended, note) = desk.status(id);
        assert_eq!(ended, status, "{failure:?}: {note}");
        assert!(note.starts_with(begins), "{failure:?}: {note}");
        assert!(note.contains("UQ_people"), "{failure:?}: {note}");
        assert!(!note.contains("zebrafinch"), "{failure:?}: {note}");
        desk.tab
            .with(|app, _| assert!(app.mcp_pending_write.is_none()));
        let sent = desk.sent(UPDATE);
        desk.approve(id, UPDATE);
        assert_eq!(desk.sent(UPDATE), sent, "{failure:?}: sent once");
    }
}

/// A stop can end in an error of the database, which says nothing about what
/// was applied before it.
#[gpui::test]
fn a_stopped_change_that_ends_in_an_error_is_not_a_failure(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let id = desk.propose(UPDATE);
    desk.approve(id, UPDATE);
    desk.tab.with(|app, cx| {
        assert!(app.cancel_tab_query(app.active_tab, cx));
    });
    desk.tab
        .server
        .fail("canceling statement due to user request");
    settle(&mut desk.tab);
    let (status, note) = desk.status(id);
    assert_eq!(status, ProposalStatus::Opened, "{note}");
    assert!(note.starts_with(proposals::WRITE_UNKNOWN), "{note}");
    assert!(note.contains("user request"), "{note}");
}

/// An error can come after rows were changed: by the statement before it, by a
/// trigger, or in a table without transactions.
#[gpui::test]
fn an_agent_hears_that_part_of_a_failed_change_may_be_applied(cx: &mut TestAppContext) {
    use sqlly_core::DatabaseType::{AzureSqlDatabase, MariaDb, MySql, Postgres, SqlServer, Sqlite};
    let any = "This change, or part of it, may have been applied.";
    let earlier = "Earlier statements of this change may have been applied.";
    let two = "UPDATE a SET x = 1 WHERE y = 1;\nUPDATE b SET x = 1 WHERE y = 1";
    let checks = "UPDATE a SET x = 1 WHERE y = 1 IF @@ROWCOUNT <> 1 RAISERROR('rows', 16, 1)";
    let mut desk = Desk::open(cx);
    for (engine, sql, says) in [
        (SqlServer, UPDATE, any),
        (SqlServer, checks, any),
        (AzureSqlDatabase, UPDATE, any),
        (MySql, UPDATE, any),
        (MariaDb, two, any),
        (Postgres, UPDATE, ""),
        (Postgres, two, earlier),
        (Postgres, "CALL move_people()", earlier),
        (Sqlite, UPDATE, ""),
    ] {
        let mut profile = desk.tab.profile.clone();
        profile.database_type = engine;
        ConnectionStore::global().change_in_memory(profile.id.0, Some(profile.clone()));
        desk.tab.with(|app, _| app.active_profile = Some(profile));
        let id = desk.propose(sql);
        desk.approve(id, sql);
        desk.tab.server.fail("no such table");
        settle(&mut desk.tab);
        let (status, note) = desk.status(id);
        assert_eq!(status, ProposalStatus::Executed, "{engine:?} {sql}: {note}");
        let rest = note.strip_prefix("failed: no such table").expect(&note);
        assert_eq!(rest.is_empty(), says.is_empty(), "{engine:?} {sql}: {note}");
        assert!(rest.contains(says), "{engine:?} {sql}: {note}");
    }
}

#[gpui::test]
fn an_agent_hears_that_a_change_is_not_committed(cx: &mut TestAppContext) {
    for (way, says) in [
        ("commits by itself", None),
        ("manual", Some("still has to commit")),
        ("left open", Some("still has to commit")),
        ("rolls back", Some("set to roll back")),
    ] {
        let mut desk = Desk::open(cx);
        desk.tab.with(|app, _| {
            asks_first(app);
            let profile = app.active_profile.as_mut().unwrap();
            profile.auto_wrap_rollback = way == "rolls back";
        });
        let profile = desk.tab.with(|app, _| app.active_profile.clone());
        ConnectionStore::global().change_in_memory(desk.tab.profile.id.0, profile);
        let left_open = &desk.tab.server.leaves_open;
        left_open.store(way == "left open", std::sync::atomic::Ordering::SeqCst);
        let id = desk.propose(DELETE);
        desk.approve(id, DELETE);
        desk.tab.with(|app, cx| {
            if way == "manual" {
                let at = app.active_tab;
                app.tabs[at].transaction_mode = crate::tabs::TransactionMode::Manual;
            }
            app.confirm_mutation(cx);
        });
        settle(&mut desk.tab);
        assert_eq!(desk.sent(DELETE), 1, "{way}");
        desk.finish();
        let (status, note) = desk.status(id);
        assert_eq!(status, ProposalStatus::Executed, "{way}: {note}");
        let open = ["manual", "left open"].contains(&way);
        assert_eq!(note.contains("commit"), open, "{way}: {note}");
        assert_eq!(
            note.contains("roll back"),
            way == "rolls back",
            "{way}: {note}"
        );
        assert!(says.is_none_or(|says| note.contains(says)), "{way}: {note}");
    }
}

impl Desk<'_> {
    /// Where `sql` was sent, each time.
    fn targets(&self, sql: &str) -> Vec<(uuid::Uuid, Option<String>)> {
        let sent = self.tab.server.sent_to.lock().unwrap();
        let sent = sent.iter().filter(|(text, ..)| text == sql);
        sent.map(|(_, id, database)| (*id, database.clone()))
            .collect()
    }

    fn active(&mut self, profile: &ConnectionProfile) {
        let profile = profile.clone();
        self.tab.with(|app, _| app.active_profile = Some(profile));
    }

    /// What can happen in another tab while the question is open.
    fn meanwhile(&mut self, what: &str, on: &ConnectionProfile) {
        match what {
            "a run of the person" => self.tab.with(|app, cx| {
                let editor = app.tabs[0].editor.clone();
                editor.update(cx, |editor, cx| editor.set_text("SELECT 5", cx));
                app.execute_query(0, cx);
            }),
            "a result for the agent" => {
                let kind = ProposalKind::Results;
                let read = new_proposal(kind, on.id.0, None, Some("SELECT 5".into()));
                proposals::write_proposal_in(&self.files.path(), &read).unwrap();
                let on = on.clone();
                self.tab
                    .with(|app, cx| app.present_mcp_result(on, read, cx));
            }
            _ => return,
        }
        settle(&mut self.tab);
        assert_eq!(self.targets("SELECT 5").len(), 1, "{what}");
        self.finish();
        self.tab.server.sent_to.lock().unwrap().clear();
    }
}

const MEANWHILE: [&str; 3] = ["nothing", "a run of the person", "a result for the agent"];

/// Another connection, and another database on the same one.
fn elsewhere_from(shop: &ConnectionProfile) -> [ConnectionProfile; 2] {
    let mut other = shop.clone();
    other.id = sqlly_core::ConnectionId::new();
    other.name = "Other".into();
    ConnectionStore::global().change_in_memory(other.id.0, Some(other.clone()));
    [other, database("hr", shop)]
}

#[gpui::test]
fn a_confirmed_change_is_sent_only_where_it_was_approved_for(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    desk.tab.with(|app, _| asks_first(app));
    let shop = desk.tab.with(|app, _| app.active_profile.clone().unwrap());
    let mut wrong = Vec::new();
    for active in elsewhere_from(&shop) {
        for what in MEANWHILE {
            desk.active(&shop);
            let id = desk.propose(DELETE);
            desk.approve(id, DELETE);
            desk.active(&active);
            desk.meanwhile(what, &active);
            desk.tab.with(|app, cx| app.confirm_mutation(cx));
            settle(&mut desk.tab);
            let sent = desk.targets(DELETE);
            desk.finish();
            desk.tab.server.sent_to.lock().unwrap().clear();
            let (status, note) = desk.status(id);
            let (open, waits) = desk.tab.with(|app, _| {
                let open = app.pending.mutation_review.take().is_some();
                (open, app.mcp_pending_write.take().is_some())
            });
            if !sent.is_empty()
                || status != ProposalStatus::Rejected
                || !note.contains("did not send")
                || open
                || waits
            {
                let on = (&active.name, &active.database);
                wrong.push(format!(
                    "{on:?}, {what}: {sent:?} {status:?} {note} {open} {waits}"
                ));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Whatever happens in other tabs, the change goes where it was approved for.
#[gpui::test]
fn a_run_in_another_tab_leaves_the_approval_alone(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    desk.tab.with(|app, _| asks_first(app));
    let shop = desk.tab.with(|app, _| app.active_profile.clone().unwrap());
    for what in MEANWHILE {
        let id = desk.propose(DELETE);
        desk.approve(id, DELETE);
        desk.meanwhile(what, &shop);
        desk.tab.with(|app, cx| app.confirm_mutation(cx));
        settle(&mut desk.tab);
        assert_eq!(
            desk.targets(DELETE),
            [(shop.id.0, shop.database.clone())],
            "{what}"
        );
        desk.finish();
        desk.tab.server.sent_to.lock().unwrap().clear();
        assert_eq!(desk.status(id).0, ProposalStatus::Executed, "{what}");
    }
}

#[gpui::test]
fn two_changes_for_two_connections_go_each_to_its_own(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    desk.tab.with(|app, _| asks_first(app));
    desk.session();
    let shop = desk.tab.with(|app, _| app.active_profile.clone().unwrap());
    let [other, _] = elsewhere_from(&shop);
    let now = chrono::Utc::now();
    proposals::grant_session_in(&desk.files.path(), other.id.0, None, 30, now).unwrap();
    let first = desk.propose(DELETE);
    let there = "DELETE FROM there WHERE id = 1";
    let second = new_proposal(ProposalKind::Write, other.id.0, None, Some(there.into()));
    proposals::write_proposal_in(&desk.files.path(), &second).unwrap();
    let poll = |desk: &mut Desk<'_>| {
        let list = proposals::list_pending_in(&desk.files.path()).unwrap();
        desk.poll(list);
    };
    let confirm = |desk: &mut Desk<'_>| {
        desk.tab.with(|app, cx| {
            if app.pending.mutation_review.is_some() {
                app.confirm_mutation(cx);
            }
        });
        settle(&mut desk.tab);
        desk.finish();
    };
    poll(&mut desk);
    poll(&mut desk);
    assert_eq!(desk.status(second.id).0, ProposalStatus::Pending, "waits");
    confirm(&mut desk);
    desk.active(&other);
    poll(&mut desk);
    confirm(&mut desk);
    assert_eq!(desk.targets(DELETE), [(shop.id.0, shop.database.clone())]);
    assert_eq!(desk.targets(there), [(other.id.0, other.database.clone())]);
    assert_eq!(desk.status(first).0, ProposalStatus::Executed);
    assert_eq!(desk.status(second.id).0, ProposalStatus::Executed);
}

/// The same for a change that the AI panel proposes.
#[gpui::test]
fn a_change_of_the_ai_panel_is_sent_only_where_it_was_proposed(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    desk.tab.with(|app, _| asks_first(app));
    let shop = desk.tab.with(|app, _| app.active_profile.clone().unwrap());
    for active in [vec![shop.clone()], elsewhere_from(&shop).to_vec()].concat() {
        for what in MEANWHILE {
            desk.active(&shop);
            desk.tab.with(|app, cx| {
                let panel = app.ai_panel.clone();
                let shop = app.active_profile.clone().unwrap();
                panel.update(cx, |panel, cx| panel.retarget_profile(shop, cx));
                let event = crate::ai_panel::AiPanelEvent::ProposeWrite { sql: DELETE.into() };
                app.handle_ai_event(panel, &event, cx);
                assert!(app.pending.mutation_review.is_some());
            });
            desk.active(&active);
            desk.meanwhile(what, &active);
            desk.tab.with(|app, cx| app.confirm_mutation(cx));
            settle(&mut desk.tab);
            let sent = desk.targets(DELETE);
            desk.finish();
            desk.tab.server.sent_to.lock().unwrap().clear();
            let here = active.id == shop.id && active.database == shop.database;
            let expected = if here {
                vec![(shop.id.0, shop.database.clone())]
            } else {
                vec![]
            };
            assert_eq!(
                sent, expected,
                "{} {:?}, {what}",
                active.name, active.database
            );
            desk.tab
                .with(|app, _| assert!(app.pending.mutation_review.is_none(), "{what}"));
        }
    }
}

/// The saved connection can be changed while the question is open.
#[gpui::test]
fn a_confirmed_change_goes_only_to_the_server_it_was_approved_for(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    desk.tab.with(|app, _| asks_first(app));
    let shop = desk.tab.with(|app, _| app.active_profile.clone().unwrap());
    let mut moved = shop.clone();
    moved.server = "db2.example".into();
    let mut renamed = shop.clone();
    renamed.name = "Shop 2".into();
    renamed.runtime_entra_access_token = Some("renewed".into());
    // What the open connection becomes, and what is saved.
    for (what, active, saved, sent) in [
        ("connected again to the new server", &moved, &moved, 0),
        ("still connected to the old server", &shop, &moved, 0),
        ("renamed, with a renewed sign-in", &renamed, &renamed, 1),
    ] {
        ConnectionStore::global().change_in_memory(shop.id.0, Some(shop.clone()));
        desk.active(&shop);
        let id = desk.propose(DELETE);
        desk.approve(id, DELETE);
        ConnectionStore::global().change_in_memory(shop.id.0, Some(saved.clone()));
        desk.active(active);
        desk.tab.with(|app, cx| app.confirm_mutation(cx));
        settle(&mut desk.tab);
        assert_eq!(desk.targets(DELETE).len(), sent, "{what}");
        desk.finish();
        desk.tab.server.sent_to.lock().unwrap().clear();
        let ends = if sent == 1 {
            ProposalStatus::Executed
        } else {
            ProposalStatus::Rejected
        };
        assert_eq!(desk.status(id).0, ends, "{what}");
    }
}

impl Desk<'_> {
    fn poll_folder(&mut self) {
        let list = proposals::list_pending_in(&self.files.path()).unwrap();
        self.poll(list);
    }
}

#[gpui::test]
fn a_change_proposed_in_the_ai_panel_runs_once_after_its_approval(cx: &mut TestAppContext) {
    for (elsewhere, asks) in [(true, true), (true, false), (false, true), (false, false)] {
        proposed_in_the_panel_runs_once(cx, elsewhere, asks, false);
    }
}

// A window of its own each: an earlier one would send it instead of this one.
#[gpui::test]
fn a_change_proposed_in_the_ai_panel_runs_once_in_a_session(cx: &mut TestAppContext) {
    proposed_in_the_panel_runs_once(cx, false, false, true);
}

#[gpui::test]
fn a_change_proposed_in_the_ai_panel_runs_once_in_a_session_elsewhere(cx: &mut TestAppContext) {
    proposed_in_the_panel_runs_once(cx, true, false, true);
}

/// A change that an agent in the AI panel proposes over MCP is asked about
/// once, for its own connection, and runs once there.
fn proposed_in_the_panel_runs_once(
    cx: &mut TestAppContext,
    elsewhere: bool,
    asks: bool,
    session: bool,
) {
    let case = format!("elsewhere {elsewhere}, asks {asks}, session {session}");
    let mut desk = Desk::open(cx);
    if asks {
        desk.tab.with(|app, _| asks_first(app));
    }
    let shop = desk.tab.with(|app, _| app.active_profile.clone().unwrap());
    ConnectionStore::global().change_in_memory(shop.id.0, Some(shop.clone()));
    let [other, _] = elsewhere_from(&shop);
    let on = if elsewhere { &other } else { &shop };
    if session {
        let now = chrono::Utc::now();
        proposals::grant_session_in(&desk.files.path(), on.id.0, None, 30, now).unwrap();
    }
    let tabs = desk.tab.with(|app, _| app.tabs.len());
    let proposal = new_proposal(ProposalKind::Write, on.id.0, None, Some(DELETE.into()));
    proposals::write_proposal_in(&desk.files.path(), &proposal).unwrap();
    // What the panel shows meanwhile makes no difference.
    desk.tab.with(|app, cx| {
        app.ai_panel.update(cx, |panel, cx| {
            for event in crate::ai_panel::tool_uses().into_iter().flatten() {
                panel.show_cli_event(event, 5, cx);
            }
        });
    });
    settle(&mut desk.tab);
    desk.tab.with(|app, _| {
        assert_eq!(app.tabs.len(), tabs, "{case}");
        assert!(app.pending.mutation_review.is_none(), "{case}");
    });
    assert!(executed(&desk.tab.server).is_empty(), "{case}");
    assert!(desk.targets(DELETE).is_empty(), "{case}");

    desk.poll_folder();
    if !session {
        let asked = desk.tab.with(|app, cx| {
            let waits = app.pending_mcp_approval.take();
            let open = app.mcp_approval_modal.take();
            let mut asked: Vec<_> = waits.iter().map(|(proposal, _)| proposal.id).collect();
            asked.extend(open.map(|view| view.read(cx).proposal_id()));
            asked
        });
        assert_eq!(asked, [proposal.id], "{case}");
        assert!(desk.targets(DELETE).is_empty(), "{case}");
        desk.approve(proposal.id, DELETE);
    }
    desk.tab.with(|app, cx| {
        assert_eq!(app.pending.mutation_review.is_some(), asks, "{case}");
        if asks {
            app.confirm_mutation(cx);
        }
    });
    settle(&mut desk.tab);
    desk.finish();
    desk.poll_folder();
    assert_eq!(
        desk.targets(DELETE),
        [(on.id.0, on.database.clone())],
        "{case}"
    );
    assert_eq!(
        desk.status(proposal.id).0,
        ProposalStatus::Executed,
        "{case}"
    );
}

/// A saved tunnel is looked up when the statement is sent, so an edit of it
/// after the approval leads elsewhere.
#[gpui::test]
fn a_change_is_not_sent_through_an_edited_tunnel(cx: &mut TestAppContext) {
    for (panel, late) in [(false, false), (false, true), (true, false), (true, true)] {
        let mut desk = Desk::open(cx);
        let hop = |host: &str| sqlly_core::TransportChain {
            proxy: Some(sqlly_core::ProxyHop {
                kind: sqlly_core::ProxyKind::Socks5,
                host: host.into(),
                port: 1080,
                username: None,
                password: None,
            }),
            ..Default::default()
        };
        let mut tunnel = sqlly_core::TunnelProfile {
            id: uuid::Uuid::new_v4(),
            name: "bastion".into(),
            chain: hop("bastion.example"),
        };
        let store = ConnectionStore::global();
        store.upsert_tunnel_profile(tunnel.clone());
        let mut shop = desk.tab.profile.clone();
        shop.tunnel_profile = Some(tunnel.id);
        ConnectionStore::resolve_tunnel_profile(&mut shop).unwrap();
        store.change_in_memory(shop.id.0, Some(shop.clone()));
        desk.active(&shop);
        desk.tab.with(|app, _| asks_first(app));

        for edited in [false, true] {
            let id = (!panel).then(|| desk.propose(DELETE));
            match id {
                Some(id) => desk.approve(id, DELETE),
                None => desk.tab.with(|app, cx| {
                    let panel = app.ai_panel.clone();
                    let shop = app.active_profile.clone().unwrap();
                    panel.update(cx, |panel, cx| panel.retarget_profile(shop, cx));
                    let event = crate::ai_panel::AiPanelEvent::ProposeWrite { sql: DELETE.into() };
                    app.handle_ai_event(panel, &event, cx);
                }),
            }
            let edit = |tunnel: &mut sqlly_core::TunnelProfile| {
                tunnel.chain = hop("other.example");
                ConnectionStore::global().upsert_tunnel_profile(tunnel.clone());
            };
            if edited && !late {
                edit(&mut tunnel);
            }
            desk.tab.with(|app, cx| {
                app.late_sign_ins = late.then(Vec::new);
                app.confirm_mutation(cx);
            });
            if edited && late {
                edit(&mut tunnel);
            }
            if late {
                end_sign_in(&mut desk.tab, None);
                desk.tab.with(|app, _| app.late_sign_ins = None);
            }
            settle(&mut desk.tab);
            let case = format!("panel {panel}, late {late}, edited {edited}");
            assert_eq!(desk.targets(DELETE).len(), usize::from(!edited), "{case}");
            desk.finish();
            desk.tab.server.sent_to.lock().unwrap().clear();
            if let Some(id) = id {
                let ends = if edited {
                    ProposalStatus::Rejected
                } else {
                    ProposalStatus::Executed
                };
                assert_eq!(desk.status(id).0, ends, "{case}");
            }
        }
    }
}

/// The person has another database open than the one the change is for.
#[gpui::test]
fn a_change_for_another_database_says_which(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let shop = desk.tab.with(|app, _| app.active_profile.clone().unwrap());
    let id = desk.propose(DELETE);
    let mut proposal = proposals::read_proposal_in(&desk.files.path(), id)
        .unwrap()
        .unwrap();
    proposal.database = Some("sales".into());
    proposals::write_proposal_in(&desk.files.path(), &proposal).unwrap();
    desk.active(&database("hr", &shop));
    desk.approve(id, DELETE);
    assert!(desk.targets(DELETE).is_empty());
    let (status, note) = desk.status(id);
    assert_eq!(status, ProposalStatus::Rejected, "{note}");
    assert!(note.starts_with("SQLly did not send the change."), "{note}");
    assert!(note.contains("sales") && !note.contains("hr"), "{note}");
    let says = desk.tab.status();
    assert!(says.contains("sales") && says.contains("hr"), "{says}");
    let open = desk.tab.with(|app, _| app.active_profile.clone().unwrap());
    assert_eq!(open.database.as_deref(), Some("hr"), "stays open");
}

/// A relay connection is open only with a session for the way it takes now.
#[gpui::test]
fn a_relay_connection_without_its_session_has_to_connect(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let shop = desk.tab.with(|app, _| app.active_profile.clone().unwrap());
    let through = |device: &str| {
        let mut profile = shop.clone();
        profile.route = sqlly_core::ConnectionRoute::ViaRelay {
            relay_device_id: device.into(),
            pair_id: "pair".into(),
            relay_hint: None,
        };
        profile
    };
    let (first, second) = (through("a"), through("b"));
    desk.active(&first);
    desk.tab.with(|app, _| {
        assert!(!app.is_open_for(&first), "no session");
        let services = app.services.clone();
        app.service_router.install(&first, services.clone());
        assert!(app.is_open_for(&first));
        assert!(!app.is_open_for(&second));
        app.active_profile = Some(second.clone());
        assert!(!app.is_open_for(&second), "the session is another device's");
        app.service_router.install(&second, services);
        assert!(app.is_open_for(&second));
    });
}

/// Opening one connection for writing opens no other.
#[gpui::test]
fn a_run_goes_by_the_unlock_of_its_own_connection(cx: &mut TestAppContext) {
    use sqlly_intel::query::safety::{Instant, UnlockWindow, WriteUnlock};
    for own in [true, false] {
        let mut desk = Desk::open(cx);
        let mut shop = desk.tab.with(|app, _| app.active_profile.clone().unwrap());
        shop.block_all_but_select = true;
        ConnectionStore::global().change_in_memory(shop.id.0, Some(shop.clone()));
        let [other, _] = elsewhere_from(&shop);
        desk.active(&shop);
        let unlocked = if own { &shop } else { &other };
        let unlock = WriteUnlock::start(UnlockWindow::OneMinute, Instant::now());
        desk.tab.with(|app, cx| {
            app.read_only_unlocks
                .insert(unlocked.id.0.to_string(), unlock);
            app.late_sign_ins = Some(Vec::new());
            let editor = app.tabs[0].editor.clone();
            editor.update(cx, |editor, cx| editor.set_text("SELECT 5", cx));
            app.execute_query(0, cx);
        });
        desk.active(&other);
        end_sign_in(&mut desk.tab, None);
        assert_eq!(
            desk.targets("SELECT 5"),
            [(shop.id.0, shop.database.clone())]
        );
        let sent = desk.tab.server.select_only.lock().unwrap().clone();
        assert_eq!(sent, [!own], "own {own}");
    }
}
