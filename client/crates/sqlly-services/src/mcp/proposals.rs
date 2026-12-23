use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProposalKind {
    Open,
    Write,
    /// Draw a diagram of `tables`.
    Diagram,
    /// Run `sql` read-only and show only its result, in its own window.
    Results,
    /// Run the app command named by `command`.
    Command,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProposalStatus {
    Pending,
    Opened,
    Executed,
    Rejected,
    Expired,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Proposal {
    pub id: Uuid,
    pub kind: ProposalKind,
    pub connection: Uuid,
    pub database: Option<String>,
    pub sql: Option<String>,
    pub created_at: String,
    pub status: ProposalStatus,
    #[serde(default)]
    pub note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client: Option<String>,
    /// Tables to draw, as `schema.table`; empty for the whole database.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tables: Vec<String>,
    /// Also include tables directly linked to `tables` when the server could not expand them.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub include_related: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
}

/// Time-boxed approval that skips the proposal review dialog (never the
/// normal mutation-review confirmation or production refusal) for follow-up
/// proposals on a connection from the same MCP client.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionApproval {
    pub connection: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client: Option<String>,
    pub until: DateTime<Utc>,
}

const SESSION_APPROVALS_FILE: &str = "session-approvals.json";

pub const PROPOSAL_TTL_SECS: u64 = 600;

#[cfg(not(target_arch = "wasm32"))]
pub fn proposals_dir() -> std::path::PathBuf {
    if let Ok(path) = std::env::var("SQLLY_MCP_PROPOSALS_DIR") {
        return std::path::PathBuf::from(path);
    }
    if let Some(dir) = dirs::data_dir() {
        let dir = dir.join("SQLLY").join("mcp-proposals");
        let _ = ensure_proposals_dir(&dir);
        return dir;
    }
    std::path::PathBuf::from("mcp-proposals")
}

#[cfg(not(target_arch = "wasm32"))]
fn ensure_proposals_dir(dir: &std::path::Path) -> std::io::Result<()> {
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

#[cfg(not(target_arch = "wasm32"))]
pub fn write_proposal(p: &Proposal) -> Result<std::path::PathBuf, String> {
    write_proposal_in(&proposals_dir(), p)
}

#[cfg(not(target_arch = "wasm32"))]
pub fn write_proposal_in(
    dir: &std::path::Path,
    p: &Proposal,
) -> Result<std::path::PathBuf, String> {
    ensure_proposals_dir(dir).map_err(|error| error.to_string())?;
    let path = dir.join(format!("{}.json", p.id));
    write_proposal_to(&path, p)?;
    Ok(path)
}

#[cfg(not(target_arch = "wasm32"))]
fn write_proposal_to(path: &std::path::Path, p: &Proposal) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(p).map_err(|error| error.to_string())?;
    write_owner_only_atomic(path, &bytes).map_err(|error| error.to_string())
}

#[cfg(not(target_arch = "wasm32"))]
pub fn read_proposal(id: Uuid) -> Result<Option<Proposal>, String> {
    read_proposal_in(&proposals_dir(), id)
}

#[cfg(not(target_arch = "wasm32"))]
pub fn read_proposal_in(dir: &std::path::Path, id: Uuid) -> Result<Option<Proposal>, String> {
    let path = dir.join(format!("{id}.json"));
    match std::fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str(&text)
            .map(Some)
            .map_err(|error| error.to_string()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.to_string()),
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub fn list_pending() -> Result<Vec<Proposal>, String> {
    list_pending_in(&proposals_dir())
}

#[cfg(not(target_arch = "wasm32"))]
pub fn list_pending_in(dir: &std::path::Path) -> Result<Vec<Proposal>, String> {
    let mut proposals = Vec::new();
    if !dir.exists() {
        return Ok(proposals);
    }
    for entry in std::fs::read_dir(dir).map_err(|error| error.to_string())? {
        let entry = match entry {
            Ok(entry) => entry,
            Err(_) => continue,
        };
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(_) => continue,
        };
        let proposal: Proposal = match serde_json::from_str(&text) {
            Ok(proposal) => proposal,
            Err(_) => continue,
        };
        if proposal.status == ProposalStatus::Pending {
            proposals.push(proposal);
        }
    }
    proposals.sort_by(|a, b| a.created_at.cmp(&b.created_at));
    Ok(proposals)
}

#[cfg(not(target_arch = "wasm32"))]
pub fn update_status(id: Uuid, status: ProposalStatus, note: Option<String>) -> Result<(), String> {
    update_status_in(&proposals_dir(), id, status, note)
}

#[cfg(not(target_arch = "wasm32"))]
pub fn update_status_in(
    dir: &std::path::Path,
    id: Uuid,
    status: ProposalStatus,
    note: Option<String>,
) -> Result<(), String> {
    let path = dir.join(format!("{id}.json"));
    let mut proposal =
        read_proposal_in(dir, id)?.ok_or_else(|| "proposal not found".to_string())?;
    proposal.status = status;
    proposal.note = note;
    write_proposal_to(&path, &proposal)
}

#[cfg(not(target_arch = "wasm32"))]
pub fn sweep_expired(now: DateTime<Utc>) -> usize {
    sweep_expired_in(&proposals_dir(), now)
}

#[cfg(not(target_arch = "wasm32"))]
pub fn sweep_expired_in(dir: &std::path::Path, now: DateTime<Utc>) -> usize {
    let mut expired = 0usize;
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(mut proposal) = serde_json::from_str::<Proposal>(&text) else {
            continue;
        };
        let Ok(created) = DateTime::parse_from_rfc3339(&proposal.created_at) else {
            continue;
        };
        let created = created.with_timezone(&Utc);
        let age = now.signed_duration_since(created);
        if proposal.status == ProposalStatus::Pending
            && age.num_seconds() > PROPOSAL_TTL_SECS as i64
        {
            proposal.status = ProposalStatus::Expired;
            let _ = write_proposal_to(&path, &proposal);
            #[cfg(not(target_arch = "wasm32"))]
            {
                let record = crate::mcp::audit::AuditRecord {
                    ts: now,
                    tool: "proposal".into(),
                    connection_id: Some(proposal.connection),
                    connection_name: None,
                    database: proposal.database.clone(),
                    sql_hash: proposal.sql.as_deref().map(sql_hash),
                    sql_redacted: proposal
                        .sql
                        .as_ref()
                        .map(|sql| truncate_redacted(sqlly_core::redact_sql(sql))),
                    duration_ms: None,
                    rows: None,
                    outcome: crate::mcp::audit::AuditOutcome::Ok,
                    proposal_id: Some(proposal.id),
                    approval: Some(crate::mcp::audit::AuditApproval::Expired),
                    note: None,
                };
                let _ = crate::mcp::audit::append(&record);
            }
            expired += 1;
        }
        if now.signed_duration_since(created).num_hours() >= 24 {
            let _ = std::fs::remove_file(&path);
        }
    }
    expired
}

