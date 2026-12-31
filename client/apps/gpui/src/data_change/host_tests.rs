//! The Data Change window inside a real workbench, on a SQLite file.

use std::path::PathBuf;

use sqlly_core::CellValue;
use sqlly_intel::query::safety::{UnlockWindow, WriteUnlock};
use sqlly_services::data_change::{
    Change, ChangeRequest, HistoryEvent, Identity, MemorySecrets, People, RunOutcome,
};

use super::*;
use crate::data_change::{Page, Probe, RulesSource};

const SQL: &str = "UPDATE customers SET name = 'Cy' WHERE id = 1";

struct Desk<'a> {
    dir: tempfile::TempDir,
    app: Entity<AppView>,
    view: Entity<DataChangeView>,
    store: Arc<ChangeStore>,
    cx: &'a mut gpui::VisualTestContext,
}

/// The window open on a two-table shop, with `SQL` as its statement.
fn desk<'a>(
    cx: &'a mut gpui::TestAppContext,
    settings: impl FnOnce(&mut ConnectionProfile),
) -> Desk<'a> {
    crate::ensure_test_tokio_runtime();
    cx.dispatcher.allow_parking();
    cx.update(|cx| {
        if cx.try_global::<gpui_component::Theme>().is_none() {
            gpui_component::init(cx);
        }
        let status = crate::update_status::handle(cx);
        status.update(cx, |s, _| {
            s.state = crate::update_status::UpdateCheckState::Checking;
        });
    });
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("shop.sqlite");
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch(
            "CREATE TABLE customers(id INTEGER PRIMARY KEY, name TEXT, password TEXT);
             INSERT INTO customers VALUES (1,'Ada','hunter2'),(2,'Bo','letmein');",
        )
        .unwrap();
    let secret = sqlly_core::SecretRef {
        provider: sqlly_core::SecretProvider::InMemory,
        key: "k".to_string(),
    };
    let mut profile = ConnectionProfile::sql_login("shop", "", "", secret);
    profile.database_type = sqlly_core::DatabaseType::Sqlite;
    profile.server = path.to_string_lossy().into_owned();
    profile.database = Some(profile.server.clone());
    settings(&mut profile);

    let store = Arc::new(ChangeStore::new(
        dir.path().join("records"),
        Box::new(MemorySecrets::default()),
    ));
    store.set_my_name("Ada").unwrap();
    let (root, cx) = cx.add_window_view(|window, cx| {
        let app = cx.new(|cx| AppView::new(sqlly_services::Services::new(), window, cx));
        gpui_component::Root::new(app, window, cx)
    });
    let app = cx.update(|_, cx| {
        let app = root.read(cx).view().clone();
        app.downcast::<AppView>().expect("root hosts the AppView")
    });
    let view = cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            app.active_profile = Some(profile);
            app.open_data_change_with(store.clone(), Some(SQL.into()), window, cx);
            app.overlays.data_change_window.clone().expect("the window")
        })
    });
    let mut desk = Desk {
        dir,
        app,
        view,
        store,
        cx,
    };
    desk.idle("the first load");
    desk
}

