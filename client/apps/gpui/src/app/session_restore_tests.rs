//! Launch-time behavior driven through the real `AppView::new`: each test
//! writes the session file the app reads on startup, opens the workbench, and
//! checks what the user gets.

use super::AppView;
use crate::workspace_session::{TabState, WorkspaceSession};
use gpui::{AppContext as _, TestAppContext};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// Points the session file at a temp dir for this test thread and puts it
/// back when the test ends (pass or fail).
pub(super) struct SessionFileGuard {
    _dir: tempfile::TempDir,
}

impl SessionFileGuard {
    pub(super) fn with(session: &WorkspaceSession) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("workspace-session.json");
        crate::workspace_session::save_session(session, &path).expect("write session");
        crate::workspace_session::set_test_session_file(Some(path));
        Self { _dir: dir }
    }
}

impl Drop for SessionFileGuard {
    fn drop(&mut self) {
        crate::workspace_session::set_test_session_file(None);
    }
}

pub(super) fn open_app(
    cx: &mut TestAppContext,
) -> (gpui::Entity<AppView>, &mut gpui::VisualTestContext) {
    crate::ensure_test_tokio_runtime();
    cx.dispatcher.allow_parking();
    cx.update(|cx| {
        if cx.try_global::<gpui_component::Theme>().is_none() {
            gpui_component::init(cx);
        }
        // Keep the startup update check off the network.
        let status = crate::update_status::handle(cx);
        status.update(cx, |s, _| {
            s.state = crate::update_status::UpdateCheckState::Checking;
        });
    });
    let (root, vcx) = cx.add_window_view(|window, cx| {
        let services = sqlly_services::Services::new();
        let app = cx.new(|cx| AppView::new(services, window, cx));
        gpui_component::Root::new(app, window, cx)
    });
    let app = vcx.update(|_, cx| {
        root.read(cx)
            .view()
            .clone()
            .downcast::<AppView>()
            .expect("root hosts the AppView")
    });
    (app, vcx)
}

fn tab(title: &str) -> TabState {
    TabState {
        title: title.to_string(),
        user_named: true,
        auto_named: Some(false),
        ..TabState::default()
    }
}

/// A TCP server that accepts connections and never answers, counting how many
/// clients dialed it. Each accepted socket is held for `hold`, then dropped.
fn silent_server(hold: Duration) -> (u16, Arc<AtomicUsize>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let dialed = Arc::new(AtomicUsize::new(0));
    let counter = dialed.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { break };
            counter.fetch_add(1, Ordering::SeqCst);
            std::thread::spawn(move || {
                std::thread::sleep(hold);
                drop(stream);
            });
        }
    });
    (port, dialed)
}

fn silent_profile(port: u16) -> sqlly_core::ConnectionProfile {
    let secret = sqlly_core::SecretRef {
        provider: sqlly_core::SecretProvider::InMemory,
        key: "k".to_string(),
    };
    let mut profile = sqlly_core::ConnectionProfile::sql_login("stuck", "127.0.0.1", "sa", secret);
    profile.port = port;
    profile
}

// https://github.com/microsoft/azuredatastudio/issues/26177
#[gpui::test]
fn restart_restores_saved_tabs_as_sql_editors_with_no_blank_extras(cx: &mut TestAppContext) {
    let files = tempfile::tempdir().expect("tempdir");
    let saved_sql = files.path().join("report.sql");
    std::fs::write(&saved_sql, "SELECT * FROM dbo.Report;").unwrap();

    let mut session = WorkspaceSession::new();
    session.tabs = vec![
        TabState {
            content: Some("SELECT 1;".into()),
            ..tab("Scratch")
        },
        TabState {
            file_path: Some(saved_sql.display().to_string()),
            ..tab("report.sql")
        },
        // A notebook whose file was deleted between sessions: it must not
        // come back as an empty editor.
        TabState {
            notebook_path: Some(files.path().join("gone.sqlnb.json").display().to_string()),
            ..tab("Gone notebook")
        },
        // Pinned to a connection that no longer exists: still a working SQL
        // editor with its text, just unpinned.
        TabState {
            content: Some("SELECT name FROM sys.tables;".into()),
            connection_id: Some(uuid::Uuid::new_v4().to_string()),
            ..tab("Orphaned pin")
        },
    ];
    let _guard = SessionFileGuard::with(&session);

    let (app, cx) = open_app(cx);
    cx.run_until_parked();
    let restored: Vec<(String, String, bool)> = cx.update(|_, cx| {
        app.read(cx)
            .tabs
            .iter()
            .map(|t| {
                (
                    t.name.clone(),
                    t.editor.read(cx).text().to_string(),
                    t.is_notebook()
                        || t.ddl_view.is_some()
                        || t.security_simulator.is_some()
                        || t.connection_target.is_some(),
                )
            })
            .collect()
    });
    assert_eq!(
        restored,
        vec![
            ("Scratch".to_string(), "SELECT 1;".to_string(), false),
            (
                "report.sql".to_string(),
                "SELECT * FROM dbo.Report;".to_string(),
                false
            ),
            (
                "Orphaned pin".to_string(),
                "SELECT name FROM sys.tables;".to_string(),
                false
            ),
        ],
        "exactly the saved SQL tabs, each with its own title and text"
    );
}

// https://github.com/dbeaver/dbeaver/issues/42803
#[gpui::test]
fn startup_restore_leaves_pinned_connections_idle(cx: &mut TestAppContext) {
    let (port, dialed) = silent_server(Duration::from_secs(30));
    let profile = silent_profile(port);
    let profile_id = profile.id.0;
    crate::connection::ConnectionStore::global().add_provisioned(vec![profile]);

    let mut session = WorkspaceSession::new();
    session.tabs = vec![
        TabState {
            content: Some("SELECT * FROM dbo.Orders;".into()),
            connection_id: Some(profile_id.to_string()),
            database: Some("sales".into()),
            ..tab("Orders")
        },
        TabState {
            content: Some("SELECT 2;".into()),
            connection_id: Some(profile_id.to_string()),
            ..tab("Second")
        },
    ];
    session.selected_tab = 0;
    let _guard = SessionFileGuard::with(&session);

    // The window opens while the server behind the pinned tab would hang
    // any connect: startup must not wait on it.
    let started = Instant::now();
    let (app, cx) = open_app(cx);
    cx.run_until_parked();
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "startup waited on the pinned server ({:?})",
        started.elapsed()
    );
    // Moving between the restored tabs is not "using" them either.
    for index in [1usize, 0] {
        cx.update(|_, cx| app.update(cx, |this, cx| this.select_tab(index, cx)));
        cx.run_until_parked();
    }
    std::thread::sleep(Duration::from_millis(300));
    cx.run_until_parked();

    cx.update(|_, cx| {
        let this = app.read(cx);
        assert_eq!(this.tabs.len(), 2);
        for tab in &this.tabs {
            assert_eq!(
                tab.connection_target.as_ref().map(|t| t.profile_id),
                Some(profile_id),
                "the tab keeps its pin"
            );
            assert!(tab.restored_connection_inert, "the pin stays idle");
        }
        assert!(
            this.active_profile.is_none(),
            "no connection was opened at startup"
        );
    });
    assert_eq!(
        dialed.load(Ordering::SeqCst),
        0,
        "startup dialed the pinned server"
    );
}

/// A restored Kusto tab speaks KQL even while it is idle and a SQL Server
/// connection is the active one: formatting it must never run the T-SQL
/// formatter over KQL. Unpinned tabs still follow the active connection.
#[gpui::test]
fn pinned_kusto_tab_keeps_kql_while_a_sql_server_connection_is_active(cx: &mut TestAppContext) {
    use sqlly_lang::sqlmodel::DatabaseType;
    let secret = sqlly_core::SecretRef {
        provider: sqlly_core::SecretProvider::InMemory,
        key: String::new(),
    };
    let mut kusto = sqlly_core::ConnectionProfile::sql_login(
        "adx",
        "https://help.kusto.windows.net",
        "",
        secret,
    );
    kusto.database_type = DatabaseType::Kusto;
    kusto.database = Some("Samples".into());
    let kusto_id = kusto.id.0;
    let sql = silent_profile(1);
    crate::connection::ConnectionStore::global().add_provisioned(vec![kusto, sql.clone()]);

    let mut session = WorkspaceSession::new();
    session.tabs = vec![
        TabState {
            content: Some("StormEvents\n| where State == \"TEXAS\"\n| count".into()),
            connection_id: Some(kusto_id.to_string()),
            database: Some("Samples".into()),
            ..tab("Storms")
        },
        TabState {
            content: Some("SELECT 1;".into()),
            ..tab("Scratch")
        },
    ];
    session.selected_tab = 1;
    let _guard = SessionFileGuard::with(&session);
    let (app, cx) = open_app(cx);
    // Making a connection active starts its background probes; port 1 refuses.
    let _runtime = crate::tokio_handle().enter();
    cx.run_until_parked();

    let kinds = |cx: &mut gpui::VisualTestContext| {
        cx.update(|_, cx| {
            app.read(cx)
                .tabs
                .iter()
                .map(|t| t.editor.read(cx).database_type())
                .collect::<Vec<_>>()
        })
    };
    assert_eq!(kinds(cx)[0], DatabaseType::Kusto, "restored, still idle");

    cx.update(|_, cx| {
        app.update(cx, |this, cx| {
            this.active_profile = Some(sql.clone());
            this.push_completion_state_to_editors(cx);
        })
    });
    cx.run_until_parked();
    let after = kinds(cx);
    assert_eq!(
        after[0],
        DatabaseType::Kusto,
        "the Kusto tab keeps its language"
    );
    assert_eq!(
        after[1], sql.database_type,
        "an unpinned tab follows the active connection"
    );
}

