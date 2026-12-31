//! What the open app does when a semantic model connection is edited: its
//! roles decide which rows come back, so nothing may go on reading with the
//! old ones.

use super::session_restore_tests::{SessionFileGuard, open_app};
use super::{AppView, StatusLevel};
use crate::connection_management::{ConnectionManagement, ConnectionManagementEvent};
use crate::workspace_session::WorkspaceSession;
use gpui::{AppContext as _, TestAppContext};
use sqlly_core::{ConnectionProfile, SecretProvider, SecretRef, SemanticModelSettings};

/// A model on a server that refuses at once.
fn model_profile() -> ConnectionProfile {
    let mut profile = ConnectionProfile::sql_login(
        "Sales model",
        "http://127.0.0.1:1/olap/msmdpump.dll",
        "ann",
        SecretRef {
            provider: SecretProvider::InMemory,
            key: "p".to_string(),
        },
    );
    profile.database_type = sqlly_core::DatabaseType::AnalysisServices;
    profile.database = Some("Sales".into());
    profile
}

/// `profile` as the connection form saves it, limited to a role.
fn with_role(profile: &ConnectionProfile) -> ConnectionProfile {
    let mut saved = profile.clone();
    saved.semantic_model = SemanticModelSettings::from_text("West", "");
    saved
}

fn save(app: &gpui::Entity<AppView>, saved: &ConnectionProfile, cx: &mut gpui::VisualTestContext) {
    let store = crate::connection::ConnectionStore::global();
    store.add_provisioned(vec![saved.clone()]);
    store.update(saved.id.0, saved.clone());
    send(app, ConnectionManagementEvent::Saved(saved.clone()), cx);
}

fn send(
    app: &gpui::Entity<AppView>,
    event: ConnectionManagementEvent,
    cx: &mut gpui::VisualTestContext,
) {
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            let form = cx.new(|cx| {
                ConnectionManagement::new(
                    app.service_router.clone(),
                    app.log.clone(),
                    app.entra_accounts_registry.clone(),
                    window,
                    cx,
                )
            });
            app.handle_management_event(form, &event, cx);
        });
    });
}

#[gpui::test]
fn a_saved_role_that_cannot_sign_in_stops_the_old_view(cx: &mut TestAppContext) {
    keyring::mock::install();
    let old = model_profile();
    let mut saved = with_role(&old);
    // A password reference whose entry is not in the keyring.
    if let Some(secret) = saved.authentication.secret_ref_mut() {
        secret.provider = SecretProvider::MacOsKeychain;
        secret.key = uuid::Uuid::new_v4().to_string();
    }
    let _guard = SessionFileGuard::with(&WorkspaceSession::new());
    let (app, cx) = open_app(cx);
    let _runtime = crate::tokio_handle().enter();
    cx.update(|_, cx| app.update(cx, |app, _| app.active_profile = Some(old.clone())));
    save(&app, &saved, cx);
    cx.update(|_, cx| {
        let app = app.read(cx);
        assert!(
            app.active_profile.is_none(),
            "a query would still run without the role"
        );
        let (message, level) = app.status_line_for_active_tab();
        assert_eq!(level, StatusLevel::Error, "{message}");
    });

    // Save and connect is the same edit.
    cx.update(|_, cx| app.update(cx, |app, _| app.active_profile = Some(old.clone())));
    send(
        &app,
        ConnectionManagementEvent::ConnectRequested(saved.clone()),
        cx,
    );
    cx.update(|_, cx| assert!(app.read(cx).active_profile.is_none()));

    // The same edit with a password it can read is taken up.
    let ready = with_role(&old);
    cx.update(|_, cx| app.update(cx, |app, _| app.active_profile = Some(old.clone())));
    save(&app, &ready, cx);
    cx.update(|_, cx| {
        let app = app.read(cx);
        let active = app.active_profile.as_ref().expect("connected");
        assert_eq!(active.semantic_model, ready.semantic_model);
        assert_eq!(app.status_line_for_active_tab().1, StatusLevel::Success);
    });
}

