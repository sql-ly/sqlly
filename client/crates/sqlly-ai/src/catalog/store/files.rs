//! Which files in a folder this store wrote, for a folder that may hold
//! someone else's files too.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags};

use super::{CATALOGS_FOLDER, sanitize};

/// What [`stored_catalog_files`] found below a catalog folder.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct CatalogFiles {
    /// Written by this store.
    pub ours: Vec<PathBuf>,
    /// A `.sqlite` file that did not show this store's tables, or a folder
    /// that could not be looked through. It may be anyone's, ours included: a
    /// catalog that is open can have its tables in the `-wal` file only.
    pub unknown: Vec<PathBuf>,
}

/// The catalog files below `root`: the ones [`super::CatalogScope::db_path`]
/// names, what SQLite keeps beside them, and the backups of damaged ones.
///
/// A catalog counts as ours only when it also holds this store's tables. Links
/// are not followed.
pub fn stored_catalog_files(root: &Path) -> CatalogFiles {
    let mut files = CatalogFiles::default();
    let folder = std::path::absolute(root)
        .unwrap_or_else(|_| root.to_path_buf())
        .join(CATALOGS_FOLDER);
    let entries = match std::fs::symlink_metadata(&folder) {
        Err(error) if error.kind() == ErrorKind::NotFound => return files,
        Ok(found) if found.is_dir() => std::fs::read_dir(&folder),
        Ok(found) if !found.is_symlink() => return files,
        // A link, or something that cannot be looked at.
        _ => {
            files.unknown.push(folder);
            return files;
        }
    };
    let Ok(entries) = entries else {
        files.unknown.push(folder);
        return files;
    };
    for entry in entries {
        let Ok(entry) = entry else {
            files.unknown.push(folder.clone());
            continue;
        };
        if !entry.file_type().is_ok_and(|kind| kind.is_file()) {
            continue;
        }
        let name = entry.file_name();
        let Some(name) = name.to_str().filter(|name| sanitize(name) == *name) else {
            continue;
        };
        if is_backup_name(name) {
            files.ours.push(entry.path());
        } else if name.ends_with(".sqlite") {
            if !holds_a_catalog(&entry.path()) {
                files.unknown.push(entry.path());
                continue;
            }
            files.ours.push(entry.path());
            for suffix in ["-wal", "-shm", "-journal"] {
                let beside = folder.join(format!("{name}{suffix}"));
                if std::fs::symlink_metadata(&beside).is_ok_and(|found| found.is_file()) {
                    files.ours.push(beside);
                }
            }
        }
    }
    files.ours.sort();
    files.unknown.sort();
    files.unknown.dedup();
    files
}

/// `<catalog>.sqlite.corrupt-<milliseconds>`, as `back_up_corrupt_catalog`
/// writes it. A damaged file cannot be asked for its tables.
fn is_backup_name(name: &str) -> bool {
    let Some((_, time)) = name.rsplit_once(".sqlite.corrupt-") else {
        return false;
    };
    let time = time
        .strip_suffix("-wal")
        .or_else(|| time.strip_suffix("-shm"))
        .unwrap_or(time);
    time.len() == 13 && time.bytes().all(|b| b.is_ascii_digit())
}

