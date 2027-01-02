//! Read-only loaders for SQLLY's saved queries (pins + SQL Library), user
//! snippets, and recent query execution history, exposed as MCP resources.
//!
//! Every loader is strictly read-only (never creates directories or writes
//! files; SQLite history is opened with `SQLITE_OPEN_READ_ONLY`) and redacts
//! SQL string/numeric literals via `sqlly_core::redact_sql` before returning.

use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use sqlly_core::redact_sql;

/// Redact string literals, comments, secret-keyword values (via `sqlly_core::redact_sql`)
/// and standalone numeric literals before exposing SQL over MCP resources.
pub fn redact_sql_literals(sql: &str) -> String {
    let base = redact_sql(sql);
    let bytes = base.as_bytes();
    let mut out = String::with_capacity(base.len());
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        // Preserve already-redacted string literals and quoted identifiers verbatim.
        if b == b'\'' || b == b'"' || b == b'`' {
            let quote = b;
            out.push(b as char);
            i += 1;
            while i < bytes.len() {
                let c = bytes[i];
                out.push(c as char);
                i += 1;
                if c == quote {
                    if i < bytes.len() && bytes[i] == quote {
                        out.push(quote as char);
                        i += 1;
                    } else {
                        break;
                    }
                }
            }
            continue;
        }
        if b == b'[' {
            out.push('[');
            i += 1;
            while i < bytes.len() {
                let c = bytes[i];
                out.push(c as char);
                i += 1;
                if c == b']' {
                    break;
                }
            }
            continue;
        }
        if b.is_ascii_digit() {
            let prev_is_ident = i > 0
                && (bytes[i - 1].is_ascii_alphanumeric()
                    || bytes[i - 1] == b'_'
                    || bytes[i - 1] == b'$');
            if !prev_is_ident {
                // Skip hex literal `0x0` already redacted by `redact_sql`.
                if b == b'0' && i + 1 < bytes.len() && matches!(bytes[i + 1], b'x' | b'X') {
                    out.push('0');
                    out.push(bytes[i + 1] as char);
                    i += 2;
                    while i < bytes.len() && bytes[i].is_ascii_hexdigit() {
                        out.push(bytes[i] as char);
                        i += 1;
                    }
                    continue;
                }
                while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'.') {
                    i += 1;
                }
                out.push('?');
                continue;
            }
        }
        let ch = base[i..].chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

pub const DEFAULT_HISTORY_LIMIT: usize = 50;

const PINS_FILE_NAME: &str = "query-history-pins.json";
const HISTORY_DB_FILE_NAME: &str = "query-history.db";
const SNIPPETS_FILE_NAME: &str = "snippets-preferences.json";
const LIBRARY_PREFS_FILE_NAME: &str = "sql-library-preferences.json";
const LIBRARY_DIR_NAME: &str = "library";
const FRONT_MATTER_PREFIX: &str = "-- sqlly:";
const MAX_LIBRARY_FILE_BYTES: u64 = 256 * 1024;
const MAX_LIBRARY_FILES: usize = 200;

const SKIP_DIR_NAMES: &[&str] = &[
    ".git",
    "node_modules",
    "dist",
    "build",
    ".next",
    "target",
    "bin",
    "obj",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedQueryItem {
    pub name: String,
    pub description: String,
    pub tags: Vec<String>,
    pub server: String,
    pub database: Option<String>,
    pub sql: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnippetItem {
    pub name: String,
    pub prefix: String,
    pub description: String,
    pub body: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryResourceItem {
    pub executed_at: String,
    pub server: String,
    pub database: Option<String>,
    pub outcome: String,
    pub duration_ms: Option<u64>,
    pub affected_rows: Option<u64>,
    pub sql: String,
}

/// On-disk shape of entries in `query-history-pins.json` (mirrors `HistoryEntry`).
#[derive(Debug, Deserialize)]
struct RawPinEntry {
    #[serde(default)]
    sql: String,
    #[serde(default)]
    server: String,
    #[serde(default)]
    database: Option<String>,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    name: String,
    #[serde(default)]
    description: String,
}

/// On-disk shape of `snippets-preferences.json` (mirrors `SnippetPreferences`).
#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct RawSnippetPreferences {
    snippets: Vec<RawUserSnippet>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct RawUserSnippet {
    prefix: String,
    body: String,
    description: String,
}

/// On-disk shape of `sql-library-preferences.json`.
#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct RawLibraryPreferences {
    root_path: Option<String>,
}

fn default_data_dir() -> Option<PathBuf> {
    dirs::data_dir().map(|d| d.join("SQLLY"))
}

fn default_config_dir() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("SQLLY"))
}

