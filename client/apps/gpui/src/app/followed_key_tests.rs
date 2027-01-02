//! The value that Follow foreign key writes into its query comes from a cell,
//! not from the user, so no question to the AI may say it.

use super::{followed_key, referenced_row_sql, split_without_followed_keys, without_followed_keys};
use crate::app::AppView;
use crate::app::session_restore_tests::{SessionFileGuard, open_app};
use crate::connection::{ConnectionStore, TestStoreGuard};
use crate::results::RunSource;
use crate::workspace_session::WorkspaceSession;
use gpui::{Entity, TestAppContext, VisualTestContext};
use sqlly_core::{CellValue, DatabaseType, ResultColumn};
use sqlly_services::QueryEvent;
use sqlly_services::row_editing::{ForeignKeySpec, TableTarget};

const ERROR: &str = "invalid input syntax for type integer: \"ann@x.example\"";

/// An empty store of its own.
fn no_connections(dir: &tempfile::TempDir) -> TestStoreGuard {
    let path = dir.path().join("connections.json");
    TestStoreGuard::with(ConnectionStore::from_path(path))
}

/// Follows a key `ann@x.example` as the app does, without running it.
/// Returns the SQL of the new tab.
fn follow(app: &Entity<AppView>, cx: &mut VisualTestContext) -> String {
    let fk = ForeignKeySpec {
        constraint_name: "fk".into(),
        referenced: TableTarget {
            schema: "public".into(),
            table: "users".into(),
        },
        column_pairs: vec![("user_email".into(), "email".into())],
        display_column: None,
    };
    let columns = [ResultColumn {
        name: "user_email".into(),
        data_type: "text".into(),
        nullable: true,
    }];
    let row = [CellValue::String("ann@x.example".into())];
    let db = DatabaseType::Postgres;
    let sql = referenced_row_sql(db, &fk, &columns, &row).unwrap();
    assert!(sql.contains("ann@x.example"), "the query needs it: {sql}");
    let key = followed_key(db, &fk, &columns, &row);
    cx.update(|_, cx| {
        app.update(cx, |app, cx| {
            app.query_history_prefs.enabled = false;
            app.open_followed_tab(sql.clone(), key, cx);
        })
    });
    sql
}

fn prompt(app: &Entity<AppView>, cx: &mut VisualTestContext) -> String {
    app.read_with(cx, |app, cx| {
        app.ai_panel.read(cx).prompt_for_test().to_string()
    })
}

#[gpui::test]
fn followed_key_is_not_in_a_question_about_its_error(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let _store = no_connections(&dir);
    let _session = SessionFileGuard::with(&WorkspaceSession::new());
    let (app, cx) = open_app(cx);
    let ask = |sql: &str, cx: &mut VisualTestContext| {
        cx.update(|_, cx| {
            app.update(cx, |app, cx| {
                app.last_query_error = Some(crate::app::ai::LastQueryError {
                    error: ERROR.into(),
                    sql: sql.into(),
                    tab_id: app.tabs[app.active_tab].id.clone(),
                    profile: ConnectionStore::create_sql_login(
                        "Local",
                        "127.0.0.1",
                        1,
                        None,
                        "u",
                        "",
                        true,
                        false,
                    ),
                    source: RunSource::on_engine_for_test(DatabaseType::Postgres),
                });
                app.handle_explain_last_error(cx);
            })
        });
        prompt(&app, cx)
    };
    let own = ask("SELECT 1", cx);
    assert!(own.contains("ann@"), "no key was followed: {own}");
    let sql = follow(&app, cx);
    let prompt = ask(&sql, cx);
    assert!(prompt.contains("invalid input syntax"), "{prompt}");
    assert!(prompt.contains("FROM \"public\".\"users\""), "{prompt}");
    assert!(!prompt.contains("ann@"), "{prompt}");
}

#[gpui::test]
fn followed_key_is_not_in_a_question_about_its_run_or_plan(cx: &mut TestAppContext) {
    use crate::execution_plan_view::PlanKind;
    const PLAN: &str = r#"<ShowPlanXML><StmtSimple StatementText="SELECT 1" StatementType="SELECT" StatementSubTreeCost="2000"><RelOp NodeId="1" LogicalOp="Table Scan" PhysicalOp="Table Scan" EstimateRows="4000" EstimatedRowsRead="4000000" EstimatedTotalSubtreeCost="2000"><TableScan><Object Database="[db]" Schema="[dbo]" Table="[old 'ann@x.example']" /></TableScan></RelOp></StmtSimple></ShowPlanXML>"#;
    let dir = tempfile::tempdir().unwrap();
    let _store = no_connections(&dir);
    let _session = SessionFileGuard::with(&WorkspaceSession::new());
    let (app, cx) = open_app(cx);
    let sql = follow(&app, cx);
    let results = app.read_with(cx, |app, _| app.tabs[app.active_tab].results.clone());
    results.update(cx, |r, cx| {
        r.set_query_sql(&sql, cx);
        r.set_source_db_types([DatabaseType::Postgres]);
        r.start_query(cx);
        let message = ERROR.into();
        r.handle_event(QueryEvent::Error { message }, cx);
        let plan = sqlly_services::plans::parser::PlanParser::new()
            .parse_xml(PLAN)
            .unwrap();
        r.set_execution_plan_with_schema(PlanKind::Estimated, sql.clone(), vec![plan], None, cx);
        let digest = r.ai_plan_explain_prompt(cx).expect("a plan");
        assert!(digest.contains("ann@"), "the plan quotes it: {}", &*digest);
    });
    cx.update(|_, cx| {
        app.update(cx, |app, cx| {
            let index = app.active_tab;
            app.tabs[index].last_run_sql = Some(sql.clone());
            app.handle_analyze_last_run_with_ai(cx);
        })
    });
    let run = prompt(&app, cx);
    assert!(run.contains("invalid input syntax"), "{run}");
    assert!(run.contains("Execution plan digest"), "{run}");
    assert!(!run.contains("ann@"), "{run}");
    cx.update(|_, cx| app.update(cx, |app, cx| app.handle_explain_plan_with_ai(cx)));
    let plan = prompt(&app, cx);
    assert!(plan.contains("Explain this SQL execution plan"), "{plan}");
    assert!(!plan.contains("ann@"), "{plan}");
}

