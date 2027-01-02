//! Unlocked writes on production hold for one connection, and the question
//! before a change names where it runs.

use sqlly_intel::query::safety::UnlockWindow;

use super::agent_tabs::Desk;
use super::late_sign_in::{executed, waiting};
use super::*;
use crate::connection::ConnectionStore;

const CHANGE: &str = "UPDATE t SET a = 1 WHERE id = 2";

fn save(profile: &ConnectionProfile) {
    ConnectionStore::global().change_in_memory(profile.id.0, Some(profile.clone()));
}

impl Desk<'_> {
    /// Both connections are production, on the same engine.
    fn on_production(cx: &mut TestAppContext) -> Desk<'_> {
        let mut desk = Desk::open(cx);
        for profile in [&mut desk.tab.profile, &mut desk.other] {
            profile.production_override = Some(true);
            save(profile);
        }
        desk
    }

    fn connect(&mut self, profile: &ConnectionProfile) {
        let profile = profile.clone();
        self.tab.with(|app, cx| {
            app.pending.mutation_review = None;
            app.active_profile = Some(profile);
            app.stamp_active_tab_connection();
            app.sync_connection_menus(cx);
        });
    }

    fn unlock(&mut self, profile: &ConnectionProfile) {
        self.connect(profile);
        self.tab
            .with(|app, cx| app.unlock_production_writes(UnlockWindow::FiveMinutes, cx));
    }

    /// Waits for `sql` to reach the server. A change on production is written
    /// to the audit log first, which takes as long as the disk does.
    fn sends(&mut self, sql: &str) {
        let (server, sent) = (self.tab.server.clone(), format!("execute {sql}"));
        let arrived = self.tab.until(|_| executed(&server).contains(&sent));
        assert!(arrived, "{}", self.tab.status());
    }

    fn locked(&mut self, profile: &ConnectionProfile) -> bool {
        self.tab
            .with(|app, _| app.production_writes_locked(profile))
    }

    /// What Run asks before the change, or says instead of running it.
    fn change(&mut self, profile: &ConnectionProfile) -> Result<String, String> {
        self.connect(profile);
        self.tab.with(|app, cx| {
            let editor = app.tabs[0].editor.clone();
            editor.update(cx, |editor, cx| editor.set_text(CHANGE, cx));
            app.status_message.clear();
            app.execute_query(0, cx);
            match &app.pending.mutation_review {
                Some(review) => Ok(review.runs_on().expect("names the place")),
                None => Err(app.status_message.to_string()),
            }
        })
    }
}

#[gpui::test]
fn an_unlock_holds_for_its_own_connection(cx: &mut TestAppContext) {
    let mut desk = Desk::on_production(cx);
    let (shop, live) = (desk.tab.profile.clone(), desk.other.clone());
    let refusal = crate::localization::text("shell.execute.production_read_only");
    let asks = |place: &str| {
        crate::localization::format("shell.mutation_review.runs_on", &[("place", place)])
    };
    desk.unlock(&shop);
    assert_eq!(desk.change(&shop), Ok(asks("Shop / sales")));
    assert_eq!(desk.change(&live), Err(refusal.clone()));
    assert!(desk.locked(&live));
    desk.tab.with(|app, cx| {
        assert!(app.row_edit_connection_block().is_some());
        let sent = app.profile_to_send(None, live.clone(), CHANGE, cx);
        assert!(sent.is_err());
    });
    assert_eq!(desk.change(&shop), Ok(asks("Shop / sales")), "still open");

    desk.unlock(&live);
    assert_eq!(desk.change(&live), Ok(asks("Live / orders")));
    assert_eq!(executed(&desk.tab.server), Vec::<String>::new());

    // Lock is for the connection that is shown.
    desk.tab.with(|app, cx| app.lock_production_writes(cx));
    assert_eq!(desk.change(&live), Err(refusal));
    assert_eq!(desk.change(&shop), Ok(asks("Shop / sales")));
}

#[gpui::test]
fn a_changed_or_deleted_connection_is_locked(cx: &mut TestAppContext) {
    let mut desk = Desk::on_production(cx);
    let shop = desk.tab.profile.clone();
    let mut other_server = shop.clone();
    other_server.server = "moved.example".into();
    let mut other_rules = shop.clone();
    other_rules.confirm_data_changes = true;
    let mut other_login = shop.clone();
    other_login.authentication = sqlly_core::AuthenticationType::SqlLogin {
        username: "someone".into(),
        secret_ref: SecretRef::empty_in_memory(),
    };
    for (what, changed) in [
        ("server", other_server),
        ("rules", other_rules),
        ("login", other_login),
    ] {
        save(&shop);
        desk.unlock(&shop);
        assert!(!desk.locked(&shop), "{what}");
        save(&changed);
        assert!(desk.locked(&changed), "{what}");
        assert!(desk.locked(&shop), "{what}: the copy in the window");
    }

    save(&shop);
    desk.unlock(&shop);
    ConnectionStore::global().change_in_memory(shop.id.0, None);
    assert!(desk.locked(&shop), "deleted");
    save(&shop);
    desk.unlock(&shop);
    desk.tab.with(|app, cx| app.connection_ended(shop.id.0, cx));
    assert!(desk.locked(&shop), "disconnected");
}

