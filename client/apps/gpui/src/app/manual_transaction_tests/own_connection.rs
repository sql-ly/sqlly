//! Whatever moves the window's connection, a statement goes where its tab says
//! or nowhere. And ordinary work is never refused.

use super::agent_tabs::{Desk, Pin, pin};
use super::late_sign_in::{EXPIRED, end_sign_in, waiting};
use super::notebook::{DELETE, Notebook, asks_first, settle};
use super::*;
use crate::cell_hydration::HydratePurpose;
use crate::connection::{ConnectionStore, TestStoreGuard};
use crate::notebook::doc_adapter::RunScope;
use crate::notebook::view::CellStatus;

mod ai_sql;

impl Desk<'_> {
    pub(super) fn agent_opens(&mut self, profile: &ConnectionProfile) {
        self.ask("open", profile);
    }

    fn type_in(&mut self, index: usize, sql: &str) {
        self.tab.with(|app, cx| {
            let editor = app.tabs[index].editor.clone();
            editor.update(cx, |editor, cx| editor.set_text(sql, cx));
        });
    }

    fn run_in(&mut self, index: usize, sql: &str) {
        self.type_in(index, sql);
        self.tab.with(|app, cx| app.execute_query(index, cx));
        settle(&mut self.tab);
    }

    fn sent(&self, sql: &str) -> Vec<Pin> {
        let sent = self.tab.server.sent_to.lock().unwrap();
        let of_sql = sent.iter().filter(|(text, ..)| text == sql);
        of_sql
            .map(|(_, id, database)| Some((*id, database.clone())))
            .collect()
    }

    /// Written for the place where the window is.
    fn panel_sends(&mut self, event: crate::ai_panel::AiPanelEvent) {
        self.tab.with(|app, cx| {
            let panel = app.ai_panel.clone();
            if let Some(window) = app.active_profile.clone() {
                panel.update(cx, |panel, cx| panel.retarget_profile(window, cx));
            }
            app.handle_ai_event(panel, &event, cx);
        });
        settle(&mut self.tab);
    }

    fn runs_suggestion(&mut self, sql: &str) {
        self.panel_sends(crate::ai_panel::AiPanelEvent::RunSql(sql.into()));
    }

    #[track_caller]
    fn is_sent_only_to(&mut self, sql: &str, place: &Pin) {
        let server = self.tab.server.clone();
        let arrived = |sent: &[(String, _, _)]| sent.iter().any(|(text, ..)| text == sql);
        self.tab.until(|_| arrived(&server.sent_to.lock().unwrap()));
        assert_eq!(self.sent(sql), std::slice::from_ref(place), "{sql}");
    }

    /// The text and how often it was changed.
    fn text_of(&mut self, index: usize) -> (String, u64) {
        self.tab.with(|app, cx| {
            let editor = app.tabs[index].editor.read(cx);
            (editor.text().to_string(), editor.content_revision())
        })
    }

    fn done(&mut self) {
        self.tab.server.finish();
        settle(&mut self.tab);
    }

    /// Runs `sql` in tab `index`, where it must go to `place` at once.
    #[track_caller]
    pub(super) fn goes(&mut self, index: usize, sql: &str, place: &Pin) {
        self.run_in(index, sql);
        let server = self.tab.server.clone();
        let arrived = |sent: &[(String, _, _)]| sent.iter().any(|(text, ..)| text == sql);
        self.tab.until(|_| arrived(&server.sent_to.lock().unwrap()));
        let sent = self.sent(sql);
        assert_eq!(
            sent,
            std::slice::from_ref(place),
            "{sql}: {}",
            self.tab.status()
        );
        self.done();
    }

    /// Runs `sql` in tab `index`, where it must not be sent, and the person
    /// reads why.
    #[track_caller]
    fn is_refused(&mut self, index: usize, sql: &str) {
        self.run_in(index, sql);
        assert_eq!(self.sent(sql), [] as [Pin; 0], "{sql}");
        self.nothing_was_run();
    }

    #[track_caller]
    fn nothing_was_run(&mut self) {
        let status = self.tab.status();
        assert!(status.starts_with("Nothing was run."), "{status}");
    }

    /// Runs `sql` in tab `index`, which belongs to `place`: it is connected
    /// there, and nothing is sent.
    #[track_caller]
    fn only_connects(&mut self, index: usize, sql: &str, place: &Pin) {
        self.run_in(index, sql);
        assert_eq!(self.sent(sql), [] as [Pin; 0], "{sql}");
        assert_eq!(&self.active(), place, "{sql}");
        self.says_run_again();
    }

    #[track_caller]
    fn says_run_again(&mut self) {
        // Taken out, so that it doesn't count for the next time.
        let said = self
            .tab
            .with(|app, _| std::mem::take(&mut app.said_in_corner));
        let said = said.last().expect("a note");
        assert!(said.ends_with("Press Run again to run it there."), "{said}");
    }

    fn nothing_was_changed(&mut self) {
        let status = self.tab.status();
        assert!(status.starts_with("Nothing was "), "{status}");
    }

    /// The first sign-in on its way ends, then any others. Later ones are not
    /// held back.
    fn signed_in(&mut self, error: Option<&'static str>) {
        self.tab.with(|app, cx| {
            let mut held = app.late_sign_ins.take().expect("held back");
            held.remove(0)(app, error, cx);
            for end in held {
                end(app, None, cx);
            }
        });
        settle(&mut self.tab);
    }

    /// A second tab, restored from the last session with this pin, behind the
    /// one in front.
    fn restored(&mut self, profile: &ConnectionProfile) -> usize {
        let place = target(profile);
        self.tab.with(|app, cx| {
            let front = app.active_tab;
            app.new_tab(cx, None);
            let index = app.active_tab;
            app.tabs[index].transaction_mode = crate::tabs::TransactionMode::Auto;
            app.tabs[index].connection_target = Some(place);
            app.tabs[index].restored_connection_inert = true;
            app.select_tab(front, cx);
            index
        })
    }

    fn third(&self) -> ConnectionProfile {
        let mut third = self.other.clone();
        third.id = sqlly_core::ConnectionId::new();
        third.name = "Prod".into();
        third.database = Some("stock".into());
        ConnectionStore::global().change_in_memory(third.id.0, Some(third.clone()));
        third
    }
}

fn target(profile: &ConnectionProfile) -> crate::tabs::TabConnectionTarget {
    crate::tabs::TabConnectionTarget {
        profile_id: profile.id.0,
        database: profile.database.clone(),
    }
}

#[gpui::test]
fn a_confirmed_change_never_goes_to_the_agents_connection(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let own = pin(&desk.tab.profile);
    let hr = database("hr", &desk.tab.profile);
    let places = [desk.other.clone(), hr];
    // A shown result also runs its own query, in the new tab.
    for (way, elsewhere) in ["open", "results"]
        .iter()
        .flat_map(|way| places.iter().map(move |place| (*way, place)))
    {
        desk.tab.with(|app, _| asks_first(app));
        desk.run_in(0, DELETE);
        desk.tab
            .with(|app, _| assert!(app.pending.mutation_review.is_some()));
        desk.ask(way, elsewhere);
        desk.tab.with(|app, cx| app.confirm_mutation(cx));
        settle(&mut desk.tab);
        assert_eq!(desk.sent(DELETE), [] as [Pin; 0]);
        desk.nothing_was_run();
        desk.tab
            .with(|app, _| assert!(app.pending.mutation_review.is_none()));
        desk.select(0);
        assert_eq!(desk.active(), own);
    }

    // Back in the tab it asks again, and then runs there.
    desk.tab.with(|app, _| asks_first(app));
    desk.run_in(0, DELETE);
    desk.tab.with(|app, cx| app.confirm_mutation(cx));
    settle(&mut desk.tab);
    assert_eq!(desk.sent(DELETE), [own]);
}

/// Edited rows wait in a question of their own.
#[gpui::test]
fn confirmed_row_edits_never_go_to_the_agents_connection(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let elsewhere = desk.other.clone();
    let own = pin(&desk.tab.profile);
    desk.goes(0, "SELECT a FROM t", &own);
    desk.tab.with(|app, cx| {
        asks_first(app);
        let results = app.tabs[0].results.clone();
        app.handle_save_staged_requested(
            results,
            Default::default(),
            String::new(),
            DELETE.into(),
            cx,
        );
        assert!(app.pending.staged_save.is_some());
    });
    desk.agent_opens(&elsewhere);
    desk.tab.with(|app, cx| {
        app.late_sign_ins = Some(Vec::new());
        app.confirm_staged_save(cx);
        assert!(app.pending.staged_save.is_none());
    });
    assert_eq!(waiting(&mut desk.tab), 0, "not even begun");
    desk.nothing_was_run();
}

/// The tab says `Shop`, the window is still on the agent's server.
#[gpui::test]
fn a_run_during_its_own_tabs_sign_in_is_not_kept(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let own = pin(&desk.tab.profile);
    let elsewhere = desk.other.clone();
    desk.agent_opens(&elsewhere);
    desk.tab.with(|app, _| app.late_sign_ins = Some(Vec::new()));
    desk.select(0);
    assert_eq!(waiting(&mut desk.tab), 1);

    desk.run_in(0, "SELECT a1");
    assert_eq!(desk.sent("SELECT a1"), [] as [Pin; 0]);
    assert!(!desk.tab.with(|app, _| app.tabs[0].can_cancel()));
    desk.signed_in(None);
    assert_eq!(desk.sent("SELECT a1"), [] as [Pin; 0]);
    desk.says_run_again();
    desk.goes(0, "SELECT a1", &own);
}

#[gpui::test]
fn the_second_run_goes_through_every_question(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let own = pin(&desk.tab.profile);
    desk.tab.with(|app, _| {
        let mut asks = app.active_profile.clone().unwrap();
        asks.confirm_data_changes = true;
        ConnectionStore::global().change_in_memory(asks.id.0, Some(asks));
    });
    let elsewhere = desk.other.clone();
    desk.agent_opens(&elsewhere);
    desk.tab.with(|app, _| app.late_sign_ins = Some(Vec::new()));
    desk.select(0);
    desk.run_in(0, DELETE);
    desk.signed_in(None);
    assert!(
        !desk
            .tab
            .with(|app, _| app.pending.mutation_review.is_some())
    );
    desk.run_in(0, DELETE);
    assert_eq!(desk.sent(DELETE), [] as [Pin; 0]);
    desk.tab.with(|app, cx| {
        assert!(app.pending.mutation_review.is_some());
        app.confirm_mutation(cx);
    });
    settle(&mut desk.tab);
    assert_eq!(desk.sent(DELETE), [own]);
}

#[gpui::test]
fn a_run_during_the_sign_in_then_stop_or_an_edit(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let own = pin(&desk.tab.profile);
    let elsewhere = desk.other.clone();
    for change in ["stop", "edit"] {
        desk.agent_opens(&elsewhere);
        desk.tab.with(|app, _| app.late_sign_ins = Some(Vec::new()));
        desk.select(0);
        desk.run_in(0, "SELECT a1");
        if change == "stop" {
            desk.tab.with(|app, cx| app.cancel_query_no_window(cx));
        } else {
            desk.type_in(0, DELETE);
        }
        desk.signed_in(None);
        for sql in ["SELECT a1", DELETE] {
            assert_eq!(desk.sent(sql), [] as [Pin; 0], "{change}");
        }
        assert_eq!(desk.active(), own, "{change}");
        assert!(
            !desk.tab.with(|app, _| app.tabs[0].can_cancel()),
            "{change}"
        );
        desk.says_run_again();
    }
    desk.goes(0, "SELECT a2", &own);
}

#[gpui::test]
fn after_a_failed_sign_in_nothing_runs_on_the_other_server(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let own = pin(&desk.tab.profile);
    let elsewhere = desk.other.clone();
    desk.agent_opens(&elsewhere);
    desk.tab.with(|app, _| app.late_sign_ins = Some(Vec::new()));
    desk.select(0);
    desk.run_in(0, "SELECT a1");
    desk.signed_in(Some(EXPIRED));
    assert_eq!(desk.sent("SELECT a1"), [] as [Pin; 0]);
    assert_eq!(desk.tab.status(), EXPIRED);
    assert!(!desk.tab.with(|app, _| app.tabs[0].can_cancel()));
    desk.is_refused(0, "SELECT a2");
    let status = desk.tab.status();
    assert!(status.contains("Shop / sales"), "{status}");
    assert!(status.contains("Live / orders"), "{status}");

    // Selected again, it signs in again.
    desk.select(1);
    desk.select(0);
    desk.goes(0, "SELECT a3", &own);
}

/// It names a connection of the last session that nobody has opened yet: Run
/// opens it, whatever an agent left the window on.
#[gpui::test]
fn a_restored_tab_does_not_run_on_the_agents_connection(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let prod = desk.third();
    let index = desk.restored(&prod);
    let elsewhere = desk.other.clone();
    desk.agent_opens(&elsewhere);
    desk.select(index);
    assert_eq!(desk.pin(index), pin(&prod));
    assert_eq!(desk.active(), pin(&elsewhere), "selecting never connects");
    desk.only_connects(index, "SELECT a0", &pin(&prod));
    desk.goes(index, "SELECT a1", &pin(&prod));
}

/// Without a connection there is nothing it could have been running on.
#[gpui::test]
fn a_restored_tab_in_front_of_no_connection(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let prod = desk.third();
    let elsewhere = desk.other.clone();
    desk.tab.with(|app, _| {
        app.active_profile = None;
        app.tabs[0].connection_target = Some(target(&prod));
        app.tabs[0].restored_connection_inert = true;
    });
    desk.agent_opens(&elsewhere);
    desk.select(0);
    assert_eq!(desk.active(), pin(&elsewhere), "selecting never connects");
    desk.only_connects(0, "SELECT a0", &pin(&prod));
    desk.goes(0, "SELECT a1", &pin(&prod));
}

/// With no agent about: a tab that says `Prod` never writes elsewhere. The
/// first Run only signs in there, the next one asks what it always asks.
#[gpui::test]
fn a_restored_tab_connects_when_it_runs(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let shop = desk.tab.profile.clone();
    let mut prod = desk.third();
    prod.confirm_data_changes = true;
    ConnectionStore::global().change_in_memory(prod.id.0, Some(prod.clone()));
    let index = desk.restored(&prod);
    desk.select(index);
    assert_eq!(desk.active(), pin(&shop), "selecting never connects");
    desk.tab.with(|app, _| app.late_sign_ins = Some(Vec::new()));
    desk.run_in(index, DELETE);
    assert_eq!(waiting(&mut desk.tab), 1);
    desk.signed_in(None);
    assert!(
        !desk
            .tab
            .with(|app, _| app.pending.mutation_review.is_some())
    );
    desk.says_run_again();
    desk.run_in(index, DELETE);
    assert_eq!(desk.sent(DELETE), [] as [Pin; 0]);
    desk.tab.with(|app, cx| {
        assert!(app.pending.mutation_review.is_some(), "Prod asks first");
        app.confirm_mutation(cx);
    });
    settle(&mut desk.tab);
    assert_eq!(desk.sent(DELETE), [pin(&prod)]);
    desk.done();
    desk.goes(index, "SELECT a1", &pin(&prod));
    desk.select(0);
    desk.goes(0, "SELECT a2", &pin(&shop));
    desk.select(index);
    desk.goes(index, "SELECT a3", &pin(&prod));
}

/// Its sign-in fails: nothing is sent, and the next Run tries again.
#[gpui::test]
fn a_restored_tab_that_cannot_sign_in(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let (shop, prod) = (desk.tab.profile.clone(), desk.third());
    for (step, chosen) in [&prod, &shop].into_iter().enumerate() {
        let index = desk.restored(&prod);
        desk.select(index);
        for _ in 0..2 {
            desk.tab.with(|app, _| app.late_sign_ins = Some(Vec::new()));
            desk.run_in(index, "SELECT a0");
            assert_eq!(waiting(&mut desk.tab), 1, "it tries");
            desk.signed_in(Some(EXPIRED));
            assert_eq!(desk.sent("SELECT a0"), [] as [Pin; 0]);
            assert_eq!(desk.tab.status(), EXPIRED);
        }
        // Or the person chooses one for it.
        if step == 1 {
            let picked = chosen.clone();
            desk.tab.with(|app, cx| app.connect_profile(picked, cx));
        } else {
            desk.only_connects(index, "SELECT a0", &pin(&prod));
        }
        for run in 0..2 {
            desk.goes(index, &format!("SELECT 'b{step}{run}'"), &pin(chosen));
        }
        desk.select(0);
    }
}

/// The text names `Shop / hr`. Whoever picks `Shop` gets there, not to the
/// database saved with it.
#[gpui::test]
fn picking_the_tabs_own_server_leads_to_its_own_database(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let hr = pin(&database("hr", &desk.tab.profile));
    let id = desk.tab.profile.id.0.to_string();
    desk.tab
        .with(|app, cx| app.switch_database("hr".into(), cx));
    let elsewhere = desk.other.clone();
    desk.agent_opens(&elsewhere);
    desk.tab.with(|app, _| app.late_sign_ins = Some(Vec::new()));
    desk.select(0);
    desk.signed_in(Some(EXPIRED));
    desk.is_refused(0, "SELECT a1");
    desk.tab.with(|app, cx| app.connect_profile_id(&id, cx));
    desk.goes(0, "SELECT a2", &hr);
}

