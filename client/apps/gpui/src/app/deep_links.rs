//! `sqlly://` deep links, local database file/directory opens, and second-instance hand-off.

use std::path::Path;
use std::sync::Mutex;

use sqlly_core::{
    ConnectionProfile, DatabaseType, DeepLink, describe_deep_link, file_connection_name,
    file_database_engine, parse_deep_link,
};
use sqlly_services::open_requests;

use super::*;
use crate::connection::ConnectionStore;
use crate::deep_link_sheet::{DeepLinkSheet, DeepLinkSheetEvent, DeepLinkSheetModel};

/// Take over the database that a link, a file or an agent's stored request
/// names. A connection to a file stays on that file. The error is for the
/// person at the screen.
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn use_database_from_outside(
    profile: &mut ConnectionProfile,
    database: Option<String>,
) -> Result<(), String> {
    if let Some(database) = database.filter(|name| !name.trim().is_empty()) {
        let chosen = sqlly_services::mcp::agent_database::chosen(profile, &database)
            .map_err(|_| crate::localization::text("shell.deep_links.other_file"))?;
        profile.database = Some(chosen);
    }
    Ok(())
}

static PENDING_OPEN_URLS: Mutex<Vec<String>> = Mutex::new(Vec::new());

pub(crate) fn queue_open_url(url: String) {
    if let Ok(mut pending) = PENDING_OPEN_URLS.lock() {
        pending.push(url);
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn prepare_startup_arg(arg: &str) -> String {
    if arg.starts_with("sqlly://")
        || arg.starts_with("file://")
        || sqlly_core::connect_url::is_raw_connection_uri(arg)
    {
        return arg.to_string();
    }
    let path = Path::new(arg);
    if file_database_engine(path).is_some()
        && path.is_relative()
        && let Ok(cwd) = std::env::current_dir()
    {
        return cwd.join(path).to_string_lossy().to_string();
    }
    arg.to_string()
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn deep_link_candidate(arg: &str) -> bool {
    arg.starts_with("sqlly://")
        || arg.starts_with("file://")
        || sqlly_core::connect_url::is_raw_connection_uri(arg)
        || sqlly_services::kusto_link::parse(arg).is_some()
        || file_database_engine(Path::new(arg)).is_some()
}

/// What a second instance writes into the open-request hand-off for the
/// running one: a raw connection URL loses its password first (the running
/// instance asks for it), so the password never touches disk.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn hand_off_form(raw: &str) -> String {
    if sqlly_core::connect_url::is_raw_connection_uri(raw) {
        sqlly_core::connect_url::redact_connection_uri(raw)
    } else {
        raw.to_string()
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub(super) fn drain_startup_deep_links() -> Vec<String> {
    STARTUP_DEEP_LINKS
        .lock()
        .ok()
        .and_then(|mut links| links.take())
        .unwrap_or_default()
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) static STARTUP_DEEP_LINKS: Mutex<Option<Vec<String>>> = Mutex::new(None);

impl AppView {
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn poll_open_requests(&mut self, cx: &mut Context<Self>) {
        let _ = open_requests::touch_instance_marker();
        let pending_urls = PENDING_OPEN_URLS
            .lock()
            .ok()
            .map(|mut urls| std::mem::take(&mut *urls))
            .unwrap_or_default();
        for raw in pending_urls {
            self.handle_deep_link_raw(raw, cx);
        }
        let Ok(requests) = open_requests::take_requests(chrono::Utc::now()) else {
            return;
        };
        for request in requests {
            if let Ok(link) = parse_deep_link(&request.raw) {
                tracing::debug!(action = %describe_deep_link(&link), "open request received");
            }
            self.handle_deep_link_raw(request.raw, cx);
        }
    }

    #[cfg(target_arch = "wasm32")]
    pub(super) fn poll_open_requests(&mut self, _cx: &mut Context<Self>) {}

    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn handle_startup_deep_links(&mut self, cx: &mut Context<Self>) {
        for raw in drain_startup_deep_links() {
            self.handle_deep_link_raw(raw, cx);
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn handle_deep_link_raw(&mut self, raw: String, cx: &mut Context<Self>) {
        if self.offer_kusto_link(&raw, cx) {
            return;
        }
        let link = match parse_deep_link(&raw) {
            Ok(link) => link,
            Err(error) => {
                self.report_deep_link_open_failed(error, cx);
                return;
            }
        };
        tracing::debug!(action = %describe_deep_link(&link), "deep link offered");
        let connection_found = match &link {
            DeepLink::Open { connection, .. } | DeepLink::Query { connection, .. } => {
                self.find_connection_by_name(connection).is_some()
            }
            DeepLink::OpenDatabaseFile { path, engine } => {
                self.find_file_profile(path, *engine).is_some()
            }
            DeepLink::NewConnection { .. } | DeepLink::Fabric { .. } => true,
            DeepLink::ConnectUrl { parsed } => {
                let profiles = ConnectionStore::global().list();
                let matched = if parsed.engine.is_lance() {
                    saved_file_profile(profiles, Path::new(&parsed.server), parsed.engine)
                        .map(|profile| profile.name)
                } else {
                    sqlly_core::connect_url::find_matching_profile(parsed, &profiles)
                        .map(|profile| profile.name.clone())
                };
                let model = DeepLinkSheetModel::new_connect_url(link.clone(), matched);
                self.show_deep_link_sheet(model, cx);
                return;
            }
        };
        let mut model = DeepLinkSheetModel::new(link, connection_found);
        if let DeepLink::OpenDatabaseFile { path, engine } = &model.link
            && engine.is_lance()
        {
            crate::sandbox_access::remember(path);
        }
        if let DeepLink::OpenDatabaseFile { path, engine } = &model.link
            && !path.exists()
        {
            model.error = Some(format!(
                "{} file not found: {}",
                engine.display_name(),
                path.to_string_lossy()
            ));
        }
        self.show_deep_link_sheet(model, cx);
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn show_deep_link_sheet(&mut self, model: DeepLinkSheetModel, cx: &mut Context<Self>) {
        let sheet = cx.new(|cx| DeepLinkSheet::new(model, cx));
        cx.subscribe(&sheet, |this, _sheet, event, cx| match event {
            DeepLinkSheetEvent::Cancelled => {
                this.overlays.deep_link_sheet = None;
                cx.notify();
            }
            DeepLinkSheetEvent::Confirmed(link) => {
                this.overlays.deep_link_sheet = None;
                this.confirm_deep_link((**link).clone(), cx);
            }
        })
        .detach();
        self.overlays.deep_link_sheet = Some(sheet);
        cx.notify();
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn find_connection_by_name(&self, name: &str) -> Option<ConnectionProfile> {
        ConnectionStore::global()
            .list()
            .into_iter()
            .find(|profile| profile.name.eq_ignore_ascii_case(name))
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn report_deep_link_open_failed(&mut self, error: impl ToString, cx: &mut Context<Self>) {
        let error = error.to_string();
        self.set_status(
            StatusLevel::Error,
            crate::localization::format("shell.deep_links.open_failed", &[("error", &error)]),
        );
        cx.notify();
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn find_file_profile(&self, path: &Path, engine: DatabaseType) -> Option<ConnectionProfile> {
        saved_file_profile(ConnectionStore::global().list(), path, engine)
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn confirm_deep_link(&mut self, link: DeepLink, cx: &mut Context<Self>) {
        match link {
            DeepLink::Open {
                connection,
                database,
                table,
            } => {
                let Some(mut profile) = self.find_connection_by_name(&connection) else {
                    return;
                };
                if let Err(error) = use_database_from_outside(&mut profile, database) {
                    self.report_deep_link_open_failed(error, cx);
                    return;
                }
                let this_tab = super::connection::ConnectionFor::ThisTab;
                self.connect_profile_for(this_tab, profile.clone(), cx, move |app, cx| {
                    if let Some(table) = table {
                        let (schema, name) = split_table_ref(&table);
                        app.sidebar.update(cx, |sidebar, cx| {
                            sidebar.reveal_object(Some(profile.id.0), schema.as_deref(), name, cx);
                        });
                    }
                });
            }
            DeepLink::Query {
                connection,
                database,
                sql,
            } => {
                let Some(mut profile) = self.find_connection_by_name(&connection) else {
                    return;
                };
                if let Err(error) = use_database_from_outside(&mut profile, database) {
                    self.report_deep_link_open_failed(error, cx);
                    return;
                }
                let needs_connect = self.active_profile.as_ref().map(|p| p.id) != Some(profile.id);
                let run = move |app: &mut Self, cx: &mut Context<Self>| {
                    app.new_tab(cx, Some(sql));
                    app.set_status(
                        StatusLevel::Info,
                        crate::localization::text("shell.deep_links.query_opened"),
                    );
                    cx.notify();
                };
                if needs_connect {
                    self.connect_profile_then(profile, cx, run);
                } else {
                    run(self, cx);
                }
            }
            DeepLink::NewConnection { parsed } => {
                let app_view = cx.entity();
                cx.defer(move |app| {
                    let Some(win) = app.active_window() else {
                        return;
                    };
                    let _ = win.update(app, |_root, window, app| {
                        app_view.update(app, |this, cx| {
                            this.open_new_connection_editor(window, cx);
                            if let Some(editor) = this.overlays.connection_editor.clone() {
                                editor.update(cx, |editor, cx| {
                                    editor.prefill_from_parsed(*parsed, window, cx);
                                });
                            }
                        });
                    });
                });
            }
            DeepLink::ConnectUrl { parsed } => self.connect_from_url(*parsed, cx),
            DeepLink::Fabric { workspace, item } => {
                self.open_fabric_link(workspace, item, cx);
            }
            DeepLink::OpenDatabaseFile { path, engine } => {
                let profile = if let Some(existing) = self.find_file_profile(&path, engine) {
                    existing
                } else {
                    let profile = match database_file_profile(&path, engine) {
                        Ok(profile) => profile,
                        Err(error) => {
                            self.report_deep_link_open_failed(error, cx);
                            return;
                        }
                    };
                    ConnectionStore::global().add(profile.clone());
                    self.sidebar
                        .update(cx, |sidebar, cx| sidebar.refresh_connections(cx));
                    profile
                };
                self.connect_profile(profile, cx);
            }
        }
        cx.notify();
    }
}

impl AppView {
    /// Opens Fabric Studio's Discover section on the linked workspace or
    /// item. It only selects: loading and connecting stay with the user.
    #[cfg(not(target_arch = "wasm32"))]
    fn open_fabric_link(
        &mut self,
        workspace: String,
        item: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let app_view = cx.entity();
        cx.defer(move |app| {
            let Some(win) = app.active_window() else {
                return;
            };
            let _ = win.update(app, |_root, window, app| {
                app_view.update(app, |this, cx| {
                    this.open_fabric_studio_tab(window, cx);
                    let view = this
                        .tabs
                        .get(this.active_tab)
                        .and_then(|tab| tab.fabric_studio.clone());
                    if let Some(view) = view {
                        view.update(cx, |view, cx| view.show_fabric_link(workspace, item, cx));
                    }
                });
            });
        });
    }

    /// Gridex #18: connect to the saved connection a raw connection URL
    /// names (taking the URL's database), or else to a session-only
    /// connection built from it. The URL's password is used only in memory.
    #[cfg(not(target_arch = "wasm32"))]
    fn connect_from_url(
        &mut self,
        parsed: sqlly_core::ParsedConnectionUrl,
        cx: &mut Context<Self>,
    ) {
        let store = ConnectionStore::global();
        let profiles = store.list();
        let saved = if parsed.engine.is_lance() {
            crate::sandbox_access::remember(Path::new(&parsed.server));
            saved_file_profile(profiles, Path::new(&parsed.server), parsed.engine)
        } else {
            sqlly_core::connect_url::find_matching_profile(&parsed, &profiles).cloned()
        };
        if let Some(mut profile) = saved {
            if let Err(error) = use_database_from_outside(&mut profile, parsed.database.clone()) {
                self.report_deep_link_open_failed(error, cx);
                return;
            }
            self.connect_profile(profile, cx);
            return;
        }
        match sqlly_core::connect_url::unsaved_profile(&parsed) {
            Ok(profile) => {
                store.add_unsaved(profile.clone());
                self.sidebar
                    .update(cx, |sidebar, cx| sidebar.refresh_connections(cx));
                self.connect_profile(profile, cx);
            }
            Err(error) => {
                self.set_status(
                    StatusLevel::Error,
                    crate::localization::format(
                        "shell.deep_links.connect_url_failed",
                        &[("error", &error)],
                    ),
                );
            }
        }
    }
}

fn split_table_ref(table: &str) -> (Option<String>, &str) {
    if let Some((schema, name)) = table.split_once('.') {
        (Some(schema.to_string()), name)
    } else {
        (None, table)
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn database_file_profile(path: &Path, engine: DatabaseType) -> Result<ConnectionProfile, String> {
    if engine.is_lance() {
        let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        return ConnectionProfile::lance_local(
            file_connection_name(path, engine),
            canonical,
            engine,
        );
    }
    let mut profile = ConnectionStore::create_sql_login(
        file_connection_name(path, engine),
        path.to_string_lossy(),
        0,
        None,
        String::new(),
        String::new(),
        false,
        false,
    );
    profile.database_type = engine;
    profile.authentication = sqlly_core::AuthenticationType::SqlLogin {
        username: String::new(),
        secret_ref: sqlly_core::SecretRef {
            provider: sqlly_core::SecretProvider::InMemory,
            key: String::new(),
        },
    };
    Ok(profile)
}

/// The saved connection for a database file opened from the command line,
/// Finder or a drop, matched by raw or canonical path: a file that is already
/// saved is reused, never refused as a duplicate.
#[cfg(not(target_arch = "wasm32"))]
fn saved_file_profile(
    profiles: Vec<ConnectionProfile>,
    path: &Path,
    engine: DatabaseType,
) -> Option<ConnectionProfile> {
    let canonical = path.canonicalize().ok();
    profiles.into_iter().find(|profile| {
        if profile.database_type != engine {
            return false;
        }
        if profile.server == path.to_string_lossy() {
            return true;
        }
        canonical.as_ref().is_some_and(|resolved| {
            let saved = Path::new(&profile.server);
            saved == resolved.as_path()
                || saved
                    .canonicalize()
                    .is_ok_and(|saved_canonical| saved_canonical.as_path() == resolved.as_path())
        })
    })
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;

    #[test]
    fn a_link_does_not_open_another_file() {
        let secret = sqlly_core::SecretRef {
            provider: sqlly_core::SecretProvider::InMemory,
            key: "k".into(),
        };
        let mut own = ConnectionProfile::sql_login("shop", "", "", secret);
        own.database_type = DatabaseType::Sqlite;
        own.database = Some("/data/shop.db".into());
        for other in ["/data/other.db", r"\\host\share\x.db"] {
            let mut profile = own.clone();
            assert!(use_database_from_outside(&mut profile, Some(other.into())).is_err());
            assert_eq!(profile.database, own.database, "{other}");
        }
        for same in [None, Some("/data/shop.db"), Some("main"), Some(" ")] {
            let mut profile = own.clone();
            use_database_from_outside(&mut profile, same.map(String::from)).unwrap();
            assert_eq!(profile.database, own.database, "{same:?}");
        }
        own.database_type = DatabaseType::Postgres;
        use_database_from_outside(&mut own, Some("reports".into())).unwrap();
        assert_eq!(own.database.as_deref(), Some("reports"));
    }

    // Regression (Beekeeper #4214, https://github.com/beekeeper-studio/beekeeper-studio/issues/4214):
    // a cold start from a double-clicked SQLite file keeps the file as a
    // startup link, absolute and parseable, and the window's first drain
    // hands it over exactly once.
    #[test]
    fn cold_start_database_file_is_kept_and_drained_once() {
        let arg = "chinook.sqlite";
        assert!(deep_link_candidate(arg));
        let prepared = prepare_startup_arg(arg);
        assert!(Path::new(&prepared).is_absolute(), "{prepared}");
        match parse_deep_link(&prepared) {
            Ok(DeepLink::OpenDatabaseFile { path, engine }) => {
                assert_eq!(engine, DatabaseType::Sqlite);
                assert!(path.ends_with("chinook.sqlite"), "{path:?}");
            }
            other => panic!("expected a database-file link, got {other:?}"),
        }

        *STARTUP_DEEP_LINKS.lock().unwrap() = Some(vec![prepared.clone()]);
        assert_eq!(drain_startup_deep_links(), vec![prepared]);
        assert!(drain_startup_deep_links().is_empty());
    }

    /// Gridex #18: a raw connection URL on the command line is a startup
    /// link, passed through untouched (a database named `app.db` is not a
    /// relative file path), and loses its password before the hand-off to a
    /// running instance.
    #[test]
    fn raw_connection_urls_are_startup_links() {
        let url = "mysql://user:s3cret@server:3306/app.db";
        assert!(deep_link_candidate(url));
        assert_eq!(prepare_startup_arg(url), url);
        assert_eq!(hand_off_form(url), "mysql://user@server:3306/app.db");
        assert!(deep_link_candidate("postgres://h/db"));
        assert!(!deep_link_candidate("--verbose"));
        assert!(!deep_link_candidate("https://example.com"));
        assert_eq!(
            hand_off_form("sqlly://open?connection=prod"),
            "sqlly://open?connection=prod"
        );
    }

    // Regression: https://github.com/pawelsalawa/sqlitestudio/issues/5351
    #[test]
    fn opening_an_already_saved_database_file_reuses_its_connection() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("conversor.db");
        std::fs::write(&file, b"").unwrap();
        let mut saved = ConnectionStore::create_sql_login(
            "conversor",
            file.canonicalize().unwrap().to_string_lossy(),
            0,
            None,
            String::new(),
            String::new(),
            false,
            false,
        );
        saved.database_type = DatabaseType::Sqlite;
        let id = saved.id;
        let profiles = vec![saved];
        // The same file by its raw and by its canonical path.
        for path in [file.clone(), file.canonicalize().unwrap()] {
            let found = saved_file_profile(profiles.clone(), &path, DatabaseType::Sqlite);
            assert_eq!(found.map(|p| p.id), Some(id), "{}", path.display());
        }
        // Another engine on the same path is a different connection.
        assert!(saved_file_profile(profiles, &file, DatabaseType::DuckDb).is_none());
    }

    #[test]
    fn raw_lance_open_builds_a_safe_profile_and_reuses_either_path_form() {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().join("数据 set.LANCE");
        std::fs::create_dir(&directory).unwrap();
        let canonical = directory.canonicalize().unwrap();

        let profile = database_file_profile(&directory, DatabaseType::Lance).unwrap();
        assert_eq!(profile.name, "数据 set");
        assert_eq!(profile.server, canonical.to_string_lossy());
        assert_eq!(profile.port, 0);
        assert_eq!(profile.database.as_deref(), Some("main"));
        assert!(profile.block_all_but_select);
        assert!(profile.enforce_read_only);
        assert!(profile.validate_lance_local().is_empty());
        assert!(
            profile
                .authentication
                .secret_ref()
                .unwrap()
                .is_empty_in_memory()
        );

        let id = profile.id;
        assert_eq!(
            saved_file_profile(vec![profile.clone()], &directory, DatabaseType::Lance)
                .map(|profile| profile.id),
            Some(id)
        );
        let mut alias_saved = profile.clone();
        alias_saved.server = directory.to_string_lossy().into_owned();
        assert_eq!(
            saved_file_profile(vec![alias_saved], &canonical, DatabaseType::Lance)
                .map(|profile| profile.id),
            Some(id)
        );
        assert!(
            saved_file_profile(vec![profile], &canonical, DatabaseType::LanceDb).is_none(),
            "an embedded root is explicit and never aliases a raw dataset"
        );
    }

    #[test]
    fn raw_lance_startup_path_uses_the_core_deep_link_parser() {
        let arg = "vectors.lance";
        assert!(deep_link_candidate(arg));
        let prepared = prepare_startup_arg(arg);
        assert!(Path::new(&prepared).is_absolute(), "{prepared}");
        match parse_deep_link(&prepared) {
            Ok(DeepLink::OpenDatabaseFile { path, engine }) => {
                assert_eq!(engine, DatabaseType::Lance);
                assert!(path.ends_with("vectors.lance"), "{path:?}");
            }
            other => panic!("expected a raw Lance link, got {other:?}"),
        }
    }
}
