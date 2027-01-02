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

/// The digest names the table, so a quoted value in its name is in it.
const PLAN: &str = r#"<ShowPlanXML><StmtSimple StatementText="SELECT id FROM users WHERE email = @who" StatementType="SELECT" StatementSubTreeCost="2000"><RelOp NodeId="1" LogicalOp="Table Scan" PhysicalOp="Table Scan" EstimateRows="4000" EstimatedRowsRead="4000000" EstimatedTotalSubtreeCost="2000"><TableScan><Object Database="[db]" Schema="[dbo]" Table="[old 'ann@x.example']" /></TableScan></RelOp></StmtSimple></ShowPlanXML>"#;

/// Starts `sql` on `profiles` as the app does, over what is shown.
fn start(
    r: &mut ResultsView,
    sql: &str,
    profiles: &[&ConnectionProfile],
    cx: &mut gpui::Context<ResultsView>,
) {
    r.keep_results_on_next_run();
    r.set_query_sql(sql, cx);
    r.set_source_db_types(profiles.iter().map(|own| own.database_type));
    r.set_masking_sources(profiles.iter().copied());
    r.start_query(cx);
}

fn finish(r: &mut ResultsView, value: &str, cx: &mut gpui::Context<ResultsView>) {
    use sqlly_services::QueryEvent;
    let mut sets = people();
    let columns = std::mem::take(&mut sets[0].columns);
    r.handle_event(QueryEvent::ResultSet { index: 0, columns }, cx);
    let rows = vec![vec![
        CellValue::String(value.into()),
        CellValue::String("555".into()),
    ]];
    r.handle_event(QueryEvent::Rows { index: 0, rows }, cx);
    r.handle_event(QueryEvent::Completed { elapsed_ms: 1 }, cx);
}

fn new_tab(app: &Entity<AppView>, cx: &mut VisualTestContext) -> Entity<ResultsView> {
    cx.update(|_, cx| {
        app.update(cx, |app, cx| {
            app.query_history_prefs.enabled = false;
            app.result_cache_prefs = Default::default();
            app.new_tab(cx, Some("SELECT 1".into()));
            app.tabs[app.active_tab].results.clone()
        })
    })
}

/// The run that failed or was planned decides, not the earlier one on screen,
/// whose connection masks nothing.
#[gpui::test]
fn a_prompt_goes_by_the_run_it_is_about(cx: &mut TestAppContext) {
    use crate::execution_plan_view::PlanKind;
    let dir = tempfile::tempdir().unwrap();
    let (_store, x, y) = two_connections(&dir);
    let _session = SessionFileGuard::with(&WorkspaceSession::new());
    let (app, cx) = open_app(cx);
    let results = new_tab(&app, cx);
    let sql = "SELECT id FROM users WHERE email = @who";
    let error = "Conversion failed when converting the varchar value 'ann@x.example' to int.";
    results.update(cx, |r, cx| {
        start(r, "SELECT email, phone FROM t", &[&x], cx);
        finish(r, "a", cx);
        start(r, sql, &[&y], cx);
        let message = error.into();
        r.handle_event(sqlly_services::QueryEvent::Error { message }, cx);
        let plan = sqlly_services::plans::parser::PlanParser::new()
            .parse_xml(PLAN)
            .unwrap();
        r.set_execution_plan_with_schema(PlanKind::Estimated, sql.into(), vec![plan], None, cx);
        let before = r.ai_plan_explain_prompt(cx).expect("a plan").to_string();
        assert!(before.contains("ann@"), "nothing is masked yet: {before}");
    });
    ConnectionStore::global()
        .override_masking(y.id.0, "email", true)
        .unwrap();
    results.update(cx, |r, cx| r.open_earlier_run_for_test(0, cx));
    results.read_with(cx, |r, cx| {
        assert_eq!(r.result_connections(), [x.id.0]);
        let plan = r.ai_plan_explain_prompt(cx).expect("a plan").to_string();
        assert!(!plan.contains("ann@"), "{plan}");
    });
    let prompt = cx.update(|_, cx| {
        app.update(cx, |app, cx| {
            let index = app.active_tab;
            app.tabs[index].last_run_sql = Some(sql.into());
            app.handle_analyze_last_run_with_ai(cx);
            app.ai_panel.read(cx).prompt_for_test().to_string()
        })
    });
    assert!(!prompt.contains("ann@"), "{prompt}");
    assert!(
        prompt.contains("Conversion failed"),
        "its own error: {prompt}"
    );
    assert!(prompt.contains("Server: Y"), "its own connection: {prompt}");
}

