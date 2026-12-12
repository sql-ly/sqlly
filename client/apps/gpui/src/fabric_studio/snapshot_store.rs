//! Live Fabric snapshots kept on disk, so "capture before a change, compare
//! after" survives a restart.
//!
//! A snapshot holds the text of every captured definition (notebook source,
//! pipeline JSON, semantic models), so it is kept encrypted, with the store
//! saved notebook results use ([`sqlly_services::notebook_security::cache`]):
//! XChaCha20-Poly1305 under the cache key in the OS credential store, one
//! file per snapshot plus an index, under a folder per Entra account whose
//! name is a keyed hash (`<data_dir>/SQLLY/fabric-snapshots/<scope>/`). An
//! account never reads another account's snapshots: a file moved between
//! folders does not decrypt. Files and folders are readable by their owner
//! only, and are written through a temp file that is flushed before the
//! rename.
//!
//! Nothing is kept when this computer has no credential store to hold the
//! key or no per-user data folder: snapshots then last until Fabric Studio
//! closes. A file that fails to decrypt (damaged, or the key was replaced)
//! is removed by the store, as for notebook results. Only snapshots read
//! from Fabric are stored; the sample tenant's are rebuilt every time.
//!
//! Earlier builds wrote one plain JSON file per account
//! (`fabric-snapshots/<hash>.json`). It is still read, and removed once its
//! snapshots are saved encrypted; one that does not parse is set aside as
//! `<hash>.json.bad`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use sha2::{Digest, Sha256};
use sqlly_core::{CellValue, ResultColumn};
use sqlly_fabric::FactSource;
use sqlly_fabric::snapshot::Snapshot;
use sqlly_services::notebook::{CellOutput, Completeness, Fingerprint, Provenance};
use sqlly_services::notebook_security::cache::{
    CacheError, EntryKey, GetOutcome, PutOptions, SnapshotStoreConfig,
};
use sqlly_services::notebook_security::{CacheKeyProvider, CacheScope, SnapshotStore};

use super::store_fs;

/// Newest snapshots kept per workspace; older ones are dropped on save.
pub const KEEP_PER_WORKSPACE: usize = 20;

/// Bumped if the layout changes; other versions are ignored.
const FILE_VERSION: u32 = 1;

/// Largest single snapshot kept. A bigger one stays in memory only.
const MAX_SNAPSHOT_BYTES: u64 = 256 * 1024 * 1024;

/// Bytes per stored row: the row codec takes the text in pieces.
const CHUNK_BYTES: usize = 256 * 1024;

const INDEX_ENTRY: &str = "fabric-snapshots-index";
const SNAPSHOT_RUN: &str = "fabric-snapshot";

/// The pre-encryption file of one account.
#[derive(serde::Serialize, serde::Deserialize)]
struct LegacyFile {
    version: u32,
    snapshots: Vec<Snapshot>,
}

/// Which snapshot files an account has.
#[derive(serde::Serialize, serde::Deserialize)]
struct Index {
    version: u32,
    entries: Vec<String>,
}

/// `<data_dir>/SQLLY/fabric-snapshots`; `None` when there is no data folder.
pub fn default_dir() -> Option<PathBuf> {
    store_fs::data_dir("fabric-snapshots")
}

/// Where the encryption key is kept: the OS credential store.
#[cfg(not(test))]
fn default_keys() -> impl CacheKeyProvider {
    sqlly_services::notebook_security::KeyringCacheKey::default()
}

/// Tests never touch the OS credential store.
#[cfg(test)]
fn default_keys() -> impl CacheKeyProvider {
    use sqlly_services::notebook_security::MemoryCacheKey;
    use sqlly_services::notebook_security::cache::MasterKey;
    MemoryCacheKey::with_key(MasterKey::from_bytes([3; 32]))
}

fn legacy_file(dir: &Path, account_id: &str) -> PathBuf {
    dir.join(format!("{}.json", store_fs::account_stem(account_id)))
}

/// One account's encrypted snapshots.
struct Sealed {
    store: SnapshotStore,
    scope: CacheScope,
}

impl Sealed {
    fn open(dir: &Path, account_id: &str, keys: &dyn CacheKeyProvider) -> Result<Self, CacheError> {
        let mut config = SnapshotStoreConfig::new(dir);
        config.max_entry_bytes = MAX_SNAPSHOT_BYTES;
        config.default_ttl = None;
        let store = SnapshotStore::open(config, keys)?;
        let scope = store.local_scope(&format!("fabric-snapshots\u{1f}{account_id}"));
        Ok(Self { store, scope })
    }

    fn index_key() -> EntryKey {
        EntryKey::Cell {
            fingerprint: INDEX_ENTRY.into(),
        }
    }

    fn snapshot_key(id: &str) -> EntryKey {
        EntryKey::Run {
            run_id: SNAPSHOT_RUN.into(),
            cell_id: id.into(),
        }
    }