/// Load saved queries (pinned history entries + SQL Library `.sql` files) from
/// SQLLY's default data directory. Read-only; never creates or modifies files.
pub fn load_saved_queries() -> Vec<SavedQueryItem> {
    let Some(dir) = default_data_dir() else {
        return Vec::new();
    };
    load_saved_queries_in(&dir)
}

/// Test-friendly variant of [`load_saved_queries`] rooted at `data_dir`.
pub fn load_saved_queries_in(data_dir: &Path) -> Vec<SavedQueryItem> {
    read_saved_queries_in(data_dir).items
}

/// The saved queries, and how much of them could not be read.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SavedQueries {
    pub items: Vec<SavedQueryItem>,
    /// Files and folders that exist and could not be read, or are too large.
    pub unreadable: usize,
    /// The library may hold more files than are read.
    pub truncated: bool,
}

/// [`load_saved_queries_in`] for callers whose answer depends on having seen
/// everything. Something that is not there is not an error.
pub fn read_saved_queries_in(data_dir: &Path) -> SavedQueries {
    let mut items = Vec::new();
    let mut unreadable = 0;

    let pins_path = data_dir.join(PINS_FILE_NAME);
    let pins = match std::fs::read_to_string(&pins_path) {
        Ok(text) => serde_json::from_str::<Vec<RawPinEntry>>(&text).ok(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(Vec::new()),
        Err(_) => None,
    };
    unreadable += usize::from(pins.is_none());
    if let Some(pins) = pins {
        for pin in pins {
            let trimmed = pin.sql.trim();
            if trimmed.is_empty() {
                continue;
            }
            let name = if pin.name.trim().is_empty() {
                first_line_preview(trimmed)
            } else {
                pin.name.trim().to_string()
            };
            items.push(SavedQueryItem {
                name,
                description: pin.description.trim().to_string(),
                tags: pin.tags,
                server: pin.server,
                database: pin.database.filter(|d| !d.trim().is_empty()),
                sql: redact_sql_literals(trimmed),
            });
        }
    }

    let library_root = resolve_library_root(data_dir);
    let mut truncated = false;
    if library_root.is_dir() {
        let mut files = Vec::new();
        collect_sql_files(&library_root, &mut files, &mut unreadable);
        files.sort();
        truncated = files.len() >= MAX_LIBRARY_FILES;
        for file in files.into_iter().take(MAX_LIBRARY_FILES) {
            match read_library_sql_file(&library_root, &file) {
                Ok(item) => items.extend(item),
                Err(()) => unreadable += 1,
            }
        }
    } else if library_root != data_dir.join(LIBRARY_DIR_NAME)
        || std::fs::symlink_metadata(&library_root)
            .is_err_and(|e| e.kind() != std::io::ErrorKind::NotFound)
    {
        // Only the default folder may be missing: nobody made a library yet.
        unreadable += 1;
    }

    SavedQueries {
        items,
        unreadable,
        truncated,
    }
}

fn resolve_library_root(data_dir: &Path) -> PathBuf {
    let prefs_path = data_dir.join(LIBRARY_PREFS_FILE_NAME);
    if let Ok(text) = std::fs::read_to_string(&prefs_path)
        && let Ok(prefs) = serde_json::from_str::<RawLibraryPreferences>(&text)
        && let Some(root) = prefs.root_path
    {
        let trimmed = root.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    data_dir.join(LIBRARY_DIR_NAME)
}

fn collect_sql_files(dir: &Path, out: &mut Vec<PathBuf>, unreadable: &mut usize) {
    if out.len() >= MAX_LIBRARY_FILES {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        *unreadable += 1;
        return;
    };
    let mut paths: Vec<PathBuf> = Vec::new();
    for entry in entries {
        match entry {
            Ok(entry) => paths.push(entry.path()),
            Err(_) => *unreadable += 1,
        }
    }
    paths.sort();
    for path in paths {
        if out.len() >= MAX_LIBRARY_FILES {
            return;
        }
        if path.is_dir() {
            if let Some(name) = path.file_name().and_then(|n| n.to_str())
                && !SKIP_DIR_NAMES.contains(&name)
            {
                collect_sql_files(&path, out, unreadable);
            }
        } else if path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("sql"))
        {
            out.push(path);
        }
    }
}

/// `Ok(None)` for a file without SQL, `Err` for one that was not read.
fn read_library_sql_file(root: &Path, path: &Path) -> Result<Option<SavedQueryItem>, ()> {
    let meta = std::fs::metadata(path).map_err(|_| ())?;
    if meta.len() > MAX_LIBRARY_FILE_BYTES {
        return Err(());
    }
    let raw = std::fs::read_to_string(path).map_err(|_| ())?;
    let normalized = raw.replace("\r\n", "\n");
    let trimmed = normalized.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let (connection, database) = parse_library_front_matter(trimmed);
    let rel_name = path
        .strip_prefix(root)
        .unwrap_or(path)
        .with_extension("")
        .to_string_lossy()
        .replace('\\', "/");
    let name = if rel_name.is_empty() {
        path.file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "query".into())
    } else {
        rel_name
    };
    Ok(Some(SavedQueryItem {
        name,
        description: "SQL Library file".into(),
        tags: vec!["sql-library".into()],
        server: connection.unwrap_or_default(),
        database,
        sql: redact_sql_literals(trimmed),
    }))
}

