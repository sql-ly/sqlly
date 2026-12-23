//! Lightweight GUI heartbeat file so `sqlly-cli mcp` knows whether the
//! desktop app is running when it queues an `open_in_app` or `propose_write`
//! request.

#[cfg(not(target_arch = "wasm32"))]
mod imp {
    use std::path::{Path, PathBuf};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use uuid::Uuid;

    use crate::mcp::proposals::proposals_dir;

    pub const DEFAULT_STALE_AFTER: Duration = Duration::from_secs(15);

    pub fn heartbeat_path() -> PathBuf {
        heartbeat_path_in(&proposals_dir())
    }

    pub fn heartbeat_path_in(dir: &Path) -> PathBuf {
        dir.join("app.alive")
    }

    pub fn touch() -> Result<(), String> {
        touch_in(&proposals_dir(), SystemTime::now())
    }

    pub fn touch_in(dir: &Path, now: SystemTime) -> Result<(), String> {
        let secs = now.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
        write_private_atomic(&heartbeat_path_in(dir), secs.to_string().as_bytes())
    }

    /// Replaces `path` in one step, readable only by the current user.
    pub(crate) fn write_private_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
        let dir = path
            .parent()
            .ok_or_else(|| "path has no parent folder".to_string())?;
        std::fs::create_dir_all(dir).map_err(|error| error.to_string())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Ok(meta) = std::fs::metadata(dir) {
                let mode = meta.permissions().mode();
                if mode & 0o777 != 0o700 {
                    let _ = std::fs::set_permissions(
                        dir,
                        std::fs::Permissions::from_mode(mode & !0o777 | 0o700),
                    );
                }
            }
        }
        let tmp = dir.join(format!(".{}.tmp", Uuid::new_v4()));
        let result = (|| -> std::io::Result<()> {
            let mut options = std::fs::OpenOptions::new();
            options.create(true).write(true).truncate(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options.open(&tmp)?;
            std::io::Write::write_all(&mut file, bytes)?;
            file.sync_all()?;
            std::fs::rename(&tmp, path)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if let Ok(meta) = std::fs::metadata(path) {
                    let mode = meta.permissions().mode();
                    if mode & 0o077 != 0 {
                        let _ = std::fs::set_permissions(
                            path,
                            std::fs::Permissions::from_mode(mode & !0o077),
                        );
                    }
                }
            }
            Ok(())
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        result.map_err(|error| error.to_string())
    }

    pub fn app_is_alive(now: SystemTime, stale_after: Duration) -> bool {
        app_is_alive_in(&proposals_dir(), now, stale_after)
    }

    pub fn app_is_alive_in(dir: &Path, now: SystemTime, stale_after: Duration) -> bool {
        let path = heartbeat_path_in(dir);
        let Ok(text) = std::fs::read_to_string(&path) else {
            return false;
        };
        let Ok(ts_secs) = text.trim().parse::<u64>() else {
            return false;
        };
        let now_secs = now.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
        now_secs.saturating_sub(ts_secs) <= stale_after.as_secs()
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn heartbeat_stale_after_window() {
            let dir = tempfile::tempdir().unwrap();
            let t0 = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
            assert!(!app_is_alive_in(dir.path(), t0, DEFAULT_STALE_AFTER));
            touch_in(dir.path(), t0).unwrap();
            assert!(app_is_alive_in(
                dir.path(),
                t0 + Duration::from_secs(10),
                DEFAULT_STALE_AFTER
            ));
            assert!(app_is_alive_in(
                dir.path(),
                t0 + Duration::from_secs(15),
                DEFAULT_STALE_AFTER
            ));
            assert!(!app_is_alive_in(
                dir.path(),
                t0 + Duration::from_secs(16),
                DEFAULT_STALE_AFTER
            ));
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub use imp::*;