impl Desk<'_> {
    fn probe(&mut self) -> Probe {
        self.view.read_with(self.cx, |view, _| view.probe())
    }

    fn wait_for(&mut self, what: &str, mut done: impl FnMut(&Probe) -> bool) -> Probe {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        loop {
            self.cx.run_until_parked();
            let probe = self.probe();
            if done(&probe) {
                return probe;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out: {what}; notice {:?}",
                probe.notice
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    fn idle(&mut self, what: &str) -> Probe {
        self.wait_for(what, |p| !p.busy && (p.request.is_none() || p.checked))
    }

    fn on_view(&mut self, act: impl FnOnce(&mut DataChangeView, &mut Context<DataChangeView>)) {
        self.view.update(self.cx, act);
    }

    fn fill(&mut self, sql: Option<&str>, reason: &str) {
        let view = self.view.clone();
        self.cx.update(|window, cx| {
            view.update(cx, |view, cx| view.fill(sql, reason, window, cx));
        });
    }

    /// Types into the statement like a person; `fill` sends no change event.
    fn type_statement(&mut self, text: &str) {
        let view = self.view.clone();
        self.cx.update(|window, cx| {
            view.update(cx, |view, cx| view.focus_statement(window, cx));
        });
        self.cx.simulate_input(text);
    }

    fn preview(&mut self) -> Probe {
        self.on_view(|view, cx| view.preview(cx));
        self.wait_for("the preview", |p| p.previewed || p.notice.is_some())
    }

    fn file(&self) -> PathBuf {
        self.dir.path().join("rename.sqllychange.json")
    }

    /// Previews `SQL` and saves it as a request that needs a second person.
    fn save(&mut self) -> PathBuf {
        self.preview();
        self.fill(None, "The customer changed their name");
        let file = self.file();
        self.on_view(|view, cx| {
            view.ask_second_person(true);
            view.create_request(Some(file.clone()), cx);
        });
        self.idle("the saved request");
        assert!(file.is_file());
        file
    }

    /// Ben, whom this computer trusts, approves the file; it is opened again.
    fn approved(&mut self) -> PathBuf {
        let file = self.save();
        let ben = Identity::load_or_create(&MemorySecrets::default(), "Ben").unwrap();
        let mut people = People::default();
        people.add("Ben", &ben.public_key()).unwrap();
        people.write(&self.store.people_path()).unwrap();
        let mut request = ChangeRequest::read(&file).unwrap();
        request.decide(&ben, true, "Checked").unwrap();
        request.write(&file).unwrap();
        self.open(&file);
        file
    }

    fn open(&mut self, file: &std::path::Path) -> Probe {
        let file = file.to_path_buf();
        self.on_view(|view, cx| view.open_request(file, cx));
        self.idle("the opened request")
    }

    fn run(&mut self) -> Probe {
        self.on_view(|view, cx| view.run(cx));
        self.wait_for("the run", |p| {
            p.reviewing || p.outcome.is_some() && !p.busy || p.notice.is_some()
        })
    }

    /// All that is saved in `file` or shown about the open request.
    fn everything(&mut self, file: &std::path::Path) -> [(&'static str, String); 4] {
        let probe = self.probe();
        let request = ChangeRequest::read(file).unwrap();
        assert!(probe.request.is_some() && !probe.labels.is_empty());
        [
            ("request", serde_json::to_string(&request.body).unwrap()),
            ("grid", format!("{:?}", probe.cells)),
            ("labels", probe.labels.join("\n")),
            ("notice", format!("{:?}", probe.notice)),
        ]
    }

    fn shows_nothing_of(&mut self, value: &str, file: &std::path::Path) {
        for (what, text) in self.everything(file) {
            assert!(!text.contains(value), "{what}: {text}");
        }
    }

    fn reason(&mut self) -> String {
        self.cx.run_until_parked();
        self.view
            .read_with(self.cx, |view, cx| view.reason_text(cx))
    }

    fn name(&self) -> String {
        rusqlite::Connection::open(self.dir.path().join("shop.sqlite"))
            .unwrap()
            .query_row("SELECT name FROM customers WHERE id = 1", [], |r| r.get(0))
            .unwrap()
    }
}

#[gpui::test]
fn a_preview_fills_the_grid_and_changes_nothing(cx: &mut gpui::TestAppContext) {
    let mut desk = desk(cx, |_| {});
    let probe = desk.preview();
    // The key, and the changed column before and after.
    assert_eq!(probe.grid, Some((1, 3)));
    let text = |value: &str| CellValue::String(value.into());
    assert_eq!(probe.cells, [vec![text("1"), text("Ada"), text("Cy")]]);
    assert_eq!(desk.name(), "Ada");
}

#[gpui::test]
fn editing_the_statement_drops_the_preview(cx: &mut gpui::TestAppContext) {
    let mut desk = desk(cx, |_| {});
    assert!(desk.preview().previewed);
    desk.fill(None, "Another reason");
    assert!(
        desk.probe().previewed,
        "the reason is not part of the preview"
    );
    desk.type_statement("x");
    let probe = desk.idle("the edit");
    assert!(!probe.previewed);
    assert_eq!(probe.grid, None);
    let file = desk.file();
    desk.on_view(|view, cx| view.create_request(Some(file.clone()), cx));
    desk.idle("nothing to save");
    assert!(!file.exists());
}

#[gpui::test]
fn an_edit_during_a_preview_discards_its_answer(cx: &mut gpui::TestAppContext) {
    let mut desk = desk(cx, |_| {});
    desk.on_view(|view, cx| view.preview(cx));
    desk.type_statement("x");
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert!(!desk.idle("the discarded preview").previewed);
}

#[gpui::test]
fn production_asks_for_a_second_person_unless_told_otherwise(cx: &mut gpui::TestAppContext) {
    let mut desk = desk(cx, |p| p.production_override = Some(true));
    assert_eq!(desk.probe().second_person, (true, false));
    desk.on_view(|view, _| view.ask_second_person(false));
    assert_eq!(desk.probe().second_person, (false, false));
}

#[gpui::test]
fn the_connection_can_insist_on_a_second_person(cx: &mut gpui::TestAppContext) {
    let mut desk = desk(cx, |p| p.require_approved_changes = true);
    desk.on_view(|view, _| view.ask_second_person(false));
    assert_eq!(desk.probe().second_person, (true, true));
}

#[gpui::test]
fn an_unapproved_request_does_not_run(cx: &mut gpui::TestAppContext) {
    let mut desk = desk(cx, |_| {});
    desk.save();
    assert!(desk.probe().refusal.is_some());
    desk.on_view(|view, cx| view.run(cx));
    assert!(desk.idle("no run").outcome.is_none());
    assert_eq!(desk.name(), "Ada");
}

#[gpui::test]
fn an_approved_request_runs_and_can_be_undone(cx: &mut gpui::TestAppContext) {
    let mut desk = desk(cx, |_| {});
    let file = desk.approved();
    let probe = desk.probe();
    assert_eq!(probe.refusal, None);
    let probe = desk.run();
    assert_eq!(probe.outcome, Some(RunOutcome::Committed));
    assert_eq!(desk.name(), "Cy");
    // The file says so too, and cannot be used again.
    assert_eq!(ChangeRequest::read(&file).unwrap().receipts.len(), 1);
    assert!(desk.open(&file).refusal.is_some());

    let probe = desk.wait_for("the history", |p| !p.history.is_empty());
    let last = probe.history[0].clone();
    assert_eq!(last.event, HistoryEvent::Committed);
    assert_eq!(last.approver.as_deref(), Some("Ben"));

    desk.on_view(|view, cx| view.copy_undo_script(last.run, cx));
    desk.idle("the script");
    let copied = desk.cx.read_from_clipboard().and_then(|c| c.text());
    assert!(copied.is_some_and(|sql| sql.contains("UPDATE") && sql.contains("'Ada'")));

    desk.on_view(|view, cx| view.undo(last.run, cx));
    let probe = desk.wait_for("the undo preview", |p| p.previewed || p.notice.is_some());
    assert!(probe.previewed, "{:?}", probe.notice);
    assert_eq!(probe.page, Page::Change);
    assert!(probe.request.is_none());
    assert_eq!(desk.name(), "Cy", "an undo is a request, not a run");

    assert_eq!(desk.reason(), "", "the old reason is not the undo's");

    desk.fill(None, "The rename was a mistake");
    let undo = desk.dir.path().join("undo.sqllychange.json");
    desk.on_view(|view, cx| {
        view.ask_second_person(true);
        view.create_request(Some(undo.clone()), cx);
    });
    let probe = desk.idle("the undo request");
    let request = probe.request.expect("the undo request");
    assert!(matches!(request.body.change, Change::Restore { run, .. } if run == last.run));
    assert!(probe.refusal.is_some());
}

#[gpui::test]
fn a_change_without_a_second_person_runs_from_the_preview(cx: &mut gpui::TestAppContext) {
    let mut desk = desk(cx, |_| {});
    desk.preview();
    desk.fill(None, "A small fix");
    desk.on_view(|view, cx| view.create_request(None, cx));
    desk.wait_for("the run", |p| p.outcome.is_some());
    assert_eq!(desk.name(), "Cy");
}

/// Another program holds the file, so the run waits for it.
#[gpui::test]
fn quitting_during_a_run_asks_first(cx: &mut gpui::TestAppContext) {
    use gpui_component::WindowExt as _;
    let mut desk = desk(cx, |_| {});
    let file = desk.approved();
    let asks = |desk: &mut Desk| {
        let app = desk.app.clone();
        desk.cx.update(|window, cx| {
            app.update(cx, |app, cx| app.handle_quit(&crate::app::Quit, window, cx));
            let asks = window.has_active_dialog(cx);
            window.close_all_dialogs(cx);
            asks
        })
    };
    assert!(!asks(&mut desk));
    let other = rusqlite::Connection::open(desk.dir.path().join("shop.sqlite")).unwrap();
    other.execute_batch("BEGIN IMMEDIATE").unwrap();
    desk.on_view(|view, cx| view.run(cx));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
    while !desk.view.read_with(desk.cx, |view, _| view.is_running()) {
        assert!(std::time::Instant::now() < deadline, "the run never began");
        desk.cx.run_until_parked();
    }
    assert!(asks(&mut desk));
    // Here the run blocks this thread as soon as it is polled, so another one
    // looks whether it still counts, and then lets it go on.
    let count = desk
        .cx
        .update(|_, cx| crate::quit_question::counter(crate::quit_question::Work::DataChange, cx));
    let watcher = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(1000));
        let during = count.load(std::sync::atomic::Ordering::SeqCst);
        other.execute_batch("ROLLBACK").unwrap();
        during
    });
    let probe = desk.wait_for("the run", |p| p.outcome.is_some() && !p.busy);
    assert_eq!(watcher.join().unwrap(), 1, "it counts until it has ended");
    assert_eq!(probe.outcome, Some(RunOutcome::Committed));
    assert!(!asks(&mut desk));
    assert!(file.is_file());
}

