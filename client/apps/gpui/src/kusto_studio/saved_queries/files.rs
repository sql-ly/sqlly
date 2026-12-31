//! Saved KQL on disk: the SQL Library's folder, and what a Kusto.Explorer
//! folder holds. Runs off the UI thread.

use std::path::{Path, PathBuf};

use sqlly_core::ToolImportPreview;
use sqlly_core::tool_import::kusto_explorer;
use sqlly_kusto::saved_queries::{KQL_EXTENSIONS, SavedQuery, file_stem, folder_parts};

use crate::sql_library_model::{is_kql_file, scan_library, unique_file_name_with};

const MAX_FILE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_LIBRARY_FILES: usize = 5_000;
const MAX_EXPLORER_FILES: usize = 2_000;
const MAX_EXPLORER_DEPTH: usize = 8;

pub struct Entry {
    pub path: PathBuf,
    pub name: String,
    /// Below the library, `/` between parts.
    pub folder: String,
    pub query: SavedQuery,
}

#[derive(Default)]
pub struct Library {
    pub entries: Vec<Entry>,
    /// KQL files that could not be read or are past the limits.
    pub unread: usize,
}

/// What the user typed for a query to save.
pub struct Draft {
    pub name: String,
    pub folder: String,
    pub query: SavedQuery,
}

pub fn library_root() -> PathBuf {
    crate::preferences::SqlLibraryPreferences::load().effective_root()
}

fn read_small(path: &Path) -> Option<Vec<u8>> {
    let small = std::fs::metadata(path).ok()?.len() <= MAX_FILE_BYTES;
    small.then(|| std::fs::read(path).ok()).flatten()
}

fn slashed(folder: &Path) -> String {
    folder
        .components()
        .map(|part| part.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

/// Every KQL file in the library.
pub fn load(root: &Path) -> Result<Library, String> {
    let tree = scan_library(root).map_err(|e| e.to_string())?;
    let mut library = Library::default();
    for entry in tree.entries {
        if !is_kql_file(&entry.path) {
            continue;
        }
        let text = (library.entries.len() < MAX_LIBRARY_FILES)
            .then(|| read_small(&entry.path))
            .flatten()
            .and_then(|bytes| kusto_explorer::decode(&bytes).ok());
        match text {
            Some(text) => library.entries.push(Entry {
                folder: slashed(&entry.folder),
                query: SavedQuery::parse(&text),
                name: entry.name,
                path: entry.path,
            }),
            None => library.unread += 1,
        }
    }
    Ok(library)
}

/// Write a query to the library and return its file. `replace` is the file
/// being edited: its query text is read again, so a change made elsewhere
/// since the list was loaded is kept, and the file moves when its name or
/// folder changed. No other file is ever replaced.
pub fn save(root: &Path, mut draft: Draft, replace: Option<&Path>) -> Result<PathBuf, String> {
    let mut folder = root.to_path_buf();
    folder.extend(folder_parts(&draft.folder));
    let stem = Some(file_stem(&draft.name))
        .filter(|stem| !stem.is_empty())
        .unwrap_or_else(|| "query".to_string());
    let error = |e: std::io::Error| e.to_string();
    let Some(old) = replace else {
        let path = unique_file_name_with(&folder, &stem, KQL_EXTENSIONS[0]);
        crate::fs_safe::write_document_atomic(&path, draft.query.render().as_bytes())
            .map_err(error)?;
        return Ok(path);
    };
    draft.query.text = SavedQuery::parse(&kusto_explorer::decode(
        &std::fs::read(old).map_err(error)?,
    )?)
    .text;
    let extension = old
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or(KQL_EXTENSIONS[0]);
    let mut path = folder.join(format!("{stem}.{extension}"));
    // On a disk that ignores letter case a new spelling finds the old file.
    let same_file = match (path.canonicalize(), old.canonicalize()) {
        (Ok(new), Ok(old)) => new == old,
        _ => false,
    };
    if !same_file && path.exists() {
        path = unique_file_name_with(&folder, &stem, extension);
    }
    if path != old {
        std::fs::create_dir_all(&folder).map_err(error)?;
        std::fs::rename(old, &path).map_err(error)?;
    }
    crate::fs_safe::write_document_atomic(&path, draft.query.render().as_bytes()).map_err(error)?;
    Ok(path)
}

pub struct Script {
    pub name: String,
    pub folder: String,
    pub text: String,
    /// From the script's own `#connect` line.
    pub cluster: Option<(String, Option<String>)>,
}

#[derive(Default)]
pub struct ExplorerFiles {
    pub scripts: Vec<Script>,
    pub connections: ToolImportPreview,
    /// KQL and connection files that could not be read.
    pub unread: usize,
    /// More files or deeper folders than are read.
    pub cut: bool,
}

/// Where Kusto.Explorer keeps its data on this computer, when it is there.
pub fn explorer_folder() -> Option<PathBuf> {
    if !cfg!(windows) {
        return None;
    }
    dirs::data_local_dir()
        .map(|dir| dir.join("Kusto.Explorer"))
        .filter(|dir| dir.is_dir())
}

/// Scripts and connection files under a folder the user chose. Links are not
/// followed.
pub fn read_explorer_folder(root: &Path) -> Result<ExplorerFiles, String> {
    let mut found = ExplorerFiles::default();
    let mut seen = 0;
    let mut folders = vec![(root.to_path_buf(), 0)];
    while let Some((folder, depth)) = folders.pop() {
        let entries = match std::fs::read_dir(&folder) {
            Ok(entries) => entries,
            Err(error) if depth == 0 => return Err(error.to_string()),
            Err(_) => {
                found.unread += 1;
                continue;
            }
        };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            if kind.is_dir() {
                if depth < MAX_EXPLORER_DEPTH {
                    folders.push((path, depth + 1));
                } else {
                    found.cut = true;
                }
                continue;
            }
            let xml = path
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("xml"));
            if !kind.is_file() || !(xml || is_kql_file(&path)) {
                continue;
            }
            if seen == MAX_EXPLORER_FILES {
                found.cut = true;
                break;
            }
            seen += 1;
            let Some(text) = read_small(&path).and_then(|b| kusto_explorer::decode(&b).ok()) else {
                found.unread += 1;
                continue;
            };
            let name = path
                .file_stem()
                .map(|stem| stem.to_string_lossy().into_owned())
                .unwrap_or_default();
            if xml {
                if !kusto_explorer::looks_like(&text) {
                    continue;
                }
                match kusto_explorer::parse_group_file(&name, &text) {
                    Ok(preview) => {
                        found.connections.connections.extend(preview.connections);
                        found.connections.skipped.extend(preview.skipped);
                    }
                    Err(_) => found.unread += 1,
                }
            } else if !text.trim().is_empty() {
                found.scripts.push(Script {
                    name,
                    folder: slashed(folder.strip_prefix(root).unwrap_or(&folder)),
                    cluster: kusto_explorer::connect_directive(&text),
                    text,
                });
            }
        }
    }
    found
        .scripts
        .sort_by(|a, b| (&a.folder, &a.name).cmp(&(&b.folder, &b.name)));
    Ok(found)
}

