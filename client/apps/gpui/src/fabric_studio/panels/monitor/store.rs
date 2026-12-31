//! The monitor archive on disk: one file per Entra account under
//! `<data_dir>/SQLLY/fabric-monitor`, readable by its owner only. Never
//! written for the sample tenant.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use chrono::Utc;
use sqlly_fabric::monitor::archive::Archive;

use super::super::super::store_fs;

/// Bumped if the file layout changes; other versions are ignored.
const FILE_VERSION: u32 = 1;

#[derive(serde::Serialize, serde::Deserialize)]
struct StoreFile {
    version: u32,
    archive: Archive,
}

/// `None` when this computer has no per-user data folder.
pub(super) fn default_dir() -> Option<PathBuf> {
    store_fs::data_dir("fabric-monitor")
}

fn file_for(dir: &Path, account_id: &str) -> PathBuf {
    dir.join(format!("{}.json", store_fs::account_stem(account_id)))
}

/// A missing or other-version file reads as empty; one that does not parse
/// is also set aside, so the next save does not overwrite it.
pub(super) fn load(dir: &Path, account_id: &str) -> Archive {
    let path = file_for(dir, account_id);
    let Ok(text) = std::fs::read_to_string(&path) else {
        return Archive::default();
    };
    match serde_json::from_str::<StoreFile>(&text) {
        Ok(file) if file.version == FILE_VERSION => file.archive,
        Ok(_) => Archive::default(),
        Err(_) => {
            store_fs::quarantine(&path);
            Archive::default()
        }
    }
}

/// `archive` as it may be written: without query text when the user's masking
/// rules hide it (`hidden`). Whether to keep text stays as the user chose.
pub(super) fn without_hidden_text(mut archive: Archive, hidden: bool) -> Archive {
    if hidden {
        for query in &mut archive.queries {
            query.text = None;
        }
    }
    archive
}

/// The number of the newest save written. Saves run in the background, and
/// an older one finishing last must not bring back text the user removed.
static LAST_SAVE: Mutex<u64> = Mutex::new(0);

pub(super) fn save(
    dir: &Path,
    account_id: &str,
    mut archive: Archive,
    number: u64,
) -> std::io::Result<()> {
    let mut last = LAST_SAVE.lock().unwrap_or_else(|e| e.into_inner());
    if number < *last {
        return Ok(());
    }
    archive.prune(Utc::now());
    let body = serde_json::to_string(&StoreFile {
        version: FILE_VERSION,
        archive,
    })
    .map_err(std::io::Error::other)?;
    store_fs::write_private_atomic(&file_for(dir, account_id), body.as_bytes())?;
    *last = number;
    Ok(())
}

/// Removes the account's file and a set-aside copy of it.
pub(super) fn delete(dir: &Path, account_id: &str, number: u64) -> std::io::Result<()> {
    let mut last = LAST_SAVE.lock().unwrap_or_else(|e| e.into_inner());
    *last = (*last).max(number);
    let path = file_for(dir, account_id);
    let _ = std::fs::remove_file(path.with_extension("json.bad"));
    match std::fs::remove_file(&path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// The next save's number, unique in this process.
pub(super) fn next_number() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_fabric::monitor::capacity_history::CapacityHour;

    fn archive(name: &str) -> Archive {
        Archive {
            capacity: vec![CapacityHour {
                hour: Utc::now(),
                capacity_id: name.into(),
                windows: 1,
                ..CapacityHour::default()
            }],
            ..Archive::default()
        }
    }

    // One test: the save counter is shared by the whole process.
    #[test]
    fn saves_stay_per_account_in_order_and_can_be_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let (first, second) = (next_number(), next_number());
        save(dir.path(), "a", archive("new"), second).unwrap();
        save(dir.path(), "a", archive("old"), first).unwrap();
        assert_eq!(load(dir.path(), "a").capacity[0].capacity_id, "new");
        assert_eq!(load(dir.path(), "b"), Archive::default());

        delete(dir.path(), "a", next_number()).unwrap();
        delete(dir.path(), "a", next_number()).unwrap();
        assert_eq!(load(dir.path(), "a"), Archive::default());
    }

    #[test]
    fn query_text_that_masking_hides_is_not_kept() {
        use sqlly_fabric::monitor::archive::QueryDay;
        let mut kept = Archive::default();
        kept.set_keep_text(true);
        kept.merge_queries(vec![QueryDay {
            item: sqlly_fabric::ResourceKey {
                workspace_id: "ws".into(),
                item_id: "wh".into(),
            },
            day: Utc::now().date_naive(),
            query_hash: "h".into(),
            runs: 1,
            average_ms: 1.0,
            average_cpu_ms: None,
            text: Some("SELECT 'ann@x.example'".into()),
        }]);
        assert_eq!(without_hidden_text(kept.clone(), false), kept);
        let written = without_hidden_text(kept, true);
        assert!(!serde_json::to_string(&written).unwrap().contains("ann@"));
        assert!(written.keep_text, "the user's choice stays");
        assert_eq!(written.queries.len(), 1);
    }

    #[test]
    fn an_unreadable_file_is_set_aside() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(file_for(dir.path(), "a"), "{").unwrap();
        assert_eq!(load(dir.path(), "a"), Archive::default());
        assert!(!file_for(dir.path(), "a").exists());
    }

    #[test]
    fn clear_all_data_removes_the_folder() {
        let roots = crate::app_data_reset::persisted_data_paths();
        if let Some(dir) = default_dir() {
            assert!(roots.iter().any(|root| dir.starts_with(root)));
        }
    }
}
