//! Checkpoint files, run paths and the recovery listing for chunked imports.

use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::UNIX_EPOCH;

use chrono::{DateTime, Utc};
use lance::Dataset;
use serde::{Deserialize, Serialize};

use super::super::import::ReviewedImport;
use super::super::paths::{FileFingerprint, canonical_root, fingerprint};
use super::super::schema::validate_table;
use super::super::{invalid, io_error, path_error};
use super::{IMPORT_STAGING_DIRECTORY, RunState};
use crate::error::{LanceError, Result};
use crate::hashing::DigestWriter;
use crate::path::sdk_path;

pub(super) const CHECKPOINT_FORMAT_VERSION: u32 = 1;
const MAX_CHECKPOINT_FILE_BYTES: u64 = 1024 * 1024;
const MAX_LISTED_PARTIAL_IMPORTS: usize = 256;

static NEXT_RUN_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Checkpoint {
    pub(super) format_version: u32,
    pub(super) run_id: String,
    pub(super) table: String,
    pub(super) source_path: PathBuf,
    pub(super) source_len: u64,
    pub(super) source_modified_nanos: Option<u128>,
    pub(super) review_fingerprint: String,
    pub(super) state: RunState,
    pub(super) staging_version: Option<u64>,
    pub(super) committed_source_rows: u64,
    pub(super) accepted_rows: u64,
    pub(super) rejected_rows: u64,
    pub(super) checkpoints: u64,
    pub(super) failure: Option<String>,
    pub(super) started_at: DateTime<Utc>,
    pub(super) updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecoveryAction {
    Resume,
    Publish,
    Discard,
}

/// An aborted or unpublished run found under a root.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PartialImport {
    pub run_id: String,
    pub table: Option<String>,
    pub source_path: Option<PathBuf>,
    pub state: Option<RunState>,
    pub staging_version: Option<u64>,
    pub committed_source_rows: u64,
    pub accepted_rows: u64,
    pub source_changed: bool,
    pub failure: Option<String>,
    pub updated_at: Option<DateTime<Utc>>,
    /// The only actions that are safe for this run.
    pub actions: Vec<RecoveryAction>,
}
fn verify_staging_directory(directory: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(directory).map_err(|source| {
        io_error(
            "inspect import staging directory",
            directory.to_path_buf(),
            source,
        )
    })?;
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Err(path_error(
            directory,
            "the import staging directory must be a real directory",
        ));
    }
    Ok(())
}

/// Resolves `<root>/.sqlly-import-staging`, verifying via `symlink_metadata`
/// that it is a real (non-symlink) directory. Returns `Ok(None)` when it does
/// not exist and `create` is false; when `create` is true it creates the
/// directory and handles a concurrent `AlreadyExists` race by re-verifying.
fn staging_directory(root: &Path, create: bool) -> Result<Option<PathBuf>> {
    let directory = root.join(IMPORT_STAGING_DIRECTORY);
    match fs::symlink_metadata(&directory) {
        Ok(metadata) => {
            if !metadata.is_dir() || metadata.file_type().is_symlink() {
                return Err(path_error(
                    &directory,
                    "the import staging directory must be a real directory",
                ));
            }
            Ok(Some(directory))
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {
            if !create {
                return Ok(None);
            }
            match fs::create_dir(&directory) {
                Ok(()) => Ok(Some(directory)),
                Err(create_err) if create_err.kind() == ErrorKind::AlreadyExists => {
                    verify_staging_directory(&directory)?;
                    Ok(Some(directory))
                }
                Err(source) => Err(io_error(
                    "create import staging directory",
                    directory,
                    source,
                )),
            }
        }
        Err(source) => Err(io_error(
            "inspect import staging directory",
            directory,
            source,
        )),
    }
}

/// Lists every checkpoint or staging dataset under `root`, with the actions
/// that are safe for it. Unreadable checkpoints are listed as discard-only.
pub fn list_partial_imports(root: impl AsRef<Path>) -> Result<Vec<PartialImport>> {
    let root = canonical_root(root.as_ref())?;
    let Some(directory) = staging_directory(&root, false)? else {
        return Ok(Vec::new());
    };
    let mut run_ids = fs::read_dir(&directory)
        .map_err(|source| io_error("list partial imports in", directory.clone(), source))?
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let id = name
                .strip_suffix(".json")
                .or_else(|| name.strip_suffix(".lance"))?;
            valid_run_id(id).then(|| id.to_owned())
        })
        .collect::<Vec<_>>();
    run_ids.sort();
    run_ids.dedup();
    run_ids.truncate(MAX_LISTED_PARTIAL_IMPORTS);
    Ok(run_ids
        .into_iter()
        .map(|run_id| describe(&directory, run_id))
        .collect())
}