/// Work of another window, or of one that is gone, is asked about too, once.
#[gpui::test]
fn one_question_covers_the_whole_app(cx: &mut gpui::TestAppContext) {
    use crate::quit_question::{Question, Work, begin, questions};
    use gpui_component::WindowExt as _;
    let desk = desk(cx, |_| {});
    let app = desk.app.clone();
    let cx = desk.cx;
    assert!(!cx.update(|_, cx| AppView::asks_before_quitting(cx)));
    for work in [Work::DataChange, Work::MaskedCopy, Work::MaskedScript] {
        let running = cx.update(|_, cx| begin(work, cx));
        assert_eq!(cx.update(|_, cx| questions(cx)), [Question::Work(work)]);
        // An update waits for it as well, whichever window installs it.
        let in_flight = |cx: &mut gpui::VisualTestContext| {
            app.read_with(cx, |app, cx| app.in_flight_work(cx).transfers)
        };
        assert_eq!(in_flight(cx), 1);
        assert!(cx.update(|_, cx| AppView::asks_before_quitting(cx)));
        cx.run_until_parked();
        cx.update(|window, cx| {
            assert!(window.has_active_dialog(cx), "{work:?}");
            app.update(cx, |app, cx| app.handle_quit(&crate::app::Quit, window, cx));
            window.close_dialog(cx);
        });
        cx.run_until_parked();
        cx.update(|window, cx| {
            assert!(!window.has_active_dialog(cx), "a second dialog");
            // Answered with Wait, so the next Quit asks again.
            app.update(cx, |app, cx| app.handle_quit(&crate::app::Quit, window, cx));
            assert!(window.has_active_dialog(cx), "{work:?}");
            window.close_all_dialogs(cx);
        });
        cx.run_until_parked();
        drop(running);
        assert!(cx.update(|_, cx| questions(cx)).is_empty());
        assert_eq!(in_flight(cx), 0);
    }
}

#[gpui::test]
fn the_author_cannot_approve(cx: &mut gpui::TestAppContext) {
    let mut desk = desk(cx, |_| {});
    let file = desk.save();
    desk.on_view(|view, cx| view.decide(true, cx));
    let probe = desk.idle("the refusal");
    assert_eq!(
        probe.notice.and_then(|n| n.key()),
        Some("services.data_change.errors.own_request")
    );
    assert!(ChangeRequest::read(&file).unwrap().decisions.is_empty());
}

#[gpui::test]
fn a_tampered_file_is_refused(cx: &mut gpui::TestAppContext) {
    let mut desk = desk(cx, |_| {});
    let file = desk.save();
    let text = std::fs::read_to_string(&file).unwrap();
    assert!(text.contains("WHERE id = 1"));
    std::fs::write(&file, text.replace("WHERE id = 1", "WHERE id > 0")).unwrap();
    let probe = desk.open(&file);
    assert_eq!(
        probe.notice.and_then(|n| n.key()),
        Some("services.data_change.errors.tampered")
    );
    assert!(probe.request.is_none());
}