/// A script with its own `#connect` line turned into a comment: the line is
/// for Kusto.Explorer, and a cluster refuses it.
pub fn without_connect_line(text: &str) -> String {
    let mut done = false;
    text.split_inclusive('\n')
        .map(|line| {
            let directive = line
                .trim_start_matches('\u{feff}')
                .trim_start()
                .to_ascii_lowercase()
                .starts_with("#connect");
            if directive && !done {
                done = true;
                format!("// {line}")
            } else {
                line.to_string()
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn draft(name: &str, folder: &str, text: &str) -> Draft {
        Draft {
            name: name.to_string(),
            folder: folder.to_string(),
            query: SavedQuery {
                tags: vec!["daily".to_string()],
                text: text.to_string(),
                ..SavedQuery::default()
            },
        }
    }

    #[test]
    fn saving_never_replaces_another_query_and_editing_moves_the_file() {
        let dir = tempfile::tempdir().expect("temp dir");
        let root = dir.path();
        let first = save(root, draft("Errors", "ops", "Logs | count\n"), None).expect("save");
        let second = save(root, draft("Errors", "ops", "Logs | take 1\n"), None).expect("save");
        assert_ne!(first, second);

        // Someone edits the text in a tab while the details are being edited.
        std::fs::write(&first, "Logs | take 9\n").expect("edit");
        let moved = save(
            root,
            draft("Hourly", "ops/new", "stale\n"),
            Some(first.as_path()),
        )
        .expect("move");
        assert!(!first.exists());
        let library = load(root).expect("load");
        assert_eq!((library.entries.len(), library.unread), (2, 0));
        let entry = library
            .entries
            .iter()
            .find(|entry| entry.path == moved)
            .expect("moved entry");
        assert_eq!(
            (entry.name.as_str(), entry.folder.as_str()),
            ("Hourly", "ops/new")
        );
        assert_eq!(entry.query.text.trim_end(), "Logs | take 9");
        assert_eq!(entry.query.tags, ["daily"]);
    }

    #[test]
    fn a_kusto_explorer_folder_gives_scripts_and_groups() {
        let dir = tempfile::tempdir().expect("temp dir");
        let recovery = dir.path().join("Recovery");
        let connections = dir.path().join("Connections");
        std::fs::create_dir_all(&recovery).expect("folder");
        std::fs::create_dir_all(&connections).expect("folder");
        std::fs::write(
            recovery.join("Tab 1.kql"),
            "#connect cluster('help').database('Samples')\nStormEvents | count",
        )
        .expect("script");
        std::fs::write(recovery.join("tracked-folders.json"), "{}").expect("other");
        std::fs::write(
            connections.join("Ops.xml"),
            "<ArrayOfServerDescriptionBase><S><Name>Help</Name><ConnectionString>Data Source=help.kusto.windows.net</ConnectionString></S></ArrayOfServerDescriptionBase>",
        )
        .expect("group");
        std::fs::write(connections.join("UserSettings.xml"), "<Settings/>").expect("other");
        let found = read_explorer_folder(dir.path()).expect("read");
        assert_eq!(found.scripts.len(), 1);
        assert_eq!(found.scripts[0].folder, "Recovery");
        assert_eq!(
            found.scripts[0].cluster,
            Some((
                "https://help.kusto.windows.net".to_string(),
                Some("Samples".to_string())
            ))
        );
        assert_eq!(
            without_connect_line(&found.scripts[0].text),
            "// #connect cluster('help').database('Samples')\nStormEvents | count"
        );
        assert_eq!(found.connections.connections.len(), 1);
        assert_eq!(
            found.connections.connections[0].group.as_deref(),
            Some("Ops")
        );
        assert_eq!((found.unread, found.cut), (0, false));
        assert!(read_explorer_folder(&dir.path().join("missing")).is_err());
    }
}