/// "Open in New Query Tab" from the SQL to KQL translator must not put KQL
/// on the active SQL Server connection: the tab is pinned (idle) to a saved
/// Kusto connection and speaks KQL.
#[gpui::test]
fn translated_kql_opens_on_a_kusto_connection_not_the_active_one(cx: &mut TestAppContext) {
    use sqlly_lang::sqlmodel::DatabaseType;
    let secret = sqlly_core::SecretRef {
        provider: sqlly_core::SecretProvider::InMemory,
        key: String::new(),
    };
    let mut kusto = sqlly_core::ConnectionProfile::sql_login(
        "adx2",
        "https://help.kusto.windows.net",
        "",
        secret,
    );
    kusto.database_type = DatabaseType::Kusto;
    // The most recently connected Kusto connection wins, so this one is
    // picked whatever other tests left in the shared store.
    kusto.status.last_connected_at = Some(chrono::Utc::now() + chrono::Duration::days(1));
    let sql = silent_profile(1);
    crate::connection::ConnectionStore::global().add_provisioned(vec![kusto, sql.clone()]);
    let _guard = SessionFileGuard::with(&WorkspaceSession::new());
    let (app, cx) = open_app(cx);
    let _runtime = crate::tokio_handle().enter();
    cx.run_until_parked();
    cx.update(|_, cx| {
        app.update(cx, |this, cx| {
            this.active_profile = Some(sql.clone());
            this.new_tab(cx, Some("StormEvents\n| take 10".into()));
            this.bind_translated_tab_to_kusto(cx);
        })
    });
    cx.run_until_parked();
    cx.update(|_, cx| {
        let this = app.read(cx);
        let tab = &this.tabs[this.active_tab];
        let target = tab
            .connection_target
            .as_ref()
            .expect("pinned to a connection");
        let pinned = crate::connection::ConnectionStore::global()
            .get(target.profile_id)
            .expect("a saved profile");
        assert_eq!(pinned.database_type, DatabaseType::Kusto);
        assert!(tab.restored_connection_inert, "idle until Run");
        assert_eq!(tab.editor.read(cx).database_type(), DatabaseType::Kusto);
    });
}

// https://github.com/HeidiSQL/HeidiSQL/issues/2282 — Ctrl+S on an already
// saved, unmodified file reopened Save As. A file-backed tab saves in place.
#[gpui::test]
fn save_on_a_file_backed_tab_writes_in_place_without_a_save_as_prompt(cx: &mut TestAppContext) {
    let files = tempfile::tempdir().expect("tempdir");
    let saved_sql = files.path().join("report.sql");
    std::fs::write(&saved_sql, "SELECT 'on disk';").unwrap();
    let mut session = WorkspaceSession::new();
    session.tabs = vec![TabState {
        file_path: Some(saved_sql.display().to_string()),
        ..tab("report.sql")
    }];
    session.selected_tab = 0;
    let _guard = SessionFileGuard::with(&session);
    let (app, cx) = open_app(cx);
    cx.run_until_parked();
    // Changed behind the editor's back: an in-place save writes the buffer.
    std::fs::write(&saved_sql, "-- replaced externally").unwrap();
    for _ in 0..2 {
        cx.update(|window, cx| {
            app.update(cx, |this, cx| {
                this.handle_save_sql(&super::SaveSql, window, cx)
            })
        });
        cx.run_until_parked();
        assert!(
            !cx.did_prompt_for_new_path(),
            "Save As opened for a saved file"
        );
    }
    assert_eq!(
        std::fs::read_to_string(&saved_sql).unwrap(),
        "SELECT 'on disk';"
    );
    cx.update(|_, cx| assert!(!app.read(cx).tabs[0].dirty));
}

// https://github.com/sequelpro/sequelpro/issues/3710 — closing one tab quit
// the whole app. Closing a tab leaves the window and every other tab running.
#[gpui::test]
fn closing_one_tab_keeps_the_window_and_the_other_tabs(cx: &mut TestAppContext) {
    let mut session = WorkspaceSession::new();
    session.tabs = vec![
        TabState {
            content: Some("SELECT 1;".into()),
            ..tab("First")
        },
        TabState {
            content: Some("SELECT 2;".into()),
            ..tab("Second")
        },
        TabState {
            content: Some("SELECT 3;".into()),
            ..tab("Third")
        },
    ];
    session.selected_tab = 1;
    let _guard = SessionFileGuard::with(&session);
    let (app, cx) = open_app(cx);
    cx.run_until_parked();
    cx.update(|_, cx| app.update(cx, |this, cx| this.close_tab(1, cx)));
    cx.run_until_parked();
    let left: Vec<(String, String)> = cx.update(|window, cx| {
        assert!(window.bounds().size.width > gpui::px(0.0), "window is gone");
        app.read(cx)
            .tabs
            .iter()
            .map(|t| (t.name.clone(), t.editor.read(cx).text().to_string()))
            .collect()
    });
    assert_eq!(
        left,
        vec![
            ("First".to_string(), "SELECT 1;".to_string()),
            ("Third".to_string(), "SELECT 3;".to_string()),
        ]
    );
}

// https://github.com/HeidiSQL/HeidiSQL/issues/2532 — imported sessions only
// appeared after a restart. An import refreshes the server explorer at once.
#[gpui::test]
fn imported_connections_reach_the_sidebar_without_a_restart(cx: &mut TestAppContext) {
    let _guard = SessionFileGuard::with(&WorkspaceSession::new());
    let (app, cx) = open_app(cx);
    cx.run_until_parked();
    let mut profile = silent_profile(1);
    profile.name = "imported-2532".to_string();
    let id = profile.id.0;
    crate::connection::ConnectionStore::global().add_provisioned(vec![profile]);
    cx.update(|_, cx| app.update(cx, |this, cx| this.connections_imported(cx)));
    cx.run_until_parked();
    cx.update(|_, cx| {
        let sidebar = app.read(cx).sidebar.read(cx);
        assert!(
            sidebar.connections().iter().any(|p| p.id.0 == id),
            "the imported connection is listed"
        );
    });
}

// https://github.com/pgadmin-org/pgadmin4/issues/10767
#[gpui::test]
fn running_against_a_stuck_server_keeps_the_window_responsive(cx: &mut TestAppContext) {
    // The server accepts the connection and then says nothing for 4 s.
    let hold = Duration::from_secs(4);
    let (port, dialed) = silent_server(hold);
    let _guard = SessionFileGuard::with(&WorkspaceSession::new());
    let (app, cx) = open_app(cx);
    cx.run_until_parked();

    cx.update(|_, cx| {
        app.update(cx, |this, cx| {
            // Keep this run out of the on-disk query version history.
            this.query_history_prefs.enabled = false;
            this.new_tab(cx, Some("SELECT 1;".into()));
            this.active_profile = Some(silent_profile(port));
        })
    });

    // Run: the call that the Run button makes returns at once.
    let started = Instant::now();
    cx.update(|_, cx| {
        app.update(cx, |this, cx| {
            let index = this.active_tab;
            this.execute_query(index, cx);
        })
    });
    cx.run_until_parked();
    let run_returned = started.elapsed();
    assert!(
        run_returned < hold / 2,
        "Run blocked the UI thread for {run_returned:?} on a stuck server"
    );

    // The query is in flight on the stuck server ...
    let deadline = Instant::now() + Duration::from_secs(10);
    while dialed.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
        cx.run_until_parked();
    }
    assert!(dialed.load(Ordering::SeqCst) > 0, "the query never dialed");
    let running = cx.update(|_, cx| {
        let this = app.read(cx);
        this.tabs[this.active_tab].results.read(cx).is_running()
    });
    assert!(running, "the query should still be waiting on the server");

    // ... and the window still does work: open, switch and type in tabs.
    let started = Instant::now();
    cx.update(|_, cx| {
        app.update(cx, |this, cx| {
            this.new_tab(cx, Some("SELECT 2;".into()));
            this.select_tab(0, cx);
            let last = this.tabs.len() - 1;
            this.select_tab(last, cx);
        })
    });
    cx.run_until_parked();
    assert!(
        started.elapsed() < hold / 2,
        "the UI was stuck behind the query for {:?}",
        started.elapsed()
    );

    cx.update(|_, cx| {
        app.update(cx, |this, cx| {
            let running_tab = this.tabs.len() - 2;
            this.cancel_tab_query(running_tab, cx);
        })
    });
}

// https://github.com/jakob/Postico/issues/869
#[gpui::test]
fn new_tabs_inherit_the_connection_without_dialing_the_server(cx: &mut TestAppContext) {
    let (port, dialed) = silent_server(Duration::from_secs(30));
    let mut profile = silent_profile(port);
    profile.database = Some("sales".into());
    let profile_id = profile.id.0;
    let _guard = SessionFileGuard::with(&WorkspaceSession::new());
    let (app, cx) = open_app(cx);
    cx.run_until_parked();

    let before = cx.update(|_, cx| app.read(cx).tabs.len());
    cx.update(|_, cx| {
        app.update(cx, |this, cx| {
            this.active_profile = Some(profile);
            for _ in 0..3 {
                this.new_tab(cx, None);
            }
        })
    });
    cx.run_until_parked();
    std::thread::sleep(Duration::from_millis(300));
    cx.run_until_parked();

    cx.update(|_, cx| {
        let this = app.read(cx);
        assert_eq!(this.tabs.len(), before + 3);
        for tab in &this.tabs[before..] {
            let target = tab.connection_target.as_ref().expect("the tab is pinned");
            assert_eq!(target.profile_id, profile_id);
            assert_eq!(target.database.as_deref(), Some("sales"));
        }
    });
    assert_eq!(
        dialed.load(Ordering::SeqCst),
        0,
        "opening a tab reconnected to the server"
    );
}

