use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use super::{io_error, path_error};
use crate::error::Result;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct FileFingerprint {
    pub(super) len: u64,
    pub(super) modified: Option<SystemTime>,
}

pub(super) fn canonical_root(root: &Path) -> Result<PathBuf> {
    if root.as_os_str().is_empty() {
        return Err(path_error(root, "the approved root is empty"));
    }
    let metadata =
        fs::metadata(root).map_err(|_| path_error(root, "the approved root is unavailable"))?;
    if !metadata.is_dir() {
        return Err(path_error(root, "the approved root is not a directory"));
    }
    fs::canonicalize(root).map_err(|source| io_error("canonicalize", root.to_path_buf(), source))
}

pub(super) fn input_path(
    root: &Path,
    path: &Path,
    max_bytes: u64,
) -> Result<(PathBuf, FileFingerprint)> {
    reject_remote_path(path)?;
    let candidate = if path.is_absolute() {
        path.to_path_buf()
    } else {
        root.join(path)
    };
    let canonical = fs::canonicalize(&candidate)
        .map_err(|_| path_error(path, "the input file does not exist or cannot be read"))?;
    if !canonical.starts_with(root) {
        return Err(path_error(path, "the input escapes the approved root"));
    }
    let metadata = fs::symlink_metadata(&candidate)
        .map_err(|_| path_error(path, "the input file does not exist or cannot be read"))?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(path_error(
            path,
            "the input must be a regular, non-symlink file",
        ));
    }
    if metadata.len() > max_bytes {
        return Err(path_error(path, "the input exceeds the byte limit"));
    }
    let fingerprint = FileFingerprint {
        len: metadata.len(),
        modified: metadata.modified().ok(),
    };
    Ok((canonical, fingerprint))
}

pub(super) fn output_path(root: &Path, path: &Path) -> Result<PathBuf> {
    reject_remote_path(path)?;
    let root = canonical_root(root)?;
    let candidate = if path.is_absolute() {
        path.to_path_buf()
    } else {
        root.join(path)
    };
    if fs::symlink_metadata(&candidate).is_ok() {
        return Err(path_error(
            path,
            "the output already exists; exports never overwrite files",
        ));
    }
    let parent = candidate
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let parent = fs::canonicalize(parent)
        .map_err(|_| path_error(path, "the output directory does not exist"))?;
    if !parent.starts_with(&root) {
        return Err(path_error(path, "the output escapes the approved root"));
    }
    let name = candidate
        .file_name()
        .filter(|name| !name.is_empty())
        .ok_or_else(|| path_error(path, "the output must name a file"))?;
    if name.to_string_lossy().len() > 240 {
        return Err(path_error(path, "the output filename is too long"));
    }
    Ok(parent.join(name))
}

pub(super) fn reject_remote_path(path: &Path) -> Result<()> {
    if path.as_os_str().is_empty() {
        return Err(path_error(path, "the path is empty"));
    }
    if path.as_os_str().to_string_lossy().contains("://") {
        return Err(path_error(path, "remote addresses are not accepted"));
    }
    Ok(())
}

pub(super) fn fingerprint(path: &Path) -> Result<FileFingerprint> {
    let metadata = fs::metadata(path)
        .map_err(|source| io_error("read input metadata from", path.to_path_buf(), source))?;
    Ok(FileFingerprint {
        len: metadata.len(),
        modified: metadata.modified().ok(),
    })
}