#[gpui::test]
fn the_same_connection_stays_unlocked(cx: &mut TestAppContext) {
    let mut desk = Desk::on_production(cx);
    let shop = desk.tab.profile.clone();
    desk.unlock(&shop);

    // Lost, with another engine in front meanwhile, and signed in to again.
    let mut elsewhere = desk.other.clone();
    elsewhere.database_type = sqlly_core::DatabaseType::Postgres;
    desk.connect(&elsewhere);
    desk.tab.with(|app, cx| {
        app.active_profile = None;
        app.sync_connection_menus(cx);
    });
    let mut signed_in = shop.clone();
    signed_in.authentication = sqlly_core::AuthenticationType::SqlLogin {
        username: "u".into(),
        secret_ref: SecretRef {
            provider: sqlly_core::SecretProvider::InMemory,
            key: "again".into(),
        },
    };
    desk.connect(&signed_in);
    assert!(!desk.locked(&signed_in));
    assert!(!desk.locked(&database("stock", &shop)), "another database");
    let mut renamed = shop.clone();
    renamed.name = "Store".into();
    save(&renamed);
    assert!(!desk.locked(&renamed));
    // As after another theme or language was chosen.
    desk.tab.with(|app, cx| {
        app.menus_reflect_theme = None;
        app.menus_reflect_localization_revision += 1;
        app.sync_connection_menus(cx);
    });
    assert!(!desk.locked(&renamed));
}

#[gpui::test]
fn the_end_of_one_unlock_is_not_the_end_of_another(cx: &mut TestAppContext) {
    use sqlly_intel::query::safety::WriteUnlock;
    let mut desk = Desk::on_production(cx);
    let (shop, live) = (desk.tab.profile.clone(), desk.other.clone());
    let ended = crate::localization::text("shell.commands.production_lock_expired");
    // Begun two minutes ago, for one.
    let begun = Instant::now()
        .checked_sub(Duration::from_secs(120))
        .unwrap();
    for (shown, says_so) in [(&live, false), (&shop, true)] {
        desk.unlock(&live);
        desk.connect(shown);
        desk.tab.with(|app, cx| {
            let unlock = WriteUnlock::start(UnlockWindow::OneMinute, begun);
            app.production_unlocks.give(&shop, unlock);
            app.status_message.clear();
            app.schedule_production_unlock_tick(cx);
        });
        desk.tab.cx.executor().advance_clock(Duration::from_secs(2));
        desk.tab.cx.run_until_parked();
        assert_eq!(desk.tab.status() == ended, says_so);
        assert!(desk.locked(&shop));
        assert!(!desk.locked(&live));
    }
}

/// Tools and Commit ask for the connection that they write to, whatever the
/// window shows.
#[gpui::test]
fn a_write_needs_the_unlock_of_where_it_goes(cx: &mut TestAppContext) {
    let mut desk = Desk::on_production(cx);
    let (shop, live) = (desk.tab.profile.clone(), desk.other.clone());
    let lock = desk.tab.with(|app, cx| app.production_lock(&live, cx));
    assert!(lock.locked_at_open);

    desk.unlock(&shop);
    desk.tab.cx.update(|_, cx| assert!(lock.is_locked(cx)));
    for (profile, may) in [(&live, false), (&shop, true)] {
        desk.connect(profile);
        let manual = desk.tab.with(|app, _| app.manual_mode_availability(0));
        assert_eq!(manual.is_available(), may, "{}", profile.name);
    }
    desk.tab
        .with(|app, _| app.tabs[0].transaction_mode = crate::tabs::TransactionMode::Manual);
    assert!(desk.tab.run(shop.clone()));

    // Its transaction is on Shop, which is locked again.
    desk.tab.with(|app, cx| app.lock_production_writes(cx));
    desk.unlock(&live);
    desk.tab.cx.update(|_, cx| assert!(!lock.is_locked(cx)));
    desk.tab.with(|app, cx| app.commit_transaction(0, cx));
    let refusal = crate::localization::text("shell.transactions.production_commit_locked");
    assert_eq!(desk.tab.status(), refusal);
    desk.unlock(&shop);
    desk.connect(&live);
    desk.tab.with(|app, cx| app.commit_transaction(0, cx));
    assert!(desk.tab.until(|app| app.tabs[0].manual_tx.is_none()));
    let log = desk.tab.server.log();
    assert!(log.contains(&"Commit sales".to_string()), "{log:?}");
}

/// A row that was open before its connection was marked as production is saved
/// by the rules of now.
#[gpui::test]
fn an_open_row_goes_by_the_settings_of_now(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let mut shop = desk.tab.profile.clone();
    save(&shop);
    let rows = Arc::new(super::row_saves::Rows::default());
    let (server, editing) = (desk.tab.server.clone(), rows.clone());
    desk.tab
        .with(|app, _| app.service_router = super::row_saves::services_of(server, editing));
    // A dialog opens in the window that is in front.
    desk.tab.cx.update(|window, _| window.activate_window());
    let sql = "SELECT id, a FROM t";
    desk.goes(0, sql, &super::agent_tabs::pin(&shop));
    desk.tab.with(|app, cx| {
        let results = app.tabs[0].results.clone();
        let run = results.read(cx).run_generation();
        let column = |name: &str| sqlly_core::ResultColumn {
            name: name.into(),
            data_type: if name == "id" { "int" } else { "nvarchar" }.into(),
            nullable: name != "id",
        };
        let row = vec![
            sqlly_core::CellValue::I64(1),
            sqlly_core::CellValue::String("Ada".into()),
        ];
        app.open_row_editor_dialog(
            (results, run),
            0,
            vec![column("id"), column("a")],
            row,
            sql.into(),
            crate::row_editor::RowEditorIntent::Edit,
            crate::row_editor::RowEditorMode::Commit,
            cx,
        );
    });
    let opened = desk.tab.until(|app| app.overlays.row_editor.is_some());
    assert!(opened, "{}", desk.tab.status());
    let editor = desk.tab.with(|app, _| {
        let (editor, ..) = app.overlays.row_editor.as_ref().expect("open");
        editor.clone()
    });
    let ready = |desk: &mut Desk<'_>| {
        // Entries of the log go to the disk first, which a busy one delays.
        let began = std::time::Instant::now();
        while began.elapsed() < Duration::from_secs(30) {
            desk.tab.until(|_| true);
            if desk.tab.cx.update(|_, cx| editor.read(cx).is_ready()) {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("the editor is not ready");
    };
    let saves = |desk: &mut Desk<'_>, text: &str| {
        ready(desk);
        let refusal = desk.tab.cx.update(|window, cx| {
            editor.update(cx, |editor, cx| editor.save_text("a", text, window, cx))
        });
        ready(desk);
        super::notebook::settle(&mut desk.tab);
        (refusal, rows.1.lock().unwrap().len())
    };

    assert_eq!(saves(&mut desk, "Bob"), (None, 1), "not production");
    shop.production_override = Some(true);
    save(&shop);
    let refusal = crate::localization::text("shell.execute.production_read_only");
    assert_eq!(saves(&mut desk, "Cleo"), (Some(refusal), 1));
    desk.unlock(&shop);
    assert_eq!(saves(&mut desk, "Cleo"), (None, 2), "unlocked");
}