/// Deletes the staging dataset and checkpoint of `run_id`. Never touches a
/// published dataset.
pub fn discard_partial_import(root: impl AsRef<Path>, run_id: &str) -> Result<()> {
    if !valid_run_id(run_id) {
        return Err(invalid("run_id", "not a chunked import run id"));
    }
    let root = canonical_root(root.as_ref())?;
    let Some(directory) = staging_directory(&root, false)? else {
        return Err(invalid("run_id", "no partial import with this id exists"));
    };
    let staging = directory.join(format!("{run_id}.lance"));
    let checkpoint = directory.join(format!("{run_id}.json"));
    let staging_meta = fs::symlink_metadata(&staging).ok();
    let checkpoint_meta = fs::symlink_metadata(&checkpoint).ok();
    if staging_meta.is_none() && checkpoint_meta.is_none() {
        return Err(invalid("run_id", "no partial import with this id exists"));
    }
    if let Some(metadata) = staging_meta {
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err(path_error(&staging, "staging data is not a real directory"));
        }
        fs::remove_dir_all(&staging)
            .map_err(|source| io_error("remove staging dataset", staging.clone(), source))?;
    }
    if let Some(metadata) = checkpoint_meta {
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return Err(path_error(
                &checkpoint,
                "the checkpoint is not a regular file",
            ));
        }
        fs::remove_file(&checkpoint)
            .map_err(|source| io_error("remove import checkpoint", checkpoint, source))?;
    }
    Ok(())
}

/// Publishes a run whose chunks are all committed (state `Completed`) by
/// renaming its staging dataset to `<root>/<table>.lance`. Refused unless the
/// staging dataset is exactly at its checkpointed version and the destination
/// does not exist; nothing is re-read or re-written.
pub async fn publish_partial_import(root: impl AsRef<Path>, run_id: &str) -> Result<PathBuf> {
    if !valid_run_id(run_id) {
        return Err(invalid("run_id", "not a chunked import run id"));
    }
    let root = canonical_root(root.as_ref())?;
    let Some(directory) = staging_directory(&root, false)? else {
        return Err(path_error(
            &root
                .join(IMPORT_STAGING_DIRECTORY)
                .join(format!("{run_id}.json")),
            "no checkpoint exists for this import",
        ));
    };
    let checkpoint_path = directory.join(format!("{run_id}.json"));
    let staging = directory.join(format!("{run_id}.lance"));
    let checkpoint = read_checkpoint(&checkpoint_path)?;
    if checkpoint.run_id != run_id {
        return Err(invalid(
            "run_id",
            "the checkpoint belongs to another import",
        ));
    }
    if checkpoint.state != RunState::Completed {
        return Err(invalid(
            "run_id",
            "only an import whose chunks are all committed can be published",
        ));
    }
    // The checkpoint file is data on disk: re-validate the name it carries
    // before it becomes part of a path.
    validate_table(&checkpoint.table)?;
    let destination = root.join(format!("{}.lance", checkpoint.table));
    if fs::symlink_metadata(&destination).is_ok() {
        return Err(path_error(
            &destination,
            "the destination dataset already exists; nothing was overwritten",
        ));
    }
    let metadata = fs::symlink_metadata(&staging)
        .map_err(|_| path_error(&staging, "the staging dataset is missing"))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(path_error(&staging, "staging data is not a real directory"));
    }
    let expected = checkpoint
        .staging_version
        .ok_or_else(|| invalid("checkpoint", "the import committed no rows"))?;
    let uri = sdk_path(&staging).ok_or_else(|| {
        path_error(
            &staging,
            "local paths must be valid UTF-8 for the Lance SDK",
        )
    })?;
    let latest = Dataset::open(&uri)
        .await
        .map_err(LanceError::lance("open staging dataset"))?
        .latest_version_id()
        .await
        .map_err(LanceError::lance("read staging head"))?;
    if latest != expected {
        return Err(invalid(
            "checkpoint",
            format!(
                "staging dataset is at version {latest}, not its checkpointed version {expected}; discard this import"
            ),
        ));
    }
    fs::rename(&staging, &destination)
        .map_err(|source| io_error("publish imported dataset to", destination.clone(), source))?;
    fs::remove_file(&checkpoint_path)
        .map_err(|source| io_error("remove import checkpoint", checkpoint_path, source))?;
    Ok(destination)
}