/// `users.*` on X, for the tests of saved results.
fn mask_users(x: &ConnectionProfile) {
    let mut masked = x.clone();
    masked.masking.include.push(sqlly_core::MaskRule {
        pattern: "users.*".into(),
        scope: sqlly_core::RuleScope::TableDotColumn,
    });
    ConnectionStore::global().update(x.id.0, masked);
}

fn restored(app: &Entity<AppView>, cx: &mut VisualTestContext) -> Entity<ResultsView> {
    cx.run_until_parked();
    app.update(cx, |app, cx| app.restore_cached_result_sets(cx));
    cx.run_until_parked();
    let results = app.read_with(cx, |app, _| app.tabs[app.active_tab].results.clone());
    results.read_with(cx, |r, _| assert!(r.historical_banner().is_some()));
    results
}

/// Only single runs set the tab's `last_run_sql`.
#[gpui::test]
fn a_cached_result_is_masked_by_the_query_that_made_it(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (_store, x, y) = two_connections(&dir);
    mask_users(&x);
    let _session = SessionFileGuard::with(&WorkspaceSession::new());
    let (app, cx) = open_app(cx);
    let results = new_tab(&app, cx);
    app.update(cx, |app, _| {
        let index = app.active_tab;
        app.tabs[index].last_run_sql = Some("SELECT email, phone FROM t".into());
    });
    results.update(cx, |r, cx| {
        start(r, "SELECT email, phone FROM t", &[&x], cx);
        finish(r, "a", cx);
        start(r, "SELECT u.email, u.phone FROM users u, t", &[&x, &y], cx);
        finish(r, "ann@x.example", cx);
    });
    let results = restored(&app, cx);
    assert_eq!(masked(&results, cx), [0, 1]);
}

/// An entry of an earlier version may hold another run's query.
#[gpui::test]
fn the_query_of_an_old_cache_entry_is_not_trusted(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (_store, x, _) = two_connections(&dir);
    mask_users(&x);
    let _session = SessionFileGuard::with(&WorkspaceSession::new());
    let (app, cx) = open_app(cx);
    let results = new_tab(&app, cx);
    results.update(cx, |r, cx| {
        start(r, "SELECT email, phone FROM t", &[&x], cx);
        finish(r, "a", cx);
    });
    let results = restored(&app, cx);
    assert_eq!(masked(&results, cx), [0; 0], "a new entry is trusted");
    let index = crate::result_cache::base_dir().join("index.json");
    let mut old: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&index).unwrap()).unwrap();
    for entry in old["entries"].as_array_mut().unwrap() {
        entry.as_object_mut().unwrap().remove("queryKnown");
    }
    std::fs::write(&index, old.to_string()).unwrap();
    let results = restored(&app, cx);
    assert_eq!(masked(&results, cx), [0, 1]);
    results.read_with(cx, |r, _| {
        assert!(r.result_set_at(0).is_some(), "it is kept")
    });
}

