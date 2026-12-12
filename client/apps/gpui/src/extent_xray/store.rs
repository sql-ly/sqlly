//! Local snapshot store: one JSON file under the app data directory holding
//! every saved Extent X-ray summary (metadata only, never secrets or data).
//!
//! Reads and writes block on the disk, so the view calls them from the
//! background executor. A save is a read-modify-write of the whole file:
//! one process-wide lock keeps two tabs or windows saving at once from
//! losing each other's snapshot.

use std::path::PathBuf;
use std::sync::Mutex;

use sqlly_core::DisplayMessage;

use super::model::{Snapshot, SnapshotKey, push_snapshot, snapshots_for};

/// Serializes saves within the process (see the module note).
static WRITE_LOCK: Mutex<()> = Mutex::new(());

#[derive(Clone)]
pub struct SnapshotStore {
    path: PathBuf,
}

/// The file's entries: the snapshots this build reads, and the rest (a
/// newer build's format, or an entry that does not parse) kept verbatim so
/// a save never drops or rewrites them.
#[derive(Default)]
struct Entries {
    readable: Vec<Snapshot>,
    foreign: Vec<serde_json::Value>,
}

impl SnapshotStore {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    /// `<data dir>/SQLLY/ExtentXray/snapshots.json`.
    pub fn default_store() -> Self {
        let mut path = crate::preferences::preferences_path();
        path.push("ExtentXray");
        path.push("snapshots.json");
        Self::new(path)
    }

    fn read(&self) -> Result<Entries, DisplayMessage> {
        let raw = match crate::fs_safe::load_json_store::<Vec<serde_json::Value>>(&self.path) {
            crate::fs_safe::StoreLoad::Missing => return Ok(Entries::default()),
            crate::fs_safe::StoreLoad::Loaded(all) => all,
            crate::fs_safe::StoreLoad::Corrupt { error } => return Err(error),
        };
        let mut entries = Entries::default();
        for value in raw {
            match serde_json::from_value::<Snapshot>(value.clone()) {
                Ok(snapshot) if snapshot.is_readable() => entries.readable.push(snapshot),
                _ => entries.foreign.push(value),
            }
        }
        Ok(entries)
    }

    /// Every snapshot this build can read, for any table.
    pub fn load(&self) -> Result<Vec<Snapshot>, DisplayMessage> {
        Ok(self.read()?.readable)
    }

    /// The snapshots of one table only: a tab never holds the other
    /// tables' history.
    pub fn load_for(&self, key: &SnapshotKey) -> Result<Vec<Snapshot>, DisplayMessage> {
        let all = self.load()?;
        Ok(snapshots_for(&all, key).into_iter().cloned().collect())
    }

    /// Browser builds have no local store to write.
    #[cfg(target_arch = "wasm32")]
    pub fn save(&self, snapshot: Snapshot) -> Result<Vec<Snapshot>, DisplayMessage> {
        let _ = (snapshot, &WRITE_LOCK, push_snapshot);
        Err(crate::localization::deferred_text(
            "extent_xray.snapshot.unavailable_in_browser",
        ))
    }

    /// Append `snapshot` and write the file atomically; returns the
    /// snapshots of its table. A file that exists but does not parse is
    /// never overwritten.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn save(&self, snapshot: Snapshot) -> Result<Vec<Snapshot>, DisplayMessage> {
        let key = SnapshotKey {
            connection_id: snapshot.connection_id.clone(),
            database: snapshot.database.clone(),
            table: snapshot.table.clone(),
        };
        // A poisoned lock only means another save panicked; the file is
        // still read fresh below.
        let _guard = WRITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut entries = self.read()?;
        push_snapshot(&mut entries.readable, snapshot);
        let mut out = entries.foreign;
        for snapshot in &entries.readable {
            out.push(serde_json::to_value(snapshot).map_err(|e| write_failed(&e.to_string()))?);
        }
        let bytes = serde_json::to_vec_pretty(&out).map_err(|e| write_failed(&e.to_string()))?;
        crate::fs_safe::write_atomic(&self.path, &bytes)
            .map_err(|e| write_failed(&e.to_string()))?;
        Ok(snapshots_for(&entries.readable, &key)
            .into_iter()
            .cloned()
            .collect())
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn write_failed(detail: &str) -> DisplayMessage {
    crate::localization::deferred("extent_xray.snapshot.save_failed", &[("detail", detail)])
}