#[gpui::test]
fn a_file_changed_after_opening_does_not_run(cx: &mut gpui::TestAppContext) {
    let mut desk = desk(cx, |_| {});
    let file = desk.approved();
    std::fs::remove_file(&file).unwrap();
    let probe = desk.run();
    assert!(probe.outcome.is_none());
    assert!(probe.notice.is_some());
    assert_eq!(desk.name(), "Ada");
}

#[gpui::test]
fn select_only_stops_an_approved_request(cx: &mut gpui::TestAppContext) {
    let mut desk = desk(cx, |_| {});
    desk.approved();
    // Switched on after the window opened.
    let app = desk.app.clone();
    app.update(desk.cx, |app, cx| {
        let view = app.overlays.data_change_window.clone().unwrap();
        view.update(cx, |view, _| {
            view.change_profile(|p| p.block_all_but_select = true);
        });
        // The window has not heard of it yet; the run must notice.
        view.update(cx, |view, cx| view.run(cx));
    });
    let probe = desk.wait_for("the refusal", |p| p.notice.is_some());
    assert_eq!(
        probe.notice.and_then(|n| n.key()),
        Some("services.data_change.errors.read_only")
    );
    assert!(probe.outcome.is_none());
    assert_eq!(desk.name(), "Ada");
}

#[gpui::test]
fn production_needs_its_unlock_and_a_confirmation(cx: &mut gpui::TestAppContext) {
    let mut desk = desk(cx, |p| p.production_override = Some(true));
    desk.approved();
    assert!(desk.probe().refusal.is_some(), "production is locked");
    desk.app.clone().update(desk.cx, |app, cx| {
        let unlock = WriteUnlock::start(UnlockWindow::FiveMinutes, Instant::now());
        let mut other = app.active_profile.clone().expect("connected");
        other.id = sqlly_core::ConnectionId(uuid::Uuid::new_v4());
        app.production_unlocks.give(&other, unlock);
        app.sync_data_change_policy(cx);
    });
    assert!(desk.probe().refusal.is_some(), "another one is unlocked");
    desk.app.clone().update(desk.cx, |app, cx| {
        let unlock = WriteUnlock::start(UnlockWindow::FiveMinutes, Instant::now());
        let profile = app.active_profile.clone().expect("connected");
        app.production_unlocks.give(&profile, unlock);
        app.sync_data_change_policy(cx);
    });
    let probe = desk.run();
    assert!(probe.reviewing);
    assert_eq!(desk.name(), "Ada");

    // Locked again while the question is on screen.
    desk.app.clone().update(desk.cx, |app, _| {
        app.production_unlocks = Default::default()
    });
    desk.on_view(|view, cx| view.press_confirm(cx));
    let probe = desk.wait_for("the refusal", |p| p.notice.is_some());
    assert!(probe.outcome.is_none());
    assert_eq!(desk.name(), "Ada");

    desk.app.clone().update(desk.cx, |app, cx| {
        let unlock = WriteUnlock::start(UnlockWindow::FiveMinutes, Instant::now());
        let profile = app.active_profile.clone().expect("connected");
        app.production_unlocks.give(&profile, unlock);
        app.sync_data_change_policy(cx);
    });
    assert!(desk.run().reviewing);
    desk.on_view(|view, cx| view.press_confirm(cx));
    desk.wait_for("the run", |p| p.outcome.is_some());
    assert_eq!(desk.name(), "Cy");
}

#[gpui::test]
fn masked_values_stay_out_of_the_grid_and_the_file(cx: &mut gpui::TestAppContext) {
    let mut desk = desk(cx, |_| {});
    desk.fill(Some("DELETE FROM customers WHERE id = 1"), "");
    let probe = desk.preview();
    let shown = format!("{:?}", probe.cells);
    assert!(shown.contains("Ada") && !shown.contains("hunter2"));
    desk.fill(None, "Asked to be forgotten");
    let file = desk.file();
    desk.on_view(|view, cx| {
        view.ask_second_person(true);
        view.create_request(Some(file.clone()), cx);
    });
    desk.idle("the saved request");
    let text = std::fs::read_to_string(&file).unwrap();
    assert!(text.contains("Ada") && !text.contains("hunter2"));
}

#[gpui::test]
fn masked_values_stay_out_of_errors_reviews_and_scripts(cx: &mut gpui::TestAppContext) {
    let mut desk = desk(cx, |_| {});
    // Written by somebody whose rules hide nothing.
    let nobody = sqlly_services::masking::MaskingRules {
        enabled: false,
        ..Default::default()
    };
    desk.on_view(|view, _| view.rules = RulesSource::These(nobody));
    desk.fill(Some("DELETE FROM customers WHERE id = 1"), "");
    desk.preview();
    desk.fill(None, "Asked to be forgotten");
    let file = desk.file();
    desk.on_view(|view, cx| {
        view.ask_second_person(false);
        view.create_request(Some(file.clone()), cx);
    });
    desk.idle("the saved request");
    let text = std::fs::read_to_string(&file).unwrap();
    assert!(text.contains("hunter2"));

    // Opened by somebody whose rules do.
    desk.on_view(|view, _| view.rules = RulesSource::These(Default::default()));
    let probe = desk.open(&file);
    let shown = format!("{:?}", probe.cells);
    assert!(
        shown.contains("Ada") && !shown.contains("hunter2"),
        "{shown}"
    );
    let body = desk.view.read_with(desk.cx, |view, _| view.shown_body());
    assert!(body.is_some_and(|b| b.effect.unseen()));

    assert_eq!(desk.run().outcome, Some(RunOutcome::Committed));
    let probe = desk.wait_for("the history", |p| !p.history.is_empty());
    let run = probe.history[0].run;
    desk.cx
        .write_to_clipboard(gpui::ClipboardItem::new_string("untouched".into()));
    desk.on_view(|view, cx| view.copy_undo_script(run, cx));
    let probe = desk.idle("the refused script");
    assert!(format!("{:?}", probe.notice).contains("password"));
    let copied = desk.cx.read_from_clipboard().and_then(|c| c.text());
    assert_eq!(copied.as_deref(), Some("untouched"));

    // Undo still puts the real value back, without showing it.
    desk.on_view(|view, cx| view.undo(run, cx));
    let probe = desk.wait_for("the undo preview", |p| p.previewed || p.notice.is_some());
    assert!(probe.previewed && !format!("{:?}", probe.cells).contains("hunter2"));
}

