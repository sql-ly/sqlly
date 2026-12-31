//! Workspace files: export open tabs, their connections (never a secret) and
//! the library's queries to one file, and open such a file. The format is
//! `sqlly_kusto::workspace_file`; Kusto Studio's query sets are the same file
//! with tabs only.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use sqlly_core::ToolImportPreview;
use sqlly_kusto::workspace_file::{
    FILE_SUFFIX, FileConnection, FileQuery, FileTab, MAX_FILE_BYTES, MAX_TABS, WorkspaceFile,
    WorkspaceFileError,
};

use super::*;
use crate::localization;

/// A query tab that can be written to a file.
#[derive(Clone)]
pub(crate) struct OpenQueryTab {
    /// The tab's id for as long as it is open.
    pub id: String,
    pub tab: FileTab,
    pub connection: Option<FileConnection>,
}

/// The saved connection a tab from a file belongs to: the same server, and
/// of several logins on it the one with the same name, then database.
fn saved_profile<'a>(
    connection: &FileConnection,
    profiles: &'a [ConnectionProfile],
) -> Option<&'a ConnectionProfile> {
    profiles
        .iter()
        .filter(|profile| connection.is_same_server(profile))
        .max_by_key(|profile| {
            (
                profile.name == connection.name,
                profile.database == connection.database,
            )
        })
}

/// The tabs of `file` that can open: those without a connection, or with one
/// that is saved. The rest come second, because Run would send them to
/// whichever connection is active.
fn tabs_ready_to_open(
    file: &WorkspaceFile,
    profiles: &[ConnectionProfile],
) -> (Vec<FileTab>, Vec<FileTab>) {
    file.tabs.iter().cloned().partition(|tab| {
        file.connection(tab.connection.as_deref())
            .is_none_or(|connection| saved_profile(connection, profiles).is_some())
    })
}

/// Every query in the library, as the library holds it. Files that cannot be
/// read are counted, not skipped in silence.
fn library_queries(root: &Path) -> (Vec<FileQuery>, usize) {
    let Ok(tree) = crate::sql_library_model::scan_library(root) else {
        return (Vec::new(), 1);
    };
    let mut unread = 0;
    let queries = tree
        .entries
        .iter()
        .filter_map(|entry| match std::fs::read_to_string(&entry.path) {
            Ok(text) => Some(FileQuery {
                folder: entry
                    .folder
                    .components()
                    .map(|part| part.as_os_str().to_string_lossy())
                    .collect::<Vec<_>>()
                    .join("/"),
                name: entry.name.clone(),
                language: if crate::sql_library_model::is_kql_file(&entry.path) {
                    "kql"
                } else {
                    "sql"
                }
                .to_string(),
                text,
            }),
            Err(_) => {
                unread += 1;
                None
            }
        })
        .collect();
    (queries, unread)
}

/// Adds queries below `root` and never replaces a file. A query already there
/// with the same text is left alone. Returns how many were added and how many
/// could not be written.
fn add_to_library(root: &Path, queries: &[FileQuery]) -> (usize, usize) {
    let (mut added, mut failed) = (0, 0);
    for query in queries {
        let mut folder = root.to_path_buf();
        folder.extend(sqlly_kusto::saved_queries::folder_parts(&query.folder));
        let stem = sqlly_kusto::saved_queries::file_stem(&query.name);
        let extension = if query.language.eq_ignore_ascii_case("kql") {
            "kql"
        } else {
            "sql"
        };
        let same = |path: PathBuf| {
            std::fs::read_to_string(path).is_ok_and(|text| {
                text.replace("\r\n", "\n").trim_end() == query.text.replace("\r\n", "\n").trim_end()
            })
        };
        if !stem.is_empty() && same(folder.join(format!("{stem}.{extension}"))) {
            continue;
        }
        let path = crate::sql_library_model::unique_file_name_with(&folder, &stem, extension);
        // The folder itself is made by the write.
        match crate::fs_safe::write_document_atomic(&path, query.text.as_bytes()) {
            Ok(()) => added += 1,
            Err(_) => failed += 1,
        }
    }
    (added, failed)
}

