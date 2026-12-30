//! The options for plans are saved per connection and belong to actual plans.

use sqlly_core::DatabaseType;
use sqlly_services::plans::{ClickHouseExplainMode, ExplainOptions, ServerVersion};

use super::actual_plan::{CHANGE, plan};
use super::late_sign_in::executed;
use super::notebook::settle;
use super::*;
use crate::execution_plan_view::PlanKind;
use crate::preferences::ExplainPreferences;

type Choice = fn(&mut AppView, &str, &mut Context<AppView>);

/// How a connection comes to have saved options.
const SAVED: [(&str, Choice); 3] = [
    ("reset", |app, _, cx| app.reset_explain_options(cx)),
    ("chosen", |app, _, cx| {
        app.set_explain_flag("buffers", true, cx)
    }),
    ("from disk", |app, id, _| {
        let options = r#"{"pg":{"analyze":true,"costs":true,"timing":true,"summary":true,"wal":true},"mysql":{"analyze":true}}"#;
        let file = format!(r#"{{"perConnection":{{"{id}":{options}}}}}"#);
        app.pending.explain_prefs = serde_json::from_str::<ExplainPreferences>(&file).unwrap();
    }),
];

fn choose(tab: &mut Tab<'_>, engine: DatabaseType, choice: Choice) {
    let mut profile = tab.profile.clone();
    profile.database_type = engine;
    let id = profile.id.0.to_string();
    tab.with(|app, cx| {
        app.active_profile = Some(profile);
        app.pending.explain_prefs = ExplainPreferences::default();
        choice(app, &id, cx);
        assert!(app.pending.explain_prefs.options_for(&id).is_some());
    });
}

#[gpui::test]
fn an_estimated_plan_stays_one_with_saved_options(cx: &mut TestAppContext) {
    let _guard = SessionFileGuard::with(&crate::workspace_session::WorkspaceSession::new());
    let mut tab = Tab::open(cx);
    let mut wrong = Vec::new();
    for engine in DatabaseType::ALL {
        if crate::capabilities::plan_unavailable_reason(engine, PlanKind::Estimated).is_some() {
            continue;
        }
        for (what, choice) in SAVED {
            choose(&mut tab, engine, choice);
            let (sent, _, _) = plan(&mut tab, engine, |_| {}, PlanKind::Estimated, CHANGE);
            assert_eq!(sent.len(), 1, "{engine:?} {what}: {sent:?}");
            if sent[0].contains("ANALYZE") {
                wrong.push(format!("{engine:?} {what}: {}", sent[0]));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    for (engine, starts) in [
        (DatabaseType::Postgres, "execute EXPLAIN (ANALYZE, BUFFERS"),
        (DatabaseType::MySql, "execute EXPLAIN ANALYZE"),
        (DatabaseType::MariaDb, "execute ANALYZE FORMAT=JSON"),
    ] {
        let (_, chosen) = SAVED[1];
        choose(&mut tab, engine, chosen);
        let (sent, _, _) = plan(&mut tab, engine, |_| {}, PlanKind::Actual, CHANGE);
        assert_eq!(sent.len(), 1, "{engine:?}: {sent:?}");
        assert!(sent[0].starts_with(starts), "{engine:?}: {sent:?}");
    }
}

#[gpui::test]
fn an_estimated_plan_of_a_change_to_joined_tables_stays_one(cx: &mut TestAppContext) {
    let _guard = SessionFileGuard::with(&crate::workspace_session::WorkspaceSession::new());
    let mut tab = Tab::open(cx);
    for engine in [DatabaseType::MySql, DatabaseType::MariaDb] {
        for sql in [
            "UPDATE notes JOIN tags ON tags.id = notes.id SET notes.a = 1, tags.a = 2",
            "DELETE notes, tags FROM notes JOIN tags ON tags.id = notes.id",
        ] {
            for (what, choice) in SAVED {
                choose(&mut tab, engine, choice);
                let (sent, _, _) = plan(&mut tab, engine, |_| {}, PlanKind::Estimated, sql);
                let only = format!("execute EXPLAIN FORMAT=JSON {sql}");
                assert_eq!(sent, [only], "{engine:?} {what}");
            }
        }
    }
}

#[gpui::test]
fn a_plan_without_analyze_is_shown_as_estimated(cx: &mut TestAppContext) {
    let _guard = SessionFileGuard::with(&crate::workspace_session::WorkspaceSession::new());
    let mut tab = Tab::open(cx);
    let estimated = crate::localization::text("shell.plans.estimated_label").to_string();
    for engine in [
        DatabaseType::Postgres,
        DatabaseType::MySql,
        DatabaseType::MariaDb,
    ] {
        choose(&mut tab, engine, |app, _, cx| {
            app.set_explain_flag("analyze", false, cx);
        });
        let (sent, _, status) = plan(&mut tab, engine, |_| {}, PlanKind::Actual, CHANGE);
        assert_eq!(sent.len(), 1, "{engine:?}: {sent:?}");
        assert!(!sent[0].contains("ANALYZE"), "{engine:?}: {sent:?}");
        assert!(status.contains(&estimated), "{engine:?}: {status}");
    }
}

#[gpui::test]
fn a_plan_is_captured_again_as_the_same_kind(cx: &mut TestAppContext) {
    let _guard = SessionFileGuard::with(&crate::workspace_session::WorkspaceSession::new());
    let mut tab = Tab::open(cx);
    for engine in [
        DatabaseType::Postgres,
        DatabaseType::MySql,
        DatabaseType::MariaDb,
    ] {
        let (_, reset) = SAVED[0];
        choose(&mut tab, engine, reset);
        plan(&mut tab, engine, |_| {}, PlanKind::Estimated, CHANGE);
        tab.server.log.lock().unwrap().clear();
        tab.with(|app, cx| {
            app.tabs[0].results.clone().update(cx, |_, cx| {
                let again = PlanKind::Estimated;
                cx.emit(crate::results::ResultsViewEvent::ExecutionPlanCaptureRequested(again));
            });
        });
        let server = tab.server.clone();
        tab.until(|_| !executed(&server).is_empty());
        settle(&mut tab);
        let sent = executed(&tab.server);
        assert_eq!(sent.len(), 1, "{engine:?}: {sent:?}");
        assert!(!sent[0].contains("ANALYZE"), "{engine:?}: {sent:?}");
    }
}

#[gpui::test]
fn one_option_does_not_change_another_saved_one(cx: &mut TestAppContext) {
    let _guard = SessionFileGuard::with(&crate::workspace_session::WorkspaceSession::new());
    let mut tab = Tab::open(cx);
    let id = tab.profile.id.0.to_string();
    let (_, reset) = SAVED[0];
    choose(&mut tab, DatabaseType::Postgres, reset);
    tab.with(|app, cx| {
        let version = ServerVersion {
            major: 17,
            minor: 0,
        };
        let versions = &mut app.pending.server_versions;
        versions.insert(id.clone(), Some(version));
        let profile = app.active_profile.clone().unwrap();
        let actual = |app: &AppView| app.effective_explain_options(&profile, PlanKind::Actual);
        app.set_explain_flag("generic_plan", true, cx);
        assert!(!actual(app).pg.analyze, "PostgreSQL refuses the pair");
        app.set_explain_flag("generic_plan", false, cx);
        assert_eq!(actual(app), ExplainOptions::actual_defaults());
    });
    let from_disk: Choice = |app, _, cx| {
        app.pending.explain_prefs = ExplainPreferences::default();
        app.set_clickhouse_explain_mode(ClickHouseExplainMode::Syntax, cx);
    };
    choose(&mut tab, DatabaseType::ClickHouse, from_disk);
    tab.with(|app, _| {
        let saved = app.pending.explain_prefs.options_for(&id).unwrap();
        assert_eq!(saved.clickhouse.mode, ClickHouseExplainMode::Syntax);
        assert!(saved.pg.analyze && saved.mysql.analyze);
    });
}

#[gpui::test]
fn an_unlock_counts_for_its_own_connection(cx: &mut TestAppContext) {
    use sqlly_intel::query::safety::{Instant, UnlockWindow, WriteUnlock};

    let _guard = SessionFileGuard::with(&crate::workspace_session::WorkspaceSession::new());
    let mut tab = Tab::open(cx);
    let mut unlocked = tab.profile.clone();
    unlocked.block_all_but_select = true;
    let mut other = unlocked.clone();
    other.id = sqlly_core::ConnectionId(uuid::Uuid::new_v4());
    tab.with(|app, _| {
        app.active_profile = Some(unlocked.clone());
        let unlock = WriteUnlock::start(UnlockWindow::FiveMinutes, Instant::now());
        let id = unlocked.id.0.to_string();
        app.read_only_unlocks.insert(id, unlock);
        app.apply_effective_rules(&mut other, None);
        assert!(other.block_all_but_select);
        app.apply_effective_rules(&mut unlocked, None);
        assert!(!unlocked.block_all_but_select);
    });
}
