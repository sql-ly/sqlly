//! Masks on results that are already on screen, through the real `AppView`:
//! whichever tab, connection or restore path put them there, a value masked
//! on its connection stays masked.

use super::AppView;
use super::session_restore_tests::{SessionFileGuard, open_app};
use crate::connection::{ConnectionStore, TestStoreGuard};
use crate::query_version_history::SnapshotSet;
use crate::results::{ResultOrigin, ResultsView};
use crate::workspace_session::WorkspaceSession;
use gpui::{Entity, TestAppContext, VisualTestContext};
use sqlly_core::{CellValue, ConnectionProfile, ResultColumn};
use uuid::Uuid;

/// A store of its own, with connections X and Y that nothing listens on.
fn two_connections(
    dir: &tempfile::TempDir,
) -> (TestStoreGuard, ConnectionProfile, ConnectionProfile) {
    let guard = TestStoreGuard::with(ConnectionStore::from_path(
        dir.path().join("connections.json"),
    ));
    let make = |name: &str| {
        let mut profile =
            ConnectionStore::create_sql_login(name, "127.0.0.1", 1, None, "u", "", true, false);
        profile.database_type = sqlly_core::DatabaseType::Postgres;
        ConnectionStore::global().add(profile.clone());
        profile
    };
    let (x, y) = (make("X"), make("Y"));
    (guard, x, y)
}

fn people() -> Vec<SnapshotSet> {
    let column = |name: &str| ResultColumn {
        name: name.into(),
        data_type: "text".into(),
        nullable: true,
    };
    let text = |value: &str| CellValue::String(value.into());
    vec![SnapshotSet {
        columns: vec![column("email"), column("phone")],
        rows: vec![vec![text("ann@x.example"), text("555")]],
        rows_affected: None,
        masked: Vec::new(),
    }]
}

fn from(connection: Uuid) -> ResultOrigin {
    ResultOrigin {
        connections: vec![connection],
        sql: Some("SELECT email, phone FROM people".into()),
    }
}

/// A new tab showing `people` of `origin`.
fn show(
    app: &Entity<AppView>,
    origin: ResultOrigin,
    cx: &mut VisualTestContext,
) -> Entity<ResultsView> {
    cx.update(|_, cx| {
        app.update(cx, |app, cx| {
            app.query_history_prefs.enabled = false;
            app.new_tab(cx, Some("SELECT 1".into()));
            let results = app.tabs[app.active_tab].results.clone();
            results.update(cx, |r, cx| {
                r.set_historical_results("restored".into(), people(), origin, cx)
            });
            results
        })
    })
}

fn masked(results: &Entity<ResultsView>, cx: &mut VisualTestContext) -> Vec<usize> {
    results.read_with(cx, |r, _| r.masked_columns(0))
}

/// The grid menu's "Always mask / Never mask … on this connection".
fn choose(results: &Entity<ResultsView>, column: &str, include: bool, cx: &mut VisualTestContext) {
    results.update(cx, |r, cx| {
        r.request_masking_override(column.into(), include, cx)
    });
    cx.run_until_parked();
}

fn saved(id: Uuid) -> Vec<String> {
    let masking = ConnectionStore::global().masking(id).unwrap();
    masking.include.into_iter().map(|r| r.pattern).collect()
}

#[gpui::test]
fn a_new_mask_reaches_every_result_of_its_connection_and_no_other(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (_store, x, y) = two_connections(&dir);
    let _session = SessionFileGuard::with(&WorkspaceSession::new());
    let (app, cx) = open_app(cx);
    let first = show(&app, from(x.id.0), cx);
    let second = show(&app, from(x.id.0), cx);
    let other = show(&app, from(y.id.0), cx);
    // The window is on Y while X's result is on show.
    cx.update(|_, cx| app.update(cx, |app, _| app.active_profile = Some(y.clone())));

    choose(&second, "email", true, cx);
    assert_eq!(masked(&second, cx), [0]);
    assert_eq!(masked(&first, cx), [0], "the other tab on the connection");
    assert_eq!(masked(&other, cx), [0; 0]);
    choose(&second, "phone", true, cx);
    assert_eq!(masked(&second, cx), [0, 1], "the first mask stays");
    assert_eq!(saved(x.id.0), ["email", "phone"]);
    assert!(saved(y.id.0).is_empty(), "nothing is saved on Y");
}

/// The grids themselves, not only the rule: a tab drawn before the mask was
/// added elsewhere paints it on its next frame.
#[gpui::test]
fn a_drawn_grid_is_masked_on_its_next_frame(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (_store, x, _) = two_connections(&dir);
    if cx.update(|cx| cx.try_global::<gpui_component::Theme>().is_none()) {
        cx.update(gpui_component::init);
    }
    let (results, cx) = cx.add_window_view(|_, cx| ResultsView::new(cx));
    results.update(cx, |r, cx| {
        r.set_historical_results("restored".into(), people(), from(x.id.0), cx)
    });
    cx.run_until_parked();
    let shown =
        |cx: &mut VisualTestContext| results.read_with(cx, |r, cx| r.first_shown_cell_for_test(cx));
    assert_eq!(shown(cx).as_deref(), Some("ann@x.example"));
    ConnectionStore::global()
        .override_masking(x.id.0, "email", true)
        .unwrap();
    cx.update(|_, cx| cx.refresh_windows());
    cx.run_until_parked();
    let after = shown(cx).expect("a cell");
    assert!(!after.contains("ann"), "{after}");
}