    fn get(&self, key: &EntryKey) -> Option<String> {
        match self.store.get(&self.scope, key, now_ms()) {
            Ok(GetOutcome::Hit(hit)) => Some(text_of(&hit.output)),
            _ => None,
        }
    }

    /// Stored until removed: never expired or evicted.
    fn put(&self, key: &EntryKey, text: &str) -> Result<(), CacheError> {
        let options = PutOptions {
            ttl: None,
            pinned: true,
        };
        self.store
            .put(&self.scope, key, &rows_of(text), options, now_ms())
            .map(|_| ())
    }

    fn index(&self) -> Vec<String> {
        self.get(&Self::index_key())
            .and_then(|text| serde_json::from_str::<Index>(&text).ok())
            .filter(|index| index.version == FILE_VERSION)
            .map(|index| index.entries)
            .unwrap_or_default()
    }
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// `text` as rows the notebook result store takes: one bytes cell per row.
fn rows_of(text: &str) -> CellOutput {
    let rows: Vec<Vec<CellValue>> = text
        .as_bytes()
        .chunks(CHUNK_BYTES)
        .map(|chunk| vec![CellValue::Bytes(chunk.to_vec())])
        .collect();
    CellOutput {
        columns: vec![ResultColumn {
            name: "json".into(),
            data_type: "varbinary".into(),
            nullable: false,
        }],
        row_count: rows.len() as u64,
        rows: Arc::new(rows),
        completeness: Completeness::Complete,
        elapsed_ms: 0,
        run_id: String::new(),
        fingerprint: Fingerprint(String::new()),
        provenance: Provenance::default(),
        freshness: Default::default(),
    }
}

fn text_of(output: &CellOutput) -> String {
    let mut bytes = Vec::new();
    for row in output.rows.iter() {
        if let Some(CellValue::Bytes(chunk)) = row.first() {
            bytes.extend_from_slice(chunk);
        }
    }
    String::from_utf8(bytes).unwrap_or_default()
}

/// A snapshot's file name: a hash of what it holds, so an unchanged
/// snapshot is not written again.
fn entry_id(json: &str) -> String {
    let hash = Sha256::digest(json.as_bytes());
    hash.iter().take(16).map(|b| format!("{b:02x}")).collect()
}

/// The plain file an earlier build wrote, if any. One that does not parse
/// is set aside.
fn load_legacy(dir: &Path, account_id: &str) -> Vec<Snapshot> {
    let path = legacy_file(dir, account_id);
    let Ok(text) = std::fs::read_to_string(&path) else {
        return Vec::new();
    };
    match serde_json::from_str::<LegacyFile>(&text) {
        Ok(file) if file.version == FILE_VERSION => file.snapshots,
        Ok(_) => Vec::new(),
        Err(_) => {
            store_fs::quarantine(&path);
            Vec::new()
        }
    }
}

/// The account's stored snapshots, oldest first. Missing, unreadable or
/// other-version data reads as none: losing history must never block
/// Fabric Studio from opening.
pub fn load(dir: &Path, account_id: &str) -> Vec<Snapshot> {
    load_with(dir, account_id, &default_keys())
}

fn load_with(dir: &Path, account_id: &str, keys: &dyn CacheKeyProvider) -> Vec<Snapshot> {
    let mut snaps = load_legacy(dir, account_id);
    match Sealed::open(dir, account_id, keys) {
        Ok(sealed) => {
            for id in sealed.index() {
                if let Some(snap) = sealed
                    .get(&Sealed::snapshot_key(&id))
                    .and_then(|text| serde_json::from_str::<Snapshot>(&text).ok())
                {
                    snaps.push(snap);
                }
            }
        }
        Err(e) => tracing::warn!("Fabric snapshots are not kept on this computer: {e:?}"),
    }
    snaps.retain(|s| s.source == FactSource::FabricRest);
    snaps.sort_by(|a, b| (a.captured_at, &a.id).cmp(&(b.captured_at, &b.id)));
    snaps.dedup_by(|a, b| a.id == b.id && a.captured_at == b.captured_at);
    snaps
}

/// Writes the account's live snapshots, keeping the newest
/// [`KEEP_PER_WORKSPACE`] per workspace. New snapshots are written first,
/// then the index, then the files of dropped snapshots are removed, so a
/// crash at any point leaves an index whose files all exist.
pub fn save(dir: &Path, account_id: &str, snapshots: &[Snapshot]) -> std::io::Result<()> {
    save_with(dir, account_id, snapshots, &default_keys())
}

fn save_with(
    dir: &Path,
    account_id: &str,
    snapshots: &[Snapshot],
    keys: &dyn CacheKeyProvider,
) -> std::io::Result<()> {
    let failed = |e: CacheError| std::io::Error::other(format!("{e:?}"));
    let kept = retain_newest(snapshots, KEEP_PER_WORKSPACE);
    let sealed = Sealed::open(dir, account_id, keys).map_err(failed)?;
    let before: BTreeSet<String> = sealed.index().into_iter().collect();
    let mut entries = Vec::with_capacity(kept.len());
    for snap in &kept {
        let json = serde_json::to_string(snap).map_err(std::io::Error::other)?;
        let id = entry_id(&json);
        if !before.contains(&id) {
            match sealed.put(&Sealed::snapshot_key(&id), &json) {
                Ok(()) => {}
                // Too large to keep: it stays in memory for this session.
                Err(CacheError::TooLarge { .. }) => continue,
                Err(e) => return Err(failed(e)),
            }
        }
        if !entries.contains(&id) {
            entries.push(id);
        }
    }
    let index = serde_json::to_string(&Index {
        version: FILE_VERSION,
        entries: entries.clone(),
    })
    .map_err(std::io::Error::other)?;
    sealed.put(&Sealed::index_key(), &index).map_err(failed)?;
    for id in before.iter().filter(|id| !entries.contains(id)) {
        let _ = sealed
            .store
            .remove(&sealed.scope, &Sealed::snapshot_key(id));
    }
    // Everything the plain file held is now encrypted (or was dropped by
    // the retention above).
    let legacy = legacy_file(dir, account_id);
    if legacy.exists() {
        let _ = std::fs::remove_file(&legacy);
    }
    Ok(())
}

/// Live snapshots only, at most `keep` per workspace (the newest), oldest
/// first.
pub fn retain_newest(snapshots: &[Snapshot], keep: usize) -> Vec<Snapshot> {
    let mut by_ws: BTreeMap<&str, Vec<&Snapshot>> = BTreeMap::new();
    for s in snapshots
        .iter()
        .filter(|s| s.source == FactSource::FabricRest)
    {
        by_ws.entry(s.workspace_id.as_str()).or_default().push(s);
    }
    let mut out: Vec<Snapshot> = by_ws
        .into_values()
        .flat_map(|mut list| {
            list.sort_by_key(|s| s.captured_at);
            let skip = list.len().saturating_sub(keep);
            list.into_iter().skip(skip).cloned().collect::<Vec<_>>()
        })
        .collect();
    out.sort_by_key(|s| s.captured_at);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Duration, TimeZone, Utc};
    use sqlly_fabric::snapshot::{DefinitionStatus, SnapshotItem, SnapshotPart};
    use sqlly_fabric::{ItemType, ResourceKey};
    use sqlly_services::notebook_security::MemoryCacheKey;
    use sqlly_services::notebook_security::cache::MasterKey;