/// The AI review and the other gates read an undo as SQL built from its rows.
#[gpui::test]
fn a_copied_masked_value_stays_out_of_what_an_ai_review_reads(cx: &mut gpui::TestAppContext) {
    let mut desk = desk(cx, |_| {});
    let nobody = sqlly_services::masking::MaskingRules {
        enabled: false,
        ..Default::default()
    };
    let copy = "UPDATE customers SET name = (SELECT c.password FROM customers c WHERE c.id = 1) WHERE id = 1";
    desk.fill(Some(copy), "");
    let probe = desk.preview();
    assert!(probe.previewed && !format!("{:?}", probe.cells).contains("hunter2"));
    desk.fill(None, "A mistake");
    desk.on_view(|view, cx| {
        view.ask_second_person(false);
        view.create_request(None, cx);
    });
    desk.wait_for("the run", |p| p.outcome.is_some());
    assert_eq!(desk.name(), "hunter2");
    let run = desk
        .wait_for("the history", |p| !p.history.is_empty())
        .history[0]
        .run;

    // The undo is prepared by somebody whose rules hide nothing.
    desk.on_view(|view, _| view.rules = RulesSource::These(nobody));
    desk.on_view(|view, cx| view.undo(run, cx));
    desk.wait_for("the undo preview", |p| p.previewed || p.notice.is_some());
    desk.fill(None, "Undo the mistake");
    let file = desk.dir.path().join("undo.sqllychange.json");
    desk.on_view(|view, cx| {
        view.ask_second_person(false);
        view.create_request(Some(file.clone()), cx);
    });
    desk.idle("the undo request");
    assert!(std::fs::read_to_string(&file).unwrap().contains("hunter2"));

    desk.on_view(|view, _| view.rules = RulesSource::These(Default::default()));
    let probe = desk.open(&file);
    assert!(!format!("{:?}", probe.cells).contains("hunter2"));
    let sql = desk.view.read_with(desk.cx, |view, _| view.run_sql());
    let sql = sql.expect("the undo as SQL");
    assert!(
        sql.contains("customers") && !sql.contains("hunter2"),
        "{sql}"
    );
}

#[gpui::test]
fn another_statement_needs_its_own_reason(cx: &mut gpui::TestAppContext) {
    let mut desk = desk(cx, |_| {});
    desk.save();
    desk.on_view(|view, cx| view.close_opened(cx));
    assert_eq!(desk.reason(), "The customer changed their name");
    desk.type_statement(" OR id = 2");
    assert_eq!(desk.reason(), "");
}

/// On MySQL `5--1` is a subtraction. The editor's own splitter takes the rest
/// of the line for a comment, so what follows reaches the window too and is
/// refused there instead of being left out.
#[gpui::test]
fn the_statement_at_the_caret_reaches_the_window_whole(cx: &mut gpui::TestAppContext) {
    use sqlly_core::DatabaseType::MySql;
    use sqlly_services::data_change::statement::parse_change;
    let desk = desk(cx, |_| {});
    let app = desk.app.clone();
    let one = "UPDATE customers SET name = 5--1 WHERE id = 1;";
    let mut before = SQL.to_string();
    for (script, accepted) in [
        (one.to_string(), true),
        (format!("{one} DELETE FROM customers;"), false),
        (format!("{one}\nDELETE FROM customers;"), false),
    ] {
        desk.cx.update(|_, cx| {
            app.update(cx, |app, cx| {
                let editor = app.tabs[app.active_tab].editor.clone();
                editor.update(cx, |editor, cx| {
                    editor.set_database_type(MySql, cx);
                    editor.set_text(script.clone(), cx);
                    editor.place_cursor(3, cx);
                    editor.change_data_safely(cx);
                });
            });
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        let shown = loop {
            desk.cx.run_until_parked();
            let shown = desk
                .view
                .read_with(desk.cx, |view, cx| view.statement_text(cx));
            if shown != before {
                break shown;
            }
            assert!(std::time::Instant::now() < deadline, "still shows {shown}");
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        assert_eq!(shown.trim(), script);
        match parse_change(MySql, &shown) {
            Ok(change) => {
                assert!(accepted, "{shown}");
                assert_eq!(change.assignments[0].expression, "5--1");
                assert_eq!(change.where_sql, "id = 1");
            }
            Err(error) => {
                assert!(!accepted, "{shown}: {error}");
                assert_eq!(
                    error.key(),
                    Some("services.data_change.errors.statement_shape")
                );
            }
        }
        before = shown;
    }
}

#[gpui::test]
fn typing_never_reaches_the_editor_behind(cx: &mut gpui::TestAppContext) {
    let mut desk = desk(cx, |_| {});
    let app = desk.app.clone();
    desk.on_view(|_, cx| cx.emit(DataChangeEvent::Close));
    desk.cx.run_until_parked();
    // As the palette does: hand focus back to the editor, then open.
    let store = desk.store.clone();
    desk.cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            app.restore_editor_focus(cx);
            app.open_data_change_with(store, None, window, cx);
        });
    });
    desk.cx.run_until_parked();
    let script = |desk: &mut Desk| {
        app.read_with(desk.cx, |app, cx| {
            app.tabs[app.active_tab]
                .editor
                .read(cx)
                .content()
                .to_string()
        })
    };
    let before = script(&mut desk);
    desk.cx.simulate_input("DELETE FROM customers");
    assert_eq!(script(&mut desk), before);
}