/// Closed and reopened, it is like a restored one.
#[gpui::test]
fn a_reopened_tab_connects_when_it_runs(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let elsewhere = desk.other.clone();
    let own = pin(&desk.tab.profile);
    desk.tab.with(|app, cx| {
        app.new_tab(cx, Some("SELECT a0".into()));
        app.connect_profile(elsewhere.clone(), cx);
        app.close_tab(app.active_tab, cx);
        app.reopen_closed_tab(cx);
        app.tabs[app.active_tab].transaction_mode = crate::tabs::TransactionMode::Auto;
    });
    let index = desk.front();
    assert_eq!(desk.active(), own);
    let place = pin(&desk.other.clone());
    desk.only_connects(index, "SELECT a1", &place);
    desk.goes(index, "SELECT a1", &place);
}

/// The translator chose that connection, not the person.
#[gpui::test]
fn translated_text_does_not_connect_by_itself(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let mut kusto = desk.third();
    kusto.database_type = sqlly_core::DatabaseType::Kusto;
    ConnectionStore::global().change_in_memory(kusto.id.0, Some(kusto.clone()));
    let own = desk.active();
    let index = desk.tab.with(|app, cx| {
        app.new_tab(cx, None);
        app.bind_translated_tab_to_kusto(cx);
        app.active_tab
    });
    assert_eq!(desk.pin(index), pin(&kusto));
    desk.is_refused(index, "T | take 1");
    assert!(desk.tab.status().contains("Prod / stock"));
    assert_eq!(desk.active(), own);
}

/// The tab names the saved database, or none. Neither way it is refused.
#[gpui::test]
fn the_saved_database_named_or_not(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let own = pin(&desk.tab.profile);
    let mut unnamed = desk.tab.profile.clone();
    unnamed.database = None;
    let index = desk.restored(&unnamed);
    desk.select(index);
    desk.goes(index, "SELECT a1", &own);
    let shop = desk.tab.profile.clone();
    let index = desk.restored(&shop);
    desk.select(index);
    desk.tab
        .with(|app, _| app.active_profile.as_mut().unwrap().database = None);
    desk.only_connects(index, "SELECT a2", &own);
    desk.goes(index, "SELECT a2", &own);
}

/// The timer neither connects nor complains every second: it stops.
#[gpui::test]
fn auto_refresh_stops_quietly_on_another_connection(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let (own, prod) = (desk.active(), desk.third());
    let index = desk.restored(&prod);
    desk.select(index);
    desk.type_in(index, "SELECT a1");
    desk.tab.with(|app, cx| {
        app.set_active_auto_refresh(Some(1), cx);
        app.status_message = "as it was".into();
        let sql = "SELECT a1".to_string();
        let origin = crate::app::execute::ExecuteOrigin::AutoRefresh { sql };
        app.execute_query_with_origin(index, origin, cx);
    });
    settle(&mut desk.tab);
    assert_eq!(desk.sent("SELECT a1"), [] as [Pin; 0]);
    assert_eq!(desk.active(), own);
    assert_eq!(desk.tab.status(), "as it was");
    assert!(
        desk.tab
            .with(|app, _| app.tabs[index].auto_refresh_secs.is_none())
    );
}

/// The assistant brings the tab of an error to the front to correct it there.
#[gpui::test]
fn a_tab_brought_to_the_front_for_a_fix(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let own = pin(&desk.tab.profile);
    let elsewhere = desk.other.clone();
    desk.agent_opens(&elsewhere);
    desk.tab.with(|app, cx| app.activate_tab_for_ai_fix(0, cx));
    assert_eq!(desk.active(), own);
    desk.goes(0, "SELECT a1", &own);
}

/// While a question is open, its connection is changed in the settings.
#[gpui::test]
fn a_connection_edited_while_a_question_is_open(cx: &mut TestAppContext) {
    for change in ["name", "sign-in", "server", "login"] {
        let mut desk = Desk::open(&mut *cx);
        let own = pin(&desk.tab.profile);
        desk.tab.with(|app, _| asks_first(app));
        desk.run_in(0, DELETE);
        desk.tab.with(|app, cx| {
            assert!(app.pending.mutation_review.is_some());
            let mut saved = app.active_profile.clone().unwrap();
            match change {
                "name" => saved.name = "Shop (renamed)".into(),
                "sign-in" => saved.runtime_entra_access_token = Some("renewed".into()),
                "server" => saved.server = "elsewhere.example".into(),
                _ => {
                    let admin = ConnectionProfile::sql_login(
                        "x",
                        "x",
                        "admin",
                        SecretRef::empty_in_memory(),
                    );
                    saved.authentication = admin.authentication;
                }
            }
            ConnectionStore::global().change_in_memory(saved.id.0, Some(saved.clone()));
            app.adopt_saved_profile(saved, cx);
            app.confirm_mutation(cx);
        });
        settle(&mut desk.tab);
        if matches!(change, "name" | "sign-in") {
            assert_eq!(desk.sent(DELETE), [own], "{change}");
        } else {
            assert_eq!(desk.sent(DELETE), [] as [Pin; 0], "{change}");
            desk.nothing_was_run();
        }
    }
}

/// The status bar can be too narrow for it, so it is said in the corner too.
#[gpui::test]
fn a_refusal_is_also_said_in_the_corner(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let own = pin(&desk.tab.profile);
    let elsewhere = desk.other.clone();
    let said = |desk: &mut Desk| {
        desk.tab
            .with(|app, _| std::mem::take(&mut app.said_in_corner))
    };
    desk.goes(0, "SELECT a FROM t", &own);
    assert_eq!(said(&mut desk), [] as [String; 0]);
    desk.agent_opens(&elsewhere);
    desk.tab.with(|app, _| app.late_sign_ins = Some(Vec::new()));
    desk.select(0);
    desk.signed_in(Some(EXPIRED));
    desk.is_refused(0, "SELECT a1");
    assert_eq!(said(&mut desk), [desk.tab.status()]);
    assert!(!desk.edits_rows("save"));
    assert_eq!(said(&mut desk), [desk.tab.status()]);

    // A transaction that is open on another database.
    desk.select(1);
    desk.select(0);
    desk.tab.with(|app, cx| app.toggle_transaction_mode(0, cx));
    desk.goes(0, "UPDATE t SET a = 1 WHERE id = 1", &own);
    assert_eq!(said(&mut desk), [] as [String; 0]);
    desk.tab
        .with(|app, cx| app.switch_database("hr".into(), cx));
    desk.run_in(0, "SELECT a2");
    assert_eq!(desk.sent("SELECT a2"), [] as [Pin; 0]);
    assert_eq!(said(&mut desk), [desk.tab.status()]);
}

#[gpui::test]
fn a_restored_tab_on_the_same_server_takes_its_own_database(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let hr = database("hr", &desk.tab.profile);
    let index = desk.restored(&hr);
    desk.select(index);
    assert_eq!(desk.active(), pin(&desk.tab.profile.clone()));
    // An older error that has nothing to do with it.
    desk.tab
        .with(|app, _| app.status_level = StatusLevel::Error);
    desk.only_connects(index, "SELECT a1", &pin(&hr));
    desk.goes(index, "SELECT a1", &pin(&hr));
    let own = pin(&desk.tab.profile);
    desk.select(0);
    desk.goes(0, "SELECT a2", &own);
}

/// Another connection to the same server, database and login is the same
/// place; another login is not.
#[gpui::test]
fn a_restored_tab_through_another_connection_to_the_same_place(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let shop = desk.tab.profile.clone();
    let mut twin = shop.clone();
    twin.id = sqlly_core::ConnectionId::new();
    twin.name = "Shop again".into();
    let mut other_login = ConnectionProfile::sql_login(
        "Shop as admin",
        &shop.server,
        "admin",
        SecretRef::empty_in_memory(),
    );
    other_login.database = shop.database.clone();
    for profile in [&twin, &other_login] {
        ConnectionStore::global().change_in_memory(profile.id.0, Some(profile.clone()));
    }
    let (same, other) = (desk.restored(&twin), desk.restored(&other_login));
    desk.select(same);
    desk.goes(same, "SELECT a1", &pin(&shop));
    desk.select(other);
    desk.only_connects(other, "SELECT a2", &pin(&other_login));
    desk.goes(other, "SELECT a2", &pin(&other_login));
}

#[gpui::test]
fn a_restored_notebook_keeps_its_connection(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let prod = desk.third();
    let index = desk.tab.with(|app, cx| {
        let model = sqlly_services::notebook::NotebookDoc::empty("nb_restored", "Restored");
        let index = app.new_notebook_tab(model, None, cx);
        app.tabs[index].connection_target = Some(target(&prod));
        app.tabs[index].restored_connection_inert = true;
        index
    });
    let elsewhere = desk.other.clone();
    desk.agent_opens(&elsewhere);
    assert_eq!(desk.pin(index), pin(&prod));
    desk.select(index);
    assert_eq!(desk.active(), pin(&elsewhere), "selecting never connects");
}

/// The next cell has no connection or database of its own.
#[gpui::test]
fn the_cells_of_a_run_stay_where_it_began(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let _store = TestStoreGuard::with(ConnectionStore::from_path(
        dir.path().join("connections.json"),
    ));
    let mut nb = Notebook::open(cx, 3);
    let own = pin(&nb.tab.profile);
    let index = nb.index;
    let mut saved = nb.tab.profile.clone();
    saved.database = Some("main".into());
    ConnectionStore::global().change_in_memory(saved.id.0, Some(saved));
    let mut other =
        ConnectionProfile::sql_login("Live", "live.example", "u", SecretRef::empty_in_memory());
    other.database = Some("orders".into());
    ConnectionStore::global().change_in_memory(other.id.0, Some(other.clone()));
    nb.tab.with(|app, cx| {
        app.toggle_transaction_mode(index, cx);
        app.stamp_active_tab_connection();
    });
    nb.run(RunScope::All, None);
    nb.sent("execute SELECT 1");
    for (elsewhere, next) in [
        (database("hr", &nb.tab.profile), "execute SELECT 2"),
        (other, "execute SELECT 3"),
    ] {
        nb.tab.with(|app, cx| {
            let proposal = sqlly_services::mcp::proposals::new_proposal(
                sqlly_services::mcp::proposals::ProposalKind::Open,
                elsewhere.id.0,
                elsewhere.database.clone(),
                Some("SELECT 9".into()),
            );
            app.open_mcp_tab(elsewhere.clone(), proposal, cx)
        });
        nb.settle();
        nb.tab.server.finish();
        nb.sent(next);
    }
    nb.tab.server.finish();
    nb.becomes("3", CellStatus::Fresh);
    let sent = nb.tab.server.sent_to.lock().unwrap().clone();
    for cell in 1..=3 {
        let sql = format!("SELECT {cell}");
        let (_, id, database) = sent.iter().find(|(text, ..)| *text == sql).unwrap();
        assert_eq!(Some((*id, database.clone())), own, "{sql}");
    }
}

// Ordinary work, none of it refused.

#[gpui::test]
fn changing_tabs_and_running_at_once(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let shop = desk.tab.profile.clone();
    // The same server as the first through a profile of its own.
    let mut twin = shop.clone();
    twin.id = sqlly_core::ConnectionId::new();
    ConnectionStore::global().change_in_memory(twin.id.0, Some(twin.clone()));
    let mut places = vec![shop.clone()];
    for profile in [desk.other.clone(), database("hr", &shop), twin] {
        let picked = profile.clone();
        desk.tab.with(|app, cx| {
            app.new_tab(cx, None);
            let index = app.active_tab;
            app.tabs[index].transaction_mode = crate::tabs::TransactionMode::Auto;
            app.connect_profile(picked, cx);
        });
        places.push(profile);
    }
    for (step, index) in [0, 1, 0, 2, 0, 3, 1, 2, 3, 0].into_iter().enumerate() {
        desk.tab.with(|app, cx| app.select_tab(index, cx));
        desk.goes(index, &format!("SELECT a{step}"), &pin(&places[index]));
    }
}

#[gpui::test]
fn choosing_a_connection_or_database_and_running(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let hr = pin(&database("hr", &desk.tab.profile));
    desk.tab
        .with(|app, cx| app.switch_database("hr".into(), cx));
    desk.goes(0, "SELECT a1", &hr);
    let (other, shop) = (desk.other.clone(), desk.tab.profile.clone());
    for (n, profile) in [other, shop].into_iter().enumerate() {
        let picked = profile.clone();
        desk.tab.with(|app, cx| app.connect_profile(picked, cx));
        desk.goes(0, &format!("SELECT 'server {n}'"), &pin(&profile));
    }
    // Through the explorer, and after an agent was there.
    let elsewhere = desk.other.clone();
    desk.agent_opens(&elsewhere);
    desk.select(0);
    let picked = elsewhere.clone();
    desk.tab
        .with(|app, cx| app.with_explorer_target_active(Some(picked), cx, |_, _| {}));
    desk.goes(0, "SELECT a2", &pin(&elsewhere));
}

#[gpui::test]
fn reconnecting_and_signing_in_again(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let shop = desk.tab.profile.clone();
    let own = pin(&shop);
    let picked = shop.clone();
    desk.tab.with(|app, cx| {
        app.disconnect_profile(shop.id.0, cx);
        app.connect_profile(picked, cx);
    });
    desk.goes(0, "SELECT a1", &own);

    // Its token has run out: the run itself renews it.
    desk.tab.with(|app, _| app.late_sign_ins = Some(Vec::new()));
    desk.run_in(0, "SELECT a2");
    desk.signed_in(None);
    assert_eq!(desk.sent("SELECT a2"), [own]);
}

#[gpui::test]
fn an_edited_or_renamed_connection(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let mut saved = desk.tab.profile.clone();
    saved.name = "Shop (renamed)".into();
    for (n, database) in [Some("sales"), Some("hr"), None].into_iter().enumerate() {
        saved.database = database.map(Into::into);
        let saved = saved.clone();
        ConnectionStore::global().change_in_memory(saved.id.0, Some(saved.clone()));
        desk.tab
            .with(|app, cx| app.adopt_saved_profile(saved.clone(), cx));
        // Without a database the one in the query bar stays.
        let database = Some(database.unwrap_or("hr").to_string());
        let place = Some((saved.id.0, database));
        desk.goes(0, &format!("SELECT a{n}"), &place);
    }
    // The settings of one connection never take the window to it.
    let elsewhere = desk.other.clone();
    desk.tab.with(|app, cx| {
        app.late_sign_ins = Some(Vec::new());
        app.adopt_saved_profile(saved.clone(), cx);
        app.active_profile = Some(elsewhere.clone());
        app.stamp_active_tab_connection();
    });
    desk.signed_in(None);
    desk.goes(0, "SELECT 'other'", &pin(&elsewhere));
}

/// A saved connection was deleted: the tab that names it runs nowhere until the
/// person chooses another one for it.
#[gpui::test]
fn a_tab_of_a_deleted_connection(cx: &mut TestAppContext) {
    for in_front in [false, true] {
        let mut desk = Desk::open(&mut *cx);
        let gone = desk.third();
        let shop = desk.tab.profile.clone();
        // Tab 0 is on the one that goes, tab 1 on the other.
        desk.picks(&gone);
        desk.all_signed_in();
        desk.tab.with(|app, cx| {
            app.new_tab(cx, None);
            app.tabs[1].transaction_mode = crate::tabs::TransactionMode::Auto;
        });
        desk.picks(&shop);
        desk.all_signed_in();
        assert_eq!(desk.active(), pin(&shop));
        if in_front {
            desk.select(0);
            desk.all_signed_in();
            assert_eq!(desk.active(), pin(&gone));
        }
        desk.deletes(&gone);

        // Also while it is behind the other one, as for a refresh. Clicking it
        // leaves the window where it is.
        for clicked in [false, true] {
            if clicked {
                let before = desk.active();
                desk.select(0);
                assert_eq!(desk.active(), before, "{in_front}");
            }
            desk.is_refused(0, "UPDATE t SET n = 1");
            let status = desk.tab.status();
            assert!(status.contains("Prod / stock"), "{status}");
            assert!(status.contains("no longer exists"), "{status}");
            desk.tab.with(|app, _| {
                let own = app.tabs[0].connection_target.as_ref().expect("kept");
                assert_eq!(own.profile_id, gone.id.0);
                let label = app.tab_profile(&app.tabs[0]).map(|p| p.name);
                assert_eq!(label, None, "no other one is shown");
            });
        }

        // The other tab still has its own, and going there changes nothing here.
        desk.select(1);
        desk.signs_in_at_once();
        desk.goes(1, "SELECT b1", &pin(&shop));
        desk.select(0);
        assert_eq!(desk.active(), pin(&shop));
        desk.is_refused(0, "UPDATE t SET n = 2");
        desk.picks(&shop);
        desk.signs_in_at_once();
        desk.goes(0, "SELECT a1", &pin(&shop));
    }
}