    const MARKER: &str = "PLAINTEXT-MARKER-7c2e";

    fn snap_with(ws: &str, minutes: i64, source: FactSource, text: Option<String>) -> Snapshot {
        let at = Utc.with_ymd_and_hms(2026, 12, 9, 8, 0, 0).unwrap() + Duration::minutes(minutes);
        let items = text
            .map(|text| SnapshotItem {
                key: ResourceKey {
                    workspace_id: ws.to_string(),
                    item_id: "nb".into(),
                },
                item_type: ItemType::Lakehouse,
                display_name: "Notebook".into(),
                description: None,
                definition: DefinitionStatus::Captured,
                parts: vec![SnapshotPart {
                    path: "notebook-content.py".into(),
                    sha256: String::new(),
                    size: text.len(),
                    text: Some(text),
                }],
            })
            .into_iter()
            .collect();
        sqlly_fabric::snapshot::build_snapshot(
            format!("{ws}-{minutes}"),
            at,
            ws.to_string(),
            format!("WS {ws}"),
            items,
            true,
            Vec::new(),
            source,
        )
    }

    fn snap(ws: &str, minutes: i64, source: FactSource) -> Snapshot {
        snap_with(ws, minutes, source, None)
    }

    fn all_files(dir: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(d) = stack.pop() {
            for entry in std::fs::read_dir(&d).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    stack.push(path);
                } else {
                    out.push(path);
                }
            }
        }
        out
    }

    fn snap_files(dir: &Path) -> usize {
        all_files(dir)
            .iter()
            .filter(|p| p.extension().is_some_and(|e| e == "snap"))
            .count()
    }

    #[test]
    fn snapshots_round_trip_per_account() {
        let dir = tempfile::tempdir().unwrap();
        let a = vec![
            snap("w1", 1, FactSource::FabricRest),
            snap("w1", 2, FactSource::FabricRest),
        ];
        save(dir.path(), "account-a", &a).unwrap();
        assert_eq!(load(dir.path(), "account-a"), a);
        assert!(
            load(dir.path(), "account-b").is_empty(),
            "accounts never share"
        );
    }

    #[test]
    fn definition_text_and_the_account_are_not_readable_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        // Long enough to span several stored rows, with multi-byte text.
        let text = format!("{MARKER} \u{2713} ").repeat(40_000);
        let snaps = vec![snap_with(
            "w1",
            1,
            FactSource::FabricRest,
            Some(text.clone()),
        )];
        save(dir.path(), "alex@contoso.com", &snaps).unwrap();
        let files = all_files(dir.path());
        assert!(!files.is_empty());
        for file in &files {
            let name = file
                .to_string_lossy()
                .replace(dir.path().to_string_lossy().as_ref(), "");
            assert!(
                !name.contains("alex") && !name.contains("contoso"),
                "{name}"
            );
            let bytes = std::fs::read(file).unwrap();
            let found = bytes.windows(MARKER.len()).any(|w| w == MARKER.as_bytes());
            assert!(!found, "{name} holds definition text in the clear");
        }
        let back = load(dir.path(), "alex@contoso.com");
        assert_eq!(back, snaps, "and it reads back whole");
        assert_eq!(
            back[0].items[0].parts[0].text.as_deref(),
            Some(text.as_str())
        );
    }

    #[test]
    fn another_key_reads_nothing() {
        let dir = tempfile::tempdir().unwrap();
        save(dir.path(), "a", &[snap("w1", 1, FactSource::FabricRest)]).unwrap();
        let other = MemoryCacheKey::with_key(MasterKey::from_bytes([8; 32]));
        assert!(load_with(dir.path(), "a", &other).is_empty());
    }

    #[test]
    fn only_live_snapshots_are_kept_and_old_ones_drop_per_workspace() {
        let mut all: Vec<Snapshot> = (0..25)
            .map(|m| snap("w1", m, FactSource::FabricRest))
            .collect();
        all.push(snap("w2", 100, FactSource::FabricRest));
        all.push(snap("w3", 5, FactSource::SampleData));
        let kept = retain_newest(&all, 20);
        assert_eq!(kept.iter().filter(|s| s.workspace_id == "w1").count(), 20);
        assert_eq!(
            kept.first().unwrap().captured_at,
            all[5].captured_at,
            "oldest five dropped"
        );
        assert!(kept.iter().any(|s| s.workspace_id == "w2"));
        assert!(kept.iter().all(|s| s.source == FactSource::FabricRest));
    }

    #[test]
    fn a_dropped_snapshot_s_file_is_removed_and_an_unchanged_one_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let three: Vec<Snapshot> = (0..3)
            .map(|m| snap("w1", m, FactSource::FabricRest))
            .collect();
        save(dir.path(), "a", &three).unwrap();
        // Three snapshots and the index.
        assert_eq!(snap_files(dir.path()), 4);
        save(dir.path(), "a", &three[2..]).unwrap();
        assert_eq!(snap_files(dir.path()), 2);
        assert_eq!(load(dir.path(), "a"), three[2..]);
    }

    #[test]
    fn a_plain_file_from_an_earlier_build_is_read_then_replaced_by_encrypted_files() {
        let dir = tempfile::tempdir().unwrap();
        let old = vec![snap_with(
            "w1",
            1,
            FactSource::FabricRest,
            Some(MARKER.to_string()),
        )];
        let legacy = legacy_file(dir.path(), "a");
        std::fs::write(
            &legacy,
            serde_json::to_string(&LegacyFile {
                version: FILE_VERSION,
                snapshots: old.clone(),
            })
            .unwrap(),
        )
        .unwrap();
        let loaded = load(dir.path(), "a");
        assert_eq!(loaded, old);
        save(dir.path(), "a", &loaded).unwrap();
        assert!(!legacy.exists(), "the plain file is gone");
        assert_eq!(load(dir.path(), "a"), old);
    }

    #[test]
    fn a_damaged_plain_file_is_set_aside_and_a_foreign_one_reads_as_empty() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = legacy_file(dir.path(), "a");
        std::fs::write(&legacy, "{not json").unwrap();
        assert!(load(dir.path(), "a").is_empty());
        assert!(!legacy.exists());
        let bad = legacy.with_file_name(format!(
            "{}.bad",
            legacy.file_name().unwrap().to_string_lossy()
        ));
        assert_eq!(std::fs::read_to_string(bad).unwrap(), "{not json");
        std::fs::write(&legacy, r#"{"version":99,"snapshots":[]}"#).unwrap();
        assert!(load(dir.path(), "a").is_empty());
    }

    #[test]
    fn clear_all_data_removes_the_snapshot_folder() {
        let data = crate::app_data_reset::persisted_data_paths();
        let Some(dir) = default_dir() else {
            return;
        };
        assert!(
            data.iter().any(|root| dir.starts_with(root)),
            "{dir:?} must sit under a folder Clear all data removes: {data:?}"
        );
    }
}