#[gpui::test]
fn a_name_is_asked_for_before_the_file(cx: &mut gpui::TestAppContext) {
    let mut desk = desk(cx, |_| {});
    desk.store.set_my_name("").unwrap();
    desk.preview();
    desk.on_view(|view, cx| view.save_request(cx));
    let probe = desk.probe();
    assert_eq!(probe.page, Page::People);
    assert_eq!(
        probe.notice.and_then(|n| n.key()),
        Some("services.data_change.errors.no_name")
    );
    assert!(!desk.cx.did_prompt_for_new_path());
}

#[gpui::test]
fn my_key_can_be_copied(cx: &mut gpui::TestAppContext) {
    let mut desk = desk(cx, |_| {});
    let file = desk.save();
    let mine = ChangeRequest::read(&file).unwrap().signed.key;
    desk.on_view(|view, cx| view.copy_my_key(cx));
    let copied = desk.cx.read_from_clipboard().and_then(|c| c.text());
    assert_eq!(copied, Some(mine));
}

/// Without this, a request for a server behind a saved tunnel would name, and
/// reach, whatever answers at the same address on this computer.
#[test]
fn a_saved_tunnel_is_used_or_the_connection_is_refused() {
    use sqlly_core::connection::{ProxyHop, ProxyKind, TransportChain, TunnelProfile};
    let secret = sqlly_core::SecretRef {
        provider: sqlly_core::SecretProvider::InMemory,
        key: "k".to_string(),
    };
    let mut profile = ConnectionProfile::sql_login("orders", "localhost", "ann", secret);
    let tunnel = TunnelProfile {
        id: uuid::Uuid::new_v4(),
        name: "bastion".to_string(),
        chain: TransportChain {
            proxy: Some(ProxyHop {
                kind: ProxyKind::Socks5,
                host: "bastion.example.com".to_string(),
                port: 1080,
                username: None,
                password: None,
            }),
            ..Default::default()
        },
    };
    profile.tunnel_profile = Some(tunnel.id);

    let missing = crate::data_change::with_tunnel(profile.clone());
    assert_eq!(
        sqlly_services::data_change::check_connection(&missing)
            .unwrap_err()
            .key(),
        Some("services.data_change.errors.tunnel_missing")
    );

    ConnectionStore::global().upsert_tunnel_profile(tunnel.clone());
    let found = crate::data_change::with_tunnel(profile);
    ConnectionStore::global().remove_tunnel_profile(tunnel.id);
    assert_eq!(found.inline_transport(), tunnel.chain);
    assert!(sqlly_services::data_change::check_connection(&found).is_ok());
}

/// Counts who connects, and hangs up.
fn listen() -> (u16, Arc<std::sync::atomic::AtomicUsize>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = seen.clone();
    std::thread::spawn(move || {
        while let Ok((socket, _)) = listener.accept() {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            drop(socket);
        }
    });
    (port, seen)
}

/// The forward through the old tunnel stays open, but no preview uses it.
#[gpui::test]
fn an_edited_tunnel_is_dialled_anew_before_the_preview(cx: &mut gpui::TestAppContext) {
    use sqlly_core::connection::{ProxyHop, ProxyKind, TransportChain, TunnelProfile};
    let seen = |count: &Arc<std::sync::atomic::AtomicUsize>| {
        count.load(std::sync::atomic::Ordering::SeqCst)
    };
    let (direct_port, direct) = listen();
    let (first_port, first) = listen();
    let (second_port, second) = listen();
    let through = |port| TransportChain {
        proxy: Some(ProxyHop {
            kind: ProxyKind::Socks5,
            host: "127.0.0.1".into(),
            port,
            username: None,
            password: None,
        }),
        ..Default::default()
    };
    let mut tunnel = TunnelProfile {
        id: uuid::Uuid::new_v4(),
        name: "bastion".into(),
        chain: through(first_port),
    };
    let store = ConnectionStore::global();
    store.upsert_tunnel_profile(tunnel.clone());
    let mut id = None;
    let mut desk = desk(cx, |profile| {
        profile.database_type = sqlly_core::DatabaseType::Postgres;
        profile.server = "127.0.0.1".into();
        profile.port = direct_port;
        profile.database = Some("shop".into());
        profile.timeout_seconds = 5;
        profile.tunnel_profile = Some(tunnel.id);
        store.add(profile.clone());
        id = Some(profile.id.0);
    });
    assert!(!desk.preview().previewed);
    assert!(seen(&first) > 0 && seen(&second) == 0);

    tunnel.chain = through(second_port);
    store.upsert_tunnel_profile(tunnel.clone());
    let before = seen(&first);
    assert!(!desk.preview().previewed);
    assert_eq!(seen(&first), before, "the old tunnel was used again");
    assert!(seen(&second) > 0);
    assert_eq!(seen(&direct), 0, "never without its tunnel");
    store.remove(id.unwrap());
    store.remove_tunnel_profile(tunnel.id);
}

/// Rules that also hide `name`.
fn name_hidden() -> RulesSource {
    let mut rules = sqlly_services::masking::MaskingRules::default();
    rules.patterns.push(sqlly_core::MaskRule {
        pattern: "name".into(),
        scope: sqlly_core::RuleScope::ColumnName,
    });
    RulesSource::These(rules)
}

/// A file of rules that breaks off in the middle.
fn damaged(desk: &Desk) -> RulesSource {
    let file = desk.dir.path().join("masking-rules.json");
    std::fs::write(&file, "{ \"enabled\": tr").unwrap();
    RulesSource::File(file)
}