/// A tool that is open on a connection that was deleted does not write.
#[gpui::test]
fn a_tool_on_a_deleted_connection_is_locked(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let shop = desk.tab.profile.clone();
    save(&shop);
    let mut never_saved = shop.clone();
    never_saved.id = sqlly_core::ConnectionId(uuid::Uuid::new_v4());
    let [lock, of_unsaved] = desk
        .tab
        .with(|app, cx| [&shop, &never_saved].map(|profile| app.production_lock(profile, cx)));
    let locked = |desk: &mut Desk<'_>| {
        let is = |lock: &crate::tool_dialog::ProductionLock, cx: &gpui::App| lock.is_locked(cx);
        desk.tab
            .cx
            .update(|_, cx| (is(&lock, cx), is(&of_unsaved, cx)))
    };
    assert_eq!(locked(&mut desk), (false, false));
    ConnectionStore::global().remove(shop.id.0);
    assert_eq!(locked(&mut desk), (true, false));
}

/// The transaction is on the server that the connection had. An unlock of what
/// is saved now is not for that one, and Commit says what helps.
#[gpui::test]
fn commit_after_the_server_was_edited_says_what_helps(cx: &mut TestAppContext) {
    let mut desk = Desk::on_production(cx);
    let shop = desk.tab.profile.clone();
    let mut moved = shop.clone();
    moved.server = "moved.example".into();
    let edited = crate::localization::format(
        "shell.transactions.production_commit_edited",
        &[("name", &shop.name)],
    );
    for commits in [true, false] {
        save(&shop);
        desk.unlock(&shop);
        desk.tab
            .with(|app, _| app.tabs[0].transaction_mode = crate::tabs::TransactionMode::Manual);
        assert!(desk.tab.run(shop.clone()));
        save(&moved);
        desk.unlock(&moved);
        desk.tab.with(|app, cx| app.commit_transaction(0, cx));
        assert_eq!(desk.tab.status(), edited);
        desk.tab
            .with(|app, _| assert!(app.tabs[0].manual_tx.is_some()));
        if commits {
            save(&shop);
            desk.unlock(&shop);
            desk.tab.with(|app, cx| app.commit_transaction(0, cx));
        } else {
            desk.tab.with(|app, cx| app.rollback_transaction(0, cx));
        }
        assert!(desk.tab.until(|app| app.tabs[0].manual_tx.is_none()));
    }
    let log = desk.tab.server.log();
    for end in ["Commit sales", "Rollback sales"] {
        assert!(log.contains(&end.to_string()), "{log:?}");
    }
}

/// Saving edited rows and a custom action name the place as well.
#[gpui::test]
fn the_other_questions_name_the_place(cx: &mut TestAppContext) {
    let mut desk = Desk::on_production(cx);
    let mut shop = desk.tab.profile.clone();
    shop.confirm_data_changes = true;
    save(&shop);
    desk.unlock(&shop);
    desk.goes(0, "SELECT a FROM t", &super::agent_tabs::pin(&shop));
    let place = crate::localization::format(
        "shell.mutation_review.runs_on",
        &[("place", "Shop / sales")],
    );
    desk.tab.with(|app, cx| {
        let results = app.tabs[0].results.clone();
        app.handle_save_staged_requested(
            results,
            Default::default(),
            String::new(),
            CHANGE.into(),
            cx,
        );
        let save = app.pending.staged_save.take().expect("asks");
        assert_eq!(save.runs_on, Some(place.clone()));

        app.arm_custom_action_review(0, "SELECT 1".into(), "Count", cx);
        let review = app.pending.mutation_review.take().expect("asks");
        assert!(
            review.bottom_line.ends_with(&place),
            "{}",
            review.bottom_line
        );
    });
}

/// Statements that change no rows ask as well, wherever they are run from.
#[gpui::test]
fn the_assistant_asks_before_ddl_on_production(cx: &mut TestAppContext) {
    const DROP: &str = "DROP TABLE t";
    let mut desk = Desk::on_production(cx);
    let shop = desk.tab.profile.clone();
    desk.unlock(&shop);
    for event in [
        crate::ai_panel::AiPanelEvent::RunSql(DROP.into()),
        crate::ai_panel::AiPanelEvent::ProposeWrite { sql: DROP.into() },
    ] {
        desk.tab.with(|app, cx| {
            let panel = app.ai_panel.clone();
            app.handle_ai_event(panel, &event, cx);
            let review = app.pending.mutation_review.as_ref().expect("asks");
            assert_eq!(review.sql, DROP);
            assert!(
                review
                    .runs_on()
                    .is_some_and(|says| says.contains("Shop / sales"))
            );
            app.cancel_mutation(cx);
        });
    }
    super::notebook::settle(&mut desk.tab);
    assert_eq!(executed(&desk.tab.server), Vec::<String>::new());
}

