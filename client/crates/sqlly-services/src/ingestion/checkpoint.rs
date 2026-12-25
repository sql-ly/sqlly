//! Persistent atomic-write checkpoint for resumable streaming and incremental
//! ingestion runs. Tracks completed sources (with content hash, row offset,
//! mtime, and byte size) and committed record lineage keys so an interrupted
//! run can resume from the last flushed batch without duplicating rows, and an
//! incremental sync (`--watch`) can skip unchanged files.

use std::collections::BTreeMap;
use std::path::Path;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::IngestionError;

pub const INGESTION_CHECKPOINT_SCHEMA_VERSION: u32 = 1;
pub const DEFAULT_BATCH_FLUSH_ROWS: usize = 1_024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceCheckpoint {
    pub source_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_hash: Option<String>,
    #[serde(default)]
    pub row_offset: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mtime_unix_secs: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
    #[serde(default)]
    pub completed: bool,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IngestionCheckpoint {
    pub schema_version: u32,
    pub run_id: String,
    #[serde(default)]
    pub config_hash: String,
    #[serde(default)]
    pub source_fingerprint: String,
    #[serde(default)]
    pub completed_sources: BTreeMap<String, SourceCheckpoint>,
    /// Maps `source_id -> lineage_key` for every record committed to Lance.
    #[serde(default)]
    pub completed_record_keys: BTreeMap<String, String>,
    #[serde(default)]
    pub rows_written: u64,
    #[serde(default)]
    pub chunks_embedded: u64,
    pub updated_at: DateTime<Utc>,
}

impl IngestionCheckpoint {
    pub fn new(
        run_id: impl Into<String>,
        config_hash: impl Into<String>,
        source_fingerprint: impl Into<String>,
    ) -> Self {
        Self {
            schema_version: INGESTION_CHECKPOINT_SCHEMA_VERSION,
            run_id: run_id.into(),
            config_hash: config_hash.into(),
            source_fingerprint: source_fingerprint.into(),
            completed_sources: BTreeMap::new(),
            completed_record_keys: BTreeMap::new(),
            rows_written: 0,
            chunks_embedded: 0,
            updated_at: Utc::now(),
        }
    }

    /// Loads a checkpoint file from disk. Returns `Ok(None)` when the file
    /// does not exist yet.
    pub fn load(path: &Path) -> Result<Option<Self>, IngestionError> {
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(IngestionError::Checkpoint(format!(
                    "failed to read checkpoint {}: {error}",
                    path.display()
                )));
            }
        };
        let checkpoint: Self = serde_json::from_slice(&bytes).map_err(|error| {
            IngestionError::Checkpoint(format!(
                "failed to parse checkpoint {}: {error}",
                path.display()
            ))
        })?;
        if checkpoint.schema_version != INGESTION_CHECKPOINT_SCHEMA_VERSION {
            return Err(IngestionError::Checkpoint(format!(
                "unsupported checkpoint schema_version {}; expected {INGESTION_CHECKPOINT_SCHEMA_VERSION}",
                checkpoint.schema_version
            )));
        }
        Ok(Some(checkpoint))
    }

    /// Persists the checkpoint atomically via temporary file + rename.
    pub fn save_atomic(&mut self, path: &Path) -> Result<(), IngestionError> {
        self.updated_at = Utc::now();
        crate::lance_util::write_json_atomic(path, self).map_err(|error| {
            IngestionError::Checkpoint(format!(
                "failed to write checkpoint {}: {error}",
                path.display()
            ))
        })
    }

    /// Returns `true` when `source_key` was previously completed and matches
    /// the current content hash (when both are known) or the current
    /// `(mtime_unix_secs, size_bytes)` metadata.
    pub fn is_source_unchanged(
        &self,
        source_key: &str,
        mtime_unix_secs: Option<i64>,
        size_bytes: Option<u64>,
        content_hash: Option<&str>,
    ) -> bool {
        let Some(entry) = self.completed_sources.get(source_key) else {
            return false;
        };
        if !entry.completed {
            return false;
        }
        if let (Some(expected), Some(actual)) = (entry.content_hash.as_deref(), content_hash) {
            return expected == actual;
        }
        match (
            entry.mtime_unix_secs,
            mtime_unix_secs,
            entry.size_bytes,
            size_bytes,
        ) {
            (Some(em), Some(am), Some(es), Some(asize)) => em == am && es == asize,
            _ => false,
        }
    }

    /// Returns the last flushed row offset for `source_key` (0 if unseen).
    pub fn source_row_offset(&self, source_key: &str) -> u64 {
        self.completed_sources
            .get(source_key)
            .map(|entry| entry.row_offset)
            .unwrap_or(0)
    }

    pub fn update_source(&mut self, entry: SourceCheckpoint) {
        self.completed_sources
            .insert(entry.source_key.clone(), entry);
    }

    pub fn mark_record_committed(
        &mut self,
        source_id: impl Into<String>,
        lineage_key: impl Into<String>,
        chunks_written: u64,
    ) {
        self.completed_record_keys
            .insert(source_id.into(), lineage_key.into());
        self.rows_written += 1;
        self.chunks_embedded += chunks_written;
    }

    pub fn is_record_committed(&self, source_id: &str, lineage_key: &str) -> bool {
        self.completed_record_keys
            .get(source_id)
            .is_some_and(|stored| stored == lineage_key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checkpoint_atomic_save_and_load_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("checkpoint.json");
        assert!(IngestionCheckpoint::load(&path).unwrap().is_none());

        let mut ckpt = IngestionCheckpoint::new("run-1", "cfg-hash", "fp-1");
        ckpt.mark_record_committed("doc-1", "lk-1", 3);
        ckpt.update_source(SourceCheckpoint {
            source_key: "docs/a.md".into(),
            content_hash: Some("abc123".into()),
            row_offset: 1,
            mtime_unix_secs: Some(1_700_000_000),
            size_bytes: Some(512),
            completed: true,
            updated_at: Utc::now(),
        });
        ckpt.save_atomic(&path).unwrap();

        let loaded = IngestionCheckpoint::load(&path).unwrap().unwrap();
        assert_eq!(loaded.run_id, "run-1");
        assert_eq!(loaded.rows_written, 1);
        assert_eq!(loaded.chunks_embedded, 3);
        assert!(loaded.is_record_committed("doc-1", "lk-1"));
        assert!(!loaded.is_record_committed("doc-1", "lk-2"));
        assert_eq!(loaded.source_row_offset("docs/a.md"), 1);
        assert!(loaded.is_source_unchanged("docs/a.md", Some(1_700_000_000), Some(512), None));
        assert!(loaded.is_source_unchanged("docs/a.md", Some(999), Some(999), Some("abc123")));
        assert!(!loaded.is_source_unchanged(
            "docs/a.md",
            Some(1_700_000_000),
            Some(512),
            Some("changed")
        ));
        assert!(!loaded.is_source_unchanged("docs/a.md", Some(1_700_000_001), Some(512), None));
    }

    #[test]
    fn incomplete_source_is_never_considered_unchanged() {
        let mut ckpt = IngestionCheckpoint::new("run-2", "cfg", "fp");
        ckpt.update_source(SourceCheckpoint {
            source_key: "part-0.parquet".into(),
            content_hash: Some("hash-0".into()),
            row_offset: 50,
            mtime_unix_secs: Some(100),
            size_bytes: Some(4096),
            completed: false,
            updated_at: Utc::now(),
        });
        assert!(!ckpt.is_source_unchanged("part-0.parquet", Some(100), Some(4096), Some("hash-0")));
        assert_eq!(ckpt.source_row_offset("part-0.parquet"), 50);
    }

    #[test]
    fn corrupt_checkpoint_returns_checkpoint_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bad.json");
        std::fs::write(&path, b"{not json").unwrap();
        let err = IngestionCheckpoint::load(&path).unwrap_err();
        assert!(matches!(err, IngestionError::Checkpoint(_)));
    }
}
