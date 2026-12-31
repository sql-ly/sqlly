//! Unlocked writes on production hold for one connection, and the question
//! before a change names where it runs.

use sqlly_intel::query::safety::UnlockWindow;

use super::agent_tabs::Desk;
use super::late_sign_in::executed;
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
        for _ in 0..200 {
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