#[gpui::test]
fn a_notebook_cell_asks_before_ddl_on_production(cx: &mut TestAppContext) {
    use crate::notebook::doc_adapter::RunScope;
    let cells = vec![("1".to_string(), "DROP TABLE t".to_string(), None)];
    let mut nb = super::notebook::Notebook::with(cx, cells, false);
    let mut shop = nb.tab.profile.clone();
    shop.production_override = Some(true);
    save(&shop);
    let index = nb.index;
    nb.tab.with(|app, cx| {
        app.toggle_transaction_mode(index, cx);
        app.active_profile = Some(shop);
        app.unlock_production_writes(UnlockWindow::FiveMinutes, cx);
    });
    nb.run(RunScope::Cell, Some("1"));
    nb.tab.with(|app, _| {
        let review = app.pending.mutation_review.as_ref().expect("asks");
        assert_eq!(review.notebook_cell.as_deref(), Some("1"));
        assert!(review.production);
    });
    assert_eq!(executed(&nb.tab.server), Vec::<String>::new());
}

/// Tabs and the saved connection follow a rename that was carried out, and
/// nothing else that runs.
#[gpui::test]
fn a_database_keeps_its_name_unless_the_rename_ran(cx: &mut TestAppContext) {
    const RENAME: &str = "alter database sales rename to archive";
    let mut desk = Desk::on_production(cx);
    let shop = desk.tab.profile.clone();
    desk.unlock(&shop);
    let rename = crate::tool_dialog::ToolDialogEvent::RenameDatabaseAndRun {
        sql: RENAME.into(),
        profile: Box::new(shop.clone()),
        server_id: shop.id.0,
        old_name: "sales".into(),
        new_name: "archive".into(),
        disconnect_others: false,
    };
    let names = |desk: &mut Desk<'_>| {
        let saved = ConnectionStore::global().get(shop.id.0).expect("saved");
        (
            desk.pin(0).and_then(|(_, database)| database),
            saved.database,
        )
    };
    let (old, new) = (Some("sales".to_string()), Some("archive".to_string()));
    for same_tab in [false, true] {
        let tab = desk.tab.with(|app, cx| {
            app.apply_tool_dialog_event(&rename, cx);
            assert!(app.pending.mutation_review.is_some(), "asks");
            app.cancel_mutation(cx);
            assert!(app.pending_database_rename.is_none());
            app.active_tab
        });
        let sql = format!("SELECT {}", u8::from(same_tab) + 1);
        let at = if same_tab { tab } else { 0 };
        desk.select(at);
        desk.goes(at, &sql, &super::agent_tabs::pin(&shop));
        super::notebook::settle(&mut desk.tab);
        assert_eq!(names(&mut desk), (old.clone(), old.clone()), "{same_tab}");
    }

    // Also where a run formats its text first.
    desk.tab.with(|app, cx| {
        app.toolbar.auto_format = true;
        app.apply_tool_dialog_event(&rename, cx);
        let review = app.pending.mutation_review.as_ref().expect("asks");
        assert_eq!(review.sql, RENAME);
        app.confirm_mutation(cx);
    });
    desk.sends(RENAME);
    desk.tab.server.finish();
    super::notebook::settle(&mut desk.tab);
    assert_eq!(
        names(&mut desk),
        (new.clone(), new),
        "{}",
        desk.tab.status()
    );
}

/// The person's own unlock is for what they run themselves.
#[gpui::test]
fn an_agent_does_not_use_the_unlock_of_the_person(cx: &mut TestAppContext) {
    let mut desk = Desk::on_production(cx);
    let shop = desk.tab.profile.clone();
    desk.unlock(&shop);
    let id = super::agent_write::stored(&shop, CHANGE);
    desk.tab.with(|app, cx| {
        app.execute_mcp_write_proposal(shop.clone(), CHANGE.into(), id, None, cx);
    });
    super::notebook::settle(&mut desk.tab);
    let ends = desk.tab.with(|app, _| app.mcp_write_ends.clone());
    let refusal = super::super::mcp_proposals::PRODUCTION_NEEDS_FULL_ACCESS;
    assert_eq!(ends, Some(vec![(false, refusal.to_string())]));
    let says = crate::localization::text("shell.mcp.production_needs_full_access");
    desk.tab.with(|app, _| {
        assert!(app.pending.mutation_review.is_none());
        assert_eq!(app.status_message.to_string(), says);
    });
    assert_eq!(executed(&desk.tab.server), Vec::<String>::new());
    assert!(desk.change(&shop).is_ok(), "their own change");
}

/// With full access the approval of the change is enough: the person has
/// unlocked nothing, and is asked as for a change of their own.
#[gpui::test]
fn an_agent_with_full_access_needs_only_its_approval(cx: &mut TestAppContext) {
    let mut desk = Desk::on_production(cx);
    let shop = desk.tab.profile.clone();
    let id = super::agent_write::stored(&shop, CHANGE);
    desk.tab.with(|app, cx| {
        app.mcp_full_access = Some(shop.id.0);
        app.execute_mcp_write_proposal(shop.clone(), CHANGE.into(), id, None, cx);
        assert!(app.production_writes_locked(&shop));
        let review = app.pending.mutation_review.as_ref().expect("asks");
        assert!(review.agents && review.production);
        app.confirm_mutation(cx);
    });
    desk.sends(CHANGE);
    super::notebook::settle(&mut desk.tab);
    assert_eq!(executed(&desk.tab.server), [format!("execute {CHANGE}")]);
}