fn parse_library_front_matter(text: &str) -> (Option<String>, Option<String>) {
    let first = text.lines().next().unwrap_or("").trim();
    let Some(mut rest) = first.strip_prefix(FRONT_MATTER_PREFIX) else {
        return (None, None);
    };
    let mut connection = None;
    let mut database = None;
    rest = rest.trim();
    while !rest.is_empty() {
        let Some(eq) = rest.find('=') else {
            break;
        };
        let key = rest[..eq].trim();
        rest = rest[eq + 1..].trim_start();
        let value = if let Some(stripped) = rest.strip_prefix('"') {
            if let Some(end) = stripped.find('"') {
                let v = stripped[..end].to_string();
                rest = stripped[end + 1..].trim_start();
                v
            } else {
                let v = stripped.to_string();
                rest = "";
                v
            }
        } else {
            let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
            let v = rest[..end].to_string();
            rest = rest[end..].trim_start();
            v
        };
        if !value.is_empty() {
            match key {
                "connection" => connection = Some(value),
                "database" => database = Some(value),
                _ => {}
            }
        }
    }
    (connection, database)
}

fn first_line_preview(sql: &str) -> String {
    let line = sql.lines().next().unwrap_or("").trim();
    let chars: Vec<char> = line.chars().collect();
    if chars.len() > 48 {
        let prefix: String = chars.into_iter().take(48).collect();
        format!("{prefix}…")
    } else {
        line.to_string()
    }
}

/// Load user SQL snippets from SQLLY's default data/config directory.
/// Read-only; never creates or modifies files.
pub fn load_snippets() -> Vec<SnippetItem> {
    if let Some(data_dir) = default_data_dir() {
        let items = load_snippets_in(&data_dir);
        if !items.is_empty() || data_dir.join(SNIPPETS_FILE_NAME).exists() {
            return items;
        }
    }
    if let Some(config_dir) = default_config_dir() {
        return load_snippets_in(&config_dir);
    }
    Vec::new()
}