/// Script As from the explorer on an object in another database opens the
/// script in a new tab on that database; the tab you were in keeps its own.
#[gpui::test]
fn explorer_script_in_a_new_tab_leaves_the_current_tabs_database_alone(cx: &mut TestAppContext) {
    let (port, _dialed) = silent_server(Duration::from_secs(30));
    let mut profile = silent_profile(port);
    profile.database = Some("sales".into());
    let _guard = SessionFileGuard::with(&WorkspaceSession::new());
    let (app, cx) = open_app(cx);
    cx.run_until_parked();

    // Switching database refreshes the tree and completions on tokio.
    let _runtime = crate::tokio_handle().enter();
    cx.update(|_, cx| {
        app.update(cx, |this, cx| {
            this.active_profile = Some(profile.clone());
            this.new_tab(cx, None);
            let working = this.active_tab;
            let db_of = |this: &AppView, index: usize| {
                this.tabs[index]
                    .connection_target
                    .as_ref()
                    .and_then(|t| t.database.clone())
            };

            let mut hr = profile.clone();
            hr.database = Some("hr".into());
            this.with_explorer_target_active(Some(hr), cx, |app, cx| {
                app.new_tab(cx, Some("CREATE TABLE t (id int);".into()));
            });
            assert_ne!(this.active_tab, working, "the script opens in a new tab");
            assert_eq!(db_of(this, this.active_tab).as_deref(), Some("hr"));
            assert_eq!(
                db_of(this, working).as_deref(),
                Some("sales"),
                "the tab the user was in must keep its database"
            );

            // A retarget that stays on the focused tab still moves it.
            let scripted = this.active_tab;
            let mut ops = profile.clone();
            ops.database = Some("ops".into());
            this.with_explorer_target_active(Some(ops), cx, |_, _| {});
            assert_eq!(db_of(this, scripted).as_deref(), Some("ops"));
            assert_eq!(db_of(this, working).as_deref(), Some("sales"));
        })
    });
    // Let the refreshes start while the runtime is entered.
    cx.run_until_parked();
}

// https://github.com/jorgerojas26/lazysql/issues/333
#[gpui::test]
fn many_tabs_in_a_narrow_window_keep_every_title_visible(cx: &mut TestAppContext) {
    let _guard = SessionFileGuard::with(&WorkspaceSession::new());
    let (app, cx) = open_app(cx);
    cx.simulate_resize(gpui::size(gpui::px(640.0), gpui::px(480.0)));
    cx.run_until_parked();
    cx.update(|_, cx| {
        app.update(cx, |this, cx| {
            while this.tabs.len() < 9 {
                this.new_tab(cx, None);
            }
        })
    });
    cx.run_until_parked();

    let count = cx.update(|_, cx| app.read(cx).tabs.len());
    // `debug_bounds` wants a `'static` selector.
    let selector = |name: String| -> &'static str { Box::leak(name.into_boxed_str()) };
    for i in 0..count {
        let title = cx
            .debug_bounds(selector(format!("query-tab-title-{i}")))
            .unwrap_or_else(|| panic!("tab {i}'s title is not painted"));
        assert!(
            title.size.width > gpui::px(8.0) && title.size.height > gpui::px(0.0),
            "tab {i}'s title was squeezed away: {title:?}"
        );
    }
}

/// The inactive-tab `server · database` cue used to take width from the
/// title ("PG tes", "Query :"); the cue now elides first and the title keeps
/// its full width, the same as when no cue is shown.
#[gpui::test]
fn inactive_tab_connection_cue_never_cuts_the_title(cx: &mut TestAppContext) {
    let _guard = SessionFileGuard::with(&WorkspaceSession::new());
    let (app, cx) = open_app(cx);
    cx.simulate_resize(gpui::size(gpui::px(1400.0), gpui::px(800.0)));
    cx.run_until_parked();
    let mut profile = silent_profile(1);
    profile.name = "Analytics Postgres production replica".into();
    profile.database = Some("docs_lab_with_a_long_name".into());
    let count = cx.update(|_, cx| {
        app.update(cx, |this, cx| {
            this.active_profile = Some(profile);
            this.new_tab(cx, None);
            this.new_tab(cx, None);
            let last = this.tabs.len() - 1;
            this.tabs[last - 1].name = "PG test".into();
            this.tabs[last].name = "PG test".into();
            cx.notify();
            this.tabs.len()
        })
    });
    cx.run_until_parked();

    let selector = |name: String| -> &'static str { Box::leak(name.into_boxed_str()) };
    let inactive = cx
        .debug_bounds(selector(format!("query-tab-title-{}", count - 2)))
        .expect("inactive title painted");
    let active = cx
        .debug_bounds(selector(format!("query-tab-title-{}", count - 1)))
        .expect("active title painted");
    assert_eq!(
        inactive.size.width, active.size.width,
        "the cue squeezed the inactive tab's title"
    );
}

/// Query tabs keep a fixed width and position when switching active tabs, even
/// when their titles differ in length and inactive tabs show a connection cue.
#[gpui::test]
fn query_tabs_keep_fixed_width_when_switched(cx: &mut TestAppContext) {
    let _guard = SessionFileGuard::with(&WorkspaceSession::new());
    let (app, cx) = open_app(cx);
    cx.simulate_resize(gpui::size(gpui::px(1400.0), gpui::px(800.0)));
    cx.run_until_parked();
    let mut profile = silent_profile(1);
    profile.name = "prod-sql".into();
    profile.database = Some("sales".into());
    let count = cx.update(|_, cx| {
        app.update(cx, |this, cx| {
            this.active_profile = Some(profile);
            this.new_tab(cx, None);
            this.new_tab(cx, None);
            this.tabs[0].name = "Q1".into();
            this.tabs[1].name = "Users report".into();
            this.tabs[2].name = "A much longer query tab name for testing".into();
            this.select_tab(0, cx);
            this.tabs.len()
        })
    });
    cx.run_until_parked();

    let selector = |name: String| -> &'static str { Box::leak(name.into_boxed_str()) };
    let capture = |cx: &mut gpui::VisualTestContext| -> Vec<gpui::Bounds<gpui::Pixels>> {
        (0..count)
            .map(|i| {
                cx.debug_bounds(selector(format!("query-tab-{i}")))
                    .unwrap_or_else(|| panic!("query-tab-{i} not painted"))
            })
            .collect()
    };

    let baseline = capture(cx);
    let expected_width = baseline[0].size.width;
    for (i, b) in baseline.iter().enumerate() {
        assert_eq!(
            b.size.width, expected_width,
            "tab {i} width differed from tab 0: {b:?} vs {:?}",
            baseline[0]
        );
    }

    for target in 1..count {
        cx.update(|_, cx| {
            app.update(cx, |this, cx| {
                this.select_tab(target, cx);
            })
        });
        cx.run_until_parked();
        let after = capture(cx);
        for i in 0..count {
            assert_eq!(
                after[i].size.width, baseline[i].size.width,
                "tab {i} resized when switching to tab {target}"
            );
            assert_eq!(
                after[i].origin.x, baseline[i].origin.x,
                "tab {i} shifted horizontally when switching to tab {target}"
            );
        }
    }
}

/// Points notebook autosave at a temp dir for this test thread.
pub(super) struct NotebookAutosaveGuard {
    _dir: tempfile::TempDir,
}

impl NotebookAutosaveGuard {
    pub(super) fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        crate::notebook::autosave::set_test_root(Some(dir.path().to_path_buf()));
        Self { _dir: dir }
    }
}

impl Drop for NotebookAutosaveGuard {
    fn drop(&mut self) {
        crate::notebook::autosave::set_test_root(None);
    }
}

#[gpui::test]
fn unsaved_notebook_comes_back_from_its_recovery_copy(cx: &mut TestAppContext) {
    let _autosave = NotebookAutosaveGuard::new();
    let mut model = crate::notebook::files::new_document();
    model.cells[0].source = "SELECT 'not saved yet' AS draft".into();
    // Created in the app, so its trust record exists beside the copy.
    crate::notebook::trust::record_created(&model, None);
    crate::notebook::autosave::write_recovery(&model).expect("recovery copy");

    let mut session = WorkspaceSession::new();
    session.tabs = vec![
        TabState {
            notebook_id: Some(model.notebook_id.clone()),
            ..tab("Draft analysis")
        },
        TabState {
            // A recovery copy that is gone: the tab is skipped, not blank.
            notebook_id: Some("missing0000".into()),
            ..tab("Lost")
        },
    ];
    let _guard = SessionFileGuard::with(&session);
    let (app, cx) = open_app(cx);
    cx.run_until_parked();
    let restored: Vec<(String, Option<String>, bool)> = cx.update(|_, cx| {
        app.read(cx)
            .tabs
            .iter()
            .map(|t| {
                (
                    t.name.clone(),
                    t.notebook
                        .as_ref()
                        .map(|nb| nb.read(cx).model().cells[0].source.clone()),
                    t.notebook
                        .as_ref()
                        .is_some_and(|nb| nb.read(cx).is_trusted()),
                )
            })
            .collect()
    });
    assert_eq!(
        restored,
        vec![(
            "Draft analysis".to_string(),
            Some("SELECT 'not saved yet' AS draft".to_string()),
            true
        )]
    );

    // The next session save records the notebook by id again, and closing
    // the tab discards its recovery copy.
    let session = cx.update(|_, cx| app.read(cx).current_workspace_session(cx));
    assert_eq!(
        session.tabs[0].notebook_id.as_deref(),
        Some(model.notebook_id.as_str())
    );
    cx.update(|_, cx| app.update(cx, |this, cx| this.close_tab_impl(0, cx)));
    assert!(crate::notebook::autosave::load_recovery(&model.notebook_id).is_none());
}