/// Several targets run only as they were when the question named them.
#[gpui::test]
fn a_target_that_changed_since_the_question_stops_the_run(cx: &mut TestAppContext) {
    let mut desk = Desk::on_production(cx);
    let (shop, live) = (desk.tab.profile.clone(), desk.other.clone());
    desk.unlock(&shop);
    desk.unlock(&live);
    let mut moved = live.clone();
    moved.server = "moved.example".into();
    let mut other_database = live.clone();
    other_database.database = Some("archive".into());
    for (what, now) in [
        ("server", Some(moved)),
        ("database", Some(other_database)),
        ("deleted", None),
    ] {
        desk.tab.with(|app, cx| {
            save(&live);
            let editor = app.tabs[0].editor.clone();
            editor.update(cx, |editor, cx| editor.set_text(CHANGE, cx));
            // The unlock of a connection that is saved anew may be over.
            let unlock = sqlly_intel::query::safety::WriteUnlock::start(
                UnlockWindow::FiveMinutes,
                sqlly_intel::query::safety::Instant::now(),
            );
            app.production_unlocks.give(&live, unlock);
            let targets = vec![shop.id.0.to_string(), live.id.0.to_string()];
            app.execute_query_on_targets(0, targets, execute::ExecuteOrigin::UserRun, cx);
            assert!(app.pending.mutation_review.is_some(), "{what}");
            ConnectionStore::global().change_in_memory(live.id.0, now);
            app.said_in_corner.clear();
            app.confirm_mutation(cx);
            assert!(app.pending.mutation_review.is_none(), "{what}");
            assert!(app.tabs[0].active_multi_run.is_none(), "{what}");
            assert_eq!(app.said_in_corner.len(), 1, "{what}");
            assert!(app.said_in_corner[0].contains("Live"), "{what}");
        });
    }
    assert_eq!(executed(&desk.tab.server), Vec::<String>::new());
}

#[gpui::test]
fn a_run_on_several_connections_needs_each_unlock(cx: &mut TestAppContext) {
    let mut desk = Desk::on_production(cx);
    let (shop, live) = (desk.tab.profile.clone(), desk.other.clone());
    let targets = [shop.id.0.to_string(), live.id.0.to_string()];
    let run = |desk: &mut Desk<'_>| {
        desk.tab.with(|app, cx| {
            let editor = app.tabs[0].editor.clone();
            editor.update(cx, |editor, cx| editor.set_text(CHANGE, cx));
            app.status_message.clear();
            app.execute_query_on_targets(0, targets.to_vec(), execute::ExecuteOrigin::UserRun, cx);
            let review = app.pending.mutation_review.take();
            (
                review.map(|review| review.runs_on()),
                app.status_message.to_string(),
            )
        })
    };
    desk.unlock(&shop);
    let (review, status) = run(&mut desk);
    assert_eq!(review, None);
    assert!(status.contains("Live"), "{status}");

    desk.unlock(&live);
    let (review, _) = run(&mut desk);
    let says = crate::localization::format(
        "shell.mutation_review.runs_on",
        &[("place", "Shop / sales, Live / orders")],
    );
    assert_eq!(review, Some(Some(says)));
}

/// Connecting takes time. A connection that leads elsewhere when it is done
/// gets nothing, and neither does one whose saved tunnel was edited.
#[gpui::test]
fn what_waits_for_a_connection_is_checked_again(cx: &mut TestAppContext) {
    use crate::tool_dialog::ToolDialogEvent;
    const DROP: &str = "drop database archive";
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
    for change in ["nothing", "server", "tunnel", "tunnel before"] {
        let mut desk = Desk::open(&mut *cx);
        let store = ConnectionStore::global();
        let mut tunnel = sqlly_core::TunnelProfile {
            id: uuid::Uuid::new_v4(),
            name: "bastion".into(),
            chain: through("bastion.example"),
        };
        store.upsert_tunnel_profile(tunnel.clone());
        let mut saved = desk.tab.profile.clone();
        saved.tunnel_profile = Some(tunnel.id);
        save(&saved);
        let held = store.picked(&saved);
        let elsewhere = desk.other.clone();
        desk.agent_opens(&elsewhere);
        if change == "tunnel before" {
            tunnel.chain = through("other.example");
            store.upsert_tunnel_profile(tunnel.clone());
        }
        let tabs = desk.tab.with(|app, _| app.tabs.len());
        desk.tab.with(|app, cx| {
            app.late_sign_ins = Some(Vec::new());
            let event = ToolDialogEvent::ScriptToEditorForProfileAndRun {
                sql: DROP.into(),
                profile: Box::new(held.clone()),
            };
            app.apply_tool_dialog_event(&event, cx);
        });
        let begun = usize::from(change != "tunnel before");
        assert_eq!(waiting(&mut desk.tab), begun, "{change}");
        match change {
            "server" => {
                saved.server = "new.example".into();
                save(&saved);
            }
            "tunnel" => {
                tunnel.chain = through("other.example");
                store.upsert_tunnel_profile(tunnel);
            }
            _ => {}
        }
        desk.all_signed_in();
        super::notebook::settle(&mut desk.tab);
        let (review, new_tabs) = desk.tab.with(|app, _| {
            let review = app.pending.mutation_review.is_some();
            (review, app.tabs.len() - tabs)
        });
        let sent = executed(&desk.tab.server);
        let arrived = review || new_tabs > 0 || sent.iter().any(|sql| sql.contains(DROP));
        let what = format!("{change}: {review} {new_tabs} {sent:?}");
        assert_eq!(arrived, change == "nothing", "{what}");
    }
}

