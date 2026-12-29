//! The database that an agent names for a connection.

use std::path::Path;

use sqlly_core::{ConnectionKind, ConnectionProfile};

const OTHER_FILE: &str = "refused: this connection is one file, and `database` cannot name \
                          another. Leave `database` out, or make a connection for the other file";

/// `database` for `profile`, if an agent may choose it. Where a connection is
/// a file, the drivers also take the file from the database, so another path
/// there would open a file that the user made no connection for.
pub fn chosen(profile: &ConnectionProfile, database: &str) -> Result<String, String> {
    if profile.database.as_deref() == Some(database) {
        return Ok(database.to_string());
    }
    if database.chars().any(char::is_control) {
        return Err("refused: a database name has no control characters".into());
    }
    let kind = profile.database_type.connection_kind();
    let file = match kind {
        ConnectionKind::SqliteFile => sqlly_engines::sqlite::database_path,
        ConnectionKind::DuckDbFile => sqlly_engines::duckdb::database_path,
        _ => return Ok(database.to_string()),
    };
    let own = file(profile).map_err(|error| error.to_string())?;
    if own == database.trim() {
        return Ok(own);
    }
    if may_be_on_network(database) {
        return Err(OTHER_FILE.into());
    }
    if is_same_file(&own, database) {
        return Ok(own);
    }
    let mut other = profile.clone();
    other.database = Some(database.to_string());
    if file(&other).is_ok_and(|path| path == own) {
        // A name in the file, or in DuckDB one that is attached.
        return Ok(database.to_string());
    }
    // The connection has its file in `database`, so a name would replace it.
    let is_name = match kind {
        ConnectionKind::DuckDbFile => {
            let stem = Path::new(&own).file_stem().and_then(|stem| stem.to_str());
            database == "main" || database == "memory" || Some(database) == stem
        }
        _ => !database.trim().is_empty() && !database.contains(['/', '\\', '.', ':']),
    };
    if is_name {
        return Ok(own);
    }
    Err(OTHER_FILE.into())
}

/// Whether Windows would take `path` to another computer: two slashes of
/// either kind at the start, or `\??\`. Only to look at such a file would
/// contact that computer. Decided by the text, and the same on each system.
fn may_be_on_network(path: &str) -> bool {
    let slash = |c: Option<char>| matches!(c, Some('/' | '\\'));
    let mut start = path.trim().chars();
    slash(start.next()) && matches!(start.next(), Some('/' | '\\' | '?'))
}

/// The same file, written another way.
fn is_same_file(own: &str, other: &str) -> bool {
    let real = |path: &str| std::fs::canonicalize(path.trim()).ok();
    real(own).is_some_and(|own| real(other) == Some(own))
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_core::{DatabaseType, SecretProvider, SecretRef};

    fn profile(engine: DatabaseType, server: &str, database: Option<&str>) -> ConnectionProfile {
        let secret = SecretRef {
            provider: SecretProvider::InMemory,
            key: "k".into(),
        };
        let mut profile = ConnectionProfile::sql_login("p", server, "", secret);
        profile.database_type = engine;
        profile.database = database.map(str::to_string);
        profile
    }

    /// The file that the driver opens for what an agent asks.
    fn opened(own: &ConnectionProfile, database: &str) -> Option<String> {
        let mut asked = own.clone();
        asked.database = Some(chosen(own, database).ok()?);
        let path = match own.database_type {
            DatabaseType::Sqlite => sqlly_engines::sqlite::database_path(&asked),
            _ => sqlly_engines::duckdb::database_path(&asked),
        };
        Some(path.unwrap())
    }

    #[test]
    fn an_agent_cannot_open_another_file() {
        let file = "/data/shop.db";
        for engine in [DatabaseType::Sqlite, DatabaseType::DuckDb] {
            let in_server = profile(engine, file, None);
            let in_database = profile(engine, "", Some(file));
            let in_both = profile(engine, file, Some(file));
            for own in [&in_server, &in_database, &in_both] {
                for name in [file, "main", "shop"] {
                    let path = opened(own, name);
                    assert_eq!(path.as_deref(), Some(file), "{engine:?} {name}");
                }
                for other in [
                    "/data/other.db",
                    "other.db",
                    "../x",
                    ":memory:",
                    "C:\\x",
                    "file:x",
                    " x.db",
                    "",
                    "a\nb",
                ] {
                    let path = opened(own, other);
                    assert!(path.is_none_or(|path| path == file), "{engine:?} {other}");
                }
            }
            assert!(chosen(&in_database, "/data/other.db").is_err());
        }
        // An attached database is a name of its own in DuckDB.
        let own = profile(DatabaseType::DuckDb, file, None);
        assert_eq!(chosen(&own, "attached").unwrap(), "attached");
        let own = profile(DatabaseType::DuckDb, "", Some(file));
        assert!(chosen(&own, "attached").is_err());
    }

    #[test]
    fn the_same_file_can_be_written_another_way() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("shop.db");
        std::fs::write(&file, "").unwrap();
        std::fs::write(dir.path().join("other.db"), "").unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        let file = file.to_str().unwrap();
        let written = |name: &str| dir.path().join("sub/..").join(name).display().to_string();
        for engine in [DatabaseType::Sqlite, DatabaseType::DuckDb] {
            for own in [profile(engine, file, None), profile(engine, "", Some(file))] {
                assert_eq!(
                    chosen(&own, &written("shop.db")).unwrap(),
                    file,
                    "{engine:?}"
                );
                let path = opened(&own, &written("other.db"));
                assert!(path.is_none_or(|path| path == file), "{engine:?}");
            }
        }
    }

    /// Decided by the text alone, before anything looks for the file.
    #[test]
    fn a_path_to_another_computer_is_refused_unseen() {
        let network = [
            r"\\host\share\x.db",
            "//host/share/x.db",
            r"\/host\share\x.db",
            r"/\host\share\x.db",
            r"\\?\UNC\host\share\x.db",
            r"\??\UNC\host\share\x.db",
            r"\\.\UNC\host\share\x.db",
            r"  \\host\share\x.db",
        ];
        for path in network {
            assert!(may_be_on_network(path), "{path}");
        }
        for path in [
            "/data/x.db",
            r"C:\data\x.db",
            "x.db",
            "../x.db",
            r"\data\x.db",
            "main",
            "",
            "/",
        ] {
            assert!(!may_be_on_network(path), "{path}");
        }
        for engine in [DatabaseType::Sqlite, DatabaseType::DuckDb] {
            for own in [
                profile(engine, "/data/shop.db", None),
                profile(engine, "", Some("/data/shop.db")),
            ] {
                for path in network {
                    assert_eq!(
                        chosen(&own, path).unwrap_err(),
                        OTHER_FILE,
                        "{engine:?} {path}"
                    );
                }
            }
            // The connection's own file may be there, spelled the same.
            let share = r"\\host\share\shop.db";
            for own in [
                profile(engine, share, None),
                profile(engine, "", Some(share)),
            ] {
                assert_eq!(chosen(&own, share).unwrap(), share, "{engine:?}");
                assert!(chosen(&own, "//host/share/shop.db").is_err(), "{engine:?}");
            }
        }
    }

    #[test]
    fn a_server_gets_the_name_as_it_is() {
        let own = profile(DatabaseType::Postgres, "db", Some("app"));
        assert_eq!(chosen(&own, "it's \"x\"").unwrap(), "it's \"x\"");
        assert!(chosen(&own, "a\nb").is_err());
    }
}
