use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use std::path::Path;
use uuid::Uuid;

pub const DEFAULT_BREAK_GLASS_SECS: u64 = 600;
pub const MAX_BREAK_GLASS_SECS: u64 = 3600;
const MIN_BREAK_GLASS_SECS: u64 = 60;
const BREAK_GLASS_FILE: &str = "break-glass.json";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BreakGlassGrant {
    pub id: Uuid,
    pub connection_id: Uuid,
    pub connection_name: String,
    pub granted_at: DateTime<Utc>,
    pub until: DateTime<Utc>,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub granted_by: Option<String>,
}

fn ensure_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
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
    Ok(())
}

#[cfg(unix)]
fn tighten_owner_only_file(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(meta) = std::fs::metadata(path) {
        let mode = meta.permissions().mode();
        if mode & 0o077 != 0 {
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode & !0o077));
        }
    }
}

fn write_owner_only_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        ensure_dir(parent)?;
    }
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(BREAK_GLASS_FILE);
    let tmp = path.with_file_name(format!(".{file_name}.{}.tmp", Uuid::new_v4()));
    let result = (|| {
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
        tighten_owner_only_file(path);
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

fn load_grants_in(dir: &Path) -> Vec<BreakGlassGrant> {
    let path = dir.join(BREAK_GLASS_FILE);
    let Ok(text) = std::fs::read_to_string(&path) else {
        return Vec::new();
    };
    serde_json::from_str(&text).unwrap_or_default()
}

fn save_grants_in(dir: &Path, grants: &[BreakGlassGrant]) -> Result<(), String> {
    let path = dir.join(BREAK_GLASS_FILE);
    let bytes = serde_json::to_vec_pretty(grants).map_err(|error| error.to_string())?;
    write_owner_only_atomic(&path, &bytes).map_err(|error| error.to_string())
}

pub fn grant_break_glass(
    connection_id: Uuid,
    connection_name: String,
    duration_secs: u64,
    reason: String,
    granted_by: Option<String>,
) -> Result<BreakGlassGrant, String> {
    grant_break_glass_in(
        &crate::mcp::proposals::proposals_dir(),
        connection_id,
        connection_name,
        duration_secs,
        reason,
        granted_by,
        Utc::now(),
    )
}

pub fn grant_break_glass_in(
    dir: &Path,
    connection_id: Uuid,
    connection_name: String,
    duration_secs: u64,
    reason: String,
    granted_by: Option<String>,
    now: DateTime<Utc>,
) -> Result<BreakGlassGrant, String> {
    let trimmed_reason = reason.trim();
    if trimmed_reason.is_empty() {
        return Err("break-glass reason must not be empty".to_string());
    }

    let clamped_secs = duration_secs.clamp(MIN_BREAK_GLASS_SECS, MAX_BREAK_GLASS_SECS);
    let until = now + Duration::seconds(clamped_secs as i64);

    let mut grants = load_grants_in(dir);
    grants.retain(|g| g.until > now && g.connection_id != connection_id);

    let grant = BreakGlassGrant {
        id: Uuid::new_v4(),
        connection_id,
        connection_name,
        granted_at: now,
        until,
        reason: trimmed_reason.to_string(),
        granted_by,
    };
    grants.push(grant.clone());
    save_grants_in(dir, &grants)?;
    Ok(grant)
}

pub fn active_break_glass(connection_id: Uuid, now: DateTime<Utc>) -> Option<BreakGlassGrant> {
    active_break_glass_in(&crate::mcp::proposals::proposals_dir(), connection_id, now)
}

pub fn active_break_glass_in(
    dir: &Path,
    connection_id: Uuid,
    now: DateTime<Utc>,
) -> Option<BreakGlassGrant> {
    load_grants_in(dir)
        .into_iter()
        .find(|g| g.connection_id == connection_id && g.until > now)
}

pub fn list_active_break_glass(now: DateTime<Utc>) -> Vec<BreakGlassGrant> {
    list_active_break_glass_in(&crate::mcp::proposals::proposals_dir(), now)
}

pub fn list_active_break_glass_in(dir: &Path, now: DateTime<Utc>) -> Vec<BreakGlassGrant> {
    load_grants_in(dir)
        .into_iter()
        .filter(|g| g.until > now)
        .collect()
}

pub fn revoke_break_glass(connection_id: Uuid) -> Result<bool, String> {
    revoke_break_glass_in(&crate::mcp::proposals::proposals_dir(), connection_id)
}

pub fn revoke_break_glass_in(dir: &Path, connection_id: Uuid) -> Result<bool, String> {
    let mut grants = load_grants_in(dir);
    let before = grants.len();
    grants.retain(|g| g.connection_id != connection_id);
    if grants.len() == before {
        return Ok(false);
    }
    save_grants_in(dir, &grants)?;
    Ok(true)
}

pub fn revoke_all_break_glass() -> Result<usize, String> {
    revoke_all_break_glass_in(&crate::mcp::proposals::proposals_dir())
}

pub fn revoke_all_break_glass_in(dir: &Path) -> Result<usize, String> {
    let grants = load_grants_in(dir);
    let count = grants.len();
    let path = dir.join(BREAK_GLASS_FILE);
    if path.exists() {
        std::fs::remove_file(&path).map_err(|error| error.to_string())?;
    }
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grant_rejects_empty_reason() {
        let dir = tempfile::tempdir().unwrap();
        let err = grant_break_glass_in(
            dir.path(),
            Uuid::new_v4(),
            "prod".into(),
            DEFAULT_BREAK_GLASS_SECS,
            "   ".into(),
            None,
            Utc::now(),
        )
        .unwrap_err();
        assert!(err.contains("reason"));
    }

    #[test]
    fn grant_clamps_duration_and_expires() {
        let dir = tempfile::tempdir().unwrap();
        let conn = Uuid::new_v4();
        let now = Utc::now();

        let short = grant_break_glass_in(
            dir.path(),
            conn,
            "prod".into(),
            5,
            "incident 123".into(),
            Some("alice".into()),
            now,
        )
        .unwrap();
        assert_eq!((short.until - short.granted_at).num_seconds(), 60);

        let long = grant_break_glass_in(
            dir.path(),
            conn,
            "prod".into(),
            99_999,
            "incident 123".into(),
            Some("alice".into()),
            now,
        )
        .unwrap();
        assert_eq!(
            (long.until - long.granted_at).num_seconds(),
            MAX_BREAK_GLASS_SECS as i64
        );

        assert!(active_break_glass_in(dir.path(), conn, now + Duration::seconds(600)).is_some());
        assert!(
            active_break_glass_in(
                dir.path(),
                conn,
                now + Duration::seconds(MAX_BREAK_GLASS_SECS as i64 + 1)
            )
            .is_none()
        );
    }

    #[test]
    fn revoke_single_and_all() {
        let dir = tempfile::tempdir().unwrap();
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        let now = Utc::now();

        grant_break_glass_in(
            dir.path(),
            a,
            "prod-a".into(),
            300,
            "debug".into(),
            None,
            now,
        )
        .unwrap();
        grant_break_glass_in(
            dir.path(),
            b,
            "prod-b".into(),
            300,
            "debug".into(),
            None,
            now,
        )
        .unwrap();
        assert_eq!(list_active_break_glass_in(dir.path(), now).len(), 2);

        assert!(revoke_break_glass_in(dir.path(), a).unwrap());
        assert!(!revoke_break_glass_in(dir.path(), a).unwrap());
        assert_eq!(list_active_break_glass_in(dir.path(), now).len(), 1);

        assert_eq!(revoke_all_break_glass_in(dir.path()).unwrap(), 1);
        assert!(list_active_break_glass_in(dir.path(), now).is_empty());
    }
}