#[gpui::test]
fn open_as_notebook_carries_the_tab_sql_and_convert_returns_it(cx: &mut TestAppContext) {
    let _autosave = NotebookAutosaveGuard::new();
    let _guard = SessionFileGuard::with(&WorkspaceSession::new());
    let (app, cx) = open_app(cx);
    cx.run_until_parked();
    let sql =
        "SELECT OrderID FROM dbo.Orders;\nUPDATE dbo.Orders SET Freight = 0 WHERE OrderID = 1;";
    let cells: Vec<(String, bool)> = cx.update(|_, cx| {
        app.update(cx, |this, cx| {
            this.new_tab(cx, Some(sql.to_string()));
            let index = this.active_tab;
            this.promote_tab_to_notebook(index, true, cx);
            let nb = this.tabs[this.active_tab]
                .notebook
                .clone()
                .expect("notebook tab");
            nb.read(cx)
                .model()
                .cells
                .iter()
                .map(|c| (c.source.clone(), c.execution_policy.read_only))
                .collect()
        })
    });
    assert_eq!(
        cells,
        vec![
            ("SELECT OrderID FROM dbo.Orders;".to_string(), true),
            (
                "UPDATE dbo.Orders SET Freight = 0 WHERE OrderID = 1;".to_string(),
                false
            ),
        ]
    );
    let script = cx.update(|_, cx| {
        app.update(cx, |this, cx| {
            let index = this.active_tab;
            this.convert_notebook_to_script(index, cx);
            this.tabs[this.active_tab]
                .editor
                .read(cx)
                .text()
                .to_string()
        })
    });
    assert_eq!(script, format!("{}\n", sql.replace('\n', "\n\n")));
}

#[gpui::test]
fn notebook_cells_resolve_their_own_profile_with_read_only_enforced(cx: &mut TestAppContext) {
    let _autosave = NotebookAutosaveGuard::new();
    let mut prod = silent_profile(1);
    prod.name = "Sales production".into();
    prod.environment = sqlly_core::ConnectionEnvironment::Production;
    let prod_id = prod.id.0;
    crate::connection::ConnectionStore::global().add_provisioned(vec![prod]);
    let _guard = SessionFileGuard::with(&WorkspaceSession::new());
    let (app, cx) = open_app(cx);
    cx.run_until_parked();
    cx.update(|_, cx| {
        app.update(cx, |this, cx| {
            this.active_profile = Some(silent_profile(2));
            let index = this.new_notebook_tab(crate::notebook::files::new_document(), None, cx);
            let read_only = crate::notebook::connection::CellRunTarget {
                profile_id: Some(prod_id),
                read_only: true,
                timeout_seconds: None,
                local: false,
            };
            let profile = this.notebook_cell_profile(index, &read_only, cx).unwrap();
            assert_eq!(profile.id.0, prod_id);
            assert!(profile.block_all_but_select && profile.enforce_read_only);
            let stored = crate::connection::ConnectionStore::global()
                .get(prod_id)
                .unwrap();
            assert!(
                !stored.block_all_but_select,
                "the saved profile is untouched"
            );

            let elevated = crate::notebook::connection::CellRunTarget {
                profile_id: None,
                read_only: false,
                timeout_seconds: None,
                local: false,
            };
            let profile = this.notebook_cell_profile(index, &elevated, cx).unwrap();
            assert_eq!(Some(profile.id), this.active_profile.as_ref().map(|p| p.id));
            assert!(!profile.enforce_read_only);

            let missing = crate::notebook::connection::CellRunTarget {
                profile_id: Some(uuid::Uuid::new_v4()),
                read_only: true,
                timeout_seconds: None,
                local: false,
            };
            assert!(this.notebook_cell_profile(index, &missing, cx).is_err());
        })
    });
}

fn notebook_source(
    app: &gpui::Entity<AppView>,
    index: usize,
    cx: &mut gpui::VisualTestContext,
) -> Option<String> {
    cx.update(|_, cx| {
        app.read(cx)
            .tabs
            .get(index)
            .and_then(|t| t.notebook.as_ref())
            .map(|nb| nb.read(cx).model().cells[0].source.clone())
    })
}

#[gpui::test]
fn saved_notebooks_keep_unsaved_changes_across_a_quit_and_never_open_twice(
    cx: &mut TestAppContext,
) {
    let _autosave = NotebookAutosaveGuard::new();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("report.sqllynb");
    let path_text = path.to_string_lossy().to_string();
    let mut saved = crate::notebook::files::new_document();
    saved.cells[0].source = "SELECT 'saved' AS v".into();
    std::fs::write(&path, saved.to_canonical_json()).unwrap();
    std::thread::sleep(Duration::from_millis(20));
    let mut unsaved = saved.clone();
    unsaved.cells[0].source = "SELECT 'unsaved' AS v".into();
    crate::notebook::autosave::write_file_recovery(&unsaved).unwrap();

    // A notebook whose file is gone, with unsaved changes left over.
    let gone = dir.path().join("gone.sqllynb");
    let mut orphan = crate::notebook::files::new_document();
    orphan.cells[0].source = "SELECT 'orphaned' AS v".into();
    crate::notebook::autosave::write_file_recovery(&orphan).unwrap();
    let never = dir.path().join("never.sqllynb");

    let mut session = WorkspaceSession::new();
    let file_tab = |title: &str, path: &std::path::Path, id: Option<&str>| TabState {
        notebook_path: Some(path.to_string_lossy().to_string()),
        notebook_id: id.map(str::to_string),
        ..tab(title)
    };
    session.tabs = vec![
        file_tab("Report", &path, Some(&saved.notebook_id)),
        file_tab("Report again", &path, Some(&saved.notebook_id)),
        file_tab("Gone", &gone, Some(&orphan.notebook_id)),
        file_tab("Never", &never, None),
    ];
    let _guard = SessionFileGuard::with(&session);
    let (app, cx) = open_app(cx);
    cx.run_until_parked();

    let (count, offered, orphan_path, status) = cx.update(|_, cx| {
        let app = app.read(cx);
        (
            app.tabs.len(),
            app.tabs[0]
                .notebook
                .as_ref()
                .is_some_and(|nb| nb.read(cx).recovery_offered()),
            app.tabs.get(1).map(|t| t.notebook_path.clone()),
            app.status_message.clone(),
        )
    });
    assert_eq!(
        count, 2,
        "one tab per file; the missing file without changes is skipped"
    );
    assert!(offered, "the newer unsaved changes are offered");
    assert_eq!(
        notebook_source(&app, 0, cx).as_deref(),
        Some("SELECT 'saved' AS v")
    );
    assert_eq!(
        notebook_source(&app, 1, cx).as_deref(),
        Some("SELECT 'orphaned' AS v"),
        "a missing file's unsaved changes come back as an unsaved notebook"
    );
    assert_eq!(orphan_path, Some(None));
    assert!(status.contains("never.sqllynb"), "{status}");

    // Opening the same file again goes to its tab.
    cx.update(|_, cx| {
        app.update(cx, |this, cx| {
            this.select_tab(1, cx);
            this.open_notebook_from_path(&path_text, cx);
        })
    });
    assert_eq!(
        cx.update(|_, cx| (app.read(cx).tabs.len(), app.read(cx).active_tab)),
        (2, 0)
    );

    // Restoring puts the changes back unsaved; quitting keeps them beside
    // the file (file autosave is off) and leaves the file alone.
    let nb = cx.update(|_, cx| app.read(cx).tabs[0].notebook.clone().unwrap());
    nb.update(cx, |nb, cx| nb.restore_offered(cx));
    assert_eq!(
        notebook_source(&app, 0, cx).as_deref(),
        Some("SELECT 'unsaved' AS v")
    );
    cx.update(|_, cx| app.update(cx, |this, cx| this.flush_notebooks_for_quit(cx)));
    assert!(std::fs::read_to_string(&path).unwrap().contains("'saved'"));
    match crate::notebook::autosave::file_recovery(&saved.notebook_id, &path_text) {
        crate::notebook::autosave::FileRecovery::Newer(doc) => {
            assert_eq!(doc.cells[0].source, "SELECT 'unsaved' AS v")
        }
        other => panic!("expected the unsaved changes, got {other:?}"),
    }

    // Save never overwrites a file someone else changed without a choice.
    std::thread::sleep(Duration::from_millis(20));
    std::fs::write(&path, "{\"theirs\": true}\n").unwrap();
    cx.update(|_, cx| app.update(cx, |this, cx| this.save_notebook(0, false, cx)));
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "{\"theirs\": true}\n"
    );
    assert!(nb.read_with(cx, |nb, _| nb.has_conflict()));
    nb.update(cx, |nb, cx| nb.keep_mine(cx));
    cx.update(|_, cx| app.update(cx, |this, cx| this.save_notebook(0, false, cx)));
    assert!(
        std::fs::read_to_string(&path)
            .unwrap()
            .contains("'unsaved'")
    );
    assert_eq!(
        crate::notebook::autosave::file_recovery(&saved.notebook_id, &path_text),
        crate::notebook::autosave::FileRecovery::None,
        "saving retires the unsaved copy"
    );
}