/// A copy of the connection from before the edit, wherever it was kept, runs
/// with the roles saved since.
#[gpui::test]
fn a_stale_copy_runs_with_the_saved_role(cx: &mut TestAppContext) {
    let old = model_profile();
    let saved = with_role(&old);
    let _guard = SessionFileGuard::with(&WorkspaceSession::new());
    let (app, cx) = open_app(cx);
    let _runtime = crate::tokio_handle().enter();
    crate::connection::ConnectionStore::global().add_provisioned(vec![saved.clone()]);
    let used = std::rc::Rc::new(std::cell::RefCell::new(None));
    let seen = used.clone();
    cx.update(|_, cx| {
        app.update(cx, |app, cx| {
            app.with_entra_sql_token(old, cx, move |_, profile, _| {
                *seen.borrow_mut() = Some(profile.semantic_model);
            });
        })
    });
    assert_eq!(used.borrow_mut().take(), Some(saved.semantic_model));
}

#[gpui::test]
fn an_open_model_explorer_follows_an_edited_connection(cx: &mut TestAppContext) {
    let old = model_profile();
    let saved = with_role(&old);
    let _guard = SessionFileGuard::with(&WorkspaceSession::new());
    let (app, cx) = open_app(cx);
    let _runtime = crate::tokio_handle().enter();
    let explorers = |cx: &mut gpui::VisualTestContext| {
        cx.update(|_, cx| {
            app.read(cx)
                .tabs
                .iter()
                .filter_map(|tab| tab.model_explorer.clone())
                .collect::<Vec<_>>()
        })
    };
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            app.active_profile = Some(old.clone());
            app.open_model_explorer(None, window, cx);
        })
    });
    let open = explorers(cx);
    assert_eq!(open.len(), 1);
    cx.update(|_, cx| open[0].update(cx, |view, _| view.show_for_test()));

    save(&app, &saved, cx);
    cx.update(|_, cx| {
        let view = open[0].read(cx);
        assert_eq!(view.profile().semantic_model, saved.semantic_model);
        assert!(!view.shows_rows(), "rows read without the role are gone");
        assert!(view.shows(&saved) && !view.shows(&old));
    });
    // Opening it again finds the same tab.
    cx.update(|window, cx| app.update(cx, |app, cx| app.open_model_explorer(None, window, cx)));
    assert_eq!(explorers(cx).len(), 1);
}

/// The model signing in with a Microsoft account. The address answers
/// nothing, so no test token leaves this computer.
fn entra_model(account: &str) -> ConnectionProfile {
    let mut profile = model_profile();
    profile.authentication = sqlly_core::AuthenticationType::EntraBrowser;
    profile.entra_account = Some(sqlly_core::EntraAccountBinding {
        account_id: account.to_string(),
        tenant_id: "tenant".to_string(),
        username: Some(account.to_string()),
    });
    profile
}

type Answer = tokio::sync::oneshot::Sender<crate::azure_sql_token::SqlTokenOutcome>;

/// The next sign-in of `app` waits until it is answered.
fn hold(app: &gpui::Entity<AppView>, cx: &mut gpui::VisualTestContext) -> Answer {
    cx.update(|_, cx| app.read(cx).entra_sql_token_provider.hold_next())
}

fn signed_in(answer: Answer, token: &str, cx: &mut gpui::VisualTestContext) {
    let _ = answer.send(crate::azure_sql_token::SqlTokenOutcome::Token {
        access_token: token.to_string(),
        expires_at: chrono::Utc::now() + chrono::Duration::hours(1),
    });
    cx.run_until_parked();
}

fn active(
    app: &gpui::Entity<AppView>,
    cx: &mut gpui::VisualTestContext,
) -> Option<ConnectionProfile> {
    cx.update(|_, cx| app.read(cx).active_profile.clone())
}

fn status(app: &gpui::Entity<AppView>, cx: &mut gpui::VisualTestContext) -> (String, StatusLevel) {
    cx.update(|_, cx| app.read(cx).status_line_for_active_tab())
}

fn connect(
    app: &gpui::Entity<AppView>,
    profile: &ConnectionProfile,
    cx: &mut gpui::VisualTestContext,
) {
    let profile = profile.clone();
    cx.update(|_, cx| app.update(cx, |app, cx| app.connect_profile(profile, cx)));
}