/// Test-friendly variant of [`load_snippets`] rooted at `dir`.
pub fn load_snippets_in(dir: &Path) -> Vec<SnippetItem> {
    let path = dir.join(SNIPPETS_FILE_NAME);
    let Ok(text) = std::fs::read_to_string(&path) else {
        return Vec::new();
    };
    let Ok(prefs) = serde_json::from_str::<RawSnippetPreferences>(&text) else {
        return Vec::new();
    };
    prefs
        .snippets
        .into_iter()
        .filter(|s| !s.body.trim().is_empty())
        .map(|s| {
            let prefix = s.prefix.trim().to_string();
            let description = s.description.trim().to_string();
            let name = if !prefix.is_empty() {
                prefix.clone()
            } else if !description.is_empty() {
                description.clone()
            } else {
                "snippet".into()
            };
            SnippetItem {
                name,
                prefix,
                description,
                body: redact_sql_literals(s.body.trim()),
            }
        })
        .collect()
}

/// Load recent query execution history from `<data_dir>/SQLLY/query-history.db`
/// in strictly read-only SQLite mode.
pub fn load_recent_history(limit: usize) -> Vec<HistoryResourceItem> {
    let Some(dir) = default_data_dir() else {
        return Vec::new();
    };
    load_recent_history_in(&dir, limit)
}

/// Test-friendly variant of [`load_recent_history`] rooted at `data_dir`.
pub fn load_recent_history_in(data_dir: &Path, limit: usize) -> Vec<HistoryResourceItem> {
    let limit = if limit == 0 {
        DEFAULT_HISTORY_LIMIT
    } else {
        limit.min(500)
    };
    let path = data_dir.join(HISTORY_DB_FILE_NAME);
    if !path.is_file() {
        return Vec::new();
    }
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let Ok(conn) = Connection::open_with_flags(&path, flags) else {
        return Vec::new();
    };
    let Ok(mut stmt) = conn.prepare(
        "SELECT executed_at, server, database, outcome, duration_ms, affected_rows, sql \
         FROM history \
         ORDER BY executed_at DESC, id DESC \
         LIMIT ?1",
    ) else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map([limit as i64], |row| {
        let executed_at: String = row.get(0)?;
        let server: String = row.get(1)?;
        let database: Option<String> = row.get(2)?;
        let outcome: String = row.get(3)?;
        let duration_ms: Option<i64> = row.get(4)?;
        let affected_rows: Option<i64> = row.get(5)?;
        let sql: String = row.get(6)?;
        Ok(HistoryResourceItem {
            executed_at,
            server,
            database: database.filter(|d| !d.trim().is_empty()),
            outcome,
            duration_ms: duration_ms.and_then(|v| u64::try_from(v).ok()),
            affected_rows: affected_rows.and_then(|v| u64::try_from(v).ok()),
            sql: redact_sql_literals(sql.trim()),
        })
    }) else {
        return Vec::new();
    };

    rows.flatten().collect()
}

pub fn saved_queries_to_json(items: &[SavedQueryItem]) -> serde_json::Value {
    serde_json::json!({
        "count": items.len(),
        "saved_queries": items,
    })
}

pub fn snippets_to_json(items: &[SnippetItem]) -> serde_json::Value {
    serde_json::json!({
        "count": items.len(),
        "snippets": items,
    })
}

pub fn history_to_json(items: &[HistoryResourceItem]) -> serde_json::Value {
    serde_json::json!({
        "count": items.len(),
        "history": items,
    })
}

