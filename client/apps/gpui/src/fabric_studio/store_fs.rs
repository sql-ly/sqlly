//! File handling shared by the Fabric stores kept on this computer
//! ([`super::run_store`], [`super::snapshot_store`]): where they live, and
//! writes that cannot leave a torn or widely readable file.

use std::io::Write;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

/// `<data_dir>/SQLLY/<name>`, or `None` when this computer has no per-user
/// data folder. There is no fallback to the temp folder: tenant data is not
/// written where other users can read it and "Clear all data" does not
/// reach, so without a data folder nothing is kept between sessions.
pub fn data_dir(name: &str) -> Option<PathBuf> {
    Some(dirs::data_dir()?.join("SQLLY").join(name))
}

/// The file-name stem for an account: a hash of its ID, so the name does
/// not reveal the user.
pub fn account_stem(account_id: &str) -> String {
    let hash = Sha256::digest(account_id.as_bytes());
    hash.iter().take(12).map(|b| format!("{b:02x}")).collect()
}

/// Creates `dir` readable by its owner only (where the platform has file
/// modes; on Windows the per-user profile folder already is).
pub fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Writes `bytes` to `path` through an owner-only temp file of its own
/// (two saves at once never share one), flushed to disk before it is
/// renamed over `path`: a crash or power loss leaves the old file or the
/// new one, never half of either.
pub fn write_private_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        create_private_dir(parent)?;
    }
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("store");
    let tmp = path.with_file_name(format!(".{name}.{}.tmp", uuid::Uuid::new_v4()));
    let result = (|| {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// Sets a file that could not be read aside as `<name>.bad` (replacing an
/// older one), so the next save does not overwrite the only copy of what
/// might still be recovered by hand.
pub fn quarantine(path: &Path) {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return;
    };
    let bad = path.with_file_name(format!("{name}.bad"));
    let _ = std::fs::remove_file(&bad);
    if let Err(e) = std::fs::rename(path, &bad) {
        tracing::warn!("could not set aside an unreadable Fabric store file: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_write_replaces_the_file_and_leaves_no_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store").join("a.json");
        write_private_atomic(&path, b"one").unwrap();
        write_private_atomic(&path, b"two").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"two");
        let names: Vec<String> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["a.json"], "temp files are renamed or removed");
    }

    #[cfg(unix)]
    #[test]
    fn files_and_folders_are_for_their_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store").join("a.json");
        write_private_atomic(&path, b"x").unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(path.parent().unwrap()), 0o700);
    }

    #[test]
    fn an_unreadable_file_is_set_aside_not_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.json");
        std::fs::write(&path, "{not json").unwrap();
        quarantine(&path);
        assert!(!path.exists());
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a.json.bad")).unwrap(),
            "{not json"
        );
    }

    #[test]
    fn the_account_stem_does_not_reveal_the_account() {
        let stem = account_stem("alex@contoso.com");
        assert_eq!(stem.len(), 24);
        assert!(!stem.contains("alex") && !stem.contains("contoso"));
        assert_ne!(stem, account_stem("sam@contoso.com"));
    }

    #[test]
    fn the_stores_live_in_the_data_folder_or_nowhere() {
        assert_eq!(
            data_dir("fabric-runs"),
            dirs::data_dir().map(|d| d.join("SQLLY").join("fabric-runs")),
            "no fallback to the temp folder"
        );
    }
}