/// A saved tunnel edited in another window leads the same connection to another
/// server. Neither an open dialog nor the list of the old one reaches it.
#[gpui::test]
fn an_edited_tunnel_refuses_what_was_made_for_the_old_one(cx: &mut TestAppContext) {
    use crate::database_dialog::DatabaseDialogMode;
    use crate::schema_tree::{ExplorerActionContext, ExplorerMenuAction, NodeKind};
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
    for (rename, edited) in [(false, false), (false, true), (true, true)] {
        let mut desk = Desk::open(&mut *cx);
        let store = ConnectionStore::global();
        let mut tunnel = sqlly_core::TunnelProfile {
            id: uuid::Uuid::new_v4(),
            name: "bastion".into(),
            chain: through("bastion.example"),
        };
        store.upsert_tunnel_profile(tunnel.clone());
        let mut saved = desk.tab.profile.clone();
        saved.tunnel_profile = Some(tunnel.id);
        save(&saved);
        let elsewhere = desk.other.clone();
        desk.agent_opens(&elsewhere);
        let id = saved.id.0;
        let drop_from_list = |app: &mut AppView, window: &mut Window, cx: &mut Context<AppView>| {
            let context = ExplorerActionContext {
                node_id: String::new(),
                title: "archive".into(),
                kind: NodeKind::Database("archive".into()),
                server_id: Some(id),
                database: Some("archive".into()),
                schema: None,
                name: Some("archive".into()),
                table: None,
                copy_name: None,
                copy_qualified: None,
                columns: Vec::new(),
                profile: None,
                position: gpui::Point::default(),
            };
            app.handle_explorer_action(context, ExplorerMenuAction::DropDatabase, window, cx);
        };
        let app = desk.tab.app.clone();
        desk.tab.cx.update(|window, cx| {
            app.update(cx, |app, cx| {
                app.sidebar.update(cx, |s, cx| s.refresh_connections(cx));
                app.late_sign_ins = Some(Vec::new());
                if rename {
                    let mode = DatabaseDialogMode::Rename {
                        name: "archive".into(),
                        is_active: false,
                    };
                    app.open_database_dialog(mode, Some(id), Some("archive"), window, cx);
                } else {
                    drop_from_list(app, window, cx);
                }
            });
        });
        let dialog = desk.tab.with(|app, _| app.overlays.database_dialog.clone());
        let dialog = dialog.expect("the dialog is open");
        if edited {
            tunnel.chain = through("other.example");
            store.upsert_tunnel_profile(tunnel);
        }
        let tabs = desk.tab.with(|app, _| app.tabs.len());
        desk.tab.cx.update(|_, cx| {
            dialog.update(cx, |dialog, cx| {
                dialog.set_new_name("archive_2");
                dialog.run_sql(cx);
            });
        });
        desk.tab.cx.run_until_parked();
        let refused = crate::localization::format(
            "shell.execute.made_for_other_server",
            &[("connection", &saved.name)],
        );
        let status = desk.tab.with(|app, _| app.status_message.to_string());
        assert_eq!(status == refused, edited, "{status}");
        assert_eq!(waiting(&mut desk.tab), usize::from(!edited), "{status}");
        assert_eq!(desk.tab.with(|app, _| app.tabs.len()), tabs);
        let open = desk
            .tab
            .with(|app, _| app.overlays.database_dialog.is_some());
        assert_eq!(open, edited, "what was entered stays after a refusal");
        if !edited {
            continue;
        }
        desk.tab.cx.update(|_, cx| {
            dialog.update(cx, |_, cx| {
                cx.emit(crate::tool_dialog::ToolDialogEvent::Close);
            });
        });
        desk.tab.cx.run_until_parked();
        desk.tab
            .with(|app, _| assert!(app.overlays.database_dialog.is_none(), "closed by hand"));

        // The list was read again by now. One that was not is refused as well.
        store.upsert_tunnel_profile(sqlly_core::TunnelProfile {
            id: saved.tunnel_profile.expect("set"),
            name: "bastion".into(),
            chain: through("third.example"),
        });
        for opens in [false, true] {
            desk.tab.cx.update(|window, cx| {
                app.update(cx, |app, cx| {
                    app.overlays.database_dialog = None;
                    app.status_message.clear();
                    drop_from_list(app, window, cx);
                    assert_eq!(app.overlays.database_dialog.is_some(), opens);
                    assert_eq!(app.status_message == refused, !opens);
                });
            });
        }
    }
}

/// What was typed is not lost when a new name is refused.
#[gpui::test]
fn a_refused_rename_keeps_the_typed_name(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx);
    let saved = desk.tab.profile.clone();
    save(&saved);
    let mut moved = saved.clone();
    moved.server = "elsewhere.example".into();
    for refused in [true, false] {
        save(if refused { &moved } else { &saved });
        desk.tab.with(|app, cx| {
            app.overlays.rename_dialog = Some(crate::app::overlays::RenameDialogState {
                server_id: Some(saved.id.0),
                database: saved.database.clone(),
                schema: "dbo".into(),
                name: "orders".into(),
                kind: crate::table_actions::ScriptObjectKind::Table,
                db: saved.database_type,
                input: None,
                value: "sales".into(),
                error: None,
                made_for: Some(saved.clone()),
                _subscription: None,
            });
            app.confirm_rename(cx);
            let typed = app.overlays.rename_dialog.as_ref().map(|d| d.value.clone());
            assert_eq!(typed, refused.then(|| "sales".to_string()));
        });
    }
}