#[gpui::test]
fn canceling_a_notebook_tab_cancels_its_cell_queries_and_closes_its_review(
    cx: &mut TestAppContext,
) {
    let _autosave = NotebookAutosaveGuard::new();
    let _guard = SessionFileGuard::with(&WorkspaceSession::new());
    let (app, cx) = open_app(cx);
    cx.run_until_parked();
    let (index, nb) = cx.update(|_, cx| {
        app.update(cx, |this, cx| {
            let index = this.new_notebook_tab(crate::notebook::files::new_document(), None, cx);
            (index, this.tabs[index].notebook.clone().unwrap())
        })
    });
    let tab_id = cx.update(|_, cx| app.read(cx).tabs[index].id.clone());
    let entity = nb.entity_id();
    nb.update(cx, |nb, _| nb.set_cell_query(entity, Some("task-7".into())));
    cx.update(|_, cx| {
        app.update(cx, |this, _| {
            this.pending.mutation_review = Some(super::pending_dialogs::PendingMutationReview {
                sql: "UPDATE t SET a = 1".into(),
                tab_id: tab_id.clone(),
                bottom_line: String::new(),
                has_unbounded: false,
                ai_review_required: false,
                production: false,
                ai_explanation: None,
                ai_generation: 0,
                agents: false,
                notebook_cell: Some("cell_1".into()),
                notebook_target: None,
                run_on: None,
                places: Vec::new(),
                debugger: false,
                multi_targets: None,
                redis_wholesale: false,
                skip_flush: false,
                profile_id: None,
            });
        })
    });
    let stopped = cx.update(|_, cx| app.update(cx, |this, cx| this.cancel_tab_query(index, cx)));
    assert!(
        stopped,
        "a notebook tab's cell queries count as its running query"
    );
    assert!(nb.update(cx, |nb, _| nb.take_cell_queries()).is_empty());
    assert!(
        cx.update(|_, cx| app.read(cx).pending.mutation_review.is_none()),
        "a review a stopped cell waited on can no longer be confirmed"
    );
}

/// Records the task ids it is asked to cancel; runs nothing.
#[derive(Default)]
struct CancelRecorder(std::sync::Mutex<Vec<String>>);

#[async_trait::async_trait]
impl sqlly_services::QueryExecutor for CancelRecorder {
    async fn execute(
        &self,
        _profile: &sqlly_core::ConnectionProfile,
        _sql: &str,
        _row_buffer: usize,
    ) -> sqlly_core::StudioResult<sqlly_services::QueryHandle> {
        Err(sqlly_core::StudioError::Other("not used".into()))
    }

    async fn cancel(&self, task_id: &str) -> sqlly_core::StudioResult<()> {
        self.0.lock().unwrap().push(task_id.to_string());
        Ok(())
    }
}