/// With the window on another one, neither its rows are edited there nor is a
/// plan taken.
#[gpui::test]
fn rows_and_plans_of_a_deleted_connection(cx: &mut TestAppContext) {
    use crate::execution_plan_view::PlanKind;
    let mut desk = Desk::open(cx);
    let gone = desk.third();
    let shop = desk.tab.profile.clone();
    desk.picks(&gone);
    desk.signs_in_at_once();
    desk.goes(0, "SELECT a FROM t", &pin(&gone));
    desk.tab.with(|app, cx| app.new_tab(cx, None));
    desk.picks(&shop);
    desk.all_signed_in();
    desk.deletes(&gone);
    desk.select(0);
    assert_eq!(desk.active(), pin(&shop));
    for edit in ROW_EDITS {
        assert!(!desk.edits_rows(edit), "{edit}");
        let status = desk.tab.status();
        assert!(status.contains("no longer exists"), "{edit}: {status}");
    }
    for kind in [PlanKind::Actual, PlanKind::Estimated] {
        desk.tab.with(|app, cx| {
            app.status_message.clear();
            app.explain_query_kind(kind, cx);
            let results = app.tabs[0].results.read(cx);
            assert!(!results.is_capturing_execution_plan(cx), "{kind:?}");
        });
        let status = desk.tab.status();
        assert!(status.contains("no longer exists"), "{kind:?}: {status}");
    }
    assert_eq!(desk.active(), pin(&shop));
}

/// "Resume connection" looks for a connection to the same server: it does not
/// choose one for a tab whose own was deleted.
#[gpui::test]
fn a_deleted_connection_is_not_resumed_as_another(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let gone = desk.third();
    desk.explorer_lists_nothing();
    desk.picks(&gone);
    desk.all_signed_in();
    desk.deletes(&gone);
    assert_eq!(desk.active(), None);
    for asks in [true, false] {
        desk.tab.with(|app, _| {
            let tab = &mut app.tabs[0];
            tab.has_pending_resume_confirmation = true;
            tab.suppress_resume_connection_confirmation = !asks;
            tab.pending_resume_connection =
                Some(crate::query_ai_summary::QueryConnectionMetadata {
                    server: gone.server.clone(),
                    database: gone.database.clone(),
                });
        });
        desk.is_refused(0, "UPDATE t SET n = 1");
        desk.all_signed_in();
        assert_eq!((desk.active(), desk.pin(0)), (None, pin(&gone)), "{asks}");
        desk.tab
            .with(|app, _| assert!(app.pending.resume_confirmation.is_none()));
    }
    // A tab without a connection of its own still gets the one to that server.
    desk.tab.with(|app, _| app.tabs[0].connection_target = None);
    desk.run_in(0, "SELECT a1");
    desk.all_signed_in();
    let resumed = database("stock", &desk.other);
    assert_eq!(desk.active(), pin(&resumed));
}

/// What opens next takes the window elsewhere: this tab does not go along.
#[gpui::test]
fn a_tab_of_a_deleted_connection_is_not_given_the_windows(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let gone = uuid::Uuid::new_v4();
    desk.tab.with(|app, cx| {
        app.new_tab(cx, None);
        app.tabs[1].connection_target = None;
        app.tabs[0].connection_target = Some(crate::tabs::TabConnectionTarget {
            profile_id: gone,
            database: Some("gone".into()),
        });
        app.keep_tabs_on_their_connection();
        let own = |index: usize| app.tabs[index].connection_target.as_ref().unwrap();
        assert_eq!(own(0).profile_id, gone);
        // One that never had a connection takes the window's.
        assert_eq!(own(1).profile_id, app.active_profile.as_ref().unwrap().id.0);
    });
}

#[gpui::test]
fn through_a_relay_that_is_connected(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let mut far = desk.third();
    far.route = sqlly_core::connection::ConnectionRoute::ViaRelay {
        relay_device_id: "device".into(),
        pair_id: "pair".into(),
        relay_hint: None,
    };
    ConnectionStore::global().change_in_memory(far.id.0, Some(far.clone()));
    let own = pin(&desk.tab.profile);
    let server = desk.tab.server.clone();
    let picked = far.clone();
    desk.tab.with(|app, cx| {
        let mut services = sqlly_services::remote::unavailable_services("test");
        services.queries = server;
        app.service_router.install(&far, services);
        app.new_tab(cx, None);
        app.tabs[1].transaction_mode = crate::tabs::TransactionMode::Auto;
        app.connect_profile(picked, cx);
    });
    desk.goes(1, "SELECT a1", &pin(&far));
    desk.select(0);
    desk.goes(0, "SELECT a2", &own);
    desk.select(1);
    desk.goes(1, "SELECT a3", &pin(&far));
}

#[gpui::test]
fn without_a_connection_or_database_of_its_own(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let own = pin(&desk.tab.profile);
    desk.tab.with(|app, _| app.tabs[0].connection_target = None);
    desk.goes(0, "SELECT a1", &own);
    // It names none, and the connection's saved one is in use.
    let id = desk.tab.profile.id.0;
    desk.tab.with(|app, _| {
        app.tabs[0].connection_target = Some(crate::tabs::TabConnectionTarget {
            profile_id: id,
            database: None,
        });
    });
    desk.goes(0, "SELECT a2", &own);
    desk.tab.with(|app, _| {
        app.active_profile.as_mut().unwrap().database = None;
        app.stamp_active_tab_connection();
    });
    desk.goes(0, "SELECT a3", &Some((id, None)));
}

#[gpui::test]
fn after_a_use_in_the_text(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let hr = pin(&database("hr", &desk.tab.profile));
    desk.run_in(0, "USE hr");
    for statement in desk.tab.server.running.lock().unwrap().iter() {
        statement.tell(QueryEvent::DatabaseChanged { name: "hr".into() });
    }
    desk.done();
    assert!(desk.tab.until(|app| {
        let active = app.active_profile.as_ref();
        active.is_some_and(|p| p.database.as_deref() == Some("hr"))
    }));
    desk.goes(0, "SELECT a1", &hr);
}

#[gpui::test]
fn on_several_connections_at_once(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let prod = desk.third();
    let ids = [desk.other.id, prod.id].map(|id| id.0.to_string());
    desk.type_in(0, "SELECT a1");
    desk.tab.with(|app, cx| {
        let origin = crate::app::execute::ExecuteOrigin::UserRun;
        app.execute_query_on_targets(0, ids.to_vec(), origin, cx);
    });
    let server = desk.tab.server.clone();
    let both = |_: &AppView| {
        let sent = server.sent_to.lock().unwrap();
        sent.iter().filter(|(sql, ..)| sql == "SELECT a1").count() == 2
    };
    assert!(desk.tab.until(both), "{}", desk.tab.status());
}

/// Cells on a connection of their own, whatever the window is on.
#[gpui::test]
fn cells_on_another_connection(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let _store = TestStoreGuard::with(ConnectionStore::from_path(
        dir.path().join("connections.json"),
    ));
    let mut other =
        ConnectionProfile::sql_login("Live", "live.example", "u", SecretRef::empty_in_memory());
    other.database = Some("orders".into());
    ConnectionStore::global().change_in_memory(other.id.0, Some(other.clone()));
    let cells = vec![("1".to_string(), "SELECT 1".to_string(), Some(&other))];
    let mut nb = Notebook::with(cx, cells, false);
    let index = nb.index;
    nb.tab
        .with(|app, cx| app.toggle_transaction_mode(index, cx));
    nb.run(RunScope::All, None);
    nb.sent("execute SELECT 1");
    let sent = nb.tab.server.sent_to.lock().unwrap().clone();
    assert_eq!(sent[0].1, other.id.0);
}

/// After the start: the person connects, and runs.
#[gpui::test]
fn the_first_run_after_the_start(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let own = pin(&desk.tab.profile);
    let (shop, prod) = (desk.tab.profile.clone(), desk.third());
    let index = desk.restored(&prod);
    desk.tab.with(|app, cx| {
        app.active_profile = None;
        app.tabs[0].restored_connection_inert = true;
        app.connect_profile(shop, cx);
    });
    desk.goes(0, "SELECT a1", &own);

    // Its connection is no longer on this machine: it does not use the
    // window's.
    desk.select(index);
    ConnectionStore::global().change_in_memory(prod.id.0, None);
    desk.is_refused(index, "SELECT a2");
    assert_eq!(desk.active(), own);
    // The person chooses one for it.
    let picked = desk.tab.profile.clone();
    desk.tab.with(|app, cx| app.connect_profile(picked, cx));
    assert_eq!(desk.pin(index), own);
    desk.goes(index, "SELECT a2", &own);
    // Nothing is connected.
    desk.tab.with(|app, _| app.active_profile = None);
    desk.run_in(0, "SELECT a3");
    let status = desk.tab.status();
    assert!(!status.starts_with("Nothing was run"), "{status}");
}

/// The edits a result grid asks the window for.
const ROW_EDITS: [&str; 6] = ["save", "editor", "cell", "paste", "insert", "delete"];

impl Desk<'_> {
    /// Asks for `edit` of the rows in tab 0 and says whether it began.
    fn edits_rows(&mut self, edit: &str) -> bool {
        self.edits_rows_in(0, edit)
    }

    fn edits_rows_in(&mut self, index: usize, edit: &str) -> bool {
        let sql = "SELECT a FROM t".to_string();
        let row = || vec![sqlly_core::CellValue::I64(1)];
        self.tab.with(|app, cx| {
            app.late_sign_ins = Some(Vec::new());
            app.status_message.clear();
            let results = app.tabs[index].results.clone();
            let columns = vec![sqlly_core::ResultColumn {
                name: "a".into(),
                data_type: "int".into(),
                nullable: true,
            }];
            match edit {
                "save" => {
                    let batch = Default::default();
                    app.handle_save_staged_requested(results, batch, String::new(), sql, cx)
                }
                "editor" => {
                    let intent = crate::row_editor::RowEditorIntent::Edit;
                    let mode = Default::default();
                    let run = results.read(cx).run_generation();
                    let of = (results, run);
                    app.open_row_editor_dialog(of, 0, columns, row(), sql, intent, mode, cx)
                }
                "cell" => {
                    let action = crate::cell_actions::CellAction::SetNull;
                    let run = results.read(cx).run_generation();
                    app.stage_cell_action(
                        (results, run),
                        0,
                        columns,
                        row(),
                        sql,
                        ("a".into(), 0),
                        action,
                        cx,
                    )
                }
                "paste" => {
                    let (text, at) = ("2".into(), (0, 0));
                    let run = results.read(cx).run_generation();
                    app.handle_paste_requested(
                        (results, run),
                        0,
                        columns,
                        Some(row()),
                        sql,
                        text,
                        at,
                        true,
                        None,
                        cx,
                    )
                }
                "insert" => app.open_batch_insert_dialog(results, 0, columns, row(), sql, cx),
                _ => {
                    let run = results.read(cx).run_generation();
                    app.stage_delete_many((results, run), 0, columns, vec![row()], row(), sql, cx)
                }
            }
        });
        let began = waiting(&mut self.tab) == 1;
        self.tab.with(|app, _| app.late_sign_ins = None);
        began
    }
}

#[gpui::test]
fn rows_and_plans_wait_for_nothing_while_the_tab_signs_in(cx: &mut TestAppContext) {
    use crate::execution_plan_view::PlanKind;
    let mut desk = Desk::open(cx);
    let own = pin(&desk.tab.profile);
    desk.goes(0, "SELECT a FROM t", &own);
    let elsewhere = desk.other.clone();
    desk.agent_opens(&elsewhere);
    desk.tab.with(|app, _| app.late_sign_ins = Some(Vec::new()));
    desk.select(0);
    let held = desk.tab.with(|app, _| app.late_sign_ins.take());
    for edit in ROW_EDITS {
        assert!(!desk.edits_rows(edit), "{edit}");
        desk.nothing_was_changed();
    }
    desk.tab.with(|app, cx| {
        app.status_message.clear();
        app.explain_query_kind(PlanKind::Actual, cx);
        let results = app.tabs[0].results.read(cx);
        assert!(!results.is_capturing_execution_plan(cx));
        app.late_sign_ins = held;
    });
    desk.signed_in(None);
    desk.says_run_again();
    for edit in ROW_EDITS {
        assert!(desk.edits_rows(edit), "{edit}: {}", desk.tab.status());
    }
}

/// The rows came from `Shop`; the same table on another server is not theirs.
#[gpui::test]
fn rows_are_only_edited_where_they_came_from(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let shop = desk.tab.profile.clone();
    desk.goes(0, "SELECT a FROM t", &pin(&shop));
    for edit in ROW_EDITS {
        assert!(desk.edits_rows(edit), "{edit}: {}", desk.tab.status());
    }
    for elsewhere in [desk.other.clone(), database("hr", &shop)] {
        for edit in ROW_EDITS {
            let picked = elsewhere.clone();
            desk.tab.with(|app, cx| app.connect_profile(picked, cx));
            assert!(!desk.edits_rows(edit), "{edit}");
            desk.nothing_was_changed();
        }
    }
    desk.tab.with(|app, cx| app.connect_profile(shop, cx));
    for edit in ROW_EDITS {
        assert!(desk.edits_rows(edit), "{edit}: {}", desk.tab.status());
    }
}

#[gpui::test]
fn rows_are_not_edited_after_a_failed_sign_in(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let own = pin(&desk.tab.profile);
    desk.goes(0, "SELECT a FROM t", &own);
    let elsewhere = desk.other.clone();
    desk.agent_opens(&elsewhere);
    desk.tab.with(|app, _| app.late_sign_ins = Some(Vec::new()));
    desk.select(0);
    desk.signed_in(Some(EXPIRED));
    for edit in ROW_EDITS {
        assert!(!desk.edits_rows(edit), "{edit}");
        desk.nothing_was_changed();
    }
}

/// `USE` and a renamed database: still the same rows.
#[gpui::test]
fn rows_are_edited_after_a_use_or_a_new_database_name(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    desk.run_in(0, "USE hr; SELECT a FROM t");
    for statement in desk.tab.server.running.lock().unwrap().iter() {
        statement.tell(QueryEvent::DatabaseChanged { name: "hr".into() });
    }
    desk.done();
    assert!(desk.tab.until(|app| {
        let active = app.active_profile.as_ref();
        active.is_some_and(|p| p.database.as_deref() == Some("hr"))
    }));
    assert!(desk.edits_rows("save"), "{}", desk.tab.status());
    let rename = crate::app::database_rename::PendingDatabaseRename {
        server_id: desk.tab.profile.id.0,
        old_name: "hr".into(),
        new_name: "people".into(),
        database_type: desk.tab.profile.database_type,
        disconnect_others: false,
    };
    desk.tab
        .with(|app, cx| app.apply_database_rename(&rename, cx));
    assert!(desk.edits_rows("save"), "{}", desk.tab.status());
}

/// An actual plan runs the statement.
#[gpui::test]
fn an_actual_plan_is_not_taken_on_the_other_server(cx: &mut TestAppContext) {
    use crate::execution_plan_view::PlanKind;
    let mut desk = Desk::open(cx);
    let elsewhere = desk.other.clone();
    desk.agent_opens(&elsewhere);
    desk.tab.with(|app, _| app.late_sign_ins = Some(Vec::new()));
    desk.select(0);
    desk.signed_in(Some(EXPIRED));
    desk.type_in(0, "SELECT a FROM t");
    for (step, kind) in [PlanKind::Actual, PlanKind::Estimated].iter().enumerate() {
        desk.tab.with(|app, cx| {
            app.status_message.clear();
            app.explain_query_kind(*kind, cx);
            let results = app.tabs[0].results.read(cx);
            assert!(!results.is_capturing_execution_plan(cx), "{step}");
        });
        desk.nothing_was_run();
    }
    // On its own server it is.
    desk.select(1);
    desk.select(0);
    desk.tab.with(|app, cx| {
        app.explain_query_kind(PlanKind::Actual, cx);
        let results = app.tabs[0].results.read(cx);
        assert!(results.is_capturing_execution_plan(cx));
    });
}

/// The panel of a tab whose sign-in failed stays on that tab's connection.
#[gpui::test]
fn the_debugger_does_not_move_to_the_other_server(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let (mut shop, mut live) = (desk.tab.profile.clone(), desk.other.clone());
    for profile in [&mut shop, &mut live] {
        profile.database_type = sqlly_core::DatabaseType::Oracle;
        ConnectionStore::global().change_in_memory(profile.id.0, Some(profile.clone()));
    }
    let first = shop.clone();
    desk.tab.with(|app, _| app.active_profile = Some(first));
    let app = desk.tab.app.clone();
    let panel = desk.tab.cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            app.open_plsql_debugger(0, window, cx).expect("a panel")
        })
    });
    let on = |desk: &mut Desk, panel: &Entity<crate::plsql_debugger::PlsqlDebuggerPanel>| {
        desk.tab.with(|app, cx| {
            app.plsql_debugger_section(0, "test", cx);
            panel.read(cx).profile().and_then(pin)
        })
    };
    assert_eq!(on(&mut desk, &panel), pin(&shop));
    desk.agent_opens(&live);
    desk.tab.with(|app, _| app.late_sign_ins = Some(Vec::new()));
    desk.select(0);
    desk.signed_in(Some(EXPIRED));
    assert_eq!(on(&mut desk, &panel), pin(&shop));
    // The person chooses it: it follows.
    desk.tab
        .with(|app, cx| app.connect_profile(live.clone(), cx));
    assert_eq!(on(&mut desk, &panel), pin(&live));
}

