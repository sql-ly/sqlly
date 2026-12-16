use std::fs;
use std::path::{Path, PathBuf};

use crate::error::{LanceError, Result};
use crate::model::ConnectionKind;

pub(crate) struct ValidatedPath {
    pub canonical: PathBuf,
    pub sdk_path: String,
}

pub(crate) fn validate_directory(path: &Path) -> Result<ValidatedPath> {
    if path.as_os_str().is_empty() {
        return Err(LanceError::InvalidPath {
            path: path.to_path_buf(),
            reason: "the path is empty".to_owned(),
        });
    }
    let metadata = fs::metadata(path).map_err(|_| LanceError::InvalidPath {
        path: path.to_path_buf(),
        reason: "the path does not exist or cannot be read".to_owned(),
    })?;
    if !metadata.is_dir() {
        return Err(LanceError::InvalidPath {
            path: path.to_path_buf(),
            reason: "expected a directory".to_owned(),
        });
    }
    let canonical = fs::canonicalize(path).map_err(|source| LanceError::Io {
        operation: "canonicalize",
        path: path.to_path_buf(),
        source,
    })?;
    let sdk_path = sdk_path(&canonical).ok_or_else(|| LanceError::InvalidPath {
        path: path.to_path_buf(),
        reason: "local paths must be valid UTF-8 for the Lance SDK".to_owned(),
    })?;
    Ok(ValidatedPath {
        canonical,
        sdk_path,
    })
}

pub(crate) fn detect_kind(path: &Path) -> Result<ConnectionKind> {
    if is_raw_dataset(path)? {
        return Ok(ConnectionKind::RawLance);
    }
    if has_lance_extension(path) {
        return Err(LanceError::InvalidPath {
            path: path.to_path_buf(),
            reason: "a raw .lance dataset must contain a version manifest".to_owned(),
        });
    }

    let entries = fs::read_dir(path).map_err(|source| LanceError::Io {
        operation: "inspect",
        path: path.to_path_buf(),
        source,
    })?;
    for entry in entries {
        let entry = entry.map_err(|source| LanceError::Io {
            operation: "inspect",
            path: path.to_path_buf(),
            source,
        })?;
        if entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false)
            && is_raw_dataset(&entry.path())?
        {
            return Ok(ConnectionKind::EmbeddedLanceDb);
        }
    }
    Err(LanceError::InvalidPath {
        path: path.to_path_buf(),
        reason: "no raw Lance dataset or embedded LanceDB tables were found".to_owned(),
    })
}

pub(crate) fn validate_raw(path: &Path) -> Result<String> {
    if !is_raw_dataset(path)? {
        return Err(LanceError::InvalidPath {
            path: path.to_path_buf(),
            reason: "a raw .lance dataset must contain a version manifest".to_owned(),
        });
    }
    path.file_stem()
        .and_then(|stem| stem.to_str())
        .filter(|stem| !stem.is_empty())
        .map(ToOwned::to_owned)
        .ok_or_else(|| LanceError::InvalidPath {
            path: path.to_path_buf(),
            reason: "the dataset directory must have a UTF-8 name ending in .lance".to_owned(),
        })
}

fn has_lance_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|value| value.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("lance"))
}

fn is_raw_dataset(path: &Path) -> Result<bool> {
    if !has_lance_extension(path) {
        return Ok(false);
    }
    let versions = path.join("_versions");
    if !versions.is_dir() {
        return Ok(false);
    }
    let entries = fs::read_dir(&versions).map_err(|source| LanceError::Io {
        operation: "inspect version manifests in",
        path: versions.clone(),
        source,
    })?;
    for entry in entries {
        let entry = entry.map_err(|source| LanceError::Io {
            operation: "inspect version manifests in",
            path: versions.clone(),
            source,
        })?;
        if entry
            .file_type()
            .map(|kind| kind.is_file())
            .unwrap_or(false)
            && entry.path().extension().and_then(|value| value.to_str()) == Some("manifest")
        {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(not(windows))]
pub(crate) fn sdk_path(path: &Path) -> Option<String> {
    path.to_str().map(ToOwned::to_owned)
}

#[cfg(windows)]
pub(crate) fn sdk_path(path: &Path) -> Option<String> {
    Some(strip_verbatim_prefix(path.to_str()?))
}

/// The SDK-facing spelling of a canonical Windows path: `fs::canonicalize` returns verbatim
/// (`\\?\`) paths, which the Lance object store does not accept. `\\?\C:\x` becomes
/// `C:\x` and `\\?\UNC\server\share\x` becomes `\\server\share\x`; anything else is
/// returned unchanged. Pure string logic, so it is tested on every platform.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn strip_verbatim_prefix(path: &str) -> String {
    if let Some(rest) = path.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = path.strip_prefix(r"\\?\") {
        rest.to_owned()
    } else {
        path.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::strip_verbatim_prefix;

    #[test]
    fn verbatim_drive_paths_lose_only_the_prefix() {
        assert_eq!(
            strip_verbatim_prefix(r"\\?\C:\data\vectors.lance"),
            r"C:\data\vectors.lance"
        );
        assert_eq!(
            strip_verbatim_prefix(r"\\?\d:\Lance DBs\ünïcode.lance"),
            r"d:\Lance DBs\ünïcode.lance"
        );
    }

    #[test]
    fn verbatim_unc_paths_become_plain_unc() {
        assert_eq!(
            strip_verbatim_prefix(r"\\?\UNC\fileserver\share\db\t.lance"),
            r"\\fileserver\share\db\t.lance"
        );
    }

    #[test]
    fn plain_windows_unc_and_posix_paths_are_unchanged() {
        for path in [
            r"C:\data\vectors.lance",
            "C:/data/vectors.lance",
            r"\\fileserver\share\t.lance",
            "/home/user/data/vectors.lance",
            "/Volumes/External Drive/db",
            "relative/dir.lance",
            "",
        ] {
            assert_eq!(strip_verbatim_prefix(path), path, "{path}");
        }
    }

    #[test]
    fn device_namespace_paths_are_not_mangled() {
        // `\\.\` is the device namespace, not a verbatim prefix; leave it for the SDK to reject.
        assert_eq!(
            strip_verbatim_prefix(r"\\.\PhysicalDrive0"),
            r"\\.\PhysicalDrive0"
        );
    }

    #[test]
    fn lance_extension_detection_is_ascii_case_insensitive() {
        use super::{ConnectionKind, detect_kind};

        let root = tempfile::tempdir().unwrap();
        let valid = root.path().join("Vectors.LANCE");
        let versions = valid.join("_versions");
        std::fs::create_dir_all(&versions).unwrap();
        std::fs::write(versions.join("1.manifest"), b"").unwrap();
        assert_eq!(detect_kind(&valid).unwrap(), ConnectionKind::RawLance);

        let empty_raw = root.path().join("Empty.Lance");
        std::fs::create_dir_all(&empty_raw).unwrap();
        let error = detect_kind(&empty_raw).unwrap_err().to_string();
        assert!(error.contains("version manifest"), "{error}");
    }
}
