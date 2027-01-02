//! SQL kept outside the database: this computer's query history, saved
//! queries, and the notebooks and scripts in a folder.

use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags, params};
use sqlly_core::ConnectionProfile;

use crate::mcp::saved_resources::{read_saved_queries_in, redact_sql_literals};
use crate::notebook::document::{CellKind, FileFormat, RandomIds};
use crate::notebook::migrate;

const HISTORY_FILE: &str = "query-history.db";
/// Different statements read from the history, newest first.
const HISTORY_CAP: usize = 20_000;
const FOLDER_FILES: usize = 5_000;
const FOLDER_ENTRIES: usize = 200_000;
const FILE_BYTES: u64 = 4 * 1024 * 1024;
const SKIPPED_FOLDERS: [&str; 6] = ["node_modules", "target", "bin", "obj", "dist", "build"];

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SourceKind {
    SavedQuery,
    Notebook,
    Script,
    History,
}

/// One piece of SQL and where it is. `sql` can hold values from history;
/// show [`Source::shown`], never `sql`.
#[derive(Clone, Debug)]
pub struct Source {
    pub kind: SourceKind,
    pub label: String,
    pub sql: String,
    pub runs: u64,
    /// When it last ran, for history.
    pub last: Option<String>,
}

impl Source {
    /// The statement without values, on one short line.
    pub fn shown(&self) -> String {
        shorten(&redact_sql_literals(&self.sql))
    }
}

pub(super) fn shorten(sql: &str) -> String {
    let line = sql.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut short: String = line.chars().take(200).collect();
    if short.len() < line.len() {
        short.push('…');
    }
    short
}

#[derive(Clone, Debug, Default)]
pub struct Gathered {
    pub sources: Vec<Source>,
    /// More was there than was read.
    pub truncated: bool,
    /// Files that could not be read or understood.
    pub skipped: usize,
}

/// Where the desktop app keeps its history on this computer.
pub fn data_dir() -> Option<PathBuf> {
    dirs::data_dir().map(|dir| dir.join("SQLLY"))
}

/// Every different statement run on this server and database, with how often.
/// No history file is an empty history.
pub fn history(data_dir: &Path, profile: &ConnectionProfile) -> Result<Gathered, String> {
    let path = data_dir.join(HISTORY_FILE);
    if !path.exists() {
        return Ok(Gathered::default());
    }
    let read = || -> rusqlite::Result<Vec<Source>> {
        let db = Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        db.busy_timeout(std::time::Duration::from_secs(5))?;
        let mut statement = db.prepare(
            "SELECT sql, SUM(run_count), MAX(executed_at) FROM history \
             WHERE server = ?1 COLLATE NOCASE AND COALESCE(database, '') = ?2 COLLATE NOCASE \
             GROUP BY sql ORDER BY MAX(executed_at) DESC, sql LIMIT ?3",
        )?;
        let limit = i64::try_from(HISTORY_CAP + 1).unwrap_or(i64::MAX);
        let rows = statement.query_map(
            params![
                profile.server,
                profile.database.as_deref().unwrap_or_default(),
                limit
            ],
            |row| {
                Ok(Source {
                    kind: SourceKind::History,
                    label: String::new(),
                    sql: row.get(0)?,
                    runs: u64::try_from(row.get::<_, i64>(1)?).unwrap_or_default(),
                    last: row.get(2)?,
                })
            },
        )?;
        rows.collect()
    };
    let mut sources = read().map_err(|e| format!("the query history could not be read: {e}"))?;
    let truncated = sources.len() > HISTORY_CAP;
    sources.truncate(HISTORY_CAP);
    Ok(Gathered {
        sources,
        truncated,
        skipped: 0,
    })
}