/// The address SQLite opens an absolute path under as unchangeable. The path
/// follows an empty host, so a network folder keeps its own two slashes:
/// `\\server\share` becomes `file:////server/share`.
fn unchangeable_uri(path: &str, windows: bool) -> String {
    let path = if windows {
        let path = match path.strip_prefix(r"\\?\UNC\") {
            Some(share) => format!(r"\\{share}"),
            None => path.strip_prefix(r"\\?\").unwrap_or(path).to_string(),
        };
        path.replace('\\', "/")
    } else {
        path.to_string()
    };
    let path = path
        .replace('%', "%25")
        .replace('?', "%3F")
        .replace('#', "%23");
    let slash = if path.starts_with('/') { "" } else { "/" };
    format!("file://{slash}{path}?immutable=1")
}

/// Opened as unchangeable, so looking at someone else's file leaves no trace
/// beside it. That also leaves out what is only in the `-wal` file.
fn holds_a_catalog(path: &Path) -> bool {
    let Some(path) = path.to_str() else {
        return false;
    };
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY
        | OpenFlags::SQLITE_OPEN_URI
        | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    Connection::open_with_flags(unchangeable_uri(path, cfg!(windows)), flags)
        .and_then(|conn| {
            conn.query_row(
                "SELECT count(*) = 2 FROM sqlite_master
                 WHERE type = 'table' AND name IN ('catalog_object', 'catalog_embedding')",
                [],
                |row| row.get(0),
            )
        })
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::super::{CatalogScope, CatalogStore};
    use super::*;

    #[test]
    fn only_files_of_this_store_are_named() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("50% shared #1");
        let scope = CatalogScope {
            root: root.clone(),
            connection_fingerprint: "srv|1433|sql".into(),
            database: Some("Sales".into()),
        };
        drop(CatalogStore::open(&scope).unwrap());
        let ours = scope.db_path();
        let folder = ours.parent().unwrap();
        let backup = folder.join("srv_1433_sql.Old.sqlite.corrupt-1766900000000");
        std::fs::write(&backup, "damaged").unwrap();

        let foreign = folder.join("accounts.sqlite");
        Connection::open(&foreign)
            .unwrap()
            .execute_batch("CREATE TABLE accounts (id INTEGER)")
            .unwrap();
        let empty = folder.join("empty.sqlite");
        std::fs::write(&empty, "").unwrap();
        let text = folder.join("text.sqlite");
        std::fs::write(&text, "not a database").unwrap();
        std::fs::write(folder.join("notes.corrupt-1766900000000"), "x").unwrap();
        std::fs::write(folder.join("accounts.sqlite-wal"), "").unwrap();
        std::fs::create_dir(folder.join("folder.sqlite")).unwrap();
        std::fs::copy(&ours, root.join("outside.sqlite")).unwrap();

        let mut ours = vec![ours, backup];
        ours.sort();
        let unknown = vec![foreign, empty, text];
        assert_eq!(stored_catalog_files(&root), CatalogFiles { ours, unknown });
    }

    #[test]
    fn a_catalog_with_its_tables_in_the_wal_only_is_unknown() {
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().join(CATALOGS_FOLDER);
        std::fs::create_dir(&folder).unwrap();
        let path = folder.join("srv.sqlite");
        let open = Connection::open(&path).unwrap();
        open.execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE catalog_object (id INTEGER);
             CREATE TABLE catalog_embedding (id INTEGER);",
        )
        .unwrap();
        assert!(folder.join("srv.sqlite-wal").exists());
        let files = stored_catalog_files(temp.path());
        assert_eq!((files.ours, files.unknown), (vec![], vec![path.clone()]));

        // The last one to close it writes the tables into the file.
        drop(open);
        assert_eq!(stored_catalog_files(temp.path()).ours, vec![path]);
    }

    #[cfg(unix)]
    #[test]
    fn a_relative_root_is_found_too() {
        let temp = tempfile::tempdir().unwrap();
        let from = std::env::current_dir().unwrap();
        let up = "../".repeat(from.components().count() - 1);
        let below = temp.path().strip_prefix("/").unwrap();
        let root = Path::new(&up).join(below);
        assert!(root.is_relative());
        let scope = CatalogScope {
            root: root.clone(),
            connection_fingerprint: "srv".into(),
            database: None,
        };
        drop(CatalogStore::open(&scope).unwrap());
        let files = stored_catalog_files(&root);
        assert_eq!(files.unknown, Vec::<PathBuf>::new());
        assert_eq!(files.ours.len(), 1);
        assert!(files.ours[0].is_absolute());
    }

    #[test]
    fn a_path_becomes_an_address_on_every_system() {
        for (windows, path, address) in [
            (false, "/home/a/x.sqlite", "file:///home/a/x.sqlite"),
            (false, "/a/50% #1?/x", "file:///a/50%25 %231%3F/x"),
            (false, r"/a/b\c", r"file:///a/b\c"),
            (true, r"C:\Users\a\x", "file:///C:/Users/a/x"),
            (true, r"\\server\share\x", "file:////server/share/x"),
            (true, r"\\?\C:\a\x", "file:///C:/a/x"),
            (true, r"\\?\UNC\server\share\x", "file:////server/share/x"),
        ] {
            assert_eq!(
                unchangeable_uri(path, windows),
                format!("{address}?immutable=1")
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn links_are_not_followed() {
        let temp = tempfile::tempdir().unwrap();
        let scope = CatalogScope {
            root: temp.path().join("elsewhere"),
            connection_fingerprint: "srv".into(),
            database: None,
        };
        drop(CatalogStore::open(&scope).unwrap());
        let root = temp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let folder = root.join(CATALOGS_FOLDER);
        std::os::unix::fs::symlink(scope.db_path().parent().unwrap(), &folder).unwrap();
        let files = stored_catalog_files(&root);
        assert_eq!((files.ours, files.unknown), (vec![], vec![folder.clone()]));

        std::fs::remove_file(&folder).unwrap();
        std::fs::create_dir(&folder).unwrap();
        std::os::unix::fs::symlink(scope.db_path(), folder.join("srv.sqlite")).unwrap();
        assert_eq!(stored_catalog_files(&root), CatalogFiles::default());
    }
}