/// Connecting takes a while, and the connection is edited meanwhile: the
/// sign-in that comes back belongs to the connection as it was.
#[gpui::test]
fn a_slow_sign_in_does_not_outlive_an_edit(cx: &mut TestAppContext) {
    let old = entra_model("ann");
    let mut saved = with_role(&old);
    saved.entra_account = entra_model("bob").entra_account;
    let _guard = SessionFileGuard::with(&WorkspaceSession::new());
    let (app, cx) = open_app(cx);
    let _runtime = crate::tokio_handle().enter();
    crate::connection::ConnectionStore::global().add_provisioned(vec![old.clone()]);
    let slow = hold(&app, cx);
    connect(&app, &old, cx);
    save(&app, &saved, cx);
    signed_in(slow, "ann", cx);
    assert_eq!(
        active(&app, cx),
        None,
        "connected as it was before the edit"
    );
    let (message, level) = status(&app, cx);
    assert_ne!(level, StatusLevel::Busy, "{message}");
    assert!(message.contains(&old.name), "{message}");

    // Connecting again takes everything from what was saved, even from a
    // copy made before the edit.
    let next = hold(&app, cx);
    connect(&app, &old, cx);
    signed_in(next, "bob", cx);
    let now = active(&app, cx).expect("connected");
    assert_eq!(now.entra_account, saved.entra_account);
    assert_eq!(now.semantic_model, saved.semantic_model);
    assert_eq!(now.runtime_entra_access_token.as_deref(), Some("bob"));
}

/// Of two saves the later one counts, whichever sign-in ends first.
#[gpui::test]
fn the_later_of_two_quick_saves_wins(cx: &mut TestAppContext) {
    let _guard = SessionFileGuard::with(&WorkspaceSession::new());
    let (app, cx) = open_app(cx);
    let _runtime = crate::tokio_handle().enter();
    for first_ends_first in [true, false] {
        let old = entra_model("ann");
        let first = with_role(&old);
        let mut second = old.clone();
        second.semantic_model = SemanticModelSettings::from_text("East", "");
        second.server = "http://127.0.0.1:2/olap/msmdpump.dll".to_string();
        cx.update(|_, cx| app.update(cx, |app, _| app.active_profile = Some(old.clone())));
        let one = hold(&app, cx);
        save(&app, &first, cx);
        // Still signing in, so nothing is connected; the edit counts anyway.
        let two = hold(&app, cx);
        save(&app, &second, cx);
        if first_ends_first {
            signed_in(one, "one", cx);
            assert_eq!(active(&app, cx), None);
            signed_in(two, "two", cx);
        } else {
            signed_in(two, "two", cx);
            signed_in(one, "one", cx);
        }
        let now = active(&app, cx).expect("connected");
        assert_eq!(now.semantic_model, second.semantic_model);
        assert_eq!(now.server, second.server);
        assert_eq!(now.runtime_entra_access_token.as_deref(), Some("two"));
        let (message, level) = status(&app, cx);
        assert_eq!(level, StatusLevel::Success, "{message}");
    }
}