pub fn format_saved_queries_markdown(items: &[SavedQueryItem]) -> String {
    let mut out = format!("# Saved Queries ({})\n", items.len());
    if items.is_empty() {
        out.push_str("\n_No saved queries found._\n");
        return out;
    }
    for item in items {
        out.push_str(&format!("\n## {}\n", item.name));
        if !item.description.is_empty() {
            out.push_str(&format!("{}\n", item.description));
        }
        let mut meta = Vec::new();
        if !item.server.is_empty() {
            meta.push(format!("server: `{}`", item.server));
        }
        if let Some(db) = &item.database {
            meta.push(format!("database: `{db}`"));
        }
        if !item.tags.is_empty() {
            meta.push(format!("tags: {}", item.tags.join(", ")));
        }
        if !meta.is_empty() {
            out.push_str(&format!("{}\n", meta.join(" · ")));
        }
        out.push_str(&format!("\n```sql\n{}\n```\n", item.sql));
    }
    out
}

pub fn format_snippets_markdown(items: &[SnippetItem]) -> String {
    let mut out = format!("# SQL Snippets ({})\n", items.len());
    if items.is_empty() {
        out.push_str("\n_No snippets configured._\n");
        return out;
    }
    for item in items {
        out.push_str(&format!("\n## `{}`", item.prefix));
        if !item.description.is_empty() {
            out.push_str(&format!(" — {}", item.description));
        }
        out.push_str(&format!("\n\n```sql\n{}\n```\n", item.body));
    }
    out
}