/// Two ordinary tabs, no agent: the sign-in belongs to the tab that asked.
#[gpui::test]
fn a_late_sign_in_stays_with_the_tab_that_asked(cx: &mut TestAppContext) {
    for left in ["other tab", "closed"] {
        let mut desk = Desk::open(&mut *cx);
        let (own, live) = (pin(&desk.tab.profile), desk.other.clone());
        let asking = desk.tab.with(|app, cx| {
            app.new_tab(cx, None);
            app.active_tab
        });
        let picked = live.clone();
        desk.tab.with(|app, cx| {
            app.late_sign_ins = Some(Vec::new());
            app.connect_profile(picked, cx);
            if left == "closed" {
                app.close_tab(asking, cx);
            } else {
                app.select_tab(0, cx);
            }
        });
        desk.signed_in(None);
        assert_eq!((desk.front(), desk.pin(0)), (0, own.clone()), "{left}");
        assert_eq!(desk.active(), own, "{left}");
        desk.goes(0, &format!("SELECT '{left}'"), &own);
        if left != "closed" {
            assert_eq!(desk.pin(asking), pin(&live));
            desk.select(asking);
            desk.goes(asking, "SELECT a1", &pin(&live));
        }
    }
}

/// A new connection chosen in the tab, and Run before its sign-in is over.
#[gpui::test]
fn a_run_before_the_connection_just_chosen_is_there(cx: &mut TestAppContext) {
    for error in [None, Some(EXPIRED)] {
        let mut desk = Desk::open(&mut *cx);
        let (own, live) = (pin(&desk.tab.profile), desk.other.clone());
        let picked = live.clone();
        desk.tab.with(|app, cx| {
            app.late_sign_ins = Some(Vec::new());
            app.connect_profile(picked, cx);
        });
        desk.run_in(0, "SELECT a1");
        assert_eq!(waiting(&mut desk.tab), 1, "only the connection's own");
        assert_eq!(desk.sent("SELECT a1"), [] as [Pin; 0]);
        end_sign_in(&mut desk.tab, error);
        assert_eq!(waiting(&mut desk.tab), 0);
        assert_eq!(desk.sent("SELECT a1"), [] as [Pin; 0]);
        if error.is_none() {
            desk.says_run_again();
            desk.run_in(0, "SELECT a1");
            // The run renews its sign-in like any other.
            desk.all_signed_in();
            assert_eq!(desk.sent("SELECT a1"), [pin(&live)], "once");
        } else {
            assert_eq!(desk.active(), own);
        }
    }
}

/// KQL in a restored tab whose own connection does not speak it.
#[gpui::test]
fn a_restored_tab_with_kql_on_a_sql_connection(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let prod = desk.third();
    let index = desk.restored(&prod);
    desk.select(index);
    desk.tab.with(|app, _| {
        app.tabs[index].language_override = Some(sqlly_core::DatabaseType::Kusto);
    });
    desk.run_in(index, "T | take 1");
    assert_eq!(desk.sent("T | take 1"), [] as [Pin; 0]);
}

/// The person stays in the tab: it gets what they chose last.
#[gpui::test]
fn the_last_chosen_connection_counts(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let (slow, shop) = (desk.other.clone(), desk.third());
    let last = shop.clone();
    desk.tab.with(|app, cx| {
        app.late_sign_ins = Some(Vec::new());
        app.connect_profile(slow, cx);
        let held = app.late_sign_ins.take();
        app.connect_profile(last, cx);
        app.late_sign_ins = held;
    });
    desk.signed_in(None);
    assert_eq!((desk.active(), desk.pin(0)), (pin(&shop), pin(&shop)));
    desk.goes(0, "SELECT a1", &pin(&shop));
}

/// Run before the tab has its connection, and the person leaves the tab.
#[gpui::test]
fn a_run_that_waits_in_a_tab_the_person_leaves(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let own = pin(&desk.tab.profile);
    let elsewhere = desk.other.clone();
    desk.agent_opens(&elsewhere);
    desk.tab.with(|app, _| app.late_sign_ins = Some(Vec::new()));
    desk.select(0);
    desk.run_in(0, "SELECT a1");
    desk.select(1);
    desk.signed_in(None);
    assert_eq!(desk.sent("SELECT a1"), [] as [Pin; 0]);
    desk.nothing_was_run();
    assert!(!desk.tab.with(|app, _| app.tabs[0].can_cancel()));
    assert_eq!((desk.active(), desk.pin(0)), (pin(&elsewhere), own.clone()));
    desk.select(0);
    desk.goes(0, "SELECT a2", &own);
}

/// The first sign-in of all: there is nothing to protect in the window, and
/// the person must not be left without a connection.
#[gpui::test]
fn a_window_without_a_connection_gets_the_late_one(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let (shop, prod) = (desk.tab.profile.clone(), desk.third());
    let restored = desk.restored(&prod);
    let picked = shop.clone();
    desk.tab.with(|app, cx| {
        app.active_profile = None;
        app.tabs[0].connection_target = None;
        app.late_sign_ins = Some(Vec::new());
        app.connect_profile(picked, cx);
        app.select_tab(restored, cx);
    });
    desk.signed_in(None);
    assert_eq!((desk.active(), desk.pin(0)), (pin(&shop), pin(&shop)));
    assert_eq!(desk.pin(restored), pin(&prod), "it keeps its own");
    desk.only_connects(restored, "SELECT a1", &pin(&prod));
    desk.goes(restored, "SELECT a1", &pin(&prod));
    desk.select(0);
    desk.goes(0, "SELECT a2", &pin(&shop));
}

/// Saved settings that need a sign-in never undo a later choice.
#[gpui::test]
fn a_database_chosen_while_settings_are_saved(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let saved = desk.tab.profile.clone();
    let hr = pin(&database("hr", &saved));
    desk.tab.with(|app, cx| {
        app.late_sign_ins = Some(Vec::new());
        app.adopt_saved_profile(saved, cx);
        let held = app.late_sign_ins.take();
        app.switch_database("hr".into(), cx);
        app.late_sign_ins = held;
    });
    desk.signed_in(None);
    assert_eq!((desk.active(), desk.pin(0)), (hr.clone(), hr.clone()));
    desk.goes(0, "SELECT a1", &hr);
}

impl Desk<'_> {
    fn rolls_back(&mut self) {
        self.tab.with(|app, _| {
            for id in [app.active_profile.as_ref().unwrap().id.0, self.other.id.0] {
                let mut profile = ConnectionStore::global().get(id).unwrap();
                profile.auto_wrap_rollback = true;
                ConnectionStore::global().change_in_memory(id, Some(profile.clone()));
                if app.active_profile.as_ref().unwrap().id.0 == id {
                    app.active_profile = Some(profile);
                }
            }
        });
        self.other.auto_wrap_rollback = true;
    }

    /// The command "Run without rollback" in the tab in front.
    fn run_without_rollback(&mut self, index: usize, sql: &str) {
        self.type_in(index, sql);
        let app = self.tab.app.clone();
        self.tab.cx.update(|window, cx| {
            app.update(cx, |app, cx| {
                app.execute_command("query.executeNoRollback", window, cx)
            })
        });
        settle(&mut self.tab);
    }

    fn is_rolled_back(&self, sql: &str) -> bool {
        let wrapped = self.tab.server.rolled_back.lock().unwrap();
        wrapped.iter().any(|text| text == sql)
    }
}

/// "Run without rollback" is for that one run, whatever becomes of it.
#[gpui::test]
fn a_refused_run_without_rollback_never_disarms_the_next(cx: &mut TestAppContext) {
    a_run_without_rollback_never_disarms_the_next(cx, "refused");
}

#[gpui::test]
fn a_failed_run_without_rollback_never_disarms_the_next(cx: &mut TestAppContext) {
    a_run_without_rollback_never_disarms_the_next(cx, "failed");
}

#[gpui::test]
fn a_stopped_run_without_rollback_never_disarms_the_next(cx: &mut TestAppContext) {
    a_run_without_rollback_never_disarms_the_next(cx, "stopped");
}

#[gpui::test]
fn a_waiting_run_without_rollback_never_disarms_the_next(cx: &mut TestAppContext) {
    a_run_without_rollback_never_disarms_the_next(cx, "waits");
}

fn a_run_without_rollback_never_disarms_the_next(cx: &mut TestAppContext, how: &str) {
    let mut desk = Desk::open(cx);
    let own = pin(&desk.tab.profile);
    desk.rolls_back();
    desk.run_without_rollback(0, "SELECT a0");
    assert_eq!(desk.sent("SELECT a0"), std::slice::from_ref(&own));
    assert!(!desk.is_rolled_back("SELECT a0"), "that is what it is for");
    desk.done();
    let elsewhere = desk.other.clone();

    desk.agent_opens(&elsewhere);
    let agents = desk.front();
    desk.tab.with(|app, _| app.late_sign_ins = Some(Vec::new()));
    desk.select(0);
    if how == "refused" {
        desk.signed_in(Some(EXPIRED));
    }
    let first = format!("SELECT '{how}'");
    desk.run_without_rollback(0, &first);
    let error = match how {
        "stopped" => {
            desk.tab.with(|app, cx| app.cancel_query_no_window(cx));
            None
        }
        "failed" => Some(EXPIRED),
        _ => None,
    };
    if how == "waits" {
        // Meanwhile another tab runs.
        let held = desk.tab.with(|app, _| app.late_sign_ins.take());
        desk.goes(agents, "SELECT 'meanwhile'", &pin(&elsewhere));
        assert!(desk.is_rolled_back("SELECT 'meanwhile'"));
        desk.tab.with(|app, _| app.late_sign_ins = held);
    }
    if how != "refused" {
        desk.signed_in(error);
    }
    assert_eq!(desk.sent(&first), [] as [Pin; 0], "{how}");
    if how == "waits" {
        desk.run_without_rollback(0, &first);
        assert_eq!(desk.sent(&first), std::slice::from_ref(&own));
        assert!(!desk.is_rolled_back(&first));
        desk.done();
    }
    desk.select(agents);
    desk.select(0);
    let next = format!("SELECT 'after {how}'");
    desk.goes(0, &next, &own);
    assert!(desk.is_rolled_back(&next), "{how}");
}

/// What can happen to a tab's connection while the one just picked signs in.
const CHANGES: [&str; 10] = [
    "another connection",
    "the same one again",
    "database",
    "settings",
    "disconnect",
    "delete",
    "rename",
    "settings of the picked one",
    "disconnecting the picked one",
    "deleting the picked one",
];

impl Desk<'_> {
    /// No test asks a real server for its databases.
    fn explorer_lists_nothing(&mut self) {
        let shop = self.tab.profile.clone();
        self.tab.with(|app, cx| {
            let services = app.services_for_profile(&shop);
            let router = app.service_router.clone();
            app.sidebar.update(cx, |s, cx| {
                s.set_services(services, cx);
                s.set_router(router, cx);
            });
        });
    }

    /// Another server for the connection, saved in its settings.
    fn moves_server(&mut self, profile: &ConnectionProfile) {
        let mut saved = profile.clone();
        saved.server = "elsewhere.example".into();
        ConnectionStore::global().change_in_memory(saved.id.0, Some(saved.clone()));
        self.tab.with(|app, cx| app.adopt_saved_profile(saved, cx));
    }

    fn deletes(&mut self, profile: &ConnectionProfile) {
        let id = profile.id.0;
        self.tab.with(|app, cx| {
            app.request_delete_connection(id, cx);
            app.confirm_delete_connection(cx);
        });
    }

    /// Tab 0 is on `Shop / sales`, and `picked` signs in. Its place in the
    /// queue of sign-ins is returned to it afterwards.
    fn changes(&mut self, change: &str, picked: &ConnectionProfile) {
        let held = self.tab.with(|app, _| app.late_sign_ins.take());
        let shop = self.tab.profile.clone();
        self.explorer_lists_nothing();
        match change {
            "another connection" => {
                let prod = self.third();
                self.tab.with(|app, cx| app.connect_profile(prod, cx));
            }
            "the same one again" => {
                let again = picked.clone();
                self.tab.with(|app, cx| app.connect_profile(again, cx));
            }
            "database" => self
                .tab
                .with(|app, cx| app.switch_database("hr".into(), cx)),
            "settings" => self.moves_server(&shop),
            "disconnect" => self
                .tab
                .with(|app, cx| app.disconnect_profile(shop.id.0, cx)),
            "delete" => self.deletes(&shop),
            "rename" => {
                let rename = crate::app::database_rename::PendingDatabaseRename {
                    server_id: shop.id.0,
                    old_name: "sales".into(),
                    new_name: "people".into(),
                    database_type: shop.database_type,
                    disconnect_others: false,
                };
                self.tab
                    .with(|app, cx| app.apply_database_rename(&rename, cx));
            }
            "settings of the picked one" => self.moves_server(picked),
            "disconnecting the picked one" => {
                let id = picked.id.0;
                self.tab.with(|app, cx| app.disconnect_profile(id, cx));
            }
            "deleting the picked one" => self.deletes(picked),
            _ => unreachable!("{change}"),
        }
        settle(&mut self.tab);
        self.tab.with(|app, _| app.late_sign_ins = held);
    }

    /// Ends every sign-in, those of the runs themselves too.
    pub(super) fn all_signed_in(&mut self) {
        while waiting(&mut self.tab) > 0 {
            end_sign_in(&mut self.tab, None);
        }
    }

    /// Like [`Self::all_signed_in`], and later sign-ins are not held back.
    fn signs_in_at_once(&mut self) {
        self.all_signed_in();
        self.tab.with(|app, _| app.late_sign_ins = None);
    }

    fn picks(&mut self, profile: &ConnectionProfile) {
        let picked = profile.clone();
        self.tab.with(|app, cx| {
            app.late_sign_ins.get_or_insert_default();
            app.connect_profile(picked, cx);
        });
    }
}