#[cfg(not(target_arch = "wasm32"))]
#[cfg(unix)]
fn tighten_owner_only_file(path: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(meta) = std::fs::metadata(path) {
        let mode = meta.permissions().mode();
        if mode & 0o077 != 0 {
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode & !0o077));
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub(super) fn write_owner_only_atomic(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        ensure_proposals_dir(parent)?;
    }
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("proposal.json");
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

fn sql_hash(sql: &str) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    sql.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

fn truncate_redacted(sql: String) -> String {
    if sql.chars().count() > 2_000 {
        sql.chars().take(2_000).collect()
    } else {
        sql
    }
}

pub fn new_proposal(
    kind: ProposalKind,
    connection: Uuid,
    database: Option<String>,
    sql: Option<String>,
) -> Proposal {
    new_proposal_with_client(kind, connection, database, sql, None)
}

pub fn new_proposal_with_client(
    kind: ProposalKind,
    connection: Uuid,
    database: Option<String>,
    sql: Option<String>,
    client: Option<String>,
) -> Proposal {
    Proposal {
        id: Uuid::new_v4(),
        kind,
        connection,
        database,
        sql,
        created_at: Utc::now().to_rfc3339(),
        status: ProposalStatus::Pending,
        note: None,
        client,
        tables: Vec::new(),
        include_related: false,
        title: None,
        command: None,
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn load_sessions_in(dir: &std::path::Path) -> Vec<SessionApproval> {
    let path = dir.join(SESSION_APPROVALS_FILE);
    let Ok(text) = std::fs::read_to_string(&path) else {
        return Vec::new();
    };
    serde_json::from_str(&text).unwrap_or_default()
}

#[cfg(not(target_arch = "wasm32"))]
fn save_sessions_in(dir: &std::path::Path, sessions: &[SessionApproval]) -> Result<(), String> {
    let path = dir.join(SESSION_APPROVALS_FILE);
    let bytes = serde_json::to_vec_pretty(sessions).map_err(|error| error.to_string())?;
    write_owner_only_atomic(&path, &bytes).map_err(|error| error.to_string())
}

#[cfg(not(target_arch = "wasm32"))]
pub fn grant_session(
    connection: Uuid,
    client: Option<String>,
    minutes: u32,
) -> Result<SessionApproval, String> {
    grant_session_in(&proposals_dir(), connection, client, minutes, Utc::now())
}

#[cfg(not(target_arch = "wasm32"))]
pub fn grant_session_in(
    dir: &std::path::Path,
    connection: Uuid,
    client: Option<String>,
    minutes: u32,
    now: DateTime<Utc>,
) -> Result<SessionApproval, String> {
    let until = now + chrono::Duration::minutes(i64::from(minutes.max(1)));
    let mut sessions = load_sessions_in(dir);
    sessions.retain(|s| s.until > now && !(s.connection == connection && s.client == client));
    let entry = SessionApproval {
        connection,
        client,
        until,
    };
    sessions.push(entry.clone());
    save_sessions_in(dir, &sessions)?;
    Ok(entry)
}

#[cfg(not(target_arch = "wasm32"))]
pub fn session_active(connection: Uuid, client: Option<&str>, now: DateTime<Utc>) -> bool {
    session_active_in(&proposals_dir(), connection, client, now)
}

#[cfg(not(target_arch = "wasm32"))]
pub fn session_active_in(
    dir: &std::path::Path,
    connection: Uuid,
    client: Option<&str>,
    now: DateTime<Utc>,
) -> bool {
    load_sessions_in(dir).into_iter().any(|s| {
        s.until > now
            && s.connection == connection
            && match (&s.client, client) {
                (None, _) => true,
                (Some(expected), Some(actual)) => expected == actual,
                (Some(_), None) => false,
            }
    })
}

#[cfg(not(target_arch = "wasm32"))]
pub fn list_active_sessions(now: DateTime<Utc>) -> Vec<SessionApproval> {
    list_active_sessions_in(&proposals_dir(), now)
}

#[cfg(not(target_arch = "wasm32"))]
pub fn list_active_sessions_in(dir: &std::path::Path, now: DateTime<Utc>) -> Vec<SessionApproval> {
    load_sessions_in(dir)
        .into_iter()
        .filter(|s| s.until > now)
        .collect()
}

#[cfg(not(target_arch = "wasm32"))]
pub fn revoke_all_sessions() -> Result<(), String> {
    revoke_all_sessions_in(&proposals_dir())
}

#[cfg(not(target_arch = "wasm32"))]
pub fn revoke_all_sessions_in(dir: &std::path::Path) -> Result<(), String> {
    let path = dir.join(SESSION_APPROVALS_FILE);
    if path.exists() {
        std::fs::remove_file(&path).map_err(|error| error.to_string())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn write_list_update_pending() {
        let dir = tempfile::tempdir().unwrap();
        let proposal = new_proposal(
            ProposalKind::Write,
            Uuid::new_v4(),
            Some("app".into()),
            Some("UPDATE t SET x = 1".into()),
        );
        write_proposal_in(dir.path(), &proposal).unwrap();
        let pending = list_pending_in(dir.path()).unwrap();
        assert_eq!(pending.len(), 1);
        update_status_in(
            dir.path(),
            proposal.id,
            ProposalStatus::Executed,
            Some("ok".into()),
        )
        .unwrap();
        assert!(list_pending_in(dir.path()).unwrap().is_empty());
        let read = read_proposal_in(dir.path(), proposal.id).unwrap().unwrap();
        assert_eq!(read.status, ProposalStatus::Executed);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn session_approval_expires() {
        let dir = tempfile::tempdir().unwrap();
        let conn = Uuid::new_v4();
        let now = Utc::now();
        grant_session_in(dir.path(), conn, Some("cursor".into()), 15, now).unwrap();
        assert!(session_active_in(
            dir.path(),
            conn,
            Some("cursor"),
            now + chrono::Duration::minutes(10)
        ));
        assert!(!session_active_in(
            dir.path(),
            conn,
            Some("other-client"),
            now + chrono::Duration::minutes(10)
        ));
        assert!(!session_active_in(
            dir.path(),
            conn,
            Some("cursor"),
            now + chrono::Duration::minutes(16)
        ));
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn revoke_clears_all() {
        let dir = tempfile::tempdir().unwrap();
        let conn = Uuid::new_v4();
        let now = Utc::now();
        grant_session_in(dir.path(), conn, None, 30, now).unwrap();
        assert_eq!(list_active_sessions_in(dir.path(), now).len(), 1);
        revoke_all_sessions_in(dir.path()).unwrap();
        assert!(list_active_sessions_in(dir.path(), now).is_empty());
    }

    #[test]
    fn truncate_redacted_handles_multibyte_utf8() {
        let s = "é".repeat(1_500);
        assert_eq!(s.len(), 3_000);
        let out = truncate_redacted(s);
        assert_eq!(out.chars().count(), 1_500);
    }
}