#[gpui::test]
fn stopping_a_notebook_cancels_relay_queries_through_the_relay(cx: &mut TestAppContext) {
    let _autosave = NotebookAutosaveGuard::new();
    let _guard = SessionFileGuard::with(&WorkspaceSession::new());
    let (app, cx) = open_app(cx);
    cx.run_until_parked();
    let (index, nb) = cx.update(|_, cx| {
        app.update(cx, |this, cx| {
            let index = this.new_notebook_tab(crate::notebook::files::new_document(), None, cx);
            (index, this.tabs[index].notebook.clone().unwrap())
        })
    });
    let relay = Arc::new(CancelRecorder::default());
    let mut relay_services = sqlly_services::remote::unavailable_services("relay");
    relay_services.queries = relay.clone();
    let entity = nb.entity_id();
    nb.update(cx, |nb, _| {
        nb.set_cell_query(entity, Some("relay-task".into()));
        nb.route_query("relay-task", relay_services.clone());
        nb.route_analysis("cell_1", relay_services);
    });
    assert!(cx.update(|_, cx| app.update(cx, |this, cx| this.cancel_tab_query(index, cx))));
    let deadline = Instant::now() + Duration::from_secs(5);
    while relay.0.lock().unwrap().is_empty() && Instant::now() < deadline {
        cx.run_until_parked();
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(*relay.0.lock().unwrap(), ["relay-task"]);
    assert!(
        nb.update(cx, |nb, _| nb.take_query_route("relay-task"))
            .is_none(),
        "the route is used once"
    );
}

/// The title bar's bottom edge. On Windows one hairline spans the whole bar
/// (left edge to under the close button), the caption buttons stop on it,
/// and the query card floats one shell gap below it instead of stacking its
/// own top border on the rule. macOS and Linux keep the rule-less bar; there
/// only the bar and caption geometry is checked.
#[gpui::test]
fn title_bar_rule_spans_the_window_and_the_card_clears_it(cx: &mut TestAppContext) {
    let _guard = SessionFileGuard::with(&WorkspaceSession::new());
    let (app, cx) = open_app(cx);
    cx.simulate_resize(gpui::size(gpui::px(1200.0), gpui::px(800.0)));
    cx.update(|_, cx| {
        app.update(cx, |this, cx| {
            this.sidebar_visible = true;
            cx.notify();
        })
    });
    cx.run_until_parked();

    let window_w = cx.update(|window, _| window.viewport_size().width);
    let bar = cx
        .debug_bounds("window-menu-bar")
        .expect("title bar painted");
    assert_eq!(bar.left(), gpui::px(0.0), "bar starts at the window edge");
    assert_eq!(bar.right(), window_w, "bar reaches the window edge");

    let ruled = crate::window_menu_bar::title_bar_has_bottom_rule();
    let rule = if ruled { gpui::px(1.0) } else { gpui::px(0.0) };
    if cfg!(not(target_os = "macos")) {
        let close = cx.debug_bounds("win-close").expect("close button painted");
        assert_eq!(close.right(), window_w, "close button sits on the edge");
        assert_eq!(close.top(), bar.top(), "close button fills the bar");
        assert_eq!(
            close.bottom(),
            bar.bottom() - rule,
            "close button stops exactly on the rule"
        );
    }

    let cards = cx
        .debug_bounds("workbench-cards")
        .expect("workbench cards painted");
    assert_eq!(
        cards.top(),
        bar.bottom(),
        "the workbench starts under the bar"
    );
    let tab = cx.debug_bounds("query-tab-0").expect("query tab painted");
    let gap = gpui::px(crate::pane_divider::PaneDivider::gap_px());
    if ruled {
        assert!(
            tab.top() >= bar.bottom() + gap,
            "card top border must sit a gap below the rule: tab {tab:?}, bar {bar:?}"
        );
    }
}

/// One tab's failed run must not follow the user to another tab: switching
/// tabs drops an error status back to Ready (other statuses stay).
#[gpui::test]
fn switching_tabs_clears_the_previous_tabs_error_status(cx: &mut TestAppContext) {
    let _guard = SessionFileGuard::with(&WorkspaceSession::new());
    let (app, cx) = open_app(cx);
    cx.run_until_parked();
    let (level, message) = cx.update(|_, cx| {
        app.update(cx, |this, cx| {
            this.new_tab(cx, None);
            this.new_tab(cx, None);
            let last = this.tabs.len() - 1;
            this.select_tab(last, cx);
            let failure = String::from("boom");
            this.set_status(super::StatusLevel::Error, failure);
            this.select_tab(last - 1, cx);
            (this.status_level, this.status_message.clone())
        })
    });
    assert_ne!(level, super::StatusLevel::Error);
    assert!(!message.contains("boom"), "{message}");
    let kept = cx.update(|_, cx| {
        app.update(cx, |this, cx| {
            let info = String::from("copied");
            this.set_status(super::StatusLevel::Info, info);
            let last = this.tabs.len() - 1;
            this.select_tab(last, cx);
            this.status_message.clone()
        })
    });
    assert_eq!(kept, "copied", "a non-error status is not cleared");
}

/// A run summary belongs to the tab that ran: a never-run tab shows Ready,
/// and returning to the tab that ran brings its own summary back.
#[gpui::test]
fn run_summary_shows_only_on_the_tab_that_ran(cx: &mut TestAppContext) {
    let _guard = SessionFileGuard::with(&WorkspaceSession::new());
    let (app, cx) = open_app(cx);
    cx.run_until_parked();
    cx.update(|_, cx| {
        app.update(cx, |this, cx| {
            this.new_tab(cx, None);
            let ran = this.active_tab;
            let ran_id = this.tabs[ran].id.clone();
            this.set_run_status(
                &ran_id,
                super::StatusLevel::Success,
                "1 statement · 50 rows · 0.50 s",
            );
            this.new_tab(cx, None);
            let fresh = this.active_tab;
            assert_ne!(fresh, ran);
            let ready = crate::localization::text("shell.status.ready");
            let (message, level) = this.status_line_for_active_tab();
            assert_eq!(message, ready, "a never-run tab shows Ready");
            assert_eq!(level, super::StatusLevel::Info);
            this.select_tab(ran, cx);
            assert_eq!(
                this.status_line_for_active_tab().0,
                "1 statement · 50 rows · 0.50 s"
            );
            // A second tab's own run shows there, and the first keeps its own.
            this.select_tab(fresh, cx);
            let fresh_id = this.tabs[fresh].id.clone();
            this.set_run_status(&fresh_id, super::StatusLevel::Success, "2 rows");
            assert_eq!(this.status_line_for_active_tab().0, "2 rows");
            this.select_tab(ran, cx);
            assert_eq!(
                this.status_line_for_active_tab().0,
                "1 statement · 50 rows · 0.50 s"
            );
            // A window-level status is not a run summary and shows anywhere.
            let info = String::from("copied");
            this.set_status(super::StatusLevel::Info, info);
            this.select_tab(fresh, cx);
            assert_eq!(this.status_line_for_active_tab().0, "copied");
        })
    });
}

/// A failed run stays its tab's status: leaving the tab hides it, coming
/// back shows it again, also after a failure no run owns was cleared by a
/// tab switch.
#[gpui::test]
fn run_failure_survives_leaving_and_returning_to_its_tab(cx: &mut TestAppContext) {
    let _guard = SessionFileGuard::with(&WorkspaceSession::new());
    let (app, cx) = open_app(cx);
    cx.run_until_parked();
    cx.update(|_, cx| {
        app.update(cx, |this, cx| {
            this.new_tab(cx, None);
            let failed = this.active_tab;
            let failed_id = this.tabs[failed].id.clone();
            this.set_run_status(&failed_id, super::StatusLevel::Error, "syntax error");
            this.new_tab(cx, None);
            let other = this.active_tab;
            let ready = crate::localization::text("shell.status.ready");
            assert_eq!(this.status_line_for_active_tab().0, ready);
            this.select_tab(failed, cx);
            let (message, level) = this.status_line_for_active_tab();
            assert_eq!(message, "syntax error");
            assert_eq!(level, super::StatusLevel::Error);
            let export_failed = String::from("export failed");
            this.set_status(super::StatusLevel::Error, export_failed.clone());
            this.select_tab(other, cx);
            assert_ne!(this.status_line_for_active_tab().0, export_failed);
            this.set_run_status(&failed_id, super::StatusLevel::Error, "syntax error");
            this.select_tab(other, cx);
            this.select_tab(failed, cx);
            let (message, level) = this.status_line_for_active_tab();
            assert_eq!(message, "syntax error");
            assert_eq!(level, super::StatusLevel::Error);
        })
    });
}

/// Changing HOME or APPDATA does not move this folder on Windows, so a test that opens the tab
/// would list, and could write to, the reviews of whoever runs it.
#[test]
fn tests_never_open_the_real_review_library() {
    let real = dirs::data_local_dir().expect("a profile");
    if let Some(store) = super::access_review::review_library() {
        assert!(!store.root().starts_with(real));
    }
}

/// A connection store of the test's own, in place of the one of whoever runs it.
fn own_store() -> (tempfile::TempDir, crate::connection::TestStoreGuard) {
    let dir = tempfile::tempdir().expect("a folder");
    let store = crate::connection::ConnectionStore::from_path(dir.path().join("connections.json"));
    (dir, crate::connection::TestStoreGuard::with(store))
}

/// A review reads the servers picked in it, not the active connection, so the status bar must not
/// name that one. Back on the query tab it returns.
#[gpui::test]
fn an_access_review_shows_no_connection_in_the_status_bar(cx: &mut TestAppContext) {
    let _store = own_store();
    let _guard = SessionFileGuard::with(&WorkspaceSession::new());
    let (app, cx) = open_app(cx);
    cx.update(|window, cx| {
        app.update(cx, |this, cx| {
            this.new_tab(cx, Some("select 1".into()));
            let query_tab = this.active_tab;
            let profile = silent_profile(1);
            let id = profile.id;
            this.active_profile = Some(profile);
            assert_eq!(this.status_bar_profile().map(|p| p.id), Some(id));
            this.open_access_review_tab(None, window, cx);
            assert!(this.tabs[this.active_tab].access_review.is_some());
            assert_eq!(this.active_profile.as_ref().map(|p| p.id), Some(id));
            assert!(this.status_bar_profile().is_none());
            assert!(this.tabs[this.active_tab].is_unbound_tool());
            assert!(!this.tabs[query_tab].is_unbound_tool());
            this.select_tab(query_tab, cx);
            assert_eq!(this.status_bar_profile().map(|p| p.id), Some(id));
        });
    });
}

/// An open simulator keeps reading its own database, so another one needs a tab of its own.
#[gpui::test]
fn the_security_simulator_opens_one_tab_per_database(cx: &mut TestAppContext) {
    let _store = own_store();
    let _guard = SessionFileGuard::with(&WorkspaceSession::new());
    let (app, cx) = open_app(cx);
    cx.update(|window, cx| {
        app.update(cx, |this, cx| {
            let on = |database: &str| {
                let mut profile = silent_profile(1);
                profile.id = sqlly_core::ConnectionId(uuid::Uuid::from_u128(7));
                profile.database = Some(database.to_string());
                Some(profile)
            };
            this.open_security_simulator_tab(on("sales"), None, window, cx);
            let sales = this.active_tab;
            let first = this.tabs[sales].security_simulator.clone();

            // Another part of the app may move the tab's own target. What the simulator reads counts.
            if let Some(target) = &mut this.tabs[sales].connection_target {
                target.database = Some("hr".to_string());
            }
            this.open_security_simulator_tab(on("hr"), None, window, cx);
            let hr = this.active_tab;
            assert_ne!(hr, sales);
            let reads = |tab: usize, this: &AppView, cx: &gpui::App| {
                let view = this.tabs[tab]
                    .security_simulator
                    .as_ref()
                    .expect("simulator");
                view.read(cx).profile().and_then(|p| p.database.clone())
            };
            assert_eq!(reads(hr, this, cx).as_deref(), Some("hr"));
            assert_eq!(reads(sales, this, cx).as_deref(), Some("sales"));
            assert_eq!(
                this.tabs[sales].security_simulator, first,
                "nothing is lost"
            );

            let tabs = this.tabs.len();
            this.open_security_simulator_tab(on("sales"), None, window, cx);
            assert_eq!((this.active_tab, this.tabs.len()), (sales, tabs));

            for view in this
                .tabs
                .iter()
                .filter_map(|t| t.security_simulator.clone())
            {
                view.update(cx, |v, _| v.cancel_background_work());
            }
        });
    });
}

/// The open simulator shows the server the connection led to before it was edited.
#[gpui::test]
fn the_security_simulator_opens_a_new_tab_for_an_edited_connection(cx: &mut TestAppContext) {
    let _store = own_store();
    let _guard = SessionFileGuard::with(&WorkspaceSession::new());
    let (app, cx) = open_app(cx);
    cx.update(|window, cx| {
        app.update(cx, |this, cx| {
            let before = silent_profile(1);
            let mut port = before.clone();
            port.port = 2;
            let mut login = before.clone();
            if let sqlly_core::AuthenticationType::SqlLogin { username, .. } =
                &mut login.authentication
            {
                *username = "auditor".to_string();
            }
            let mut renamed = before.clone();
            renamed.name = "Another name".to_string();

            this.open_security_simulator_tab(Some(before), None, window, cx);
            let first = this.active_tab;
            for edited in [port, login] {
                let tabs = this.tabs.len();
                this.open_security_simulator_tab(Some(edited), None, window, cx);
                assert_eq!((this.active_tab, this.tabs.len()), (tabs, tabs + 1));
            }
            let tabs = this.tabs.len();
            this.open_security_simulator_tab(Some(renamed), None, window, cx);
            assert_eq!((this.active_tab, this.tabs.len()), (first, tabs));

            for view in this
                .tabs
                .iter()
                .filter_map(|t| t.security_simulator.clone())
            {
                view.update(cx, |v, _| v.cancel_background_work());
            }
        });
    });
}

/// The review is in a tab behind another one, in a window behind this one.
#[gpui::test]
fn opening_a_review_brings_the_window_that_has_it_forward(cx: &mut TestAppContext) {
    let _store = own_store();
    let _guard = SessionFileGuard::with(&WorkspaceSession::new());
    let review: sqlly_services::access_review::AccessReview =
        serde_json::from_value(serde_json::json!({
            "format": "sqlly-access-review",
            "format_version": sqlly_services::access_review::REVIEW_VERSION,
            "id": uuid::Uuid::new_v4().to_string(), "name": "Q4",
            "started_at_utc": "", "finished_at_utc": "", "tool_version": "t",
            "servers": [], "scopes": [], "items": [], "effective": [], "groups": [],
            "warnings": [], "queries": [], "content_sha256": "",
        }))
        .expect("review shape");
    let id = review.id.clone();
    let mut other = cx.clone();
    let (first_app, first) = open_app(cx);
    let (second_app, second) = open_app(&mut other);
    let review_tab = first.update(|window, cx| {
        first_app.update(cx, |this, cx| {
            this.open_access_review_tab(None, window, cx);
            let review_tab = this.active_tab;
            let view = this.tabs[review_tab].access_review.clone().expect("tab");
            view.update(cx, |v, cx| v.show_for_test(review, cx));
            this.new_tab(cx, Some("select 1".into()));
            assert_ne!(this.active_tab, review_tab);
            review_tab
        })
    });
    second.update(|window, cx| {
        window.activate_window();
        second_app.update(cx, |this, cx| {
            this.open_access_review_tab(None, window, cx);
            let view = this.tabs[this.active_tab].access_review.clone();
            view.expect("tab").update(cx, |v, cx| v.open_saved(id, cx));
        });
    });
    second.run_until_parked();
    first.update(|window, cx| {
        assert_eq!(first_app.read(cx).active_tab, review_tab);
        assert!(window.is_window_active());
    });
}

/// Behind a tunnel, `localhost:1433` is another server than it is without one.
#[gpui::test]
fn a_review_never_connects_without_its_tunnel(cx: &mut TestAppContext) {
    let _store = own_store();
    let (port, dialed) = silent_server(Duration::from_secs(2));
    let mut profile = silent_profile(port);
    profile.tunnel_profile = Some(uuid::Uuid::new_v4());
    let id = profile.id.0;
    crate::connection::ConnectionStore::global().add_provisioned(vec![profile]);
    let _guard = SessionFileGuard::with(&WorkspaceSession::new());
    let (app, cx) = open_app(cx);
    cx.update(|window, cx| {
        app.update(cx, |this, cx| {
            this.open_access_review_tab(Some(id), window, cx);
            let view = this.tabs[this.active_tab]
                .access_review
                .clone()
                .expect("review tab");
            view.update(cx, |v, cx| v.start_named("Q4", window, cx));
        });
    });
    cx.run_until_parked();
    std::thread::sleep(Duration::from_millis(500));
    cx.run_until_parked();
    assert_eq!(
        dialed.load(Ordering::SeqCst),
        0,
        "the review dialed the address without the tunnel"
    );
}

/// The tab keeps a list of connections; one edited since then is read where it is now.
#[gpui::test]
fn a_review_reads_a_connection_as_it_is_saved_now(cx: &mut TestAppContext) {
    let _store = own_store();
    let (old_port, old) = silent_server(Duration::ZERO);
    let (new_port, new) = silent_server(Duration::ZERO);
    let mut profile = silent_profile(old_port);
    let id = profile.id.0;
    let store = crate::connection::ConnectionStore::global();
    store.add_provisioned(vec![profile.clone()]);
    let _guard = SessionFileGuard::with(&WorkspaceSession::new());
    let (app, cx) = open_app(cx);
    let view = cx.update(|window, cx| {
        app.update(cx, |this, cx| {
            this.open_access_review_tab(Some(id), window, cx);
            this.tabs[this.active_tab].access_review.clone()
        })
    });
    let view = view.expect("review tab");
    profile.port = new_port;
    store.update(id, profile);
    cx.update(|window, cx| view.update(cx, |v, cx| v.start_named("Q4", window, cx)));
    let give_up = Instant::now() + Duration::from_secs(10);
    while new.load(Ordering::SeqCst) == 0 && Instant::now() < give_up {
        cx.run_until_parked();
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(new.load(Ordering::SeqCst) > 0, "the saved address");
    assert_eq!(old.load(Ordering::SeqCst), 0, "the address before the edit");
}

/// What the session file on disk holds for the first tab.
fn first_tab_on_disk() -> Option<String> {
    let path = crate::workspace_session::session_file();
    let session: WorkspaceSession =
        serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
    session.tabs.first()?.content.clone()
}

fn type_into_first_tab(app: &gpui::Entity<AppView>, text: &str, cx: &mut gpui::VisualTestContext) {
    let text = text.to_string();
    cx.update(|_, cx| {
        let editor = app.read(cx).tabs[0].editor.clone();
        editor.update(cx, |editor, cx| editor.set_text(text, cx));
    });
}

fn session_of_one_tab() -> WorkspaceSession {
    WorkspaceSession {
        tabs: vec![TabState {
            content: Some("SELECT 'old'".into()),
            ..tab("Scratch")
        }],
        ..WorkspaceSession::new()
    }
}

// The system's log-out and shutdown end the app without `handle_quit`, and a
// save left on a background thread dies with the process: quitting itself has
// to write the last edits, also while an earlier write is still busy.
#[gpui::test]
fn quitting_waits_for_the_last_edits_to_be_saved(cx: &mut TestAppContext) {
    let _file = SessionFileGuard::with(&session_of_one_tab());
    let (app, cx) = open_app(cx);
    type_into_first_tab(&app, "SELECT 'queued'", cx);
    cx.update(|_, cx| app.update(cx, |this, cx| this.save_workspace_session(cx)));
    type_into_first_tab(&app, "SELECT 'last'", cx);

    let (locked, is_locked) = std::sync::mpsc::channel();
    let slow = std::thread::spawn(move || {
        AppView::hold_session_writes(Duration::from_millis(300), || locked.send(()).unwrap())
    });
    is_locked.recv().unwrap();
    cx.cx.update(|cx| cx.shutdown());
    assert_eq!(first_tab_on_disk().as_deref(), Some("SELECT 'last'"));
    slow.join().unwrap();

    // The save queued before must not put the older text back.
    cx.run_until_parked();
    assert_eq!(first_tab_on_disk().as_deref(), Some("SELECT 'last'"));
}

/// It can hold rows the leak check has not looked at yet.
#[gpui::test]
fn quitting_deletes_a_masked_copy_script_that_is_not_finished(cx: &mut TestAppContext) {
    use sqlly_services::masked_copy::{
        ColumnRule, CopyCancel, CopyEvent, CopyRequest, CopyTarget, MaskKey, MaskKind, RowMode,
        inspect, run_copy, suggest,
    };
    if crate::fs_safe::passed_in_a_process_of_its_own() {
        return;
    }
    let _file = SessionFileGuard::with(&session_of_one_tab());
    let (_app, cx) = open_app(cx);
    let folder = tempfile::tempdir().expect("tempdir");
    let database = folder.path().join("source.db");
    rusqlite::Connection::open(&database)
        .and_then(|source| {
            source.execute_batch(
                "CREATE TABLE notes (id INTEGER PRIMARY KEY, note TEXT);
                 INSERT INTO notes WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n
                 WHERE i < 200000) SELECT i, 'a note' FROM n;",
            )
        })
        .expect("source");
    let scripts = folder.path().join("scripts");
    std::fs::create_dir(&scripts).expect("folder");
    let files = || {
        std::fs::read_dir(&scripts)
            .expect("list")
            .map(|entry| entry.expect("entry").file_name())
            .collect::<Vec<_>>()
    };

    let mut profile = sqlly_core::ConnectionProfile::sql_login(
        "source",
        database.to_string_lossy(),
        "",
        sqlly_core::SecretRef {
            provider: sqlly_core::SecretProvider::InMemory,
            key: String::new(),
        },
    );
    profile.database_type = sqlly_core::DatabaseType::Sqlite;
    let path = scripts.join("copy.sql");
    let (events, mut seen) = tokio::sync::mpsc::unbounded_channel();
    let copy = std::thread::spawn(move || {
        let work = async move {
            let cancel = CopyCancel::default();
            let schema = inspect(&profile, &cancel).await.expect("inspect").schema;
            let mut plan = suggest::new_plan(&schema);
            for table in plan.tables.values_mut() {
                table.rows = RowMode::All;
                for column in ["id", "note"] {
                    let keep = ColumnRule::new(MaskKind::Keep);
                    table.columns.insert(column.into(), keep);
                }
            }
            let request = CopyRequest {
                source: profile,
                plan,
                key: MaskKey::new("a secret for this test").expect("key"),
                target: CopyTarget::Script {
                    path,
                    overwrite: false,
                },
                create_structure: true,
                replace_rows: false,
                undo_on_leak: true,
            };
            let services = sqlly_services::Services::new();
            run_copy(&services, &request, &cancel, &events).await
        };
        tokio::runtime::Runtime::new()
            .expect("runtime")
            .block_on(work)
    });
    while !matches!(seen.blocking_recv(), Some(CopyEvent::Writing { .. })) {
        assert!(!copy.is_finished(), "{:?}", copy.join());
    }
    assert_eq!(files().len(), 1, "the unfinished script");
    cx.cx.update(|cx| cx.shutdown());
    assert!(files().is_empty(), "{:?}", files());
    copy.join().expect("copy").expect_err("the app is gone");
    assert!(files().is_empty(), "{:?}", files());
}

#[gpui::test]
fn a_save_that_hangs_does_not_keep_the_app_open(cx: &mut TestAppContext) {
    let _file = SessionFileGuard::with(&session_of_one_tab());
    let (app, cx) = open_app(cx);
    let (locked, is_locked) = std::sync::mpsc::channel();
    let slow = std::thread::spawn(move || {
        AppView::hold_session_writes(Duration::from_millis(600), || locked.send(()).unwrap())
    });
    is_locked.recv().unwrap();
    let began = Instant::now();
    let saved = cx.update(|_, cx| {
        app.update(cx, |this, cx| {
            this.save_workspace_session_by(Instant::now() + Duration::from_millis(50), cx)
        })
    });
    assert!(!saved);
    assert!(began.elapsed() < Duration::from_millis(500));
    slow.join().unwrap();
}

#[gpui::test]
fn closing_the_last_window_saves_its_edits(cx: &mut TestAppContext) {
    let _file = SessionFileGuard::with(&session_of_one_tab());
    let (app, cx) = open_app(cx);
    type_into_first_tab(&app, "SELECT 'closed'", cx);
    assert!(cx.simulate_close());
    assert_eq!(first_tab_on_disk().as_deref(), Some("SELECT 'closed'"));
}

#[gpui::test]
fn quitting_after_delete_all_data_leaves_no_session_behind(cx: &mut TestAppContext) {
    let _file = SessionFileGuard::with(&session_of_one_tab());
    let (_app, cx) = open_app(cx);
    cx.run_until_parked();
    std::fs::remove_file(crate::workspace_session::session_file()).unwrap();
    cx.cx.update(|cx| {
        AppView::never_save_the_session_again(cx);
        cx.shutdown();
    });
    assert!(!crate::workspace_session::session_file().exists());
}

// Closing one window after the other is how many people quit. The window that
// goes last used to write only its own tabs over the session.
#[gpui::test]
fn windows_closed_in_turn_all_leave_their_tabs(cx: &mut TestAppContext) {
    let _file = SessionFileGuard::with(&session_of_one_tab());
    let mut second = cx.clone();
    let (first_app, first) = open_app(cx);
    let (second_app, second) = open_app(&mut second);
    type_into_first_tab(&first_app, "SELECT 'first window'", first);
    type_into_first_tab(&second_app, "SELECT 'second window'", second);

    for window in [first, second] {
        assert!(window.simulate_close());
        window.update(|window, _| window.remove_window());
    }
    let session = crate::workspace_session::load_session(&crate::workspace_session::session_file());
    let mut texts: Vec<_> = session.tabs.into_iter().filter_map(|t| t.content).collect();
    texts.sort();
    assert_eq!(texts, ["SELECT 'first window'", "SELECT 'second window'"]);
}

// A last write held up by the disk, finishing after the user opened a new
// window and that one saved.
#[gpui::test]
fn a_late_last_save_does_not_replace_a_newer_one(cx: &mut TestAppContext) {
    let _file = SessionFileGuard::with(&session_of_one_tab());
    let (app, cx) = open_app(cx);
    type_into_first_tab(&app, "SELECT 'late'", cx);
    let late = cx.update(|_, cx| app.update(cx, |this, cx| this.session_write(true, cx)));
    type_into_first_tab(&app, "SELECT 'newer'", cx);
    let newer = cx.update(|_, cx| app.update(cx, |this, cx| this.session_write(true, cx)));
    newer();
    late();
    assert_eq!(first_tab_on_disk().as_deref(), Some("SELECT 'newer'"));
}

/// How the user leaves two windows that show the same notebook.
#[derive(Clone, Copy, Debug)]
enum Leaving {
    Quit,
    QuitFromTheFirst,
    ClosingInTurn,
}

/// Opens `notebook` in two windows (what New Window does), makes the given
/// edits in the first and the second, and leaves.
fn leave_two_windows_on(
    notebook: TabState,
    file_autosave: bool,
    edits: [Option<&str>; 2],
    leaving: Leaving,
    cx: &mut TestAppContext,
) {
    let mut session = WorkspaceSession::new();
    session.tabs = vec![notebook];
    let _file = SessionFileGuard::with(&session);
    let mut other = cx.clone();
    let (first_app, first) = open_app(cx);
    let (second_app, second) = open_app(&mut other);
    first.run_until_parked();
    for (app, window, edit) in [
        (&first_app, &mut *first, edits[0]),
        (&second_app, &mut *second, edits[1]),
    ] {
        window.update(|_, cx| {
            let nb = app.read(cx).tabs[0].notebook.clone().expect("a notebook");
            nb.update(cx, |nb, cx| {
                nb.set_autosave_files(file_autosave, cx);
                if let Some(edit) = edit {
                    let cell = nb.model().cells[0].id.clone();
                    nb.doc_mut_for_test().set_source(&cell, edit);
                    nb.mark_dirty_for_test(cx);
                }
            });
        });
    }
    match leaving {
        Leaving::Quit => first.cx.update(|cx| cx.shutdown()),
        Leaving::QuitFromTheFirst => {
            first.update(|window, _| window.activate_window());
            first.cx.update(|cx| cx.shutdown());
        }
        Leaving::ClosingInTurn => {
            for window in [first, second] {
                assert!(window.simulate_close());
                window.update(|window, _| window.remove_window());
            }
        }
    }
}

#[gpui::test]
fn an_untouched_second_window_keeps_an_unsaved_notebooks_new_text(cx: &mut TestAppContext) {
    for leaving in [Leaving::Quit, Leaving::ClosingInTurn] {
        let _autosave = NotebookAutosaveGuard::new();
        let mut cx = TestAppContext::build(cx.dispatcher.clone(), None);
        let mut model = crate::notebook::files::new_document();
        model.cells[0].source = "SELECT 'old'".into();
        crate::notebook::trust::record_created(&model, None);
        crate::notebook::autosave::write_recovery(&model).unwrap();
        let notebook = TabState {
            notebook_id: Some(model.notebook_id.clone()),
            ..tab("Draft")
        };
        leave_two_windows_on(
            notebook,
            false,
            [Some("SELECT 'new'"), None],
            leaving,
            &mut cx,
        );
        let copy = crate::notebook::autosave::load_recovery(&model.notebook_id).unwrap();
        assert_eq!(copy.cells[0].source, "SELECT 'new'", "{leaving:?}");
    }
}

/// A notebook file on disk and the tab that shows it.
fn notebook_file(dir: &std::path::Path) -> (String, String, TabState) {
    let path = dir.join("report.sqllynb");
    let mut model = crate::notebook::files::new_document();
    model.cells[0].source = "SELECT 'old'".into();
    std::fs::write(&path, model.to_canonical_json()).unwrap();
    let path = path.to_string_lossy().to_string();
    let notebook = TabState {
        notebook_path: Some(path.clone()),
        notebook_id: Some(model.notebook_id.clone()),
        ..tab("Report")
    };
    (path, model.notebook_id, notebook)
}

#[gpui::test]
fn an_untouched_second_window_keeps_a_notebook_files_unsaved_changes(cx: &mut TestAppContext) {
    for leaving in [Leaving::Quit, Leaving::ClosingInTurn] {
        let _autosave = NotebookAutosaveGuard::new();
        let mut cx = TestAppContext::build(cx.dispatcher.clone(), None);
        let dir = tempfile::tempdir().unwrap();
        let (path, id, notebook) = notebook_file(dir.path());
        leave_two_windows_on(
            notebook,
            false,
            [Some("SELECT 'new'"), None],
            leaving,
            &mut cx,
        );
        assert!(std::fs::read_to_string(&path).unwrap().contains("'old'"));
        match crate::notebook::autosave::file_recovery(&id, &path) {
            crate::notebook::autosave::FileRecovery::Newer(doc) => {
                assert_eq!(doc.cells[0].source, "SELECT 'new'", "{leaving:?}")
            }
            other => panic!("{leaving:?}: expected the unsaved changes, got {other:?}"),
        }
    }
}

// Only one window can win the file; the other's changes stay in the copy.
#[gpui::test]
fn changes_in_two_windows_both_survive_file_autosave(cx: &mut TestAppContext) {
    for leaving in [Leaving::Quit, Leaving::ClosingInTurn] {
        let _autosave = NotebookAutosaveGuard::new();
        let mut cx = TestAppContext::build(cx.dispatcher.clone(), None);
        let dir = tempfile::tempdir().unwrap();
        let (path, id, notebook) = notebook_file(dir.path());
        let edits = [Some("SELECT 'first window'"), Some("SELECT 'the second'")];
        leave_two_windows_on(notebook, true, edits, leaving, &mut cx);
        let file = std::fs::read_to_string(&path).unwrap();
        let copy = match crate::notebook::autosave::file_recovery(&id, &path) {
            crate::notebook::autosave::FileRecovery::Newer(doc) => doc.cells[0].source.clone(),
            other => panic!("{leaving:?}: expected a copy, got {other:?}"),
        };
        for text in ["first window", "the second"] {
            assert!(
                file.contains(text) != copy.contains(text),
                "{leaving:?}: {text} must be in the file or the copy; copy: {copy}"
            );
        }
    }
}

#[gpui::test]
fn the_front_windows_changes_to_a_notebook_file_win(cx: &mut TestAppContext) {
    let _autosave = NotebookAutosaveGuard::new();
    let dir = tempfile::tempdir().unwrap();
    let (path, id, notebook) = notebook_file(dir.path());
    let edits = [Some("SELECT 'in front'"), Some("SELECT 'behind'")];
    leave_two_windows_on(notebook, false, edits, Leaving::QuitFromTheFirst, cx);
    match crate::notebook::autosave::file_recovery(&id, &path) {
        crate::notebook::autosave::FileRecovery::Newer(doc) => {
            assert_eq!(doc.cells[0].source, "SELECT 'in front'")
        }
        other => panic!("expected the unsaved changes, got {other:?}"),
    }
}

// Closing a changed notebook without saving discards the changes, also those
// an earlier quit kept; closing an unchanged one says nothing about them.
#[gpui::test]
fn closing_a_notebook_file_discards_only_its_own_changes(cx: &mut TestAppContext) {
    for changed in [false, true] {
        let _autosave = NotebookAutosaveGuard::new();
        let mut cx = TestAppContext::build(cx.dispatcher.clone(), None);
        let dir = tempfile::tempdir().unwrap();
        let (path, id, notebook) = notebook_file(dir.path());
        let mut session = WorkspaceSession::new();
        session.tabs = vec![notebook];
        let _file = SessionFileGuard::with(&session);
        let (app, cx) = open_app(&mut cx);
        cx.run_until_parked();
        let nb = cx.update(|_, cx| app.read(cx).tabs[0].notebook.clone().unwrap());
        let mut copy = nb.read_with(cx, |nb, _| nb.model().clone());
        copy.cells[0].source = "SELECT 'kept'".into();
        crate::notebook::autosave::write_file_recovery(&copy).unwrap();
        if changed {
            nb.update(cx, |nb, cx| nb.mark_dirty_for_test(cx));
        }
        cx.update(|_, cx| app.update(cx, |this, cx| this.close_tab_impl(0, cx)));
        let left = crate::notebook::autosave::file_recovery(&id, &path);
        assert_eq!(
            left != crate::notebook::autosave::FileRecovery::None,
            !changed,
            "{left:?}"
        );
    }
}

/// The app binds Escape for the whole window; the rest still gets it.
#[gpui::test]
fn escape_reaches_whatever_has_the_keyboard(cx: &mut TestAppContext) {
    let (app, cx) = open_app(cx);
    cx.update(|_, cx| cx.bind_keys(super::tab_switcher::escape_key_bindings()));
    let tree = app.read_with(cx, |app, cx| app.sidebar.read(cx).tree_for_test());
    let profile = sqlly_core::ConnectionProfile::sql_login(
        "made up",
        "localhost",
        "u",
        sqlly_core::SecretRef {
            provider: sqlly_core::SecretProvider::InMemory,
            key: "k".into(),
        },
    );
    cx.update(|window, cx| {
        tree.update(cx, |tree, cx| {
            tree.set_connections(vec![profile], cx);
            tree.focus(window, cx);
        });
    });
    cx.run_until_parked();
    let selected = |cx: &gpui::VisualTestContext| {
        tree.read_with(cx, |tree, _| {
            tree.explorer_action_context_for_selection().is_some()
        })
    };
    cx.simulate_keystrokes("down");
    assert!(selected(cx), "the tree has the keyboard");
    cx.simulate_keystrokes("escape");
    assert!(!selected(cx), "Escape takes the selection back");

    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            app.handle_toggle_command_palette(&super::ToggleCommandPalette, window, cx)
        });
    });
    cx.run_until_parked();
    let open = |cx: &gpui::VisualTestContext| {
        app.read_with(cx, |app, _| app.overlays.command_palette.is_some())
    };
    assert!(open(cx));
    cx.simulate_keystrokes("escape");
    assert!(!open(cx), "Escape closes the command palette");
}