#[gpui::test]
fn followed_key_is_not_in_a_question_about_the_selected_sql(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let _store = no_connections(&dir);
    let _session = SessionFileGuard::with(&WorkspaceSession::new());
    let (app, cx) = open_app(cx);
    let ask = |sql: &str, cx: &mut VisualTestContext| {
        cx.update(|window, cx| {
            app.update(cx, |app, cx| {
                let editor = app.tabs[app.active_tab].editor.clone();
                editor.update(cx, |e, cx| e.adopt_caret_state(sql.len(), Some(0), cx));
                app.handle_send_selection_to_ai(&crate::app::SendSelectionToAi, window, cx);
            })
        });
        prompt(&app, cx)
    };
    let own = "SELECT 1 FROM t WHERE sender = 'ann@x.example'";
    cx.update(|_, cx| app.update(cx, |app, cx| app.new_tab(cx, Some(own.into()))));
    let asked = ask(own, cx);
    assert!(asked.contains("ann@"), "no key was followed: {asked}");
    let sql = follow(&app, cx);
    let prompt = ask(&sql, cx);
    assert!(prompt.contains("FROM \"public\".\"users\""), "{prompt}");
    assert!(!prompt.contains("ann@"), "{prompt}");
}

#[gpui::test]
fn followed_key_is_not_in_a_script_to_convert_for_fabric(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let _store = no_connections(&dir);
    let _session = SessionFileGuard::with(&WorkspaceSession::new());
    let (app, cx) = open_app(cx);
    let sql = follow(&app, cx);
    let warehouse = ConnectionStore::create_sql_login(
        "Warehouse",
        "x.datawarehouse.fabric.microsoft.com",
        1433,
        None,
        "u",
        "",
        true,
        false,
    );
    cx.update(|_, cx| {
        app.update(cx, |app, cx| {
            app.active_profile = Some(warehouse);
            let editor = app.tabs[app.active_tab].editor.clone();
            editor.update(cx, |e, cx| e.adopt_caret_state(sql.len(), Some(0), cx));
            app.convert_selection_for_fabric(cx);
        })
    });
    let prompt = prompt(&app, cx);
    assert!(prompt.contains("FROM \"public\".\"users\""), "{prompt}");
    assert!(!prompt.contains("ann@"), "{prompt}");
}

/// The text around the caret, for a completion.
#[gpui::test]
fn followed_key_is_not_in_the_text_that_is_completed(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let _store = no_connections(&dir);
    let _session = SessionFileGuard::with(&WorkspaceSession::new());
    let (app, cx) = open_app(cx);
    let sql = follow(&app, cx);
    let editor = app.read_with(cx, |app, _| app.tabs[app.active_tab].editor.entity_id());
    let at = sql.find("LIMIT").unwrap();
    assert!(sql[..at].contains("ann@"));
    let (before, after) = split_without_followed_keys(Some(editor), &sql, at).unwrap();
    assert!(before.starts_with("SELECT *") && !before.contains("ann@"));
    assert_eq!(after, "LIMIT 1");
    let inside = sql.find("x.example").unwrap();
    assert_eq!(
        split_without_followed_keys(Some(editor), &sql, inside),
        None
    );
}

/// The condition can be copied to another tab; a value of the user's own
/// stays in a question about it.
#[gpui::test]
fn followed_key_is_known_by_its_condition_in_other_tabs(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let _store = no_connections(&dir);
    let _session = SessionFileGuard::with(&WorkspaceSession::new());
    let (app, cx) = open_app(cx);
    let sql = follow(&app, cx);
    let copied = without_followed_keys(None, &format!("{sql} -- again"));
    assert!(!copied.contains("ann@"), "{copied}");
    let own = "SELECT 1 FROM t WHERE sender = 'ann@x.example'";
    assert_eq!(without_followed_keys(None, own), own);
}

#[gpui::test]
fn followed_key_is_not_in_a_question_about_kql(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let _store = no_connections(&dir);
    let _session = SessionFileGuard::with(&WorkspaceSession::new());
    let (app, cx) = open_app(cx);
    follow(&app, cx);
    let kql = "users | where email == 'ann@x.example'";
    for cheaper in [false, true] {
        cx.update(|_, cx| {
            app.update(cx, |app, cx| {
                let editor = app.tabs[app.active_tab].editor.clone();
                editor.update(cx, |e, cx| {
                    e.set_database_type(DatabaseType::Kusto, cx);
                    e.set_text(kql, cx);
                });
                if cheaper {
                    app.handle_make_kql_cheaper_with_ai(cx);
                } else {
                    app.handle_explain_kql_with_ai(cx);
                }
            })
        });
        let prompt = prompt(&app, cx);
        assert!(prompt.contains("users | where email"), "{prompt}");
        assert!(!prompt.contains("ann@"), "{prompt}");
    }
}