/// A saved tunnel that nobody edited is no reason to refuse anything.
#[gpui::test]
fn what_offers_connections_knows_their_tunnels(cx: &mut TestAppContext) {
    use crate::tool_dialog::ToolDialogContext;
    use crate::workbench::{Surface, WorkbenchView};
    let mut desk = Desk::open(cx);
    let store = ConnectionStore::global();
    let mut tunnel = sqlly_core::TunnelProfile {
        id: uuid::Uuid::new_v4(),
        name: "bastion".into(),
        chain: sqlly_core::TransportChain {
            proxy: Some(sqlly_core::ProxyHop {
                kind: sqlly_core::ProxyKind::Socks5,
                host: "127.0.0.1".into(),
                port: 1,
                username: None,
                password: None,
            }),
            ..Default::default()
        },
    };
    store.upsert_tunnel_profile(tunnel.clone());
    let mut saved = desk.tab.profile.clone();
    saved.tunnel_profile = Some(tunnel.id);
    save(&saved);
    let bare = store.get(saved.id.0).expect("saved");
    assert!(bare.inline_transport().is_empty());
    let held = store.with_its_tunnel(bare.clone());

    // Nothing answers there: the panes list databases when they open.
    let quiet = crate::tool_dialog::unreachable_tool_context(saved.database_type);
    let router = crate::service_router::ServiceRouter::new(quiet.services);
    let app = desk.tab.app.clone();
    let offered = desk.tab.cx.update(|window, cx| {
        let router = router.clone();
        let context = ToolDialogContext::new(held.clone(), router.services_for(&held));
        let data = cx.new(|cx| {
            let router = router.clone();
            crate::data_compare::DataComparePane::new(context.clone(), router, window, cx)
        });
        let schema = cx.new(|cx| {
            let (context, router) = (context.clone(), router.clone());
            crate::schema_compare::SchemaComparePane::new(context, router, window, cx)
        });
        let cart = cx.new(|cx| {
            let router = router.clone();
            crate::deploy_cart::DeployCartDialog::new(router, window, cx)
        });
        let page = cx.new(|cx| WorkbenchView::new(Surface::Refactor, None, router, cx));
        let board = sqlly_services::boards::Board::new("Sales", Some(held.id.0), &held.name);
        let of_cart = cart.read(cx).offered(held.id.0);
        let (source, targets) = of_cart.split_first().expect("the source");
        let ways = [
            ("tool", vec![context.profile]),
            ("data compare", data.read(cx).offered().to_vec()),
            ("schema compare", schema.read(cx).offered().to_vec()),
            ("deploy cart, source", vec![source.clone()]),
            ("deploy cart, target", targets.to_vec()),
            ("page", page.read(cx).context().connections()),
            (
                "board",
                crate::workbench::boards::profile_of(&board)
                    .into_iter()
                    .collect(),
            ),
        ];
        app.update(cx, |app, cx| {
            app.sidebar.update(cx, |s, cx| s.refresh_connections(cx));
            let id = held.id.0;
            let more = [
                ("menu", app.resolve_explorer_target(Some(&id), None, cx)),
                ("list", app.sidebar.read(cx).listed(id, cx)),
                ("AI panel", crate::app::ai::saved_profile_for(&held)),
                ("picked", Some(store.picked(&held))),
            ];
            let more = more.map(|(way, p)| (way, p.into_iter().collect()));
            ways.into_iter().chain(more).collect::<Vec<_>>()
        })
    });
    let mut refuses = |profile: &ConnectionProfile| {
        desk.tab
            .with(|app, cx| app.refuses_other_server(profile, cx))
    };
    for (way, list) in &offered {
        let own = list.iter().find(|p| p.id == saved.id).expect(way);
        assert!(!refuses(own), "{way}");
    }
    assert!(refuses(&bare), "nobody can say where this one led");

    // What was opened for the old tunnel keeps to it.
    tunnel.chain.proxy.as_mut().expect("set").port = 2;
    store.upsert_tunnel_profile(tunnel);
    for (way, list) in &offered {
        let own = list.iter().find(|p| p.id == saved.id).expect(way);
        assert!(refuses(own), "{way}");
    }
    let late = ToolDialogContext::new(held.clone(), router.services_for(&held));
    assert!(refuses(&late.profile));

    // The AI panel opens its SQL on the connection as it is saved now.
    let elsewhere = desk.other.clone();
    desk.agent_opens(&elsewhere);
    desk.tab.with(|app, cx| {
        app.late_sign_ins = Some(Vec::new());
        app.run_on_connection(bare, cx, |_, _, _| {});
    });
    assert_eq!(waiting(&mut desk.tab), 1);
}