pub fn format_history_markdown(items: &[HistoryResourceItem]) -> String {
    let mut out = format!("# Recent Query History ({})\n", items.len());
    if items.is_empty() {
        out.push_str("\n_No query history recorded._\n");
        return out;
    }
    for item in items {
        let target = match &item.database {
            Some(db) => format!("{}/{db}", item.server),
            None => item.server.clone(),
        };
        let duration = item
            .duration_ms
            .map(|ms| format!(" · {ms} ms"))
            .unwrap_or_default();
        let rows = item
            .affected_rows
            .map(|n| format!(" · {n} rows"))
            .unwrap_or_default();
        out.push_str(&format!(
            "\n### `{}` — `{target}` ({}{duration}{rows})\n\n```sql\n{}\n```\n",
            item.executed_at, item.outcome, item.sql
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_pins_and_library_files_and_redacts_literals() {
        let dir = tempfile::tempdir().unwrap();
        let pins = serde_json::json!([
            {
                "name": "Daily Revenue",
                "description": "Morning totals",
                "tags": ["finance", "daily"],
                "server": "analytics-pg",
                "database": "warehouse",
                "timestamp": "2026-12-20T08:00:00Z",
                "sql": "SELECT * FROM orders WHERE customer_email = 'alice@example.com' AND total > 500"
            }
        ]);
        std::fs::write(
            dir.path().join(PINS_FILE_NAME),
            serde_json::to_string_pretty(&pins).unwrap(),
        )
        .unwrap();

        let lib_dir = dir.path().join(LIBRARY_DIR_NAME).join("reports");
        std::fs::create_dir_all(&lib_dir).unwrap();
        std::fs::write(
            lib_dir.join("active_users.sql"),
            "-- sqlly: connection=\"prod-ro\" database=app\nSELECT id FROM users WHERE secret_token = 'tok_12345'\n",
        )
        .unwrap();

        let items = load_saved_queries_in(dir.path());
        assert_eq!(items.len(), 2);

        assert_eq!(items[0].name, "Daily Revenue");
        assert_eq!(items[0].tags, vec!["finance", "daily"]);
        assert_eq!(items[0].server, "analytics-pg");
        assert_eq!(items[0].database.as_deref(), Some("warehouse"));
        assert!(!items[0].sql.contains("alice@example.com"));
        assert!(!items[0].sql.contains("500"));

        assert_eq!(items[1].name, "reports/active_users");
        assert_eq!(items[1].server, "prod-ro");
        assert_eq!(items[1].database.as_deref(), Some("app"));
        assert_eq!(items[1].tags, vec!["sql-library"]);
        assert!(!items[1].sql.contains("tok_12345"));

        let md = format_saved_queries_markdown(&items).replace("\r\n", "\n");
        assert!(md.contains("# Saved Queries (2)"));
        assert!(md.contains("## Daily Revenue"));
        assert!(md.contains("## reports/active_users"));

        let json = saved_queries_to_json(&items);
        assert_eq!(json["count"], 2);
    }

    #[test]
    fn loads_snippets_and_redacts_literals() {
        let dir = tempfile::tempdir().unwrap();
        let raw = serde_json::json!({
            "version": 1,
            "snippets": [
                {
                    "prefix": "seluser",
                    "description": "Lookup user by email",
                    "body": "SELECT * FROM users WHERE email = 'secret@corp.com' LIMIT 10"
                }
            ],
            "quickActions": []
        });
        std::fs::write(
            dir.path().join(SNIPPETS_FILE_NAME),
            serde_json::to_string_pretty(&raw).unwrap(),
        )
        .unwrap();

        let items = load_snippets_in(dir.path());
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].prefix, "seluser");
        assert_eq!(items[0].description, "Lookup user by email");
        assert!(!items[0].body.contains("secret@corp.com"));

        let md = format_snippets_markdown(&items).replace("\r\n", "\n");
        assert!(md.contains("# SQL Snippets (1)"));
        assert!(md.contains("## `seluser` — Lookup user by email"));

        let json = snippets_to_json(&items);
        assert_eq!(json["count"], 1);
    }

    #[test]
    fn loads_recent_history_readonly_and_redacts_literals() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join(HISTORY_DB_FILE_NAME);
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE history (
                    id INTEGER PRIMARY KEY,
                    executed_at TEXT NOT NULL,
                    server TEXT NOT NULL,
                    database TEXT,
                    sql TEXT NOT NULL,
                    sql_hash TEXT NOT NULL,
                    outcome TEXT NOT NULL,
                    duration_ms INTEGER,
                    affected_rows INTEGER,
                    provenance TEXT NOT NULL DEFAULT 'manual',
                    rollback_sql TEXT,
                    run_count INTEGER NOT NULL DEFAULT 1
                );
                INSERT INTO history (executed_at, server, database, sql, sql_hash, outcome, duration_ms, affected_rows)
                VALUES
                  ('2026-12-20T09:00:00Z', 'srv1', 'db1', 'SELECT * FROM users WHERE ssn = ''123-45-6789''', 'h1', 'succeeded', 14, 1),
                  ('2026-12-20T10:00:00Z', 'srv2', NULL, 'UPDATE accounts SET balance = 99999 WHERE id = 7', 'h2', 'failed', 5, 0);",
            )
            .unwrap();
        }

        let items = load_recent_history_in(dir.path(), 10);
        assert_eq!(items.len(), 2);
        // Most recent first
        assert_eq!(items[0].executed_at, "2026-12-20T10:00:00Z");
        assert_eq!(items[0].server, "srv2");
        assert_eq!(items[0].database, None);
        assert_eq!(items[0].outcome, "failed");
        assert_eq!(items[0].duration_ms, Some(5));
        assert!(!items[0].sql.contains("99999"));

        assert_eq!(items[1].executed_at, "2026-12-20T09:00:00Z");
        assert_eq!(items[1].database.as_deref(), Some("db1"));
        assert!(!items[1].sql.contains("123-45-6789"));

        let md = format_history_markdown(&items).replace("\r\n", "\n");
        assert!(md.contains("# Recent Query History (2)"));
        assert!(md.contains("srv1/db1"));
        assert!(md.contains("14 ms"));

        let json = history_to_json(&items);
        assert_eq!(json["count"], 2);
    }

    #[test]
    fn missing_files_return_empty_without_creating_anything() {
        let dir = tempfile::tempdir().unwrap();
        assert!(load_saved_queries_in(dir.path()).is_empty());
        assert!(load_snippets_in(dir.path()).is_empty());
        assert!(load_recent_history_in(dir.path(), DEFAULT_HISTORY_LIMIT).is_empty());
        // Strictly read-only: no files created.
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }
}