/// A sign-in only counts if nothing changed the tab's connection meanwhile,
/// and a run that waits for it is dropped at once.
#[gpui::test]
fn a_later_change_of_the_connection_counts(cx: &mut TestAppContext) {
    let mut wrong = Vec::new();
    for change in CHANGES {
        for runs in [false, true] {
            let mut desk = Desk::open(&mut *cx);
            let picked = desk.other.clone();
            desk.picks(&picked);
            if runs {
                desk.run_in(0, "SELECT a1");
            }
            desk.changes(change, &picked);
            let (active, pinned) = (desk.active(), desk.pin(0));
            let said = desk.tab.with(|app, _| {
                let run_is_gone = !app.tabs[0].can_cancel();
                (run_is_gone, app.said_in_corner.len())
            });
            desk.all_signed_in();
            if desk.sent("SELECT a1") != [] as [Pin; 0] {
                wrong.push(format!("{change}, {runs}: sent"));
            }
            if (desk.active(), desk.pin(0)) != (active, pinned) {
                wrong.push(format!("{change}, {runs}: the late sign-in counts"));
            }
            if said != (true, usize::from(runs)) {
                wrong.push(format!("{change}, {runs}: said {said:?}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[gpui::test]
fn what_is_no_change_of_the_connection(cx: &mut TestAppContext) {
    for what in [
        "nothing",
        "new name",
        "tab and back",
        "USE of an earlier run",
    ] {
        let mut desk = Desk::open(&mut *cx);
        let picked = desk.other.clone();
        let own = desk.tab.profile.clone();
        let second = desk.tab.with(|app, cx| {
            app.new_tab(cx, None);
            let second = app.active_tab;
            app.select_tab(0, cx);
            second
        });
        if what == "USE of an earlier run" {
            desk.run_in(0, "USE hr");
        }
        desk.explorer_lists_nothing();
        desk.picks(&picked);
        match what {
            "new name" => {
                for profile in [&own, &picked] {
                    let mut saved = profile.clone();
                    saved.name = "Renamed".into();
                    let store = ConnectionStore::global();
                    store.change_in_memory(saved.id.0, Some(saved.clone()));
                    let held = desk.tab.with(|app, _| app.late_sign_ins.take());
                    desk.tab.with(|app, cx| app.adopt_saved_profile(saved, cx));
                    desk.tab.with(|app, _| app.late_sign_ins = held);
                }
            }
            "tab and back" => {
                desk.select(second);
                desk.select(0);
            }
            "USE of an earlier run" => {
                for statement in desk.tab.server.running.lock().unwrap().iter() {
                    statement.tell(QueryEvent::DatabaseChanged { name: "hr".into() });
                }
                desk.done();
            }
            _ => {}
        }
        desk.run_in(0, "SELECT a1");
        assert_eq!(desk.sent("SELECT a1"), [] as [Pin; 0], "{what}");
        desk.all_signed_in();
        assert_eq!(desk.sent("SELECT a1"), [] as [Pin; 0], "{what}");
        desk.says_run_again();
        desk.run_in(0, "SELECT a1");
        desk.all_signed_in();
        assert_eq!(desk.sent("SELECT a1"), [pin(&picked)], "{what}: once");
        assert_eq!(desk.active(), pin(&picked), "{what}");
    }
}

/// Run waits for the first connection, and the person picks a second one.
#[gpui::test]
fn a_run_never_moves_to_the_connection_picked_after_it(cx: &mut TestAppContext) {
    for order in [[0, 0], [1, 0]] {
        let mut desk = Desk::open(&mut *cx);
        let (first, second) = (desk.other.clone(), desk.third());
        desk.picks(&first);
        desk.run_in(0, "SELECT a1");
        desk.picks(&second);
        let said = desk.tab.with(|app, _| app.said_in_corner.pop());
        assert!(said.is_some_and(|said| said.contains("connection was changed")));
        assert_eq!(waiting(&mut desk.tab), 2);
        for next in order {
            desk.tab.with(|app, cx| {
                let end = app.late_sign_ins.as_mut().unwrap().remove(next);
                end(app, None, cx);
            });
            settle(&mut desk.tab);
        }
        desk.all_signed_in();
        assert_eq!(desk.sent("SELECT a1"), [] as [Pin; 0], "{order:?}");
        assert_eq!((desk.active(), desk.pin(0)), (pin(&second), pin(&second)));
        desk.tab.with(|app, _| app.late_sign_ins = None);
        desk.goes(0, "SELECT a2", &pin(&second));
    }
}

/// Once the database is picked, everything shows it, and Run goes there.
#[gpui::test]
fn a_run_after_the_database_was_picked(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let hr = pin(&database("hr", &desk.tab.profile));
    let picked = desk.other.clone();
    desk.picks(&picked);
    desk.changes("database", &picked);
    desk.run_in(0, "SELECT a1");
    desk.all_signed_in();
    assert_eq!(desk.sent("SELECT a1"), std::slice::from_ref(&hr));
    assert_eq!((desk.active(), desk.pin(0)), (hr.clone(), hr));
}

/// The same database through another connection, whose rules differ.
#[gpui::test]
fn a_restored_tab_keeps_its_own_safety_rules(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let mut own = desk.tab.profile.clone();
    own.id = sqlly_core::ConnectionId::new();
    own.name = "Shop, read only".into();
    own.block_all_but_select = true;
    ConnectionStore::global().change_in_memory(own.id.0, Some(own.clone()));
    let index = desk.restored(&own);
    desk.select(index);
    desk.only_connects(index, DELETE, &pin(&own));
    desk.run_in(index, DELETE);
    assert_eq!(desk.active(), pin(&own));
    assert_eq!(desk.sent(DELETE), [] as [Pin; 0]);
    desk.tab.with(|app, cx| app.cancel_mutation(cx));
    desk.goes(index, "SELECT a1", &pin(&own));
}

/// A table opened from the explorer, and a plain query.
#[gpui::test]
fn ordinary_rows_stay_editable(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let shop = desk.tab.profile.clone();
    desk.tab.with(|app, cx| {
        app.with_explorer_target_active(Some(shop), cx, |app, cx| {
            app.new_tab(cx, Some("SELECT * FROM t LIMIT 1000".into()));
            app.tabs[app.active_tab].transaction_mode = crate::tabs::TransactionMode::Auto;
            app.execute_query(app.active_tab, cx);
        });
    });
    settle(&mut desk.tab);
    desk.done();
    for script in [
        "SELECT a FROM t",
        "SET NOCOUNT ON;\nUSE sales;\nGO\n-- the rows\nSELECT a FROM t",
        "DECLARE @a int; SELECT a FROM t OPTION (USE HINT('x'))",
        "SELECT a FROM t -- use hr",
    ] {
        if script != "SELECT a FROM t" {
            desk.run_in(1, script);
            desk.done();
        }
        for edit in ROW_EDITS {
            assert!(desk.edits_rows_in(1, edit), "{edit}: {}", desk.tab.status());
        }
        // Saved, and read again.
        desk.tab.with(|app, cx| {
            let results = app.tabs[1].results.clone();
            app.refresh_results_after_row_edit(results, SaveEnd::Saved, cx);
        });
        settle(&mut desk.tab);
        desk.done();
        for edit in ROW_EDITS {
            assert!(desk.edits_rows_in(1, edit), "{edit}: {}", desk.tab.status());
        }
    }
}

/// The rows were read in `sales`, and the window went to `hr` with the script.
#[gpui::test]
fn rows_read_before_a_use_are_read_only(cx: &mut TestAppContext) {
    for (script, end) in [
        ("SELECT a FROM t;\nUSE hr", Some("hr")),
        (
            "SELECT a FROM t\nGO\nUSE hr\nGO\nSELECT a FROM t",
            Some("hr"),
        ),
        ("USE hr;\nSELECT a FROM t;\nUSE sales", None),
        ("EXEC('USE hr; SELECT a FROM t')", None),
    ] {
        let mut desk = Desk::open(&mut *cx);
        desk.run_in(0, script);
        if let Some(end) = end {
            for statement in desk.tab.server.running.lock().unwrap().iter() {
                statement.tell(QueryEvent::DatabaseChanged { name: end.into() });
            }
        }
        desk.done();
        let place = end.unwrap_or("sales");
        assert!(desk.tab.until(|app| {
            let active = app.active_profile.as_ref();
            active.is_some_and(|p| p.database.as_deref() == Some(place))
        }));
        for edit in ROW_EDITS {
            assert!(!desk.edits_rows(edit), "{edit}: {script}");
            let status = desk.tab.status();
            assert!(status.contains("switched to another database"), "{status}");
        }
    }
}

impl Desk<'_> {
    fn shows_earlier_run(&mut self) {
        self.tab.with(|app, cx| {
            let results = app.tabs[0].results.clone();
            results.update(cx, |results, cx| {
                let columns = vec![sqlly_core::ResultColumn {
                    name: "a".into(),
                    data_type: "int".into(),
                    nullable: true,
                }];
                let rows = vec![vec![sqlly_core::CellValue::I64(1)]];
                let set = crate::query_version_history::SnapshotSet {
                    columns,
                    rows,
                    rows_affected: None,
                    masked: Vec::new(),
                };
                let origin = crate::results::ResultOrigin {
                    connections: results.result_connections(),
                    sql: Some("SELECT a FROM t".into()),
                };
                results.set_historical_results("Earlier".into(), vec![set], origin, cx);
            });
        });
    }
}

/// The same connection, but which database that was is not kept.
#[gpui::test]
fn rows_of_an_earlier_run_are_read_only(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let own = pin(&desk.tab.profile);
    desk.goes(0, "SELECT a FROM t", &own);
    desk.shows_earlier_run();
    for edit in ROW_EDITS {
        assert!(!desk.edits_rows(edit), "{edit}");
        let status = desk.tab.status();
        assert!(status.contains("earlier run"), "{status}");
    }
}

/// Edits collected on one database; then an agent shows a result on another
/// of the same connection.
#[gpui::test]
fn collected_edits_after_an_agents_result_on_another_database(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let own = pin(&desk.tab.profile);
    desk.goes(0, "SELECT a FROM t", &own);
    let hr = database("hr", &desk.tab.profile);
    desk.tab.with(|app, cx| {
        let session = sqlly_services::row_editing::RowEditSession {
            target: sqlly_services::row_editing::TableTarget {
                schema: "dbo".into(),
                table: "t".into(),
            },
            key_columns: vec!["a".into()],
            rowversion_column: None,
            columns: Vec::new(),
            original_row: Vec::new(),
            foreign_keys: Vec::new(),
            fk_display: Vec::new(),
            check_constraints: Vec::new(),
            incoming_foreign_keys: Vec::new(),
        };
        app.tabs[0].results.update(cx, |results, _| {
            let pending = results.pending_for_test();
            pending.stage_insert(session, Vec::new())
        });
    });
    let kept = |desk: &mut Desk| {
        desk.tab
            .with(|app, cx| app.tabs[0].results.read(cx).has_staged_changes())
    };
    assert!(kept(&mut desk));
    desk.ask("results", &hr);
    // While the window is there, and nothing brought it back.
    assert_eq!(desk.active(), pin(&hr));
    assert!(!desk.edits_rows("save"));
    let status = desk.tab.status();
    assert!(
        status.contains("sales") && status.contains("hr"),
        "{status}"
    );
    assert!(kept(&mut desk));
    // Back in the tab, the rows and the window are on `sales` again.
    desk.select(0);
    assert_eq!(desk.active(), own);
    assert!(desk.edits_rows("save"), "{}", desk.tab.status());
}

/// Without an event the text says where the rows are from.
#[gpui::test]
fn rows_after_a_use_are_from_its_database(cx: &mut TestAppContext) {
    let script = "USE hr;\nSELECT a FROM t";
    let mut desk = Desk::open(cx);
    desk.run_in(0, script);
    desk.done();
    for edit in ROW_EDITS {
        assert!(!desk.edits_rows(edit), "{edit}");
        let status = desk.tab.status();
        assert!(status.starts_with("Nothing was changed."), "{status}");
        assert!(
            status.contains("hr") && status.contains("sales"),
            "{status}"
        );
    }
    desk.run_in(0, script);
    for statement in desk.tab.server.running.lock().unwrap().iter() {
        statement.tell(QueryEvent::DatabaseChanged { name: "hr".into() });
    }
    desk.done();
    for edit in ROW_EDITS {
        assert!(desk.edits_rows(edit), "{edit}: {}", desk.tab.status());
    }
}

/// What the person does not notice: the window's connection is another one.
#[gpui::test]
fn a_full_cell_is_read_where_its_row_came_from(cx: &mut TestAppContext) {
    let mut desk = Desk::open(&mut *cx);
    let own = pin(&desk.tab.profile);
    desk.goes(0, "SELECT a FROM t", &own);
    let hr = database("hr", &desk.tab.profile);
    desk.ask("results", &hr);
    let from = desk.tab.with(|app, cx| {
        let results = app.tabs[0].results.clone();
        app.profile_of_rows(&results, cx).map(|p| pin(&p))
    });
    assert_eq!(from, Some(own));

    // Of an earlier run, or read before a USE: not at all.
    for earlier in [true, false] {
        let mut desk = Desk::open(&mut *cx);
        desk.run_in(0, "SELECT a FROM t;\nUSE hr");
        desk.done();
        if earlier {
            desk.shows_earlier_run();
        }
        for purpose in [HydratePurpose::Viewer, HydratePurpose::Dock] {
            desk.tab.with(|app, cx| {
                app.late_sign_ins = Some(Vec::new());
                let column = sqlly_core::ResultColumn {
                    name: "a".into(),
                    data_type: "nvarchar(max)".into(),
                    nullable: true,
                };
                let truncated = sqlly_services::TruncatedCell {
                    row: 0,
                    column: 0,
                    total_len: 100_000,
                    kind: sqlly_services::TruncatedKind::Text,
                };
                app.hydrate_cell(
                    app.tabs[0].results.clone(),
                    0,
                    vec![column],
                    vec![sqlly_core::CellValue::String("a".into())],
                    "SELECT a FROM t".into(),
                    0,
                    "a".into(),
                    truncated,
                    purpose,
                    cx,
                );
            });
            assert_eq!(waiting(&mut desk.tab), 0, "nothing is read");
            assert_eq!(desk.tab.status(), "Could not read the full cell value.");
        }
    }
}

/// Two tables opened one after the other on a server that still signs in.
/// A connection picked after them counts more.
#[gpui::test]
fn everything_opened_during_a_sign_in_opens(cx: &mut TestAppContext) {
    for picks in [false, true] {
        let mut desk = Desk::open(&mut *cx);
        let (shop, other) = (desk.third(), desk.other.clone());
        desk.tab.with(|app, _| app.late_sign_ins = Some(Vec::new()));
        for table in ["t1", "t2"] {
            let profile = other.clone();
            desk.tab.with(|app, cx| {
                app.connect_profile_then(profile, cx, move |app, cx| {
                    app.new_tab(cx, Some(table.into()));
                });
            });
        }
        if picks {
            desk.picks(&shop);
        }
        desk.all_signed_in();
        let opened = desk.tab.with(|app, cx| {
            let texts = app.tabs.iter().map(|tab| tab.editor.read(cx).text());
            texts.filter(|text| matches!(&**text, "t1" | "t2")).count()
        });
        assert_eq!(opened, if picks { 0 } else { 2 });
        if picks {
            assert_eq!((desk.active(), desk.pin(0)), (pin(&shop), pin(&shop)));
        }
    }
}

/// In another window, so that this one is told nothing.
#[gpui::test]
fn a_connection_saved_or_deleted_elsewhere_during_its_sign_in(cx: &mut TestAppContext) {
    for deleted in [false, true] {
        let mut desk = Desk::open(&mut *cx);
        let own = pin(&desk.tab.profile);
        let mut saved = desk.other.clone();
        desk.picks(&saved.clone());
        desk.run_in(0, "SELECT a1");
        saved.server = "moved.example".into();
        let id = saved.id.0;
        ConnectionStore::global().change_in_memory(id, (!deleted).then_some(saved));
        desk.all_signed_in();
        assert_eq!(desk.sent("SELECT a1"), [] as [Pin; 0], "{deleted}");
        assert_eq!((desk.active(), desk.pin(0)), (own.clone(), own));
        assert_eq!(desk.tab.with(|app, _| app.said_in_corner.len()), 1);
    }
}

/// One found in Azure, for example.
#[gpui::test]
fn a_connection_that_is_not_saved_is_not_a_deleted_one(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let found = desk.other.clone();
    ConnectionStore::global().change_in_memory(found.id.0, None);
    desk.picks(&found);
    desk.run_in(0, "SELECT a1");
    desk.all_signed_in();
    desk.says_run_again();
    desk.run_in(0, "SELECT a1");
    desk.all_signed_in();
    assert_eq!(desk.sent("SELECT a1"), [pin(&found)], "once");
    assert_eq!(desk.active(), pin(&found));
}

fn via(device: &str, hint: Option<&str>) -> sqlly_core::connection::ConnectionRoute {
    sqlly_core::connection::ConnectionRoute::ViaRelay {
        relay_device_id: device.into(),
        pair_id: format!("pair of {device}"),
        relay_hint: hint.map(Into::into),
    }
}

/// A relay session that a test opened, by its executor.
type Session = Arc<Server>;

impl Desk<'_> {
    /// `Shop` is reached through the relay device `old`.
    fn relayed(&mut self, saved: bool) -> ConnectionProfile {
        self.explorer_lists_nothing();
        let mut profile = self.third();
        profile.route = via("old", None);
        ConnectionStore::global().change_in_memory(profile.id.0, saved.then(|| profile.clone()));
        profile
    }

    fn asks_relay(
        &mut self,
        profile: &ConnectionProfile,
    ) -> crate::app::connection::ConnectionRequest {
        let id = profile.id.0;
        let this_tab = crate::app::connection::ConnectionFor::ThisTab;
        self.tab
            .with(|app, cx| app.request_connection(this_tab, id, cx))
    }

    /// Its session opens, or does not. Says whether what follows may begin.
    fn relay_ends(
        &mut self,
        request: crate::app::connection::ConnectionRequest,
        profile: &ConnectionProfile,
        opens: bool,
    ) -> (Session, Option<bool>) {
        let session = Session::default();
        let mut services = sqlly_services::remote::unavailable_services("test");
        services.queries = session.clone();
        // It stays open for as long as the test needs it.
        let (open, closed) = tokio::sync::watch::channel(false);
        std::mem::forget(open);
        let result = if opens {
            Ok(crate::remote_session::OpenedRelaySession {
                services,
                relay_hostname: "relay.example".into(),
                bridge_name: "bridge".into(),
                closed,
            })
        } else {
            Err(sqlly_core::DisplayMessage::raw("no relay"))
        };
        let (profile, follows) = (
            profile.clone(),
            std::rc::Rc::new(std::cell::Cell::new(None)),
        );
        let told = follows.clone();
        self.tab.with(|app, cx| {
            app.relay_opened(request, profile, result, cx, move |_, counts, _| {
                told.set(Some(counts));
            });
        });
        settle(&mut self.tab);
        (session, follows.get())
    }

    fn uses(&mut self, profile: &ConnectionProfile, session: &Session) -> bool {
        let services = self.tab.with(|app, _| app.services_for_profile(profile));
        let queries = sqlly_services::query::recorded_by_caller(&services.queries);
        std::ptr::addr_eq(Arc::as_ptr(&queries), Arc::as_ptr(session))
    }

    fn is_unreachable(&mut self, profile: &ConnectionProfile) -> bool {
        let id = profile.id.0;
        let state = self
            .tab
            .with(|app, cx| app.sidebar.read(cx).connection_states(cx).get(&id).copied());
        state == Some(crate::schema_tree::ConnectionState::Unreachable)
    }
}

/// The session through a relay takes seconds to open, or to fail.
#[gpui::test]
fn a_relay_session_nobody_waits_for_is_dropped(cx: &mut TestAppContext) {
    let mut wrong = Vec::new();
    for change in ["device", "deleted", "disconnected", "another picked"] {
        for opens in [true, false] {
            let mut desk = Desk::open(&mut *cx);
            let profile = desk.relayed(true);
            let request = desk.asks_relay(&profile);
            let id = profile.id.0;
            match change {
                "device" => {
                    let mut saved = profile.clone();
                    saved.route = via("new", None);
                    ConnectionStore::global().change_in_memory(id, Some(saved));
                }
                "deleted" => ConnectionStore::global().change_in_memory(id, None),
                "disconnected" => desk.tab.with(|app, cx| app.disconnect_profile(id, cx)),
                _ => {
                    let other = desk.other.clone();
                    desk.tab.with(|app, cx| app.connect_profile(other, cx));
                }
            }
            let before = (desk.active(), desk.pin(0));
            let (session, follows) = desk.relay_ends(request, &profile, opens);
            if desk.uses(&profile, &session) || desk.is_unreachable(&profile) {
                wrong.push(format!("{change}, {opens}: installed or marked"));
            }
            if (desk.active(), desk.pin(0)) != before || follows != Some(false) {
                wrong.push(format!("{change}, {opens}: connected, {follows:?}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// The first one, through the old device, ends last.
#[gpui::test]
fn the_old_relay_device_never_replaces_the_new_one(cx: &mut TestAppContext) {
    for opens in [true, false] {
        let mut desk = Desk::open(&mut *cx);
        let old = desk.relayed(true);
        let first = desk.asks_relay(&old);
        let mut new = old.clone();
        new.route = via("new", None);
        ConnectionStore::global().change_in_memory(new.id.0, Some(new.clone()));
        let second = desk.asks_relay(&new);
        let (session, follows) = desk.relay_ends(second, &new, true);
        assert_eq!(follows, Some(true));
        desk.relay_ends(first, &old, opens);
        assert!(desk.uses(&new, &session), "{opens}");
        assert!(!desk.is_unreachable(&new), "{opens}");
        let route = desk
            .tab
            .with(|app, _| app.active_profile.clone().unwrap().route);
        assert_eq!(route, via("new", None));
    }
}

/// Nothing changed that matters, or the connection was never saved.
#[gpui::test]
fn a_relay_session_still_wanted_is_used(cx: &mut TestAppContext) {
    for what in ["nothing", "not saved", "another hint", "tab left"] {
        let mut desk = Desk::open(&mut *cx);
        let profile = desk.relayed(what != "not saved");
        let request = desk.asks_relay(&profile);
        match what {
            "another hint" => {
                let mut saved = profile.clone();
                saved.route = via("old", Some("relay2.example"));
                ConnectionStore::global().change_in_memory(saved.id.0, Some(saved));
            }
            "tab left" => desk.tab.with(|app, cx| app.new_tab(cx, None)),
            _ => {}
        }
        let window = desk.active();
        let (session, follows) = desk.relay_ends(request, &profile, true);
        assert_eq!(follows, Some(true), "{what}");
        assert!(desk.uses(&profile, &session), "{what}");
        assert_eq!(desk.pin(0), pin(&profile), "{what}");
        let expected = if what == "tab left" {
            window
        } else {
            pin(&profile)
        };
        assert_eq!(desk.active(), expected, "{what}");
    }
}

/// Two tabs want the same connection: each gets it.
#[gpui::test]
fn two_tabs_open_the_same_relay_session(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let profile = desk.relayed(true);
    let first = desk.asks_relay(&profile);
    let second_tab = desk.tab.with(|app, cx| {
        app.new_tab(cx, None);
        app.active_tab
    });
    let second = desk.asks_relay(&profile);
    for request in [second, first] {
        let (session, follows) = desk.relay_ends(request, &profile, true);
        assert_eq!(follows, Some(true));
        assert!(desk.uses(&profile, &session));
    }
    for tab in [0, second_tab] {
        assert_eq!(desk.pin(tab), pin(&profile));
    }
}

/// The sign-in fails: the run is over, and the status line says why.
#[gpui::test]
fn a_run_ends_with_the_failed_sign_in_it_waits_for(cx: &mut TestAppContext) {
    for relay in [false, true] {
        let mut desk = Desk::open(&mut *cx);
        let error = if relay {
            let profile = desk.relayed(true);
            let request = desk.asks_relay(&profile);
            let slot = desk.tab.with(|app, _| {
                app.begin_return_of_tab(crate::tabs::TabConnectionTarget::of(&profile))
            });
            desk.run_in(0, "SELECT a1");
            let result = Err(sqlly_core::DisplayMessage::raw("no relay"));
            desk.tab.with(|app, cx| {
                app.relay_opened(request, profile, result, cx, move |app, counts, cx| {
                    app.end_return_of_tab(slot, counts, cx);
                });
            });
            settle(&mut desk.tab);
            "no relay"
        } else {
            let picked = desk.other.clone();
            desk.picks(&picked);
            desk.run_in(0, "SELECT a1");
            end_sign_in(&mut desk.tab, Some(EXPIRED));
            EXPIRED
        };
        assert!(!desk.tab.with(|app, _| app.tabs[0].can_cancel()));
        assert_eq!(desk.tab.status(), error);
        assert_eq!(desk.sent("SELECT a1"), [] as [Pin; 0]);
    }
}

impl Desk<'_> {
    fn opens_workspace(&mut self) {
        self.explorer_lists_nothing();
        let app = self.tab.app.clone();
        self.tab.cx.update(|window, cx| {
            app.update(cx, |app, cx| {
                app.apply_workspace_session(Default::default(), window, cx);
            });
        });
        settle(&mut self.tab);
    }

    /// The script ends in another database, as the server says last.
    fn done_in(&mut self, database: &str) {
        for statement in self.tab.server.running.lock().unwrap().iter() {
            let name = database.to_string();
            statement.tell(QueryEvent::DatabaseChanged { name });
        }
        self.done();
    }
}

/// Its first tab gets the id of the old one.
#[gpui::test]
fn another_workspace_opened_during_a_sign_in(cx: &mut TestAppContext) {
    for (picks, runs) in [(true, true), (true, false), (false, true), (false, false)] {
        let mut desk = Desk::open(&mut *cx);
        let elsewhere = desk.other.clone();
        let id = desk.tab.with(|app, _| app.tabs[0].id.clone());
        if picks {
            desk.picks(&elsewhere);
        } else {
            // Its own connection comes back.
            desk.agent_opens(&elsewhere);
            desk.tab.with(|app, _| app.late_sign_ins = Some(Vec::new()));
            desk.select(0);
        }
        assert_eq!(waiting(&mut desk.tab), 1);
        if runs {
            desk.run_in(0, "SELECT a1");
        }
        desk.opens_workspace();
        assert_eq!(desk.tab.with(|app, _| app.tabs[0].id.clone()), id);
        let place = (desk.active(), desk.pin(0));
        let said = desk.tab.with(|app, _| app.said_in_corner.len());
        // What a new connection sends. Reads for the agent can still follow.
        let first = desk.tab.profile.database_type.trivial_query();
        let sent = desk.sent(first);
        desk.all_signed_in();
        assert_eq!((desk.active(), desk.pin(0)), place, "{picks} {runs}");
        assert_eq!(said, usize::from(runs));
        assert_eq!(desk.sent(first), sent);
        assert_eq!(desk.sent("SELECT a1"), [] as [Pin; 0]);
    }
}

/// A script and a question from the old workspace do not reach the new tab,
/// which has the same id and is on the same connection.
#[gpui::test]
fn what_another_workspace_leaves_behind(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let shop = desk.tab.profile.clone();
    desk.run_in(0, "USE hr");
    desk.opens_workspace();
    let again = shop.clone();
    desk.tab.with(|app, cx| app.connect_profile(again, cx));
    desk.done_in("hr");
    assert_eq!((desk.active(), desk.pin(0)), (pin(&shop), pin(&shop)));
    assert!(!desk.tab.with(|app, _| app.tabs[0].can_cancel()));

    desk.tab.with(|app, _| asks_first(app));
    desk.run_in(0, DELETE);
    assert!(
        desk.tab
            .with(|app, _| app.pending.mutation_review.is_some())
    );
    desk.opens_workspace();
    desk.tab.with(|app, cx| {
        app.connect_profile(shop, cx);
        app.confirm_mutation(cx);
    });
    settle(&mut desk.tab);
    assert_eq!(desk.sent(DELETE), [] as [Pin; 0]);
}

/// The script's `USE` ends after the person picked another database.
#[gpui::test]
fn a_database_picked_during_a_script_stays(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    desk.run_in(0, "USE hr; SELECT a FROM t");
    desk.tab
        .with(|app, cx| app.switch_database("stock".into(), cx));
    desk.done_in("hr");
    let stock = pin(&database("stock", &desk.tab.profile));
    assert_eq!((desk.active(), desk.pin(0)), (stock.clone(), stock));
    assert!(!desk.edits_rows("save"), "its rows are from hr");
    let status = desk.tab.status();
    assert!(
        status.contains("hr") && status.contains("stock"),
        "{status}"
    );
}

/// Saved twice, and the first sign-in ends last.
#[gpui::test]
fn the_settings_saved_last_count(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    desk.explorer_lists_nothing();
    desk.tab.with(|app, _| app.late_sign_ins = Some(Vec::new()));
    for server in ["one.example", "two.example"] {
        let mut saved = desk.tab.profile.clone();
        saved.server = server.into();
        ConnectionStore::global().change_in_memory(saved.id.0, Some(saved.clone()));
        desk.tab.with(|app, cx| app.adopt_saved_profile(saved, cx));
    }
    assert_eq!(waiting(&mut desk.tab), 2);
    desk.tab.with(|app, cx| {
        let mut ends = app.late_sign_ins.take().unwrap();
        while let Some(end) = ends.pop() {
            end(app, None, cx);
        }
    });
    settle(&mut desk.tab);
    let server = desk
        .tab
        .with(|app, _| app.active_profile.clone().map(|p| p.server));
    assert_eq!(server.as_deref(), Some("two.example"));
}

impl Desk<'_> {
    /// Saves the connection of tab 0, with its sign-in held back or not.
    fn saves(&mut self, held: bool, change: impl FnOnce(&mut ConnectionProfile)) {
        let mut saved = self.tab.profile.clone();
        change(&mut saved);
        ConnectionStore::global().change_in_memory(saved.id.0, Some(saved.clone()));
        let others = self.tab.with(|app, _| app.late_sign_ins.take());
        self.tab.with(|app, cx| {
            app.late_sign_ins = held.then(Vec::new);
            app.adopt_saved_profile(saved, cx);
            if let Some(others) = others {
                app.late_sign_ins.get_or_insert_default().extend(others);
            }
        });
        settle(&mut self.tab);
    }
}

/// The run itself renews its sign-in, with a copy of the connection.
#[gpui::test]
fn settings_saved_while_a_run_renews_its_sign_in(cx: &mut TestAppContext) {
    for what in ["name", "server", "read only", "rollback", "deleted"] {
        for held in [false, true] {
            let mut desk = Desk::open(&mut *cx);
            desk.explorer_lists_nothing();
            let own = pin(&desk.tab.profile);
            desk.tab.with(|app, _| app.late_sign_ins = Some(Vec::new()));
            desk.run_in(0, "SELECT a1");
            assert_eq!(waiting(&mut desk.tab), 1);
            if what == "deleted" {
                ConnectionStore::global().change_in_memory(desk.tab.profile.id.0, None);
            } else {
                desk.saves(held, |saved| match what {
                    "name" => saved.name = "Renamed".into(),
                    "server" => saved.server = "moved.example".into(),
                    "read only" => saved.block_all_but_select = true,
                    _ => saved.auto_wrap_rollback = true,
                });
            }
            desk.all_signed_in();
            let expected = if what == "name" { vec![own] } else { vec![] };
            assert_eq!(desk.sent("SELECT a1"), expected, "{what}, {held}");
            let said = desk.tab.with(|app, _| app.said_in_corner.len());
            assert_eq!(said, usize::from(what != "name"), "{what}, {held}");
        }
    }
}

/// Run right after saving: the sign-in with the new settings is still on its
/// way, or it failed.
#[gpui::test]
fn a_run_goes_with_the_settings_saved_before_it(cx: &mut TestAppContext) {
    for failed in [false, true] {
        let mut desk = Desk::open(&mut *cx);
        desk.explorer_lists_nothing();
        let own = pin(&desk.tab.profile);
        desk.saves(true, |saved| {
            saved.server = "moved.example".into();
            saved.auto_wrap_rollback = true;
        });
        if failed {
            end_sign_in(&mut desk.tab, Some(EXPIRED));
            // It fails again: the run ends with the error.
            desk.run_in(0, "SELECT a1");
            assert_eq!(waiting(&mut desk.tab), 1);
            end_sign_in(&mut desk.tab, Some(EXPIRED));
            desk.tab.with(|app, _| {
                assert!(app.tabs[0].waiting_runs.is_empty());
                assert!(app.status_level == crate::app::StatusLevel::Error);
            });
        }
        desk.run_in(0, "SELECT a1");
        assert_eq!(waiting(&mut desk.tab), 1, "{failed}");
        assert_eq!(desk.sent("SELECT a1"), [] as [Pin; 0], "{failed}");
        desk.all_signed_in();
        assert_eq!(desk.sent("SELECT a1"), [own], "{failed}: once");
        assert!(desk.is_rolled_back("SELECT a1"), "{failed}");
        let server = desk
            .tab
            .with(|app, _| app.active_profile.clone().map(|p| p.server));
        assert_eq!(server.as_deref(), Some("moved.example"));
    }
}

/// Confirmed while the sign-in with the new settings is still on its way.
#[gpui::test]
fn a_confirmed_run_never_goes_with_old_settings(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    desk.explorer_lists_nothing();
    desk.tab.with(|app, _| asks_first(app));
    desk.run_in(0, DELETE);
    assert!(
        desk.tab
            .with(|app, _| app.pending.mutation_review.is_some())
    );
    desk.saves(true, |saved| saved.block_all_but_select = true);
    desk.tab.with(|app, cx| app.confirm_mutation(cx));
    desk.all_signed_in();
    assert_eq!(desk.sent(DELETE), [] as [Pin; 0]);
}

impl Desk<'_> {
    /// Another connection is picked in tab 0 and Run is pressed while it still
    /// signs in. `meanwhile` happens before the sign-in ends.
    fn runs_while_it_signs_in(
        &mut self,
        meanwhile: impl FnOnce(&mut AppView, &mut Context<AppView>),
    ) {
        let picked = self.other.clone();
        self.tab.with(|app, cx| {
            app.late_sign_ins = Some(Vec::new());
            app.connect_profile(picked, cx);
        });
        self.run_in(0, "SELECT a1");
        assert_eq!(self.sent("SELECT a1"), [] as [Pin; 0]);
        // What happens meanwhile needs no sign-in of its own.
        let held = self.tab.with(|app, _| app.late_sign_ins.take());
        self.tab.with(meanwhile);
        settle(&mut self.tab);
        self.tab.with(|app, _| app.late_sign_ins = held);
        self.all_signed_in();
    }
}

/// The new settings are already stored when the older copy is picked; Run is
/// pressed, and then the app takes the new settings over. All of it goes by
/// the new ones.
#[gpui::test]
fn settings_saved_during_the_sign_in(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let old = desk.other.clone();
    let mut saved = old.clone();
    saved.server = "moved.example".into();
    ConnectionStore::global().change_in_memory(saved.id.0, Some(saved.clone()));
    desk.runs_while_it_signs_in(move |app, cx| app.adopt_saved_profile(saved, cx));
    let window = desk.tab.with(|app, _| app.active_profile.clone().unwrap());
    assert_eq!(
        (window.id, window.server.as_str()),
        (old.id, "moved.example")
    );
    assert_eq!(desk.sent("SELECT a1"), [] as [Pin; 0]);
    desk.run_in(0, "SELECT a1");
    desk.all_signed_in();
    assert_eq!(desk.sent("SELECT a1"), [pin(&old)]);
}

/// The usual order: picked first, saved afterwards.
#[gpui::test]
fn settings_saved_after_the_pick(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let mut saved = desk.other.clone();
    saved.server = "moved.example".into();
    desk.runs_while_it_signs_in(move |app, cx| {
        ConnectionStore::global().change_in_memory(saved.id.0, Some(saved.clone()));
        app.adopt_saved_profile(saved, cx);
    });
    assert_eq!(desk.sent("SELECT a1"), [] as [Pin; 0]);
}

/// "Ask first" was switched on in the same save.
#[gpui::test]
fn an_older_copy_that_is_picked_gets_the_saved_rules(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let old = desk.other.clone();
    let mut saved = old.clone();
    saved.confirm_data_changes = true;
    ConnectionStore::global().change_in_memory(saved.id.0, Some(saved));
    desk.picks(&old);
    desk.all_signed_in();
    desk.run_in(0, DELETE);
    assert!(
        desk.tab
            .with(|app, _| app.pending.mutation_review.is_some())
    );
    desk.all_signed_in();
    assert_eq!(desk.sent(DELETE), [] as [Pin; 0]);
}

/// A role, warehouse or schema is no other database: the rows belong to the
/// database the run began in.
#[gpui::test]
fn use_of_something_else_than_a_database(cx: &mut TestAppContext) {
    use sqlly_core::DatabaseType;
    enter_runtime();
    let mut wrong = Vec::new();
    for (engine, script) in [
        (DatabaseType::Snowflake, "SELECT a FROM t"),
        (DatabaseType::Snowflake, "USE WAREHOUSE w; SELECT a FROM t"),
        (DatabaseType::Snowflake, "USE ROLE r; SELECT a FROM t"),
        (DatabaseType::Snowflake, "USE SCHEMA s; SELECT a FROM t"),
        (
            DatabaseType::Snowflake,
            "USE DATABASE sales; SELECT a FROM t",
        ),
        (DatabaseType::Databricks, "USE SCHEMA s; SELECT a FROM t"),
        (DatabaseType::DuckDb, "USE main; SELECT a FROM t"),
    ] {
        let mut desk = Desk::open(&mut *cx);
        let mut start = desk.tab.profile.clone();
        start.database_type = engine;
        ConnectionStore::global().change_in_memory(start.id.0, Some(start.clone()));
        let began_in = start.database.clone();
        desk.tab.with(|app, cx| {
            app.connect_profile(start, cx);
            app.tabs[0].transaction_mode = crate::tabs::TransactionMode::Auto;
        });
        desk.run_in(0, script);
        desk.done();
        let rows_in = desk.tab.with(|app, cx| {
            let results = app.tabs[0].results.clone();
            app.profile_of_rows(&results, cx).and_then(|p| p.database)
        });
        if rows_in != began_in {
            wrong.push(format!("{engine:?} {script}: rows from {rows_in:?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// A saved tunnel is looked up when a statement is sent, so another one, or
/// none, is another way.
#[gpui::test]
fn a_saved_tunnel_is_part_of_the_way(cx: &mut TestAppContext) {
    for what in ["edited", "removed", "missing"] {
        let mut desk = Desk::open(&mut *cx);
        desk.explorer_lists_nothing();
        let through = |host: &str| sqlly_core::TransportChain {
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
            chain: through("bastion.example"),
        };
        let store = ConnectionStore::global();
        store.upsert_tunnel_profile(tunnel.clone());
        let mut shop = desk.tab.profile.clone();
        shop.tunnel_profile = Some(tunnel.id);
        store.change_in_memory(shop.id.0, Some(shop.clone()));
        let own = pin(&shop);
        desk.tab
            .with(|app, cx| app.connect_profile(shop.clone(), cx));
        desk.goes(0, "SELECT a FROM t", &own);
        assert!(desk.edits_rows(ROW_EDITS[0]), "{what}");
        desk.all_signed_in();

        desk.tab.with(|app, _| app.late_sign_ins = Some(Vec::new()));
        desk.run_in(0, "SELECT a1");
        assert_eq!(waiting(&mut desk.tab), 1, "{what}");
        if what == "edited" {
            tunnel.chain = through("other.example");
            store.upsert_tunnel_profile(tunnel);
        } else {
            store.remove_tunnel_profile(tunnel.id);
        }
        if what == "missing" {
            store.change_in_memory(shop.id.0, Some(shop));
        }
        desk.all_signed_in();
        assert_eq!(desk.sent("SELECT a1"), [] as [Pin; 0], "{what}");
        let missing = crate::localization::text("connections.store.tunnel_profile_missing");
        assert_eq!(desk.tab.status() == missing, what == "missing", "{what}");

        // Nobody can say that these rows are from where the window is now.
        for edit in ROW_EDITS {
            assert!(!desk.edits_rows(edit), "{edit}, {what}");
        }
        // Run again goes the new way, if there is one.
        desk.run_in(0, "SELECT a2");
        desk.all_signed_in();
        let expected = if what == "missing" { vec![] } else { vec![own] };
        assert_eq!(desk.sent("SELECT a2"), expected, "{what}");
    }
}

/// A session that is open belongs to the device it was opened with.
#[gpui::test]
fn another_relay_device_never_gets_the_old_session(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    desk.explorer_lists_nothing();
    let mut far = desk.third();
    let through = |device: &str| sqlly_core::connection::ConnectionRoute::ViaRelay {
        relay_device_id: device.into(),
        pair_id: "pair".into(),
        relay_hint: None,
    };
    far.route = through("old");
    let server = desk.tab.server.clone();
    let opens = move |app: &mut AppView, profile: &ConnectionProfile| {
        let mut services = sqlly_services::remote::unavailable_services("test");
        services.queries = server.clone();
        app.service_router.install(profile, services);
    };
    let store = ConnectionStore::global();
    store.change_in_memory(far.id.0, Some(far.clone()));
    desk.tab.with(|app, cx| {
        opens(app, &far);
        app.connect_profile(far.clone(), cx);
    });
    desk.goes(0, "SELECT a1", &pin(&far));

    let mut saved = far.clone();
    saved.route = through("new");
    store.change_in_memory(saved.id.0, Some(saved.clone()));
    desk.run_in(0, "SELECT a2");
    desk.all_signed_in();
    let adopted = saved.clone();
    desk.tab
        .with(|app, cx| app.adopt_saved_profile(adopted, cx));
    desk.run_in(0, "SELECT a2");
    desk.all_signed_in();
    assert_eq!(desk.sent("SELECT a2"), [] as [Pin; 0]);

    desk.tab.with(|app, cx| {
        assert!(!app.is_open_for(&saved), "a new session is needed");
        opens(app, &saved);
        app.connect_profile(saved.clone(), cx);
        assert!(app.is_open_for(&saved));
    });
    desk.goes(0, "SELECT a3", &pin(&saved));
}

/// The toolbar of another window saves the role it picks with the connection.
#[gpui::test]
fn a_role_picked_in_another_window_stays_there(cx: &mut TestAppContext) {
    enter_runtime();
    let mut desk = Desk::open(cx);
    desk.explorer_lists_nothing();
    let mut shop = desk.tab.profile.clone();
    shop.database_type = sqlly_core::DatabaseType::Snowflake;
    let role = |profile: &mut ConnectionProfile, role: &str| {
        let own = sqlly_core::warehouse::SnowflakeSettings {
            role: Some(role.into()),
            warehouse: Some(format!("{role}_WH")),
            ..Default::default()
        };
        profile.warehouse = Some(sqlly_core::WarehouseSettings::Snowflake(own));
    };
    role(&mut shop, "ANALYST");
    let store = ConnectionStore::global();
    store.change_in_memory(shop.id.0, Some(shop.clone()));
    let own = pin(&shop);
    let first = shop.clone();
    desk.tab.with(|app, cx| app.connect_profile(first, cx));
    let sent_as = |desk: &Desk| {
        let roles = desk.tab.server.roles.lock().unwrap();
        roles.last().cloned().flatten()
    };

    role(&mut shop, "ADMIN");
    store.change_in_memory(shop.id.0, Some(shop.clone()));
    desk.goes(0, "SELECT a1", &own);
    assert_eq!(sent_as(&desk).as_deref(), Some("ANALYST"));

    // While a run waits for its sign-in.
    desk.tab.with(|app, _| app.late_sign_ins = Some(Vec::new()));
    desk.run_in(0, "SELECT a2");
    assert_eq!(waiting(&mut desk.tab), 1);
    role(&mut shop, "SYSADMIN");
    store.change_in_memory(shop.id.0, Some(shop.clone()));
    desk.all_signed_in();
    assert_eq!(desk.sent("SELECT a2"), std::slice::from_ref(&own));
    assert_eq!(sent_as(&desk).as_deref(), Some("ANALYST"));
    desk.done();

    // Another server counts and comes with its own role. A role saved while it
    // signs in does not count.
    shop.server = "moved.example".into();
    store.change_in_memory(shop.id.0, Some(shop.clone()));
    desk.run_in(0, "SELECT a3");
    assert_eq!(waiting(&mut desk.tab), 1);
    role(&mut shop, "ADMIN");
    store.change_in_memory(shop.id.0, Some(shop.clone()));
    desk.all_signed_in();
    assert_eq!(desk.sent("SELECT a3"), [own]);
    assert_eq!(sent_as(&desk).as_deref(), Some("SYSADMIN"));
    desk.done();
    let window = |desk: &mut Desk| {
        let profile = desk.tab.with(|app, _| app.active_profile.clone().unwrap());
        (profile.server.clone(), role_of(&profile))
    };
    let now = window(&mut desk);
    assert_eq!(now, ("moved.example".into(), Some("SYSADMIN".into())));

    // A role picked for the old server does not get to the new one.
    desk.tab.with(|app, _| app.late_sign_ins = Some(Vec::new()));
    shop.server = "newer.example".into();
    role(&mut shop, "READER");
    store.change_in_memory(shop.id.0, Some(shop.clone()));
    desk.tab.with(|app, cx| {
        app.adopt_saved_profile(shop.clone(), cx);
        role(app.active_profile.as_mut().unwrap(), "ACCOUNTADMIN");
    });
    desk.all_signed_in();
    let now = window(&mut desk);
    assert_eq!(now, ("newer.example".into(), Some("READER".into())));

    role(&mut shop, "ADMIN");
    store.change_in_memory(shop.id.0, Some(shop.clone()));
    // The editor of this window: what is entered there applies.
    desk.tab
        .with(|app, cx| app.adopt_saved_profile(shop.clone(), cx));
    desk.all_signed_in();
    assert_eq!(window(&mut desk).1.as_deref(), Some("ADMIN"));

    // The same server, now production.
    shop.production_override = Some(true);
    role(&mut shop, "READER");
    store.change_in_memory(shop.id.0, Some(shop.clone()));
    desk.run_in(0, "SELECT a4");
    desk.all_signed_in();
    assert_eq!(desk.sent("SELECT a4"), [pin(&shop)]);
    assert_eq!(sent_as(&desk).as_deref(), Some("READER"));
}

const SUGGESTED: [&str; 3] = [
    "SELECT s1",
    "INSERT INTO t (id, a) VALUES (1, 2)",
    "UPDATE t SET a = 1 WHERE id = 2",
];

/// It runs on the window's connection, in a tab of its own: the restored one
/// keeps its text, its undo steps and its connection.
#[gpui::test]
fn a_suggestion_with_a_restored_tab_in_front(cx: &mut TestAppContext) {
    for sql in SUGGESTED {
        let mut desk = Desk::open(&mut *cx);
        let own = pin(&desk.tab.profile);
        let hr = database("hr", &desk.tab.profile);
        // Another server under the same name, with a database of the same name.
        let mut namesake = desk.third();
        namesake.name = desk.tab.profile.name.clone();
        namesake.database = desk.tab.profile.database.clone();
        ConnectionStore::global().change_in_memory(namesake.id.0, Some(namesake.clone()));
        for elsewhere in [desk.third(), hr, namesake] {
            let index = desk.restored(&elsewhere);
            desk.type_in(index, "SELECT kept");
            desk.select(index);
            let before = desk.text_of(index);
            desk.runs_suggestion(sql);
            desk.is_sent_only_to(sql, &own);
            assert_eq!(desk.text_of(index), before, "{sql}");
            assert_eq!(desk.pin(index), pin(&elsewhere), "{sql}");
            assert_eq!(desk.active(), own, "{sql}");
            desk.done();
            desk.tab.server.sent_to.lock().unwrap().clear();
            desk.select(0);
        }
        // A tab on the window's connection takes it itself.
        let tabs = desk.tab.with(|app, _| app.tabs.len());
        desk.runs_suggestion(sql);
        desk.is_sent_only_to(sql, &own);
        assert_eq!(desk.text_of(0).0, sql);
        assert_eq!(desk.tab.with(|app, _| app.tabs.len()), tabs);
    }
}

/// A tool in front has no text of its own to run: the suggestion gets a tab.
#[gpui::test]
fn a_suggestion_with_a_tool_in_front(cx: &mut TestAppContext) {
    for sql in SUGGESTED {
        let mut desk = Desk::open(&mut *cx);
        let own = pin(&desk.tab.profile);
        let tool = desk.tab.with(|app, cx| {
            app.open_sql_to_kql_tab(cx);
            app.active_tab
        });
        let before = desk.text_of(tool);
        desk.runs_suggestion(sql);
        desk.is_sent_only_to(sql, &own);
        assert_eq!(desk.text_of(tool), before, "{sql}");
        let front = desk.tab.with(|app, _| app.active_tab);
        assert_ne!(front, tool, "{sql}");
        assert_eq!(desk.text_of(front).0, sql);
    }
}

/// Neither the server just chosen for the tab in front nor its text is what
/// the suggestion was made for.
#[gpui::test]
fn a_suggestion_while_the_tab_signs_in_elsewhere(cx: &mut TestAppContext) {
    use crate::ai_panel::AiPanelEvent;
    for sql in SUGGESTED {
        let sql = || sql.to_string();
        let ways = [
            AiPanelEvent::RunSql(sql()),
            AiPanelEvent::OpenInlineResultInTab { sql: sql() },
            AiPanelEvent::ProposeWrite { sql: sql() },
        ];
        for (way, event) in ways.into_iter().enumerate() {
            let mut desk = Desk::open(&mut *cx);
            let own = pin(&desk.tab.profile);
            let picked = desk.other.clone();
            let chosen = pin(&picked);
            desk.type_in(0, "SELECT kept");
            let before = desk.text_of(0);
            desk.tab.with(|app, cx| {
                app.late_sign_ins = Some(Vec::new());
                app.connect_profile(picked, cx);
            });
            assert_eq!(waiting(&mut desk.tab), 1);
            desk.panel_sends(event);
            desk.signed_in(None);
            desk.is_sent_only_to(&sql(), &own);
            assert_eq!(desk.text_of(0), before, "{way}");
            assert_eq!((desk.pin(0), desk.active()), (chosen, own), "{way}");
        }
    }
}

/// The window goes to another server while the sign-in is renewed.
#[gpui::test]
fn a_suggestion_does_not_follow_the_window(cx: &mut TestAppContext) {
    for sql in SUGGESTED {
        let mut desk = Desk::open(&mut *cx);
        let own = pin(&desk.tab.profile);
        let live = desk.other.clone();
        desk.agent_opens(&live);
        desk.select(0);
        let prod = desk.third();
        let index = desk.restored(&prod);
        desk.select(index);
        desk.tab.with(|app, _| app.late_sign_ins = Some(Vec::new()));
        desk.runs_suggestion(sql);
        desk.select(1);
        assert_eq!(waiting(&mut desk.tab), 2);
        desk.tab.with(|app, cx| {
            let mut held = app.late_sign_ins.take().expect("held back");
            held.remove(1)(app, None, cx);
            assert_eq!(app.active_profile.as_ref().map(|p| p.id), Some(live.id));
            held.remove(0)(app, None, cx);
        });
        settle(&mut desk.tab);
        desk.is_sent_only_to(sql, &own);
        assert_eq!(desk.active(), pin(&live), "{sql}");
    }
}

const FIRST_RUNS: [&str; 3] = [
    "SELECT a1",
    "INSERT INTO t (id, a) VALUES (1, 2)",
    "UPDATE t SET a = 1 WHERE id = 2",
];

impl Desk<'_> {
    /// Run, pressed `times` times before anything else can happen.
    fn presses_run(&mut self, index: usize, times: usize) {
        self.tab.with(|app, cx| {
            for _ in 0..times {
                app.execute_query(index, cx);
            }
        });
    }

    /// What was sent of a text about `t`, `a1` and `a3`.
    fn statements_from_text(&self) -> Vec<(String, uuid::Uuid, Option<String>)> {
        let sent = self.tab.server.sent_to.lock().unwrap();
        let own = |sql: &str| {
            ["a1", "UPDATE t", "a3"]
                .iter()
                .any(|part| sql.contains(part))
        };
        sent.iter().filter(|(sql, ..)| own(sql)).cloned().collect()
    }

    fn time_passes(&mut self, millis: u64) {
        let time = std::time::Duration::from_millis(millis);
        self.tab.cx.executor().advance_clock(time);
        self.tab.cx.run_until_parked();
    }
}

/// The window shows another server or database until then, so the first Run
/// connects and sends nothing, and the second one runs it there once.
#[gpui::test]
fn the_first_run_of_a_restored_tab_only_connects(cx: &mut TestAppContext) {
    for sql in FIRST_RUNS {
        for same_server in [false, true] {
            let mut desk = Desk::open(&mut *cx);
            let shop = desk.tab.profile.clone();
            let own = if same_server {
                database("hr", &shop)
            } else {
                desk.third()
            };
            let index = desk.restored(&own);
            desk.select(index);
            assert_eq!(desk.active(), pin(&shop));
            desk.only_connects(index, sql, &pin(&own));
            desk.goes(index, sql, &pin(&own));
        }
    }
}

/// A double press or a held key: nobody has read by then where it would run.
#[gpui::test]
fn a_quick_second_press_does_not_count(cx: &mut TestAppContext) {
    let sql = FIRST_RUNS[2];
    for same_server in [false, true] {
        let mut desk = Desk::open(&mut *cx);
        let own = if same_server {
            database("hr", &desk.tab.profile)
        } else {
            desk.third()
        };
        let index = desk.restored(&own);
        desk.type_in(index, sql);
        desk.select(index);
        desk.presses_run(index, 3);
        // Each press begins the pause again.
        for _ in 0..5 {
            desk.time_passes(700);
            desk.presses_run(index, 1);
        }
        assert_eq!(desk.sent(sql), [] as [Pin; 0]);
        let notes = desk.tab.with(|app, _| app.said_in_corner.len());
        assert_eq!(notes, 1, "it stays, and is not said again");
        desk.time_passes(1100);
        desk.goes(index, sql, &pin(&own));
    }
}

#[gpui::test]
fn presses_during_the_sign_in_do_not_count(cx: &mut TestAppContext) {
    let sql = FIRST_RUNS[2];
    let mut desk = Desk::open(cx);
    let prod = desk.third();
    let index = desk.restored(&prod);
    desk.type_in(index, sql);
    desk.select(index);
    desk.tab.with(|app, _| app.late_sign_ins = Some(Vec::new()));
    for _ in 0..4 {
        desk.presses_run(index, 2);
        desk.time_passes(3000);
    }
    assert_eq!(waiting(&mut desk.tab), 1, "one sign-in");
    desk.tab.with(|app, cx| {
        let end = app.late_sign_ins.take().unwrap().remove(0);
        end(app, None, cx);
        app.execute_query(index, cx);
    });
    desk.time_passes(100);
    assert_eq!(desk.sent(sql), [] as [Pin; 0]);
    desk.says_run_again();
    desk.time_passes(1100);
    desk.goes(index, sql, &pin(&prod));
}

/// The key repeats about every 75 ms, for much longer than the pause, and the
/// sign-in takes long as well.
#[gpui::test]
fn a_held_key_only_connects(cx: &mut TestAppContext) {
    let sql = FIRST_RUNS[2];
    for slow in [false, true] {
        let mut desk = Desk::open(&mut *cx);
        let prod = desk.third();
        let index = desk.restored(&prod);
        desk.type_in(index, sql);
        desk.select(index);
        let holds = |desk: &mut Desk| {
            for _ in 0..60 {
                desk.presses_run(index, 1);
                desk.time_passes(75);
            }
        };
        if slow {
            desk.tab.with(|app, _| app.late_sign_ins = Some(Vec::new()));
            holds(&mut desk);
            assert_eq!(waiting(&mut desk.tab), 1, "one sign-in");
            desk.tab.with(|app, cx| {
                let end = app.late_sign_ins.take().unwrap().remove(0);
                end(app, None, cx);
            });
        }
        holds(&mut desk);
        assert_eq!(desk.sent(sql), [] as [Pin; 0], "slow {slow}");
        desk.says_run_again();
        desk.time_passes(1100);
        desk.goes(index, sql, &pin(&prod));
    }
}

/// Only what is selected, or up to the cursor: the second Run decides anew.
#[gpui::test]
fn part_of_a_restored_tab_runs_the_second_time(cx: &mut TestAppContext) {
    let text = "SELECT a1;\nUPDATE t SET a = 1 WHERE id = 2;\nSELECT a3";
    let update = "UPDATE t SET a = 1 WHERE id = 2";
    for statement in [false, true] {
        let mut desk = Desk::open(&mut *cx);
        let prod = desk.third();
        let index = desk.restored(&prod);
        desk.type_in(index, text);
        desk.select(index);
        let start = text.find(update).unwrap();
        for sent in [0, 1] {
            desk.tab.with(|app, cx| {
                if statement {
                    app.pending.run_statement_offset = Some(start + 3);
                } else {
                    let editor = app.tabs[index].editor.clone();
                    editor.update(cx, |editor, cx| {
                        editor.adopt_caret_state(start + update.len(), Some(start), cx);
                    });
                }
                app.execute_query(index, cx);
                assert_eq!(app.pending.run_statement_offset, None);
            });
            settle(&mut desk.tab);
            assert_eq!(desk.statements_from_text().len(), sent);
        }
        let all = desk.statements_from_text();
        assert!(all[0].0.contains(update) && !all[0].0.contains("SELECT"));
        assert_eq!(all[0].1, prod.id.0);
    }
}

/// An actual plan runs the statement, too.
#[gpui::test]
fn the_first_plan_of_a_restored_tab_only_connects(cx: &mut TestAppContext) {
    use crate::execution_plan_view::PlanKind;
    for kind in [PlanKind::Actual, PlanKind::Estimated] {
        for same_server in [false, true] {
            let mut desk = Desk::open(&mut *cx);
            let own = if same_server {
                database("hr", &desk.tab.profile)
            } else {
                desk.third()
            };
            let index = desk.restored(&own);
            desk.type_in(index, "SELECT a FROM t");
            desk.select(index);
            let plans = |desk: &mut Desk| {
                desk.tab.with(|app, cx| {
                    app.explain_query_kind(kind, cx);
                    let results = app.tabs[index].results.read(cx);
                    results.is_capturing_execution_plan(cx)
                })
            };
            assert!(!plans(&mut desk));
            assert_eq!(desk.active(), pin(&own));
            desk.says_run_again();
            assert!(!plans(&mut desk), "pressed twice");
            desk.time_passes(1100);
            assert!(plans(&mut desk));
        }
    }
}

/// While its sign-in is renewed the tab gets another connection: the change is
/// not made on the one it has left.
#[gpui::test]
fn a_tab_moved_while_its_sign_in_is_renewed(cx: &mut TestAppContext) {
    let sql = FIRST_RUNS[2];
    for how in ["stays", "tab and back", "server", "database"] {
        let mut desk = Desk::open(&mut *cx);
        let own = pin(&desk.tab.profile);
        let second = desk.restored(&desk.tab.profile.clone());
        desk.tab.with(|app, _| app.late_sign_ins = Some(Vec::new()));
        desk.run_in(0, sql);
        assert_eq!(waiting(&mut desk.tab), 1);
        assert!(desk.tab.with(|app, _| app.tabs[0].can_cancel()), "{how}");
        let held = desk.tab.with(|app, _| app.late_sign_ins.take());
        match how {
            "server" => {
                let picked = desk.other.clone();
                desk.tab.with(|app, cx| app.connect_profile(picked, cx));
            }
            "database" => desk
                .tab
                .with(|app, cx| app.switch_database("hr".into(), cx)),
            "tab and back" => {
                desk.select(second);
                desk.select(0);
            }
            _ => {}
        }
        desk.tab.with(|app, _| app.late_sign_ins = held);
        desk.all_signed_in();
        if matches!(how, "server" | "database") {
            assert_eq!(desk.sent(sql), [] as [Pin; 0], "{how}");
            desk.nothing_was_run();
        } else {
            assert_eq!(desk.sent(sql), [own], "{how}: once");
        }
    }
}

/// The tab in front may get another server than the suggestion was made for.
#[gpui::test]
fn a_suggestion_in_a_window_without_a_connection(cx: &mut TestAppContext) {
    for sql in SUGGESTED {
        for signs_in in [true, false] {
            let mut desk = Desk::open(&mut *cx);
            let prod = desk.third();
            let index = desk.restored(&prod);
            desk.type_in(index, "SELECT kept");
            desk.select(index);
            desk.tab.with(|app, cx| {
                app.active_profile = None;
                app.late_sign_ins = Some(Vec::new());
                if signs_in {
                    app.connect_profile(prod, cx);
                }
            });
            assert_eq!(waiting(&mut desk.tab), usize::from(signs_in));
            let before = desk.text_of(index);
            desk.runs_suggestion(sql);
            assert_eq!(desk.tab.status(), "No active connection");
            desk.all_signed_in();
            assert_eq!(desk.sent(sql), [] as [Pin; 0], "{signs_in}");
            assert_eq!(desk.text_of(index), before, "{signs_in}");
        }
    }
}

/// The tab in front is in the same place, so the suggestion waits in it.
#[gpui::test]
fn a_suggestion_while_the_window_signs_in_again(cx: &mut TestAppContext) {
    for sql in SUGGESTED {
        let mut desk = Desk::open(&mut *cx);
        let shop = desk.tab.profile.clone();
        let tabs = desk.tab.with(|app, _| app.tabs.len());
        desk.picks(&shop);
        assert_eq!(waiting(&mut desk.tab), 1);
        desk.runs_suggestion(sql);
        desk.all_signed_in();
        desk.is_sent_only_to(sql, &pin(&shop));
        assert_eq!(desk.text_of(0).0, sql);
        assert_eq!(desk.tab.with(|app, _| app.tabs.len()), tabs);
    }
}

#[gpui::test]
fn a_suggestion_leaves_the_results_of_the_other_tab(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let own = pin(&desk.tab.profile);
    desk.goes(0, "SELECT kept", &own);
    let live = desk.other.clone();
    desk.agent_opens(&live);
    let results = desk.tab.with(|app, _| app.tabs[0].results.clone());
    let shown = |desk: &mut Desk| {
        let results = results.clone();
        desk.tab.with(move |_, cx| {
            let results = results.read(cx);
            let sql = results.current_run_sql().map(str::to_string);
            (results.run_generation(), sql)
        })
    };
    let before = shown(&mut desk);
    desk.tab.with(|app, _| app.late_sign_ins = Some(Vec::new()));
    desk.select(0);
    desk.runs_suggestion("SELECT s1");
    desk.all_signed_in();
    desk.is_sent_only_to("SELECT s1", &pin(&live));
    desk.done();
    assert_eq!(shown(&mut desk), before);
}

/// The rules are those of the window's connection, not of the tab in front.
#[gpui::test]
fn a_suggestion_is_run_by_the_rules_of_the_window(cx: &mut TestAppContext) {
    for rule in ["asks", "read only"] {
        let mut desk = Desk::open(&mut *cx);
        let own = pin(&desk.tab.profile);
        let mut shop = desk.tab.profile.clone();
        shop.confirm_data_changes = rule == "asks";
        shop.block_all_but_select = rule == "read only";
        ConnectionStore::global().change_in_memory(shop.id.0, Some(shop.clone()));
        desk.tab.with(|app, _| app.active_profile = Some(shop));
        let prod = desk.third();
        let index = desk.restored(&prod);
        desk.type_in(index, "SELECT kept");
        desk.select(index);
        desk.runs_suggestion(DELETE);
        assert_eq!(desk.sent(DELETE), [] as [Pin; 0], "{rule}");
        let asked = desk
            .tab
            .with(|app, _| app.pending.mutation_review.is_some());
        assert!(asked, "{rule}: {}", desk.tab.status());
        if rule == "asks" {
            desk.tab.with(|app, cx| app.confirm_mutation(cx));
            desk.is_sent_only_to(DELETE, &own);
        }
        assert_eq!(desk.text_of(index).0, "SELECT kept");
    }
}

/// In the place of the window a suggestion is part of the transaction that is
/// open in front; anywhere else it leaves it alone. It never ends one.
#[gpui::test]
fn a_suggestion_with_an_open_transaction_in_front(cx: &mut TestAppContext) {
    use crate::tabs::TransactionMode;
    for elsewhere in [true, false] {
        let mut desk = Desk::open(&mut *cx);
        let sales = desk.tab.profile.clone();
        desk.tab
            .with(|app, _| app.tabs[0].transaction_mode = TransactionMode::Manual);
        assert!(desk.tab.run(sales.clone()));
        let open = ManualTxState::Open { statements: 1 };
        desk.tab.server.set_all(open);
        let mut place = sales;
        if elsewhere {
            place = desk.other.clone();
            desk.agent_opens(&place);
            desk.tab.with(|app, _| app.late_sign_ins = Some(Vec::new()));
            desk.select(0);
        }
        desk.runs_suggestion(SUGGESTED[2]);
        desk.all_signed_in();
        desk.is_sent_only_to(SUGGESTED[2], &pin(&place));
        let ran_in = desk.front();
        assert_eq!(ran_in == 0, !elsewhere);
        desk.tab.with(|app, _| {
            assert!(app.tabs[0].manual_tx.is_some());
            assert!(app.tabs[0].transaction_mode == TransactionMode::Manual);
            assert_eq!(app.tabs[ran_in].manual_tx.is_some(), !elsewhere);
        });
        let mut log = desk.tab.server.log();
        log.retain(|entry| !entry.starts_with("execute"));
        assert_eq!(log, ["begin sales"], "neither committed nor rolled back");
    }
}

/// The tab is where the window is, and only its sign-in is renewed: here Run
/// waits, as nobody is taken anywhere.
#[gpui::test]
fn a_run_waits_for_the_same_place(cx: &mut TestAppContext) {
    for how in ["waits", "stopped", "edited", "left"] {
        let mut desk = Desk::open(&mut *cx);
        let own = pin(&desk.tab.profile);
        desk.rolls_back();
        let shop = desk.tab.with(|app, _| app.active_profile.clone().unwrap());
        let second = desk.restored(&shop);
        desk.picks(&shop);
        assert_eq!(waiting(&mut desk.tab), 1);
        desk.run_without_rollback(0, "SELECT a1");
        assert_eq!(desk.sent("SELECT a1"), [] as [Pin; 0], "{how}");
        assert!(desk.tab.with(|app, _| app.tabs[0].can_cancel()), "{how}");
        match how {
            "stopped" => desk.tab.with(|app, cx| app.cancel_query_no_window(cx)),
            "edited" => desk.type_in(0, "SELECT a2"),
            "left" => desk.select(second),
            _ => {}
        }
        desk.all_signed_in();
        assert!(
            !desk
                .tab
                .with(|app, _| app.pending.mutation_review.is_some())
        );
        // It is still its tab's text and connection if the person left it.
        if matches!(how, "waits" | "left") {
            assert_eq!(desk.sent("SELECT a1"), std::slice::from_ref(&own), "once");
            assert!(!desk.is_rolled_back("SELECT a1"));
            desk.done();
        } else {
            assert_eq!(desk.sent("SELECT a1"), [] as [Pin; 0], "{how}");
            assert_eq!(desk.sent("SELECT a2"), [] as [Pin; 0], "{how}");
        }
        if how == "edited" {
            desk.nothing_was_run();
        }
        desk.select(0);
        desk.all_signed_in();
        desk.tab.with(|app, _| app.late_sign_ins = None);
        desk.goes(0, "SELECT a3", &own);
        assert!(desk.is_rolled_back("SELECT a3"), "{how}");
    }
}

/// The timer or an agent runs something within the pause: the next press
/// comes no less early for that.
#[gpui::test]
fn a_refresh_does_not_end_the_pause(cx: &mut TestAppContext) {
    let sql = FIRST_RUNS[2];
    let mut desk = Desk::open(cx);
    let prod = desk.third();
    let index = desk.restored(&prod);
    desk.type_in(index, sql);
    desk.select(index);
    desk.presses_run(index, 1);
    desk.time_passes(100);
    assert_eq!(desk.active(), pin(&prod));
    let read = "SELECT 'refresh'".to_string();
    desk.tab.with(|app, cx| {
        let origin = crate::app::execute::ExecuteOrigin::AutoRefresh { sql: read };
        app.execute_query_with_origin(index, origin, cx);
        assert!(app.shows_run_again());
        app.execute_query(index, cx);
    });
    desk.time_passes(100);
    assert_eq!(desk.sent(sql), [] as [Pin; 0]);
}

/// It says "this tab" and names a place.
#[gpui::test]
fn the_note_goes_with_its_tab_and_place(cx: &mut TestAppContext) {
    for change in ["nothing", "tab", "connection", "database", "closed"] {
        let mut desk = Desk::open(&mut *cx);
        let prod = desk.third();
        let index = desk.restored(&prod);
        desk.select(index);
        desk.only_connects(index, "SELECT a1", &pin(&prod));
        assert!(desk.tab.with(|app, _| app.shows_run_again()), "{change}");
        let live = desk.other.clone();
        desk.tab.with(|app, cx| match change {
            "tab" => app.select_tab(0, cx),
            "connection" => app.connect_profile(live, cx),
            "database" => app.switch_database("hr".into(), cx),
            "closed" => app.close_tab_impl(index, cx),
            _ => cx.notify(),
        });
        settle(&mut desk.tab);
        let shows = desk.tab.with(|app, _| app.shows_run_again());
        assert_eq!(shows, change == "nothing", "{change}");
    }
}

/// The query bar shows the new connection, but the window is still on the old
/// one: a plan is made on neither.
#[gpui::test]
fn a_plan_before_the_connection_just_chosen_is_there(cx: &mut TestAppContext) {
    use crate::execution_plan_view::PlanKind;
    for kind in [PlanKind::Actual, PlanKind::Estimated] {
        let mut desk = Desk::open(&mut *cx);
        let live = desk.other.clone();
        desk.type_in(0, "SELECT a FROM t");
        let plans = |desk: &mut Desk| {
            desk.tab.with(|app, cx| {
                app.explain_query_kind(kind, cx);
                let results = app.tabs[0].results.read(cx);
                results.is_capturing_execution_plan(cx)
            })
        };
        desk.picks(&live);
        assert!(!plans(&mut desk));
        desk.all_signed_in();
        assert_eq!(desk.active(), pin(&live));
        desk.says_run_again();
        desk.time_passes(1100);
        assert!(plans(&mut desk));
    }
}