const DAMAGED: &str = "services.data_change.errors.masking_rules_damaged";

#[gpui::test]
fn a_mask_set_after_the_preview_hides_the_rows_shown(cx: &mut gpui::TestAppContext) {
    let mut desk = desk(cx, |_| {});
    let before = desk.preview();
    assert!(format!("{:?}", before.cells).contains("Ada"));
    desk.on_view(|view, _| view.rules = name_hidden());
    crate::preferences::result_formats_changed_for_test();
    // What every draw of the workbench does.
    let app = desk.app.clone();
    app.update(desk.cx, |app, cx| app.sync_data_change_policy(cx));
    let probe = desk.probe();
    assert!(probe.previewed && probe.grid_id.is_some());
    assert_ne!(probe.grid_id, before.grid_id, "drawn again");
    assert!(!format!("{:?}", probe.cells).contains("Ada"));
}

#[gpui::test]
fn a_request_is_not_saved_with_values_masked_since_the_preview(cx: &mut gpui::TestAppContext) {
    let mut desk = desk(cx, |_| {});
    // The request names its author, who must not be called like the value.
    desk.store.set_my_name("Nora").unwrap();
    desk.preview();
    desk.fill(None, "The customer changed their name");
    desk.on_view(|view, _| view.rules = name_hidden());
    let file = desk.file();
    desk.on_view(|view, cx| {
        view.ask_second_person(true);
        view.create_request(Some(file.clone()), cx);
    });
    let probe = desk.idle("the refusal");
    let key = probe.notice.and_then(|n| n.key());
    assert_eq!(key, Some("services.data_change.errors.masks_changed"));
    assert!(!file.exists() && !format!("{:?}", probe.cells).contains("Ada"));

    desk.save();
    desk.shows_nothing_of("Ada", &file);

    // The same search finds the value where it is not masked.
    std::fs::remove_file(&file).unwrap();
    // An open request takes no new preview.
    desk.on_view(|view, cx| {
        view.close_opened(cx);
        view.rules = RulesSource::These(Default::default());
    });
    desk.save();
    let [saved, grid, ..] = desk.everything(&file);
    assert!(saved.1.contains("Ada") && grid.1.contains("Ada"));
}

/// An undo spells out recorded values in the SQL that the window writes.
#[gpui::test]
fn an_undo_request_shows_no_masked_value_anywhere(cx: &mut gpui::TestAppContext) {
    let mut desk = desk(cx, |_| {});
    desk.store.set_my_name("Nora").unwrap();
    desk.preview();
    desk.fill(None, "A small fix");
    desk.on_view(|view, cx| view.create_request(None, cx));
    desk.wait_for("the run", |p| p.outcome.is_some());
    let probe = desk.wait_for("the history", |p| !p.history.is_empty());
    let run = probe.history[0].run;
    let default = RulesSource::These(Default::default());
    for (rules, masked) in [(name_hidden(), true), (default, false)] {
        desk.on_view(|view, cx| {
            view.rules = rules;
            view.undo(run, cx);
        });
        let probe = desk.wait_for("the undo preview", |p| p.previewed || p.notice.is_some());
        assert!(probe.previewed, "{:?}", probe.notice);
        desk.fill(None, "A mistake");
        let file = desk
            .dir
            .path()
            .join(format!("undo-{masked}.sqllychange.json"));
        desk.on_view(|view, cx| {
            view.ask_second_person(true);
            view.create_request(Some(file.clone()), cx);
        });
        desk.idle("the undo request");
        if masked {
            desk.shows_nothing_of("Ada", &file);
        } else {
            // The same search finds the value where it is not masked.
            let [saved, grid, labels, _] = desk.everything(&file);
            assert!([saved, grid, labels].iter().all(|(_, t)| t.contains("Ada")));
        }
    }
}

#[gpui::test]
fn a_mask_format_counts_in_the_window(cx: &mut gpui::TestAppContext) {
    crate::tool_dialog::mask_by_format_for_test("customers.name");
    assert_eq!(crate::tool_dialog::mask_formats(), ["name"]);
    let mut desk = desk(cx, |_| {});
    let probe = desk.preview();
    assert!(probe.previewed && !format!("{:?}", probe.cells).contains("Ada"));
    // The dot is part of this name.
    crate::tool_dialog::mask_by_format_for_test("Customer No.");
    assert_eq!(crate::tool_dialog::mask_formats(), ["Customer No."]);
}

#[gpui::test]
fn damaged_rules_stop_a_preview_a_save_and_an_opened_request(cx: &mut gpui::TestAppContext) {
    let mut desk = desk(cx, |_| {});
    let file = desk.save();
    desk.on_view(|view, cx| view.close_opened(cx));
    desk.preview();
    let rules = damaged(&desk);
    desk.on_view(|view, _| view.rules = rules);
    let refused = |probe: Probe| assert_eq!(probe.notice.and_then(|n| n.key()), Some(DAMAGED));

    let second = desk.dir.path().join("second.sqllychange.json");
    desk.fill(None, "Again");
    desk.on_view(|view, cx| view.create_request(Some(second.clone()), cx));
    let probe = desk.idle("no request");
    assert!(!second.exists() && !format!("{:?}", probe.cells).contains("Ada"));
    refused(probe);
    let probe = desk.preview();
    assert!(!probe.previewed);
    refused(probe);
    let probe = desk.open(&file);
    assert!(probe.request.is_none());
    refused(probe);
}

#[gpui::test]
fn damaged_rules_stop_a_run_before_it_starts(cx: &mut gpui::TestAppContext) {
    let mut desk = desk(cx, |_| {});
    let file = desk.approved();
    let rules = damaged(&desk);
    desk.on_view(|view, _| view.rules = rules);
    let probe = desk.run();
    assert!(probe.outcome.is_none());
    assert_eq!(probe.notice.and_then(|n| n.key()), Some(DAMAGED));
    assert_eq!(desk.name(), "Ada");
    assert!(ChangeRequest::read(&file).unwrap().receipts.is_empty());
    assert!(desk.store.runs().unwrap().is_empty());
}

