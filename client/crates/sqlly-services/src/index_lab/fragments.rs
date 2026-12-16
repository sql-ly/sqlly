//! Fragment statistics from Lance's public dataset API: per-fragment physical
//! rows, deletion counts and data-file sizes. Nothing here inspects index
//! internals or infers traversal behavior.

use std::path::{Path, PathBuf};

use lance::Dataset;
use serde::{Deserialize, Serialize};
use sqlly_lance::{BackendKind, CancellationToken, LanceAdapter, LanceError};

use super::IndexLabError;

pub const MAX_LISTED_FRAGMENTS: usize = 4_096;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SizeSource {
    /// Every size came from the dataset manifest.
    Manifest,
    /// At least one size came from the local file system.
    FileSystem,
    /// At least one data file size is unknown.
    Incomplete,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FragmentStat {
    pub id: u64,
    pub physical_rows: u64,
    pub deleted_rows: u64,
    pub live_rows: u64,
    pub data_files: usize,
    pub data_file_bytes: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RowCountSpread {
    pub min: u64,
    pub max: u64,
    pub mean: f64,
    pub coefficient_of_variation: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FragmentStatistics {
    pub table: String,
    pub version: u64,
    pub fragment_count: usize,
    pub total_physical_rows: u64,
    pub total_deleted_rows: u64,
    pub total_live_rows: u64,
    /// `None` when any data file's size is unknown.
    pub total_data_bytes: Option<u64>,
    pub size_source: SizeSource,
    pub live_row_spread: Option<RowCountSpread>,
    pub deletion_ratio: Option<f64>,
    pub fragments: Vec<FragmentStat>,
    pub fragments_truncated: bool,
    pub source: String,
}

/// Local directory of a table's Lance dataset. Only local, adapter-validated
/// paths are supported.
pub(crate) fn dataset_directory(
    adapter: &LanceAdapter,
    table: &str,
) -> Result<PathBuf, IndexLabError> {
    if table.is_empty()
        || table.contains(['/', '\\'])
        || table == "."
        || table == ".."
        || table.starts_with('.')
    {
        return Err(IndexLabError::InvalidInput(format!(
            "`{table}` is not a valid table name"
        )));
    }
    let root = &adapter.info().path;
    let path = match adapter.backend() {
        BackendKind::RawLance => root.clone(),
        BackendKind::EmbeddedLanceDb => root.join(format!("{table}.lance")),
    };
    if !path.is_dir() {
        return Err(IndexLabError::InvalidInput(format!(
            "the dataset directory for `{table}` was not found"
        )));
    }
    Ok(path)
}

pub async fn fragment_statistics(
    adapter: &LanceAdapter,
    table: &str,
    version: Option<u64>,
    cancellation: &CancellationToken,
) -> Result<FragmentStatistics, IndexLabError> {
    let resolved = adapter
        .schema(table, version, cancellation)
        .await
        .map_err(IndexLabError::Resolve)?;
    let directory = dataset_directory(adapter, table)?;
    let lance_err = |err: lance::Error| {
        IndexLabError::Resolve(LanceError::MetadataUnavailable {
            table: table.to_owned(),
            metadata: "fragment statistics",
            reason: err.to_string(),
        })
    };
    let uri = directory.to_string_lossy().into_owned();
    let dataset = Dataset::open(&uri).await.map_err(lance_err)?;
    let dataset = if dataset.version().version == resolved.resolved_version {
        dataset
    } else {
        dataset
            .checkout_version(resolved.resolved_version)
            .await
            .map_err(lance_err)?
    };

    let mut fragments = Vec::new();
    let mut size_source = SizeSource::Manifest;
    let mut total_physical = 0u64;
    let mut total_deleted = 0u64;
    let mut total_bytes = Some(0u64);
    let mut fragments_truncated = false;
    let all = dataset.get_fragments();
    let fragment_count = all.len();
    let mut live_counts = Vec::with_capacity(fragment_count.min(MAX_LISTED_FRAGMENTS));
    for fragment in all {
        if cancellation.is_cancelled() {
            return Err(IndexLabError::Resolve(LanceError::Cancelled));
        }
        let meta = fragment.metadata();
        let physical = match meta.physical_rows {
            Some(rows) => rows as u64,
            None => fragment.physical_rows().await.map_err(lance_err)? as u64,
        };
        let deleted = match &meta.deletion_file {
            None => 0,
            Some(file) => match file.num_deleted_rows {
                Some(rows) => rows as u64,
                None => fragment.count_deletions().await.map_err(lance_err)? as u64,
            },
        };
        let mut bytes = Some(0u64);
        for file in &meta.files {
            let size = match file.file_size_bytes.get() {
                Some(size) => Some(size.get()),
                None if file.base_id.is_none() => {
                    let local = directory.join("data").join(&file.path);
                    let size = tokio::fs::metadata(&local).await.ok().map(|m| m.len());
                    if size.is_some() && size_source == SizeSource::Manifest {
                        size_source = SizeSource::FileSystem;
                    }
                    size
                }
                None => None,
            };
            bytes = bytes.zip(size).map(|(a, b)| a + b);
        }
        if bytes.is_none() {
            size_source = SizeSource::Incomplete;
        }
        total_bytes = total_bytes.zip(bytes).map(|(a, b)| a + b);
        total_physical += physical;
        total_deleted += deleted;
        let live = physical.saturating_sub(deleted);
        live_counts.push(live);
        if fragments.len() < MAX_LISTED_FRAGMENTS {
            fragments.push(FragmentStat {
                id: meta.id,
                physical_rows: physical,
                deleted_rows: deleted,
                live_rows: live,
                data_files: meta.files.len(),
                data_file_bytes: bytes,
            });
        } else {
            fragments_truncated = true;
        }
    }

    Ok(FragmentStatistics {
        table: table.to_owned(),
        version: resolved.resolved_version,
        fragment_count,
        total_physical_rows: total_physical,
        total_deleted_rows: total_deleted,
        total_live_rows: total_physical.saturating_sub(total_deleted),
        total_data_bytes: total_bytes,
        size_source,
        live_row_spread: spread(&live_counts),
        deletion_ratio: (total_physical > 0).then(|| total_deleted as f64 / total_physical as f64),
        fragments,
        fragments_truncated,
        source: "Lance dataset manifest (fragment metadata and deletion files); data file sizes from the manifest or, when it has none, the local file system.".to_owned(),
    })
}

fn spread(values: &[u64]) -> Option<RowCountSpread> {
    let (&min, &max) = (values.iter().min()?, values.iter().max()?);
    let n = values.len() as f64;
    let mean = values.iter().map(|v| *v as f64).sum::<f64>() / n;
    let cv = (values.len() >= 2 && mean > 0.0).then(|| {
        let variance = values
            .iter()
            .map(|v| (*v as f64 - mean).powi(2))
            .sum::<f64>()
            / (n - 1.0);
        variance.sqrt() / mean
    });
    Some(RowCountSpread {
        min,
        max,
        mean,
        coefficient_of_variation: cv,
    })
}

/// Summary of one directory walk: total bytes, file count, whether `limit`
/// was exceeded, and the largest regular file encountered.
pub(crate) struct DirectoryBytesScan {
    pub(crate) bytes: u64,
    pub(crate) files: u64,
    pub(crate) exceeded: bool,
    pub(crate) largest_file: Option<(PathBuf, u64)>,
}

/// Sum of regular file sizes under `path` (skipping symlinks), stopping once
/// `limit` is passed. Also records the largest regular file seen so callers do
/// not walk the directory twice. Blocking: run on the blocking pool.
pub(crate) fn directory_bytes(path: &Path, limit: u64) -> std::io::Result<DirectoryBytesScan> {
    let mut total = 0u64;
    let mut files = 0u64;
    let mut largest_file: Option<(PathBuf, u64)> = None;
    let mut pending = vec![path.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in std::fs::read_dir(&directory)? {
            let entry = entry?;
            let file_type = entry.file_type()?;
            if file_type.is_symlink() {
                continue;
            }
            if file_type.is_dir() {
                pending.push(entry.path());
            } else if file_type.is_file() {
                let len = entry.metadata()?.len();
                total = total.saturating_add(len);
                files += 1;
                if largest_file.as_ref().is_none_or(|(_, best)| len > *best) {
                    largest_file = Some((entry.path(), len));
                }
                if total > limit {
                    return Ok(DirectoryBytesScan {
                        bytes: total,
                        files,
                        exceeded: true,
                        largest_file,
                    });
                }
            }
        }
    }
    Ok(DirectoryBytesScan {
        bytes: total,
        files,
        exceeded: false,
        largest_file,
    })
}