/// The table is named past the part of the query that is saved.
#[gpui::test]
fn a_query_that_was_cut_short_is_not_trusted(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (_store, x, _) = two_connections(&dir);
    mask_users(&x);
    let _session = SessionFileGuard::with(&WorkspaceSession::new());
    let (app, cx) = open_app(cx);
    let results = new_tab(&app, cx);
    let long = format!(
        "SELECT email, phone, {} AS n FROM users u, t",
        "1 + ".repeat(900) + "1"
    );
    results.update(cx, |r, cx| {
        start(r, &long, &[&x], cx);
        finish(r, "ann@x.example", cx);
    });
    let results = restored(&app, cx);
    assert_eq!(masked(&results, cx), [0, 1]);
}

#[gpui::test]
fn a_completed_run_is_saved_even_when_an_earlier_one_was_opened(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (_store, x, y) = two_connections(&dir);
    let _session = SessionFileGuard::with(&WorkspaceSession::new());
    let (app, cx) = open_app(cx);
    let results = new_tab(&app, cx);
    results.update(cx, |r, cx| {
        start(r, "SELECT email, phone FROM t", &[&x], cx);
        finish(r, "first", cx);
        start(r, "SELECT email, phone FROM users", &[&y], cx);
        finish(r, "second", cx);
    });
    results.update(cx, |r, cx| r.open_earlier_run_for_test(0, cx));
    cx.run_until_parked();
    // As after the short wait that follows a run.
    app.update(cx, |app, cx| {
        app.persist_completed_run_results(&results, cx)
    });
    let results = restored(&app, cx);
    results.read_with(cx, |r, _| {
        assert_eq!(
            r.result_set_at(0).unwrap().rows[0][0],
            CellValue::String("second".into())
        );
        assert_eq!(r.result_connections(), [y.id.0]);
        assert_eq!(r.query_sql(), Some("SELECT email, phone FROM users"));
    });
}

#[gpui::test]
fn explain_error_goes_by_the_run_that_failed(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (_store, x, y) = two_connections(&dir);
    let _session = SessionFileGuard::with(&WorkspaceSession::new());
    let (app, cx) = open_app(cx);
    let results = new_tab(&app, cx);
    let sql = "SELECT CAST(email AS int) FROM users";
    let error = "Conversion failed when converting the varchar value 'ann@x.example' to int.";
    results.update(cx, |r, cx| {
        start(r, "SELECT email, phone FROM t", &[&x], cx);
        finish(r, "a", cx);
        start(r, sql, &[&y], cx);
        let message = error.into();
        r.handle_event(sqlly_services::QueryEvent::Error { message }, cx);
    });
    let source = results.read_with(cx, |r, _| r.current_run_facts().source);
    results.update(cx, |r, cx| r.open_earlier_run_for_test(0, cx));
    let ask = |cx: &mut VisualTestContext| {
        cx.update(|_, cx| {
            app.update(cx, |app, cx| {
                app.last_query_error = Some(super::ai::LastQueryError {
                    error: error.into(),
                    sql: sql.into(),
                    tab_id: app.tabs[app.active_tab].id.clone(),
                    profile: y.clone(),
                    source: source.clone(),
                });
                app.handle_explain_last_error(cx);
                app.ai_panel.read(cx).prompt_for_test().to_string()
            })
        })
    };
    let before = ask(cx);
    assert!(before.contains("ann@"), "nothing is masked yet: {before}");
    // Set after the failure: the masks as saved now count.
    ConnectionStore::global()
        .override_masking(y.id.0, "email", true)
        .unwrap();
    let prompt = ask(cx);
    assert!(prompt.contains("Conversion failed"), "{prompt}");
    assert!(!prompt.contains("ann@"), "{prompt}");
}

/// What Follow foreign key writes for the key `ann@x.example`.
const FOLLOWED: &str =
    "SELECT *\nFROM \"public\".\"users\"\nWHERE \"email\" = 'ann@x.example'\nLIMIT 1";