/// Why a file did not open. Worded on the UI thread.
enum ReadProblem {
    File(std::io::Error),
    Content(WorkspaceFileError),
}

impl ReadProblem {
    fn text(&self) -> String {
        match self {
            Self::File(error) => error.to_string(),
            Self::Content(WorkspaceFileError::NotAWorkspace) => {
                localization::text("workspace.file.not_a_workspace")
            }
            Self::Content(WorkspaceFileError::Newer(_)) => {
                localization::text("workspace.file.newer_version")
            }
            Self::Content(WorkspaceFileError::TooMuch) => {
                localization::text("workspace.file.too_large")
            }
        }
    }
}

fn read_file(path: &Path) -> Result<WorkspaceFile, ReadProblem> {
    let size = std::fs::metadata(path).map_err(ReadProblem::File)?.len();
    if size > MAX_FILE_BYTES {
        return Err(ReadProblem::Content(WorkspaceFileError::TooMuch));
    }
    let text = std::fs::read_to_string(path).map_err(ReadProblem::File)?;
    WorkspaceFile::parse(&text).map_err(ReadProblem::Content)
}

impl AppView {
    /// The accounts signed in with Microsoft Entra and what mints their
    /// tokens.
    pub(crate) fn azure_session(
        &self,
    ) -> (
        Vec<EntraAccountBinding>,
        crate::azure_sql_token::EntraSqlTokenProvider,
    ) {
        let accounts = self
            .entra_accounts_registry
            .list()
            .into_iter()
            .map(|account| EntraAccountBinding {
                account_id: account.id.0.clone(),
                tenant_id: account.tenant_id.clone(),
                username: Some(account.username.clone()),
            })
            .collect();
        (accounts, self.entra_sql_token_provider.clone())
    }

    /// The query tabs that hold text, in tab order. Notebooks and tool tabs
    /// have files or state of their own and are not included.
    pub(crate) fn open_query_tabs(&self, cx: &gpui::App) -> Vec<OpenQueryTab> {
        let store = ConnectionStore::global();
        self.tabs
            .iter()
            .filter(|tab| {
                !tab.is_tool_tab() && !tab.is_lance() && !tab.is_notebook() && !tab.snapshot_only
            })
            .filter_map(|tab| {
                let text = tab.editor.read(cx).text().to_string();
                if text.trim().is_empty() {
                    return None;
                }
                let (profile, database) = match &tab.connection_target {
                    Some(target) => (store.get(target.profile_id), target.database.clone()),
                    None => (
                        self.active_profile.clone(),
                        self.active_profile
                            .as_ref()
                            .and_then(|p| p.database.clone()),
                    ),
                };
                let connection = profile.as_ref().map(FileConnection::of);
                Some(OpenQueryTab {
                    id: tab.id.clone(),
                    tab: FileTab {
                        title: tab.name.clone(),
                        text,
                        connection: connection.as_ref().map(|c| c.key.clone()),
                        database: database.filter(|d| !d.is_empty()),
                    },
                    connection,
                })
            })
            .collect()
    }