/// A save in one window reaches the others: their connection, their AI
/// panel and their Model Explorer tabs.
#[gpui::test]
fn a_save_in_another_window_is_followed(cx: &mut TestAppContext) {
    let old = entra_model("ann");
    let mut saved = with_role(&old);
    saved.database = Some("Finance".into());
    let _guard = SessionFileGuard::with(&WorkspaceSession::new());
    let (here, cx) = open_app(cx);
    let mut other_cx = cx.cx.clone();
    let (there, there_cx) = open_app(&mut other_cx);
    let _runtime = crate::tokio_handle().enter();
    crate::connection::ConnectionStore::global().add_provisioned(vec![old.clone()]);
    there_cx.update(|window, cx| {
        there.update(cx, |app, cx| {
            app.active_profile = Some(old.clone());
            app.ai_panel
                .update(cx, |p, cx| p.set_profile(Some(old.clone()), cx));
            app.open_model_explorer(None, window, cx);
        })
    });
    let explorer = there_cx.update(|_, cx| {
        there
            .read(cx)
            .tabs
            .iter()
            .find_map(|tab| tab.model_explorer.clone())
            .expect("open")
    });
    there_cx.update(|_, cx| explorer.update(cx, |view, _| view.show_for_test()));
    let answers = [hold(&there, there_cx), hold(&there, there_cx)];
    save(&here, &saved, cx);
    cx.run_until_parked();
    there_cx.update(|_, cx| {
        let app = there.read(cx);
        assert!(app.active_profile.is_none(), "still the old role");
        assert!(!app.ai_panel.read(cx).has_profile(), "AI runs would use it");
        let view = explorer.read(cx);
        assert!(!view.shows_rows());
        assert_eq!(view.profile().semantic_model, saved.semantic_model);
    });
    for answer in answers {
        signed_in(answer, "new", there_cx);
    }
    let now = active(&there, there_cx).expect("connected again");
    assert_eq!(now.semantic_model, saved.semantic_model);
    assert_eq!(now.database.as_deref(), Some("Finance"));
    there_cx.update(|_, cx| {
        assert!(there.read(cx).ai_panel.read(cx).has_profile());
        assert!(explorer.read(cx).shows(&saved));
        let app = there.read(cx);
        let tab = app
            .tabs
            .iter()
            .find(|tab| tab.model_explorer.is_some())
            .unwrap();
        assert!(tab.name.contains("Finance"), "{}", tab.name);
    });
}

/// What the results menu does to always (`include`) or never mask `column`,
/// on a result of the connection the window is on.
fn mask(
    app: &gpui::Entity<AppView>,
    include: bool,
    column: &str,
    cx: &mut gpui::VisualTestContext,
) {
    let results = shown_results(app, cx);
    let connection = active(app, cx).expect("connected");
    results.update(cx, |view, cx| {
        view.set_masking_sources([&connection]);
        cx.emit(crate::results::ResultsViewEvent::MaskingOverrideRequested {
            column_name: column.to_string(),
            include,
        })
    });
    cx.run_until_parked();
}

fn shown_results(
    app: &gpui::Entity<AppView>,
    cx: &mut gpui::VisualTestContext,
) -> gpui::Entity<crate::results::ResultsView> {
    cx.update(|_, cx| {
        let app = app.read(cx);
        app.tabs[app.active_tab].results.clone()
    })
}

fn names(rules: &[sqlly_core::MaskRule]) -> Vec<&str> {
    rules.iter().map(|rule| rule.pattern.as_str()).collect()
}

/// The connections of a relay proxy cannot be edited, but what somebody masks
/// stays masked: with the next column, the next run and a reconnect.
#[gpui::test]
fn masks_stay_in_a_proxied_session(cx: &mut TestAppContext) {
    use crate::connection::{ConnectionStore, TestStoreGuard};
    let dir = tempfile::tempdir().unwrap();
    let _store = TestStoreGuard::with(ConnectionStore::from_path(dir.path().join("c.json")));
    let _guard = SessionFileGuard::with(&WorkspaceSession::new());
    let (app, cx) = open_app(cx);
    let _runtime = crate::tokio_handle().enter();
    let model = model_profile();
    let mut sql = ConnectionProfile::sql_login("Orders", "h", "u", SecretRef::empty_in_memory());
    sql.database_type = sqlly_core::DatabaseType::Postgres;
    let listing = sqlly_core::credential_proxy::ProxyCatalog {
        profiles: vec![sql.clone(), model.clone()],
        ..Default::default()
    };
    let store = ConnectionStore::global();
    store.replace_with_proxied(&listing);
    for profile in [&sql, &model] {
        cx.update(|_, cx| app.update(cx, |app, _| app.active_profile = Some(profile.clone())));
        mask(&app, true, "email", cx);
        mask(&app, true, "phone", cx);
        let now = active(&app, cx).unwrap().masking;
        assert_eq!(names(&now.include), ["email", "phone"]);
        shown_results(&app, cx).read_with(cx, |view, _| assert_eq!(view.masking_overrides(), now));
    }
    assert!(!dir.path().join("c.json").exists(), "nothing is saved");

    let run = |cx: &mut gpui::VisualTestContext| {
        cx.update(|_, cx| {
            app.update(cx, |app, cx| {
                app.query_history_prefs.enabled = false;
                app.new_tab(cx, Some("EVALUATE Sales".into()));
                app.active_profile = Some(model.clone());
                app.execute_query(app.active_tab, cx);
            })
        });
        cx.run_until_parked();
        shown_results(&app, cx).read_with(cx, |view, _| view.masking_overrides())
    };
    assert_eq!(names(&run(cx).include), ["email", "phone"]);

    // Taking a mask off again is kept in the same way.
    mask(&app, false, "email", cx);
    store.replace_with_proxied(&listing);
    let after = run(cx);
    assert_eq!(names(&after.include), ["phone"]);
    assert_eq!(names(&after.exclude), ["email"]);
}

