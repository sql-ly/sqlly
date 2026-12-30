//! An actual plan runs its statement, so the rules for Run hold for it too.

use sqlly_core::DatabaseType;
use sqlly_core::connection::ConnectionEnvironment;

use super::late_sign_in::executed;
use super::notebook::settle;
use super::*;
use crate::connection::{ClientEntity, ConnectionStore, ProjectEntity, SafetyFeatures};
use crate::execution_plan_view::PlanKind;

pub(super) const CHANGE: &str = "UPDATE notes SET id = 2 WHERE id = 1";
const READ: &str = "SELECT id FROM notes";
const ENGINES: [DatabaseType; 2] = [DatabaseType::SqlServer, DatabaseType::Postgres];

/// A name for the rule, and how a connection gets it.
type Rule = (&'static str, fn(&mut ConnectionProfile));

const REFUSES: [Rule; 7] = [
    ("locked", |p| p.production_override = Some(true)),
    ("locked by its environment", |p| {
        p.environment = ConnectionEnvironment::Production;
    }),
    ("asks first", |p| p.confirm_data_changes = true),
    ("asks first by its project", |p| {
        p.project = Some("Plans ask first".into());
    }),
    ("only reads", |p| p.block_all_but_select = true),
    ("only reads by its project", |p| {
        p.project = Some("Plans only read".into());
    }),
    ("only approved changes", |p| {
        p.require_approved_changes = true
    }),
];

const ROLLS_BACK: [Rule; 4] = [
    ("own", |p| p.auto_wrap_rollback = true),
    ("project", |p| p.project = Some("Plans roll back".into())),
    ("client", |p| p.client = Some("Plans roll back".into())),
    ("environment", |p| {
        p.environment = ConnectionEnvironment::Staging;
    }),
];

/// Puts back what the shared list of environments had.
struct Environments(Vec<crate::connection::EnvironmentEntity>);

impl Drop for Environments {
    fn drop(&mut self) {
        for own in self.0.drain(..) {
            ConnectionStore::global().upsert_environment(own);
        }
    }
}

fn rules() -> Environments {
    let store = ConnectionStore::global();
    let roll_back = SafetyFeatures {
        use_outer_transaction_rollback_scope: true,
        ..Default::default()
    };
    let ask_first = SafetyFeatures {
        use_confirmation_dialog: true,
        ..Default::default()
    };
    let only_read = SafetyFeatures {
        only_allow_select: true,
        ..Default::default()
    };
    for (name, safety) in [
        ("Plans roll back", roll_back.clone()),
        ("Plans ask first", ask_first),
        ("Plans only read", only_read),
    ] {
        store.upsert_project(ProjectEntity {
            id: uuid::Uuid::new_v4(),
            name: name.into(),
            color_hex: None,
            image_path: None,
            safety,
        });
    }
    store.upsert_client(ClientEntity {
        id: uuid::Uuid::new_v4(),
        name: "Plans roll back".into(),
        color_hex: None,
        image_path: None,
        safety: roll_back.clone(),
    });
    let environments = store.environments();
    let staging = ConnectionEnvironment::Staging
        .find_entity(&environments, |own| &own.name)
        .expect("built in")
        .clone();
    let mut changed = staging.clone();
    changed.safety = roll_back;
    store.upsert_environment(changed);
    Environments(vec![staging])
}

/// Where only queries are taken, neither Run nor the estimated plan would help.
fn refusal(what: &str) -> String {
    crate::localization::text(if what.starts_with("only") {
        "shell.execute.actual_plan_only_reads"
    } else {
        "shell.execute.actual_plan_runs_statement"
    })
}

/// What the server was sent for a plan of `sql`, whether it was to be rolled
/// back, and what the status bar says.
pub(super) fn plan(
    tab: &mut Tab<'_>,
    engine: DatabaseType,
    rule: fn(&mut ConnectionProfile),
    kind: PlanKind,
    sql: &str,
) -> (Vec<String>, Vec<bool>, String) {
    tab.server.log.lock().unwrap().clear();
    tab.server.wrapped.lock().unwrap().clear();
    tab.server.against_rules.lock().unwrap().clear();
    let mut profile = tab.profile.clone();
    profile.database_type = engine;
    rule(&mut profile);
    tab.with(|app, cx| {
        app.active_tab = 0;
        app.active_profile = Some(profile);
        app.tabs[0].transaction_mode = crate::tabs::TransactionMode::Auto;
        let editor = app.tabs[0].editor.clone();
        editor.update(cx, |editor, cx| editor.set_text(sql, cx));
        app.status_message.clear();
        app.explain_query_kind(kind, cx);
    });
    let status = tab.status();
    if ["locked", "only reads"]
        .iter()
        .all(|what| status != refusal(what))
    {
        let server = tab.server.clone();
        tab.until(|_| !executed(&server).is_empty());
    }
    settle(tab);
    let wrapped = tab.server.wrapped.lock().unwrap().clone();
    (executed(&tab.server), wrapped, status)
}

#[gpui::test]
fn an_actual_plan_of_a_change_follows_the_rules_of_the_connection(cx: &mut TestAppContext) {
    let _guard = SessionFileGuard::with(&crate::workspace_session::WorkspaceSession::new());
    let _rules = rules();
    let mut tab = Tab::open(cx);
    let after_a_query = "WITH x AS (SELECT 1 AS id) DELETE FROM notes WHERE id = 1";
    for engine in ENGINES {
        for (what, rule) in REFUSES {
            for sql in [CHANGE, after_a_query] {
                let (sent, _, status) = plan(&mut tab, engine, rule, PlanKind::Actual, sql);
                assert!(sent.is_empty(), "{engine:?} {what}: {sent:?}");
                assert_eq!(status, refusal(what), "{engine:?} {what}: {sql}");
            }
        }
    }
    let (engine, sql) = (DatabaseType::SqlServer, "EXEC some_procedure");
    let (what, locked) = REFUSES[0];
    let (sent, _, status) = plan(&mut tab, engine, locked, PlanKind::Actual, sql);
    assert!(sent.is_empty(), "{sent:?}");
    assert_eq!(status, refusal(what));
}

#[gpui::test]
fn an_actual_plan_is_rolled_back_where_a_run_is(cx: &mut TestAppContext) {
    let _guard = SessionFileGuard::with(&crate::workspace_session::WorkspaceSession::new());
    let _rules = rules();
    let mut tab = Tab::open(cx);
    for engine in ENGINES {
        for (what, rule) in ROLLS_BACK {
            let (sent, wrapped, _) = plan(&mut tab, engine, rule, PlanKind::Actual, CHANGE);
            let refused = tab.server.against_rules.lock().unwrap().clone();
            assert!(refused.is_empty(), "{engine:?} {what}: {refused:?}");
            assert_eq!(sent.len(), 1, "{engine:?} {what}: {sent:?}");
            assert_eq!(wrapped, [true], "{engine:?} {what}");
        }
    }
}

#[gpui::test]
fn plans_that_change_nothing_are_captured_as_before(cx: &mut TestAppContext) {
    let _guard = SessionFileGuard::with(&crate::workspace_session::WorkspaceSession::new());
    let _rules = rules();
    let mut tab = Tab::open(cx);
    let mut against_rules = Vec::new();
    for engine in ENGINES {
        for (what, rule) in REFUSES.into_iter().chain(ROLLS_BACK) {
            for (kind, sql) in [(PlanKind::Estimated, CHANGE), (PlanKind::Actual, READ)] {
                let (sent, _, _) = plan(&mut tab, engine, rule, kind, sql);
                assert_eq!(sent.len(), 1, "{engine:?} {what}: {sql}: {sent:?}");
                assert!(sent[0].contains(sql), "{engine:?} {what}: {sent:?}");
                let refused = tab.server.against_rules.lock().unwrap().clone();
                // For approved changes the driver keeps its stricter check.
                if kind == PlanKind::Actual && what != "only approved changes" {
                    against_rules.extend(refused.iter().map(|r| format!("{engine:?} {what}: {r}")));
                }
            }
        }
        let (sent, wrapped, _) = plan(&mut tab, engine, |_| {}, PlanKind::Actual, CHANGE);
        assert_eq!(sent.len(), 1, "{engine:?}: {sent:?}");
        assert_eq!(wrapped, [false], "{engine:?}");
    }
    assert!(against_rules.is_empty(), "{against_rules:#?}");
}

/// Where a connection that takes only approved changes gets no actual plan.
#[test]
fn the_estimated_plan_of_a_query_passes_where_changes_need_approval() {
    use sqlly_services::plans::{ExplainOptions, explain_sql_with_options};

    for engine in [DatabaseType::SqlServer, DatabaseType::AzureSqlDatabase] {
        let dialect = sqlly_services::plan_dialect(engine).expect("has plans");
        let options = ExplainOptions::estimated_defaults();
        let sql = explain_sql_with_options(dialect, &options, false, READ);
        let mut profile = ConnectionProfile::sql_login("p", "s", "u", SecretRef::empty_in_memory());
        profile.database_type = engine;
        profile.require_approved_changes = true;
        let policy = sqlly_intel::query::safety::apply_connection_policy_for(&profile, &sql);
        assert!(policy.is_ok(), "{engine:?} {sql}: {policy:?}");
    }
}