    /// Ask where, then write a workspace file. `only` keeps the tabs with
    /// these ids and leaves the library out: a query set.
    pub(crate) fn export_workspace_file(
        &mut self,
        only: Option<HashSet<String>>,
        cx: &mut Context<Self>,
    ) {
        let whole = only.is_none();
        let mut tabs = self.open_query_tabs(cx);
        if let Some(only) = only {
            tabs.retain(|open| only.contains(&open.id));
        }
        if tabs.len() > MAX_TABS {
            self.set_status(
                StatusLevel::Error,
                localization::format(
                    "workspace.file.too_many_tabs",
                    &[("maximum", localization::count(MAX_TABS))],
                ),
            );
            cx.notify();
            return;
        }
        let mut file = WorkspaceFile::default();
        for open in tabs {
            if let Some(connection) = open.connection
                && file.connection(Some(&connection.key)).is_none()
            {
                file.connections.push(connection);
            }
            file.tabs.push(open.tab);
        }
        let root = crate::preferences::SqlLibraryPreferences::load().effective_root();
        let name = if whole { "workspace" } else { "queries" };
        let rx = cx.prompt_for_new_path(
            &crate::results::default_export_directory(),
            Some(&format!("{name}.{FILE_SUFFIX}")),
        );
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(path))) = rx.await else {
                return;
            };
            let write = cx.background_spawn(async move {
                let mut unread = 0;
                if whole {
                    (file.saved_queries, unread) = library_queries(&root);
                }
                crate::fs_safe::write_document_atomic(&path, file.to_json().as_bytes())
                    .map(|()| {
                        (
                            file.tabs.len(),
                            file.connections.len(),
                            file.saved_queries.len(),
                            unread,
                        )
                    })
                    .map_err(|e| e.to_string())
            });
            let result = write.await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok((tabs, connections, queries, unread)) => this.set_status(
                        if unread == 0 {
                            StatusLevel::Success
                        } else {
                            StatusLevel::Warning
                        },
                        localization::format(
                            "workspace.file.exported",
                            &[
                                ("tabs", localization::count(tabs)),
                                ("connections", localization::count(connections)),
                                ("queries", localization::count(queries)),
                                ("unread", localization::count(unread)),
                            ],
                        ),
                    ),
                    Err(error) => this.set_status(
                        StatusLevel::Error,
                        localization::format("workspace.file.export_failed", &[("error", error)]),
                    ),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Pick a workspace file or query set and open it. Nothing in it runs or
    /// connects.
    pub(crate) fn import_workspace_file(&mut self, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(localization::text("workspace.file.import_prompt").into()),
        });
        let root = crate::preferences::SqlLibraryPreferences::load().effective_root();
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = rx.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            let read = cx.background_spawn(async move {
                read_file(&path).map(|file| {
                    let counts = add_to_library(&root, &file.saved_queries);
                    (file, counts)
                })
            });
            let result = read.await;
            let _ = this.update(cx, |this, cx| match result {
                Ok((file, (added, failed))) => {
                    if added > 0 {
                        this.library_changed(cx);
                    }
                    this.open_workspace_file(file, added, failed, cx);
                }
                Err(problem) => {
                    this.set_status(
                        StatusLevel::Error,
                        localization::format(
                            "workspace.file.import_failed",
                            &[("error", problem.text())],
                        ),
                    );
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// The library folder gained or lost files outside its own panel.
    pub(crate) fn library_changed(&mut self, cx: &mut Context<Self>) {
        self.sidebar
            .update(cx, |sidebar, cx| sidebar.rescan_library(cx));
    }

    /// Tabs whose connection is saved open at once. The others wait until
    /// the user has reviewed the file's connections, so a query meant for one
    /// server does not open on whichever is active.
    fn open_workspace_file(
        &mut self,
        file: WorkspaceFile,
        added: usize,
        failed: usize,
        cx: &mut Context<Self>,
    ) {
        let profiles = ConnectionStore::global().list();
        let missing: Vec<&FileConnection> = file
            .connections
            .iter()
            .filter(|connection| saved_profile(connection, &profiles).is_none())
            .collect();
        let (imports, refused): (Vec<_>, Vec<_>) = missing
            .iter()
            .map(|connection| (connection.name.clone(), connection.to_import()))
            .partition(|(_, import)| import.is_some());
        let tunnel = missing.iter().any(|connection| connection.tunnel);
        let preview = ToolImportPreview {
            not_carried: tunnel
                .then(|| localization::text("connections.editor.summary_ssh_on"))
                .into_iter()
                .collect(),
            connections: imports
                .into_iter()
                .filter_map(|(_, import)| import)
                .collect(),
            skipped: refused
                .into_iter()
                .map(|(name, _)| sqlly_core::SkippedConnection {
                    name,
                    reason: localization::deferred_text("workspace.file.connection_refused"),
                })
                .collect(),
            ..ToolImportPreview::default()
        };
        let (ready, waiting) = tabs_ready_to_open(&file, &profiles);
        let opened = ready.len();
        self.open_file_tabs(
            WorkspaceFile {
                tabs: ready,
                ..file.clone()
            },
            cx,
        );
        self.set_status(
            if failed == 0 {
                StatusLevel::Success
            } else {
                StatusLevel::Warning
            },
            localization::format(
                "workspace.file.imported",
                &[
                    ("tabs", localization::count(opened)),
                    ("waiting", localization::count(waiting.len())),
                    ("queries", localization::count(added)),
                    ("failed", localization::count(failed)),
                ],
            ),
        );
        let waiting = WorkspaceFile {
            tabs: waiting,
            saved_queries: Vec::new(),
            ..file
        };
        if preview.connections.is_empty() || crate::connection::connections_are_proxied() {
            self.leave_tabs_closed(waiting.tabs.len());
        } else {
            self.review_imported_connections(preview, Some(waiting), cx);
        }
        cx.notify();
    }

    /// Open the tabs that waited for an import. One whose connection was
    /// skipped, or saved without its tunnel, still has none.
    pub(super) fn open_waiting_tabs(&mut self, file: WorkspaceFile, cx: &mut Context<Self>) {
        let (ready, unknown) = tabs_ready_to_open(&file, &ConnectionStore::global().list());
        self.open_file_tabs(
            WorkspaceFile {
                tabs: ready,
                ..file
            },
            cx,
        );
        self.leave_tabs_closed(unknown.len());
    }

    /// Tabs whose connection stays unknown do not open: Run would use whichever
    /// connection is active. They are still in the file.
    pub(super) fn leave_tabs_closed(&mut self, tabs: usize) {
        if tabs > 0 {
            self.set_status(
                StatusLevel::Warning,
                localization::format(
                    "workspace.file.tabs_not_opened",
                    &[("tabs", localization::count(tabs))],
                ),
            );
        }
    }

    /// Show connections from a file in the import dialog. `waiting` holds
    /// tabs to open once the user has decided.
    pub(crate) fn review_imported_connections(
        &mut self,
        preview: ToolImportPreview,
        waiting: Option<WorkspaceFile>,
        cx: &mut Context<Self>,
    ) {
        if self.refuse_if_connections_proxied(cx) {
            return;
        }
        let existing: HashSet<String> = ConnectionStore::global()
            .list()
            .iter()
            .map(|p| {
                sqlly_core::login_dedupe_key(
                    p.database_type,
                    &p.server,
                    p.port,
                    p.database.as_deref(),
                    p.authentication.username(),
                )
            })
            .collect();
        let (bundle, skipped) = sqlly_core::preview_to_bundle(&preview, &existing);
        self.pending_tool_import = Some(files::PendingToolImport {
            bundle,
            skipped,
            not_carried: preview.not_carried,
            notes: preview.notes,
            has_ssh_handler: false,
            kind: sqlly_core::ToolFileKind::KustoExplorerUserConnectionsXml,
            had_password_in_source: preview.connections.iter().any(|c| c.had_password),
            waiting_tabs: waiting,
        });
        cx.notify();
    }

    /// One new tab per file tab, each pinned to its saved connection and idle
    /// until Run. A tab whose connection is not saved names it in its title.
    fn open_file_tabs(&mut self, file: WorkspaceFile, cx: &mut Context<Self>) {
        let profiles = ConnectionStore::global().list();
        for file_tab in &file.tabs {
            let connection = file.connection(file_tab.connection.as_deref());
            let profile = connection.and_then(|c| saved_profile(c, &profiles));
            self.new_tab(cx, Some(file_tab.text.clone()));
            let Some(tab) = self.tabs.get_mut(self.active_tab) else {
                continue;
            };
            tab.auto_named = false;
            tab.name = match (connection, profile) {
                (Some(connection), None) => format!("{} ({})", file_tab.title, connection.name),
                _ => file_tab.title.clone(),
            };
            tab.connection_target = profile.map(|profile| crate::tabs::TabConnectionTarget {
                profile_id: profile.id.0,
                database: file_tab.database.clone(),
            });
            tab.restored_connection_inert = tab.connection_target.is_some();
            if let Some(connection) = connection {
                let engine = connection.engine;
                tab.editor
                    .clone()
                    .update(cx, |editor, cx| editor.set_database_type(engine, cx));
            }
        }
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shared_file_adds_queries_and_never_replaces_or_escapes() {
        let root = tempfile::tempdir().expect("temp dir");
        let library = root.path().join("library");
        let query = |folder: &str, name: &str, text: &str| FileQuery {
            folder: folder.to_string(),
            name: name.to_string(),
            language: "kql".to_string(),
            text: text.to_string(),
        };
        let first = [query("ops", "Errors", "Logs | count\n")];
        assert_eq!(add_to_library(&library, &first), (1, 0));
        // The same query again adds nothing; another under its name is kept
        // beside it.
        assert_eq!(add_to_library(&library, &first), (0, 0));
        assert_eq!(
            add_to_library(&library, &[query("ops", "Errors", "Logs | take 1\n")]),
            (1, 0)
        );
        assert_eq!(
            std::fs::read_to_string(library.join("ops").join("Errors.kql"))
                .expect("first file")
                .replace("\r\n", "\n"),
            "Logs | count\n"
        );
        assert_eq!(
            add_to_library(&library, &[query("../../out", "../x", "T\n")]),
            (1, 0)
        );
        assert!(!root.path().join("out").exists());
        assert!(library.join("out").join("x.kql").exists());

        let (queries, unread) = library_queries(&library);
        assert_eq!((queries.len(), unread), (3, 0));
        assert!(queries.iter().all(|q| q.language == "kql"));
        assert!(
            queries
                .iter()
                .any(|q| q.folder == "ops" && q.name == "Errors")
        );
    }

    #[test]
    fn a_tab_whose_connection_is_not_saved_is_not_opened() {
        let profile =
            ConnectionProfile::azure_sql_entra_browser("Prod", "srv.database.windows.net", "a");
        let connection = |name: &str, tunnel: bool| {
            let mut connection = FileConnection::of(&profile);
            connection.key = name.to_string();
            connection.tunnel = tunnel;
            connection
        };
        let tab = |title: &str, connection: Option<&str>| FileTab {
            title: title.to_string(),
            connection: connection.map(str::to_string),
            ..FileTab::default()
        };
        let file = WorkspaceFile {
            connections: vec![connection("Prod", false), connection("Tunnelled", true)],
            tabs: vec![
                tab("none", None),
                tab("saved", Some("Prod")),
                tab("no tunnel", Some("Tunnelled")),
            ],
            ..WorkspaceFile::default()
        };
        let titles = |tabs: Vec<FileTab>| tabs.into_iter().map(|t| t.title).collect::<Vec<_>>();
        let (ready, unknown) = tabs_ready_to_open(&file, std::slice::from_ref(&profile));
        assert_eq!(titles(ready), ["none", "saved"]);
        assert_eq!(titles(unknown), ["no tunnel"]);
    }

    #[test]
    fn a_tab_finds_its_own_connection_among_several() {
        let mut other =
            ConnectionProfile::azure_sql_entra_browser("Other", "srv.database.windows.net", "a");
        other.id = sqlly_core::ConnectionId(uuid::Uuid::new_v4());
        let mut mine = other.clone();
        mine.id = sqlly_core::ConnectionId(uuid::Uuid::new_v4());
        mine.name = "Mine".to_string();
        let wanted = FileConnection::of(&mine);
        let profiles = [mine.clone(), other.clone()];
        assert_eq!(
            saved_profile(&wanted, &profiles).map(|p| p.id),
            Some(mine.id)
        );
        other.server = "elsewhere.database.windows.net".to_string();
        assert!(saved_profile(&wanted, &[other]).is_none());
    }
}
