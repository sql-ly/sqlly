//! Descriptions kept on this computer, one file per Entra account, like the
//! run history: named by a hash of the account ID, readable by its owner
//! only, removed by Clear all data.

use std::path::{Path, PathBuf};

use sqlly_fabric::schema::notes::Notes;

use super::super::super::store_fs;

const FILE_VERSION: u32 = 1;

#[derive(serde::Serialize, serde::Deserialize)]
struct StoreFile {
    version: u32,
    notes: Notes,
}

pub(super) fn default_dir() -> Option<PathBuf> {
    store_fs::data_dir("fabric-descriptions")
}

fn file_for(dir: &Path, account_id: &str) -> PathBuf {
    dir.join(format!("{}.json", store_fs::account_stem(account_id)))
}

/// The account's descriptions. `Err` when there is a file that cannot be
/// read now or was written by a newer SQLLY: it must not be written over.
/// A file that does not parse is set aside as `<name>.bad`.
pub(super) fn load(dir: &Path, account_id: &str) -> Result<Notes, String> {
    let path = file_for(dir, account_id);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Notes::default()),
        Err(e) => return Err(e.to_string()),
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
        store_fs::quarantine(&path);
        return Ok(Notes::default());
    };
    let version = value.get("version").and_then(serde_json::Value::as_u64);
    if version.is_some_and(|v| v > u64::from(FILE_VERSION)) {
        return Err("written by a newer SQLLY".to_string());
    }
    match serde_json::from_value::<StoreFile>(value) {
        Ok(file) => Ok(file.notes),
        Err(_) => {
            store_fs::quarantine(&path);
            Ok(Notes::default())
        }
    }
}

pub(super) fn save(dir: &Path, account_id: &str, notes: &Notes) -> std::io::Result<()> {
    let body = serde_json::to_string(&StoreFile {
        version: FILE_VERSION,
        notes: notes.clone(),
    })
    .map_err(std::io::Error::other)?;
    store_fs::write_private_atomic(&file_for(dir, account_id), body.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_fabric::ResourceKey;
    use sqlly_fabric::schema::notes::NotePath;

    #[test]
    fn descriptions_stay_with_their_account() {
        let dir = tempfile::tempdir().unwrap();
        let item = ResourceKey {
            workspace_id: "w".into(),
            item_id: "i".into(),
        };
        let path = NotePath {
            schema: "dbo".into(),
            object: "t".into(),
            column: None,
        };
        let mut notes = Notes::default();
        notes.set(&item, path, "Sales").unwrap();
        save(dir.path(), "a", &notes).unwrap();
        assert_eq!(load(dir.path(), "a").unwrap(), notes);
        assert_eq!(load(dir.path(), "b").unwrap(), Notes::default());
    }

    #[test]
    fn a_newer_file_is_not_taken_as_empty() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(file_for(dir.path(), "a"), r#"{"version":2,"other":true}"#).unwrap();
        assert!(load(dir.path(), "a").is_err());
        assert!(file_for(dir.path(), "a").exists());
    }
}