#[gpui::test]
fn an_undo_goes_on_without_the_rules_and_shows_no_value(cx: &mut gpui::TestAppContext) {
    let mut desk = desk(cx, |_| {});
    desk.approved();
    assert_eq!(desk.run().outcome, Some(RunOutcome::Committed));
    let probe = desk.wait_for("the history", |p| !p.history.is_empty());
    let run = probe.history[0].run;
    let rules = damaged(&desk);
    desk.on_view(|view, _| view.rules = rules);
    desk.on_view(|view, cx| view.copy_undo_script(run, cx));
    let probe = desk.idle("no script");
    assert_eq!(probe.notice.and_then(|n| n.key()), Some(DAMAGED));

    desk.on_view(|view, cx| view.undo(run, cx));
    let probe = desk.wait_for("the undo preview", |p| p.previewed || p.notice.is_some());
    assert!(probe.previewed, "{:?}", probe.notice);
    let shown = format!("{:?}", probe.cells);
    assert_eq!(probe.cells.len(), 1);
    assert!(!shown.contains("Ada") && !shown.contains("Cy"), "{shown}");
    desk.fill(None, "A mistake");
    desk.on_view(|view, cx| {
        view.ask_second_person(false);
        view.create_request(None, cx);
    });
    desk.wait_for("the undo", |p| p.outcome == Some(RunOutcome::Committed));
    assert_eq!(desk.name(), "Ada");
}

/// Until dropped, the file of saved connections is a damaged one.
fn damaged_connections(desk: &Desk) -> crate::connection::TestStoreGuard {
    let file = desk.dir.path().join("connections.json");
    std::fs::write(&file, "{ \"version\": 1, ").unwrap();
    crate::connection::TestStoreGuard::with(crate::connection::ConnectionStore::from_path(file))
}

#[gpui::test]
fn damaged_connections_show_no_request_and_no_script(cx: &mut gpui::TestAppContext) {
    const CONNECTIONS_DAMAGED: &str = "services.data_change.errors.connections_damaged";
    let mut desk = desk(cx, |_| {});
    let file = desk.approved();
    let text = std::fs::read_to_string(&file).unwrap();
    let damaged = damaged_connections(&desk);
    desk.on_view(|view, cx| view.decide(false, cx));
    let probe = desk.idle("no decision");
    let notice = probe.notice.expect("the reason");
    assert_eq!(notice.key(), Some(CONNECTIONS_DAMAGED));
    assert!(notice.fallback().contains("connections.json"));
    assert_eq!(std::fs::read_to_string(&file).unwrap(), text);
    let probe = desk.open(&file);
    assert!(probe.request.is_none());
    assert_eq!(
        probe.notice.and_then(|n| n.key()),
        Some(CONNECTIONS_DAMAGED)
    );

    drop(damaged);
    desk.open(&file);
    assert_eq!(desk.run().outcome, Some(RunOutcome::Committed));
    let probe = desk.wait_for("the history", |p| !p.history.is_empty());
    let run = probe.history[0].run;
    let _damaged = damaged_connections(&desk);
    desk.on_view(|view, cx| view.copy_undo_script(run, cx));
    let probe = desk.idle("no script");
    assert_eq!(
        probe.notice.and_then(|n| n.key()),
        Some(CONNECTIONS_DAMAGED)
    );

    // An undo goes on. As a request it shows no value.
    desk.on_view(|view, cx| view.undo(run, cx));
    let probe = desk.wait_for("the undo preview", |p| p.previewed || p.notice.is_some());
    assert!(probe.previewed, "{:?}", probe.notice);
    desk.fill(None, "A mistake");
    let undo = desk.dir.path().join("undo.sqllychange.json");
    desk.on_view(|view, cx| {
        view.ask_second_person(false);
        view.create_request(Some(undo.clone()), cx);
    });
    desk.idle("the undo request");
    let probe = desk.open(&undo);
    assert!(probe.request.is_some(), "{:?}", probe.notice);
    let shown = format!("{:?}", probe.cells);
    assert!(!shown.contains("Ada") && !shown.contains("Cy"), "{shown}");
}

/// The window's connection was deleted and saved again without its masks.
#[gpui::test]
fn an_undo_script_minds_the_masks_of_the_run(cx: &mut gpui::TestAppContext) {
    let mut desk = desk(cx, |profile| {
        profile.masking.include = vec![sqlly_core::MaskRule {
            pattern: "name".into(),
            scope: sqlly_core::RuleScope::ColumnName,
        }];
    });
    desk.preview();
    desk.fill(None, "The customer changed their name");
    desk.on_view(|view, cx| {
        view.ask_second_person(false);
        view.create_request(None, cx);
    });
    desk.wait_for("the run", |p| p.outcome == Some(RunOutcome::Committed));
    let probe = desk.wait_for("the history", |p| !p.history.is_empty());
    let run = probe.history[0].run;
    let chosen = desk
        .view
        .read_with(desk.cx, |view, _| view.current_profile());
    let mut again = chosen.expect("the connection");
    again.masking = Default::default();
    let file = desk.dir.path().join("connections.json");
    let store = crate::connection::ConnectionStore::from_path(file);
    store.add(again);
    let _saved = crate::connection::TestStoreGuard::with(store);
    desk.on_view(|view, cx| view.copy_undo_script(run, cx));
    let probe = desk.idle("no script");
    let key = probe.notice.and_then(|n| n.key());
    assert_eq!(key, Some("services.data_change.errors.masked_undo"));
}