#[gpui::test]
fn restored_and_moved_results_keep_their_masks(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (_store, x, y) = two_connections(&dir);
    let store = ConnectionStore::global();
    store.override_masking(x.id.0, "email", true).unwrap();
    let _session = SessionFileGuard::with(&WorkspaceSession::new());
    let (app, cx) = open_app(cx);
    cx.update(|_, cx| app.update(cx, |app, _| app.active_profile = Some(y.clone())));

    // Moved to another window, with a mask that is on this result only.
    let source = show(&app, from(x.id.0), cx);
    source.update(cx, |r, cx| r.mask_column_here("phone", cx));
    cx.update(|_, cx| {
        app.update(cx, |app, cx| {
            let transfer = app.capture_tab_transfer(app.active_tab, cx).unwrap();
            app.adopt_transferred_tab(transfer, cx);
        })
    });
    let moved = cx.update(|_, cx| app.read(cx).tabs.last().unwrap().results.clone());
    assert_ne!(moved.entity_id(), source.entity_id());
    assert_eq!(masked(&moved, cx), [0, 1]);

    // Saved by a version that did not record the connection: any mask counts.
    let old = show(&app, ResultOrigin::default(), cx);
    assert_eq!(masked(&old, cx), [0]);
    // Its connection is gone.
    let gone = show(&app, from(Uuid::new_v4()), cx);
    assert_eq!(masked(&gone, cx), [0]);

    // With no known connection the choice masks here and is saved nowhere.
    choose(&old, "phone", true, cx);
    assert_eq!(masked(&old, cx), [0, 1]);
    assert_eq!(saved(x.id.0), ["email"]);
    assert!(saved(y.id.0).is_empty());
}

#[gpui::test]
fn a_directive_masks_a_restored_result(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (_store, x, _) = two_connections(&dir);
    let _session = SessionFileGuard::with(&WorkspaceSession::new());
    let (app, cx) = open_app(cx);
    let mut origin = from(x.id.0);
    origin.sql =
        Some("-- sqlly format: column=phone; mask=0/2\nSELECT email, phone FROM people".into());
    let hints = crate::query_format::parse(origin.sql.as_deref().unwrap());
    let column = &people()[0].columns[1];
    assert!(
        crate::query_format::display_format_for_column(column, &hints).is_some(),
        "the directive parses"
    );
    let results = show(&app, origin, cx);
    assert_eq!(masked(&results, cx), [1]);
}

/// Switching tabs once connected with the sidebar's older copy.
#[gpui::test]
fn a_connection_is_opened_with_its_masks_as_saved_now(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (_store, x, _) = two_connections(&dir);
    let _session = SessionFileGuard::with(&WorkspaceSession::new());
    let (app, cx) = open_app(cx);
    let listed = |cx: &mut VisualTestContext| {
        app.read_with(cx, |app, cx| {
            let sidebar = app.sidebar.read(cx);
            let listed = sidebar.connections().iter().find(|p| p.id == x.id);
            listed.expect("listed").masking.include.len()
        })
    };
    ConnectionStore::global()
        .override_masking(x.id.0, "email", true)
        .unwrap();
    assert_eq!(listed(cx), 0, "the sidebar has the older copy");
    let target = cx.update(|_, cx| {
        app.update(cx, |app, cx| {
            app.resolve_explorer_target(Some(&x.id.0), Some("d"), cx)
        })
    });
    let target = target.expect("found");
    assert_eq!(target.masking.include.len(), 1);
    assert_eq!(target.database.as_deref(), Some("d"));
}

/// "Analyze last run" and "Explain last error" put the database's words in a
/// prompt, and the database quotes the value it could not convert.
#[gpui::test]
fn a_prompt_about_a_failed_run_leaves_the_masked_value_out(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (_store, x, _) = two_connections(&dir);
    let _session = SessionFileGuard::with(&WorkspaceSession::new());
    let (app, cx) = open_app(cx);
    let results = show(&app, from(x.id.0), cx);
    choose(&results, "email", true, cx);
    let sql = "SELECT CAST(email AS int) FROM users";
    let error = "Conversion failed when converting the varchar value 'ann@x.example' to int.";
    results.update(cx, |r, cx| {
        r.start_query(cx);
        r.set_masking_sources([&x]);
        r.handle_event(
            sqlly_services::QueryEvent::Error {
                message: error.into(),
            },
            cx,
        );
        assert_eq!(r.execution_error(), Some(error), "the user sees it all");
    });
    let prompt = cx.update(|_, cx| {
        app.update(cx, |app, cx| {
            let index = app.active_tab;
            app.tabs[index].last_run_sql = Some(sql.into());
            app.handle_analyze_last_run_with_ai(cx);
            app.ai_panel.read(cx).prompt_for_test().to_string()
        })
    });
    assert!(prompt.contains("Conversion failed"), "{prompt}");
    assert!(!prompt.contains("ann@"), "{prompt}");
}