/// Pinned queries of this connection, and the SQL library.
pub fn saved(data_dir: &Path, profile: &ConnectionProfile) -> Gathered {
    let all = read_saved_queries_in(data_dir);
    let database = profile.database.as_deref().unwrap_or_default();
    let sources = all
        .items
        .into_iter()
        .filter(|q| {
            (q.server.is_empty() || q.server.eq_ignore_ascii_case(&profile.server))
                && q.database
                    .as_deref()
                    .is_none_or(|d| d.is_empty() || d.eq_ignore_ascii_case(database))
        })
        .map(|q| Source {
            kind: SourceKind::SavedQuery,
            label: q.name,
            sql: q.sql,
            runs: 0,
            last: None,
        })
        .collect();
    Gathered {
        sources,
        truncated: all.truncated,
        skipped: all.unreadable,
    }
}

/// Notebooks and `.sql` files below `root`. Links are not followed.
pub fn folder(root: &Path, profile: &ConnectionProfile) -> Result<Gathered, String> {
    let mut found = Gathered::default();
    let mut files: Vec<PathBuf> = Vec::new();
    let mut open = vec![root.to_path_buf()];
    let mut entries_seen = 0;
    while let Some(dir) = open.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if dir == root => return Err(format!("{}: {e}", root.display())),
            Err(_) => {
                found.skipped += 1;
                continue;
            }
        };
        for entry in entries.flatten() {
            entries_seen += 1;
            if entries_seen > FOLDER_ENTRIES {
                found.truncated = true;
                open.clear();
                break;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                if !name.starts_with('.') && !SKIPPED_FOLDERS.contains(&name.as_str()) {
                    open.push(entry.path());
                }
            } else if kind.is_file()
                && (name.to_ascii_lowercase().ends_with(".sql")
                    || FileFormat::from_path(&name).is_some())
            {
                files.push(entry.path());
            }
        }
    }
    files.sort();
    found.truncated |= files.len() > FOLDER_FILES;
    files.truncate(FOLDER_FILES);
    for path in files {
        let label = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        let small = std::fs::metadata(&path).is_ok_and(|m| m.len() <= FILE_BYTES);
        let Some(text) = small.then(|| std::fs::read_to_string(&path).ok()).flatten() else {
            found.skipped += 1;
            continue;
        };
        if FileFormat::from_path(&label).is_none() {
            found.sources.push(Source {
                kind: SourceKind::Script,
                label,
                sql: text,
                runs: 0,
                last: None,
            });
            continue;
        }
        let loaded = migrate::load(
            Some(&label),
            &text,
            &mut RandomIds,
            Some(profile.database_type),
        );
        let Ok(loaded) = loaded else {
            found.skipped += 1;
            continue;
        };
        for (at, cell) in loaded.doc.cells.into_iter().enumerate() {
            if cell.kind != CellKind::Sql || cell.source.trim().is_empty() {
                continue;
            }
            let place = cell.name.unwrap_or_else(|| (at + 1).to_string());
            found.sources.push(Source {
                kind: SourceKind::Notebook,
                label: format!("{label} ({place})"),
                sql: cell.source,
                runs: 0,
                last: None,
            });
        }
    }
    Ok(found)
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use sqlly_core::{DatabaseType, SecretProvider, SecretRef};

    pub fn profile(server: &str, database: &str) -> ConnectionProfile {
        let mut profile = ConnectionProfile::sql_login(
            "test",
            server,
            "user",
            SecretRef {
                provider: SecretProvider::InMemory,
                key: "unused".into(),
            },
        );
        profile.database_type = DatabaseType::Postgres;
        profile.database = Some(database.to_string());
        profile
    }

    pub fn write_history(dir: &Path, rows: &[(&str, &str, &str, i64, &str)]) {
        let db = Connection::open(dir.join(HISTORY_FILE)).unwrap();
        db.execute_batch(
            "CREATE TABLE history (executed_at TEXT, server TEXT, database TEXT, sql TEXT, run_count INTEGER)",
        )
        .unwrap();
        for (server, database, sql, runs, at) in rows {
            db.execute(
                "INSERT INTO history VALUES (?1, ?2, ?3, ?4, ?5)",
                params![at, server, database, sql, runs],
            )
            .unwrap();
        }
    }

    #[test]
    fn history_counts_runs_of_this_database_only() {
        let dir = tempfile::tempdir().unwrap();
        write_history(
            dir.path(),
            &[
                ("srv", "shop", "SELECT 1", 3, "2026-01-01T00:00:00Z"),
                ("SRV", "Shop", "SELECT 1", 2, "2026-02-01T00:00:00Z"),
                ("srv", "other", "SELECT 1", 50, "2026-03-01T00:00:00Z"),
                ("else", "shop", "SELECT 1", 50, "2026-03-01T00:00:00Z"),
            ],
        );
        let found = history(dir.path(), &profile("srv", "shop")).unwrap();
        assert_eq!(found.sources.len(), 1);
        assert_eq!(found.sources[0].runs, 5);
        assert_eq!(
            found.sources[0].last.as_deref(),
            Some("2026-02-01T00:00:00Z")
        );
    }

    #[test]
    fn a_missing_history_is_empty_and_a_broken_one_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let me = profile("srv", "shop");
        assert!(history(dir.path(), &me).unwrap().sources.is_empty());
        std::fs::write(
            dir.path().join(HISTORY_FILE),
            "not a database, but long enough",
        )
        .unwrap();
        assert!(history(dir.path(), &me).is_err());
    }

    #[test]
    fn shown_text_has_no_values() {
        let source = Source {
            kind: SourceKind::History,
            label: String::new(),
            sql: "SELECT *\n FROM people WHERE email = 'ann@example.com' AND age = 41".to_string(),
            runs: 1,
            last: None,
        };
        let shown = source.shown();
        assert!(!shown.contains("ann@") && !shown.contains("41"), "{shown}");
        assert!(shown.contains("people") && !shown.contains('\n'), "{shown}");
    }

    #[test]
    fn a_saved_query_that_cannot_be_read_is_counted_not_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let me = profile("srv", "shop");
        let none = saved(dir.path(), &me);
        assert_eq!((none.sources.len(), none.skipped), (0, 0));

        let library = dir.path().join("library");
        std::fs::create_dir_all(&library).unwrap();
        std::fs::write(library.join("good.sql"), "SELECT id FROM orders").unwrap();
        std::fs::write(library.join("empty.sql"), " \n").unwrap();
        std::fs::write(library.join("binary.sql"), [0xff, 0xfe, 0x00]).unwrap();
        std::fs::write(dir.path().join("query-history-pins.json"), "[{").unwrap();
        let found = saved(dir.path(), &me);
        assert_eq!(found.sources.len(), 1);
        // The pins and the binary file; an empty file has nothing to miss.
        assert_eq!(found.skipped, 2);
        assert!(!found.truncated);

        // A library somebody moved elsewhere, on a drive that is not there.
        let away = tempfile::tempdir().unwrap();
        std::fs::write(
            away.path().join("sql-library-preferences.json"),
            serde_json::json!({ "rootPath": away.path().join("gone") }).to_string(),
        )
        .unwrap();
        assert_eq!(saved(away.path(), &me).skipped, 1);
    }

    #[test]
    fn a_folder_gives_scripts_and_notebook_cells() {
        let dir = tempfile::tempdir().unwrap();
        let deep = dir.path().join("a");
        std::fs::create_dir_all(deep.join("node_modules")).unwrap();
        std::fs::write(deep.join("q.sql"), "SELECT 1").unwrap();
        std::fs::write(deep.join("node_modules/x.sql"), "SELECT 2").unwrap();
        std::fs::write(deep.join("broken.ipynb"), "{").unwrap();
        std::fs::write(deep.join("notes.txt"), "SELECT 3").unwrap();
        let found = folder(dir.path(), &profile("srv", "shop")).unwrap();
        let labels: Vec<&str> = found.sources.iter().map(|s| s.label.as_str()).collect();
        assert_eq!(labels, ["a/q.sql"]);
        assert_eq!(found.skipped, 1);
        assert!(folder(&dir.path().join("missing"), &profile("srv", "shop")).is_err());
    }
}