/// Masking a column in a window that has not caught up changes the masking
/// and nothing else, whatever the engine.
#[gpui::test]
fn masking_a_column_keeps_a_newer_edit(cx: &mut TestAppContext) {
    use crate::connection::{ConnectionStore, TestStoreGuard};
    // Results of an unknown connection show the masks of every connection in
    // the store, also those of other tests.
    let dir = tempfile::tempdir().unwrap();
    let _store = TestStoreGuard::with(ConnectionStore::from_path(dir.path().join("c.json")));
    let store = ConnectionStore::global();
    let _guard = SessionFileGuard::with(&WorkspaceSession::new());
    let (app, cx) = open_app(cx);
    let _runtime = crate::tokio_handle().enter();
    let model = model_profile();
    let mut sql = ConnectionProfile::sql_login("Orders", "h", "u", SecretRef::empty_in_memory());
    sql.database_type = sqlly_core::DatabaseType::Postgres;
    for old in [model, sql] {
        let mut saved = with_role(&old);
        saved.enforce_read_only = !old.enforce_read_only;
        saved.masking.exclude.push(sqlly_core::MaskRule {
            pattern: "phone".into(),
            scope: sqlly_core::RuleScope::ColumnName,
        });
        store.add_provisioned(vec![old.clone()]);
        cx.update(|_, cx| app.update(cx, |app, _| app.active_profile = Some(old.clone())));
        store.update(saved.id.0, saved.clone());
        mask(&app, true, "email", cx);
        mask(&app, false, "city", cx);
        let mut now = store.get(saved.id.0).expect("saved");
        assert_eq!(names(&now.masking.include), ["email"]);
        assert_eq!(names(&now.masking.exclude), ["phone", "city"]);
        assert_eq!(active(&app, cx).unwrap().masking, now.masking);
        now.masking = saved.masking.clone();
        now.provenance = saved.provenance;
        assert_eq!(now, saved);
    }
}

/// "Signing in…" goes away once the sign-in after a save is done.
#[gpui::test]
fn a_save_that_signs_in_ends_as_saved(cx: &mut TestAppContext) {
    let _guard = SessionFileGuard::with(&WorkspaceSession::new());
    let (app, cx) = open_app(cx);
    let _runtime = crate::tokio_handle().enter();
    let mut sql = entra_model("ann");
    sql.database_type = sqlly_core::DatabaseType::SqlServer;
    sql.server = "127.0.0.1".to_string();
    sql.port = 1;
    for old in [entra_model("ann"), sql] {
        cx.update(|_, cx| app.update(cx, |app, _| app.active_profile = Some(old.clone())));
        let answer = hold(&app, cx);
        save(&app, &old, cx);
        assert_eq!(status(&app, cx).1, StatusLevel::Busy);
        signed_in(answer, "t", cx);
        let (message, level) = status(&app, cx);
        assert_eq!(level, StatusLevel::Success, "{message}");
        assert!(message.contains(&old.name), "{message}");

        // A sign-in that fails stays in sight.
        let answer = hold(&app, cx);
        save(&app, &old, cx);
        let _ = answer.send(crate::azure_sql_token::SqlTokenOutcome::SignInRequired);
        cx.run_until_parked();
        assert_eq!(status(&app, cx).1, StatusLevel::Error);
    }
}