#[gpui::test]
fn followed_key_opens_a_result_masked_like_any_other(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (_store, x, y) = two_connections(&dir);
    let _session = SessionFileGuard::with(&WorkspaceSession::new());
    let (app, cx) = open_app(cx);
    mask_users(&x);
    for (profile, expected) in [(&x, vec![0, 1]), (&y, Vec::new())] {
        let results = new_tab(&app, cx);
        results.update(cx, |r, cx| {
            start(r, FOLLOWED, &[profile], cx);
            finish(r, "ann@x.example", cx);
        });
        assert_eq!(masked(&results, cx), expected, "{}", profile.name);
    }
}

/// Through the real lookup of the row in a SQLite file.
#[gpui::test]
fn copy_as_update_skips_masked_columns_and_refuses_a_masked_key(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let _store = TestStoreGuard::with(ConnectionStore::from_path(
        dir.path().join("connections.json"),
    ));
    let _session = SessionFileGuard::with(&WorkspaceSession::new());
    let path = dir.path().join("people.db");
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch(
        "CREATE TABLE people (id INTEGER PRIMARY KEY, email TEXT, city TEXT);
         INSERT INTO people VALUES (7, 'ann@x.example', 'Oslo');",
    )
    .unwrap();
    drop(db);
    let mut profile = ConnectionProfile::sql_login(
        "people",
        path.to_string_lossy().to_string(),
        "",
        sqlly_core::SecretRef {
            provider: sqlly_core::SecretProvider::InMemory,
            key: String::new(),
        },
    );
    profile.database_type = sqlly_core::DatabaseType::Sqlite;
    let (app, cx) = open_app(cx);
    let results = new_tab(&app, cx);
    let row = vec![
        CellValue::I64(7),
        CellValue::String("ann@x.example".into()),
        CellValue::String("Oslo".into()),
    ];
    results.update(cx, |r, cx| {
        use sqlly_services::QueryEvent;
        start(r, "SELECT id, email, city FROM people", &[&profile], cx);
        let column = |name: &str, data_type: &str| ResultColumn {
            name: name.into(),
            data_type: data_type.into(),
            nullable: true,
        };
        let columns = vec![
            column("id", "INTEGER"),
            column("email", "TEXT"),
            column("city", "TEXT"),
        ];
        r.handle_event(QueryEvent::ResultSet { index: 0, columns }, cx);
        let rows = vec![row.clone()];
        r.handle_event(QueryEvent::Rows { index: 0, rows }, cx);
        r.handle_event(QueryEvent::Completed { elapsed_ms: 1 }, cx);
    });
    let copy = |cx: &mut VisualTestContext| {
        cx.write_to_clipboard(gpui::ClipboardItem::new_string("before".into()));
        cx.update(|_, cx| {
            app.update(cx, |app, cx| {
                app.active_profile = Some(profile.clone());
                app.status_message = String::new();
                results.update(cx, |r, cx| r.request_copy_update(0, vec![row.clone()], cx));
            })
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            cx.run_until_parked();
            let status = app.read_with(cx, |app, _| app.status_message.clone());
            if !status.is_empty() || std::time::Instant::now() > deadline {
                let text = cx.read_from_clipboard().and_then(|item| item.text());
                return (status, text.unwrap_or_default());
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    };
    let (status, text) = copy(cx);
    assert!(
        text.contains("ann@") && text.contains("email"),
        "{status}: {text}"
    );

    results.update(cx, |r, cx| r.mask_column_here("email", cx));
    let (status, text) = copy(cx);
    assert!(text.starts_with("UPDATE "), "{status}: {text}");
    assert!(text.contains("Oslo") && text.contains('7'), "{text}");
    assert!(
        !text.contains("ann@") && !text.contains('•') && !text.contains("email"),
        "{text}"
    );
    assert!(status.contains("email"), "names what is missing: {status}");

    results.update(cx, |r, cx| r.mask_column_here("id", cx));
    let (status, text) = copy(cx);
    assert_eq!(text, "before", "{status}");
    assert!(status.contains("id"), "{status}");
}

/// The values of a column are listed while typing and by Look Up.
#[gpui::test]
fn the_values_of_a_masked_column_are_not_listed(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let _store = TestStoreGuard::with(ConnectionStore::from_path(
        dir.path().join("connections.json"),
    ));
    let _session = SessionFileGuard::with(&WorkspaceSession::new());
    let mut profile = ConnectionStore::create_sql_login("X", "db", 1, None, "u", "", true, false);
    profile.masking.include = vec![
        sqlly_core::MaskRule {
            pattern: "ref_code".into(),
            scope: sqlly_core::RuleScope::ColumnName,
        },
        sqlly_core::MaskRule {
            pattern: "users.title".into(),
            scope: sqlly_core::RuleScope::TableDotColumn,
        },
    ];
    let (app, cx) = open_app(cx);
    crate::tool_dialog::mask_by_format_for_test("color");
    app.update(cx, |app, cx| {
        let mut masked = |table: Option<&str>, column: &str| {
            app.status_message = String::new();
            let masked = app.values_are_masked(&profile, None, table, column, cx);
            assert_eq!(
                masked,
                app.status_message.contains(column.trim_matches('"'))
            );
            masked
        };
        assert!(masked(Some("t"), "ref_code"));
        assert!(masked(None, "\"REF_CODE\""));
        assert!(masked(Some("users"), "title"));
        assert!(!masked(Some("books"), "title"));
        assert!(masked(None, "title"), "of a table that is not known");
        assert!(masked(Some("t"), "color"), "a Mask format of the Settings");
        assert!(!masked(Some("t"), "city"));
    });
}

/// The server would run the second statement, and show its rows as a plan.
#[gpui::test]
fn every_plan_preset_refuses_a_second_statement(cx: &mut TestAppContext) {
    use sqlly_services::plans::ExplainPreset;
    let dir = tempfile::tempdir().unwrap();
    let (_store, x, _) = two_connections(&dir);
    let _session = SessionFileGuard::with(&WorkspaceSession::new());
    let (app, cx) = open_app(cx);
    for preset in [ExplainPreset::Estimated, ExplainPreset::Profile] {
        let (status, capturing) = cx.update(|_, cx| {
            app.update(cx, |app, cx| {
                app.query_history_prefs.enabled = false;
                app.new_tab(cx, Some("SELECT 1; SELECT email FROM people".into()));
                app.active_profile = Some(x.clone());
                app.status_message.clear();
                app.explain_with_preset(preset, cx);
                let results = app.tabs[app.active_tab].results.clone();
                let capturing = results.read(cx).is_capturing_execution_plan(cx);
                (app.status_message.clone(), capturing)
            })
        });
        let refusal = crate::localization::text("shell.plans.explain_single_statement_only");
        assert_eq!(status, refusal, "{preset:?}");
        assert!(!capturing, "{preset:?}");
    }
}

/// `holder.number` is a field in `holder` on MongoDB, and column `number` of a
/// table on PostgreSQL. The masks worked out for one are not used for the other.
#[gpui::test]
fn a_field_of_a_masked_document_is_masked_in_the_grid(cx: &mut TestAppContext) {
    use sqlly_core::DatabaseType::{Cassandra, CosmosDb, MongoDb, Postgres, SqlServer};
    use sqlly_services::QueryEvent;
    let dir = tempfile::tempdir().unwrap();
    let (_store, x, _) = two_connections(&dir);
    ConnectionStore::global()
        .override_masking(x.id.0, "holder", true)
        .unwrap();
    let _session = SessionFileGuard::with(&WorkspaceSession::new());
    let (app, cx) = open_app(cx);
    let results = new_tab(&app, cx);
    let run_text = |sql: &str, engines: &[_], cx: &mut VisualTestContext| {
        results.update(cx, |r, cx| {
            r.set_query_sql(sql, cx);
            r.set_source_db_types(engines.iter().copied());
            r.set_masking_sources([&x]);
            r.start_query(cx);
            let columns = ["holder.number", "city"].map(|name| ResultColumn {
                name: name.into(),
                data_type: "text".into(),
                nullable: true,
            });
            let columns = columns.to_vec();
            r.handle_event(QueryEvent::ResultSet { index: 0, columns }, cx);
            let row = vec![CellValue::String("n".into()), CellValue::String("c".into())];
            let rows = vec![row];
            r.handle_event(QueryEvent::Rows { index: 0, rows }, cx);
            r.handle_event(QueryEvent::Completed { elapsed_ms: 1 }, cx);
        });
        masked(&results, cx)
    };
    // The same text on each, so that only the engine differs.
    let run = |engines: &[_], cx: &mut VisualTestContext| run_text("db.people.find()", engines, cx);
    assert_eq!(run(&[Postgres], cx), [0; 0]);
    assert_eq!(run(&[MongoDb], cx), [0], "after a result of PostgreSQL");
    assert_eq!(run(&[Postgres], cx), [0; 0], "and back");
    assert_eq!(run(&[Postgres, MongoDb], cx), [0], "one of several engines");
    let none = [0; 0];
    assert_eq!(
        run(&[Postgres, SqlServer], cx),
        none,
        "all of them speak SQL"
    );
    // A statement that can return the field under another name.
    let renamed = "SELECT holder.number AS city FROM people";
    let says_why = |cx: &mut VisualTestContext| results.read_with(cx, |r, _| r.is_hidden_whole());
    assert_eq!(run_text(renamed, &[Cassandra], cx), [0, 1]);
    assert!(says_why(cx));
    assert_eq!(run_text(renamed, &[Postgres], cx), none);
    assert!(!says_why(cx));
    assert_eq!(run_text(renamed, &[Postgres, CosmosDb], cx), [0, 1]);
    let whole_row = "SELECT JSON * FROM people";
    assert_eq!(run_text(whole_row, &[Cassandra], cx), [0, 1]);
    assert_eq!(run_text(whole_row, &[Postgres], cx), none);
    // A rule for a table is met by the container, not by its name in FROM.
    let mut other = x.clone();
    other.masking.include.push(sqlly_core::MaskRule {
        pattern: "people.city".into(),
        scope: sqlly_core::RuleScope::TableDotColumn,
    });
    ConnectionStore::global().update(x.id.0, other);
    let container = "-- container: people\n-- cross partition\nSELECT * FROM c";
    assert_eq!(run_text(container, &[CosmosDb], cx), [1]);
    assert!(!says_why(cx));
}

/// A restored result is masked for every engine it came from.
#[gpui::test]
fn a_cached_result_of_several_engines_is_masked_as_it_was(cx: &mut TestAppContext) {
    use sqlly_core::DatabaseType::{Cassandra, Postgres};
    let dir = tempfile::tempdir().unwrap();
    let (_store, x, _) = two_connections(&dir);
    ConnectionStore::global()
        .override_masking(x.id.0, "holder", true)
        .unwrap();
    let _session = SessionFileGuard::with(&WorkspaceSession::new());
    let (app, cx) = open_app(cx);
    let results = new_tab(&app, cx);
    let sql = "SELECT holder.number AS email, phone FROM people";
    results.update(cx, |r, cx| {
        r.set_query_sql(sql, cx);
        r.set_source_db_types([Postgres, Cassandra]);
        r.set_masking_sources([&x]);
        r.start_query(cx);
        finish(r, "n", cx);
    });
    assert_eq!(masked(&results, cx), [0, 1]);
    let results = restored(&app, cx);
    assert_eq!(masked(&results, cx), [0, 1]);
    let engines = results.read_with(cx, |r, _| r.results_engines());
    assert_eq!(engines, [Postgres, Cassandra]);
}