pub(super) fn describe(directory: &Path, run_id: String) -> PartialImport {
    let checkpoint = read_checkpoint(&directory.join(format!("{run_id}.json"))).ok();
    let Some(checkpoint) = checkpoint else {
        return PartialImport {
            run_id,
            table: None,
            source_path: None,
            state: None,
            staging_version: None,
            committed_source_rows: 0,
            accepted_rows: 0,
            source_changed: true,
            failure: Some("the checkpoint is missing or unreadable".to_owned()),
            updated_at: None,
            actions: vec![RecoveryAction::Discard],
        };
    };
    let source_changed = fingerprint(&checkpoint.source_path)
        .map(|current| {
            current.len != checkpoint.source_len
                || modified_nanos(&current) != checkpoint.source_modified_nanos
        })
        .unwrap_or(true);
    let actions = match checkpoint.state {
        RunState::Completed => vec![RecoveryAction::Publish, RecoveryAction::Discard],
        RunState::InProgress if !source_changed => {
            vec![RecoveryAction::Resume, RecoveryAction::Discard]
        }
        _ => vec![RecoveryAction::Discard],
    };
    PartialImport {
        run_id,
        table: Some(checkpoint.table),
        source_path: Some(checkpoint.source_path),
        state: Some(checkpoint.state),
        staging_version: checkpoint.staging_version,
        committed_source_rows: checkpoint.committed_source_rows,
        accepted_rows: checkpoint.accepted_rows,
        source_changed,
        failure: checkpoint.failure,
        updated_at: Some(checkpoint.updated_at),
        actions,
    }
}

pub(super) struct RunPaths {
    pub(super) run_id: String,
    pub(super) checkpoint: PathBuf,
    pub(super) staging: PathBuf,
    pub(super) staging_uri: String,
    pub(super) destination: PathBuf,
}

impl RunPaths {
    pub(super) fn new(reviewed: &ReviewedImport, run_id: &str) -> Result<Self> {
        if !valid_run_id(run_id) {
            return Err(invalid("run_id", "not a chunked import run id"));
        }
        let root = &reviewed.inspection.root;
        let directory = staging_directory(root, true)?
            .expect("staging_directory with create=true always returns Some on Ok");
        let staging = directory.join(format!("{run_id}.lance"));
        let staging_uri = sdk_path(&staging).ok_or_else(|| {
            path_error(
                &staging,
                "local paths must be valid UTF-8 for the Lance SDK",
            )
        })?;
        Ok(Self {
            run_id: run_id.to_owned(),
            checkpoint: directory.join(format!("{run_id}.json")),
            staging,
            staging_uri,
            destination: root.join(format!("{}.lance", reviewed.review.table)),
        })
    }
}

pub(super) fn new_run_id() -> String {
    let millis = Utc::now().timestamp_millis().max(0);
    let sequence = NEXT_RUN_ID.fetch_add(1, Ordering::Relaxed);
    format!("imp-{millis}-{}-{sequence}", std::process::id())
}

pub(super) fn valid_run_id(run_id: &str) -> bool {
    run_id.len() <= 64
        && run_id.starts_with("imp-")
        && run_id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || byte.is_ascii_lowercase() || byte == b'-')
}

pub(super) fn modified_nanos(fingerprint: &FileFingerprint) -> Option<u128> {
    fingerprint
        .modified
        .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_nanos())
}

/// Stable digest of everything a resumed run must agree on with the original.
pub(super) fn review_fingerprint(reviewed: &ReviewedImport) -> String {
    let mut digest = DigestWriter::new();
    let inspection = &reviewed.inspection;
    digest.text(match inspection.format {
        super::super::TransferFormat::Csv => "csv",
        super::super::TransferFormat::JsonLines => "json_lines",
        super::super::TransferFormat::ArrowIpc => "arrow_ipc",
        super::super::TransferFormat::Parquet => "parquet",
    });
    digest.u64(u64::from(inspection.options.csv_has_header));
    digest.u64(u64::from(inspection.options.csv_delimiter));
    digest.text(&reviewed.review.table);
    digest.text(match reviewed.review.rejection_policy {
        super::super::import::RejectionPolicy::RejectImport => "reject_import",
        super::super::import::RejectionPolicy::QuarantineRows => "quarantine_rows",
    });
    digest.u64(reviewed.review.schema.fields().len() as u64);
    for field in reviewed.review.schema.fields() {
        digest.text(field.name());
        digest.data_type(field.data_type());
        digest.u64(u64::from(field.is_nullable()));
    }
    digest.u64(reviewed.review.mapping.len() as u64);
    for mapping in &reviewed.review.mapping {
        digest.text(&mapping.source);
        digest.text(&mapping.target);
    }
    digest.hex()
}