/// iCloud sync writes to the saved connections without a form, and each
/// window hears of it afterwards.
#[gpui::test]
fn a_synced_edit_is_followed(cx: &mut TestAppContext) {
    let _guard = SessionFileGuard::with(&WorkspaceSession::new());
    let (app, cx) = open_app(cx);
    let _runtime = crate::tokio_handle().enter();
    let store = crate::connection::ConnectionStore::global();
    let old = model_profile();
    let saved = with_role(&old);
    store.add_provisioned(vec![old.clone()]);
    cx.update(|_, cx| app.update(cx, |app, _| app.active_profile = Some(old.clone())));
    store.update(saved.id.0, saved.clone());
    cx.update(|_, cx| app.update(cx, |app, cx| app.connections_imported(cx)));
    assert_eq!(
        active(&app, cx).and_then(|p| p.semantic_model),
        saved.semantic_model
    );
}

/// Two servers picked one after the other: the one picked last stays.
#[gpui::test]
fn a_slow_model_does_not_take_over_from_a_later_pick(cx: &mut TestAppContext) {
    let _guard = SessionFileGuard::with(&WorkspaceSession::new());
    let (app, cx) = open_app(cx);
    let _runtime = crate::tokio_handle().enter();
    let slow = entra_model("ann");
    let later = model_profile();
    crate::connection::ConnectionStore::global().add_provisioned(vec![slow.clone(), later.clone()]);
    let answer = hold(&app, cx);
    connect(&app, &slow, cx);
    connect(&app, &later, cx);
    signed_in(answer, "ann", cx);
    assert_eq!(active(&app, cx).map(|p| p.id), Some(later.id));
}

/// The window leaves an edited model until the sign-in is over. It does not
/// come back to it after a disconnect, nor from what was picked since.
#[gpui::test]
fn an_edited_model_does_not_undo_a_later_choice(cx: &mut TestAppContext) {
    let _guard = SessionFileGuard::with(&WorkspaceSession::new());
    let (app, cx) = open_app(cx);
    let _runtime = crate::tokio_handle().enter();
    for picks in [true, false] {
        let old = entra_model("ann");
        let other = model_profile();
        crate::connection::ConnectionStore::global().add_provisioned(vec![other.clone()]);
        cx.update(|_, cx| app.update(cx, |app, _| app.active_profile = Some(old.clone())));
        let answer = hold(&app, cx);
        save(&app, &with_role(&old), cx);
        assert_eq!(active(&app, cx), None);
        if picks {
            connect(&app, &other, cx);
        } else {
            let id = old.id.0;
            cx.update(|_, cx| app.update(cx, |app, cx| app.disconnect_profile(id, cx)));
        }
        signed_in(answer, "ann", cx);
        let now = active(&app, cx).map(|p| p.id);
        assert_eq!(now, picks.then_some(other.id));
    }
}

/// Import From Another Tool says it before anything is imported.
#[gpui::test]
fn a_tool_import_warns_about_a_readable_password(cx: &mut TestAppContext) {
    let _guard = SessionFileGuard::with(&WorkspaceSession::new());
    let (app, cx) = open_app(cx);
    let _runtime = crate::tokio_handle().enter();
    for (server, warns) in [
        ("http://bi.example/olap/msmdpump.dll", true),
        ("https://bi.example/olap/msmdpump.dll", false),
    ] {
        let mut profile = model_profile();
        profile.server = server.to_string();
        let bundle = sqlly_core::ProfileExportBundle {
            version: 1,
            profiles: vec![sqlly_core::profile_store::export_profile(&profile)],
            clients: Vec::new(),
            projects: Vec::new(),
            environments: Vec::new(),
            sql_auth_accounts: Vec::new(),
        };
        cx.update(|window, cx| {
            app.update(cx, |app, cx| {
                app.pending_tool_import = Some(super::files::PendingToolImport {
                    bundle,
                    skipped: Vec::new(),
                    not_carried: Vec::new(),
                    notes: Vec::new(),
                    has_ssh_handler: false,
                    kind: sqlly_core::ToolFileKind::DbeaverDataSourcesJson,
                    had_password_in_source: false,
                    waiting_tabs: None,
                });
                cx.notify();
            });
            window.refresh();
        });
        cx.run_until_parked();
        assert_eq!(
            cx.debug_bounds("import-readable-password").is_some(),
            warns,
            "{server}"
        );
    }
}