/// Once the window of the saved tunnels is closed, tools go through the
/// edited one. A running statement and an open transaction are left alone.
#[gpui::test]
fn closing_the_tunnel_window_takes_the_edited_tunnel(cx: &mut TestAppContext) {
    use std::sync::atomic::Ordering::SeqCst;
    let mut desk = Desk::open(cx);
    let store = ConnectionStore::global();
    let mut tunnel = sqlly_core::TunnelProfile {
        id: uuid::Uuid::new_v4(),
        name: "bastion".into(),
        chain: sqlly_core::TransportChain {
            proxy: Some(sqlly_core::ProxyHop {
                kind: sqlly_core::ProxyKind::Socks5,
                host: "127.0.0.1".into(),
                port: 1,
                username: None,
                password: None,
            }),
            ..Default::default()
        },
    };
    store.upsert_tunnel_profile(tunnel.clone());
    let mut saved = desk.tab.profile.clone();
    saved.tunnel_profile = Some(tunnel.id);
    save(&saved);
    let held = store.with_its_tunnel(saved);
    desk.tab.with(|app, _| {
        app.active_profile = Some(held);
        app.tabs[0].transaction_mode = crate::tabs::TransactionMode::Manual;
    });
    desk.tab.server.takes_statements.store(true, SeqCst);
    start(&mut desk.tab);
    assert!(desk.tab.until(|app| app.tabs[0].active_query_id.is_some()));
    let running = desk.tab.with(|app, _| app.tabs[0].active_query_id.clone());

    for edited in [false, true] {
        let app = desk.tab.app.clone();
        desk.tab.cx.update(|window, cx| {
            app.update(cx, |app, cx| {
                app.open_tunnel_profiles_dialog(None, window, cx);
            });
        });
        if edited {
            tunnel.chain.proxy.as_mut().expect("set").port = 2;
            store.upsert_tunnel_profile(tunnel.clone());
        }
        let dialog = desk
            .tab
            .with(|app, _| app.overlays.tunnel_profiles_dialog.clone());
        let dialog = dialog.expect("the dialog is open");
        desk.tab.cx.update(|_, cx| {
            dialog.update(cx, |_, cx| {
                cx.emit(crate::tool_dialog::ToolDialogEvent::Close);
            });
        });
        desk.tab.cx.run_until_parked();
        desk.tab.with(|app, cx| {
            let active = app.active_profile.clone().expect("still connected");
            let proxy = active.inline_transport().proxy.expect("with its tunnel");
            assert_eq!(proxy.port, if edited { 2 } else { 1 });
            let services = app.services_for_profile(&active);
            let tool = crate::tool_dialog::ToolDialogContext::new(active, services);
            assert!(!app.refuses_other_server(&tool.profile, cx));
            assert!(app.tabs[0].active_query_id == running, "still running");
        });
        assert!(desk.tab.server.stopped.lock().unwrap().is_empty());
    }

    desk.tab.server.finish();
    assert!(desk.tab.until(|app| !app.tabs[0].query_running()));
    assert_eq!(desk.tab.server.log(), ["begin sales", "execute SELECT 1"]);
    desk.tab
        .server
        .set_all(ManualTxState::Open { statements: 1 });
    desk.tab.with(|app, cx| {
        app.refresh_manual_tx(0, true, cx);
        assert!(app.has_pending_transactions(), "nothing was ended");
        app.commit_transaction(0, cx);
    });
    assert!(desk.tab.until(|app| app.tabs[0].manual_tx.is_none()));
    let log = desk.tab.server.log();
    assert_eq!(log.first().map(String::as_str), Some("begin sales"));
    assert_eq!(log.last().map(String::as_str), Some("Commit sales"));
}

/// What a dialog or page made for one server does not go to another that its
/// connection leads to by now.
#[gpui::test]
fn what_was_made_for_one_server_does_not_reach_another(cx: &mut TestAppContext) {
    use crate::tool_dialog::ToolDialogEvent;
    const DROP: &str = "drop database archive";
    let mut desk = Desk::open(cx);
    let held = desk.tab.profile.clone();
    let boxed = || Box::new(held.clone());
    let made = [
        ToolDialogEvent::ScriptToEditorForProfileAndRun {
            sql: DROP.into(),
            profile: boxed(),
        },
        ToolDialogEvent::RenameDatabaseAndRun {
            sql: DROP.into(),
            profile: boxed(),
            server_id: held.id.0,
            old_name: "sales".into(),
            new_name: "archive".into(),
            disconnect_others: false,
        },
        ToolDialogEvent::ScriptToEditorForProfile {
            sql: DROP.into(),
            profile: boxed(),
        },
    ];
    type Change = fn(&mut ConnectionProfile);
    let elsewhere: [Change; 4] = [
        |p| p.server = "new.example".into(),
        |p| p.port += 1,
        |p| p.database_type = sqlly_core::DatabaseType::Postgres,
        |p| {
            p.authentication =
                ConnectionProfile::sql_login("", "", "another login", SecretRef::empty_in_memory())
                    .authentication;
        },
    ];
    let refused = crate::localization::format(
        "shell.execute.made_for_other_server",
        &[("connection", &held.name)],
    );
    for change in elsewhere {
        let mut saved = held.clone();
        change(&mut saved);
        save(&saved);
        for event in &made {
            desk.tab.with(|app, cx| {
                let tabs = app.tabs.len();
                app.apply_tool_dialog_event(event, cx);
                assert_eq!(app.status_message.to_string(), refused);
                assert_eq!(app.tabs.len(), tabs, "no tab with the script either");
                assert!(app.pending.mutation_review.is_none());
                assert!(app.pending_database_rename.is_none());
                app.status_message.clear();
            });
        }
        desk.tab.with(|app, cx| {
            let tabs = app.tabs.len();
            app.open_page_script(&held, "Drift", DROP, cx);
            assert_eq!(app.tabs.len(), tabs);
        });
        super::notebook::settle(&mut desk.tab);
        assert_eq!(executed(&desk.tab.server), Vec::<String>::new());
    }

    // Another name is the same server.
    let mut saved = held.clone();
    saved.name = "Renamed".into();
    save(&saved);
    desk.tab.with(|app, cx| {
        let tabs = app.tabs.len();
        app.apply_tool_dialog_event(&made[2], cx);
        assert_eq!(app.tabs.len(), tabs + 1);
    });
}