pub(super) fn read_checkpoint(path: &Path) -> Result<Checkpoint> {
    let metadata = fs::symlink_metadata(path)
        .map_err(|_| path_error(path, "no checkpoint exists for this import"))?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(path_error(path, "the checkpoint is not a regular file"));
    }
    if metadata.len() > MAX_CHECKPOINT_FILE_BYTES {
        return Err(path_error(path, "the checkpoint is too large"));
    }
    let bytes = fs::read(path)
        .map_err(|source| io_error("read import checkpoint", path.to_path_buf(), source))?;
    let checkpoint: Checkpoint =
        serde_json::from_slice(&bytes).map_err(|source| LanceError::Json {
            operation: "decode import checkpoint",
            source,
        })?;
    if checkpoint.format_version != CHECKPOINT_FORMAT_VERSION {
        return Err(invalid(
            "checkpoint",
            format!(
                "checkpoint format {} is not supported",
                checkpoint.format_version
            ),
        ));
    }
    Ok(checkpoint)
}

/// Writes the checkpoint to a sibling temp file, syncs it and renames it over
/// the previous one, so a crash leaves either the old or the new checkpoint.
pub(super) fn write_checkpoint(paths: &RunPaths, checkpoint: &Checkpoint) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(checkpoint).map_err(|source| LanceError::Json {
        operation: "encode import checkpoint",
        source,
    })?;
    let temporary = paths.checkpoint.with_extension("json.tmp");
    let write_result = (|| -> std::io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&temporary)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(source) = write_result {
        let _ = fs::remove_file(&temporary);
        return Err(io_error("write import checkpoint", temporary, source));
    }
    if let Err(source) = fs::rename(&temporary, &paths.checkpoint) {
        let _ = fs::remove_file(&temporary);
        return Err(io_error(
            "publish import checkpoint",
            paths.checkpoint.clone(),
            source,
        ));
    }
    Ok(())
}

/// Brings the staging dataset back to exactly its checkpointed version.
/// Returns the version that was rolled back, if any.
pub(super) async fn reconcile_staging(
    paths: &RunPaths,
    checkpoint: &mut Checkpoint,
) -> Result<Option<u64>> {
    let Some(expected) = checkpoint.staging_version else {
        // No chunk was ever checkpointed: whatever the writer left is garbage.
        if fs::symlink_metadata(&paths.staging).is_ok() {
            fs::remove_dir_all(&paths.staging).map_err(|source| {
                io_error(
                    "remove uncheckpointed staging data",
                    paths.staging.clone(),
                    source,
                )
            })?;
        }
        checkpoint.committed_source_rows = 0;
        checkpoint.accepted_rows = 0;
        checkpoint.rejected_rows = 0;
        return Ok(None);
    };
    let dataset = Dataset::open(&paths.staging_uri)
        .await
        .map_err(LanceError::lance("open staging dataset"))?;
    let latest = dataset
        .latest_version_id()
        .await
        .map_err(LanceError::lance("read staging head"))?;
    if latest == expected {
        return Ok(None);
    }
    if latest < expected {
        return Err(invalid(
            "checkpoint",
            format!(
                "staging dataset is at version {latest}, behind its checkpoint {expected}; discard this import"
            ),
        ));
    }
    let mut target = dataset
        .checkout_version(expected)
        .await
        .map_err(LanceError::lance("check out checkpointed staging version"))?;
    target
        .restore_from(latest)
        .await
        .map_err(LanceError::lance(
            "roll back uncheckpointed staging version",
        ))?;
    checkpoint.staging_version = Some(target.version().version);
    checkpoint.updated_at = Utc::now();
    write_checkpoint(paths, checkpoint)?;
    Ok(Some(latest))
}
