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
    /// The agent key it was made with. The app asks whether that key may
    /// still change anything before it runs the proposal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_key: Option<Uuid>,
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

/// What an agent reads from the moment its change is sent until SQLly knows
/// how it ended. Also true if SQLly stopped in between.
pub const WRITE_STARTED: &str = "SQLly has started this change and has no result yet. Don't send it again; ask the person to check.";

/// What an agent reads when SQLly lost the answer to a change it sent.
pub const WRITE_UNKNOWN: &str = "SQLly could not confirm the result. The change may have been applied. Check the data before you send it again.";

/// What an agent reads about a change that waited too long.
const WRITE_EXPIRED: &str = "SQLly did not send this change. It expired while it waited for approval or for another change to end.";

/// Why a proposal was not claimed. Nothing may be sent then.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClaimError {
    /// It was sent, declined or expired already, here or in another SQLly.
    Handled,
    /// The claim could not be written.
    Failed(String),
}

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
    crate::pending_reset::may_save()?;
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
    let mut proposal = read_stored(dir, id)?;
    // Claimed, and SQLly stopped before it could write that down.
    if let Some(proposal) = proposal.as_mut()
        && proposal.status == ProposalStatus::Pending
        && is_claimed_in(dir, id)
    {
        let ended = std::fs::read_to_string(claim_path(dir, id))
            .ok()
            .and_then(|text| serde_json::from_str(text.strip_prefix(CLAIMED_TO_END)?).ok());
        if ended.is_none() {
            proposal.note = Some(WRITE_STARTED.into());
        }
        proposal.status = ended.unwrap_or(ProposalStatus::Opened);
    }
    Ok(proposal)
}

#[cfg(not(target_arch = "wasm32"))]
fn read_stored(dir: &std::path::Path, id: Uuid) -> Result<Option<Proposal>, String> {
    let path = dir.join(format!("{id}.json"));
    match std::fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str(&text)
            .map(Some)
            .map_err(|error| error.to_string()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.to_string()),
    }
}

/// In a claim that ends a proposal unsent, before its status. Any other claim
/// means that the change may have been sent.
#[cfg(not(target_arch = "wasm32"))]
const CLAIMED_TO_END: &str = "end ";

/// Not `.json`, which every reader of the folder takes for a proposal.
#[cfg(not(target_arch = "wasm32"))]
fn claim_path(dir: &std::path::Path, id: Uuid) -> std::path::PathBuf {
    dir.join(format!("{id}.claim"))
}

/// A claim that can't be looked at counts as taken.
#[cfg(not(target_arch = "wasm32"))]
pub fn is_claimed_in(dir: &std::path::Path, id: Uuid) -> bool {
    claim_path(dir, id).try_exists().unwrap_or(true)
}

/// Whether the proposal still waits for its answer, read fresh.
#[cfg(not(target_arch = "wasm32"))]
pub fn is_open_in(dir: &std::path::Path, id: Uuid) -> bool {
    !is_claimed_in(dir, id)
        && matches!(read_stored(dir, id), Ok(Some(p)) if p.status == ProposalStatus::Pending)
}

/// Creates the claim file, which only one caller can do, in any window or
/// process. Once acted on it is never taken back: it goes when the proposal
/// goes.
#[cfg(not(target_arch = "wasm32"))]
fn take_claim(dir: &std::path::Path, id: Uuid, what_for: &str) -> Result<Proposal, ClaimError> {
    let mut options = std::fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = match options.open(claim_path(dir, id)) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(ClaimError::Handled);
        }
        Err(error) => return Err(ClaimError::Failed(error.to_string())),
    };
    let written =
        std::io::Write::write_all(&mut file, what_for.as_bytes()).and_then(|()| file.sync_all());
    // The entry in the folder has to survive a power cut as well.
    #[cfg(unix)]
    let written = written.and_then(|()| std::fs::File::open(dir)?.sync_all());
    if let Err(error) = written {
        // Nobody acted on it, so the proposal is as open as before.
        let _ = std::fs::remove_file(claim_path(dir, id));
        return Err(ClaimError::Failed(error.to_string()));
    }
    // Read once more: whoever cleans up removes the proposal before its claim,
    // and an older version ends proposals without one.
    match read_stored(dir, id) {
        Ok(Some(proposal)) if proposal.status == ProposalStatus::Pending => Ok(proposal),
        Ok(_) => Err(ClaimError::Handled),
        Err(error) => Err(ClaimError::Failed(error)),
    }
}

/// The right to send the change of a proposal, given out once. Until
/// [`end_claimed_in`] the proposal says that it was started.
#[cfg(not(target_arch = "wasm32"))]
pub fn claim_in(dir: &std::path::Path, id: Uuid) -> Result<(), ClaimError> {
    let mut proposal = take_claim(dir, id, "send")?;
    // `Opened`, because older versions know it and don't offer it again.
    proposal.status = ProposalStatus::Opened;
    proposal.note = Some(WRITE_STARTED.into());
    store_status(dir, &proposal).map_err(|error| {
        let _ = std::fs::remove_file(claim_path(dir, id));
        ClaimError::Failed(error)
    })
}

/// How a change ended that this caller claimed. Only the owner of the claim
/// calls this, once, and it overrules whatever an older version wrote.
#[cfg(not(target_arch = "wasm32"))]
pub fn end_claimed_in(
    dir: &std::path::Path,
    id: Uuid,
    status: ProposalStatus,
    note: Option<String>,
) -> Result<Proposal, String> {
    let mut proposal = read_stored(dir, id)?.ok_or("proposal not found")?;
    proposal.status = status;
    proposal.note = note;
    store_status(dir, &proposal)?;
    Ok(proposal)
}

/// Ends a proposal whose change was not sent. It can't be sent afterwards.
#[cfg(not(target_arch = "wasm32"))]
pub fn end_unsent_in(
    dir: &std::path::Path,
    id: Uuid,
    status: ProposalStatus,
    note: Option<String>,
) -> Result<Proposal, ClaimError> {
    let status_text =
        serde_json::to_string(&status).map_err(|error| ClaimError::Failed(error.to_string()))?;
    let mut proposal = take_claim(dir, id, &format!("{CLAIMED_TO_END}{status_text}"))?;
    proposal.status = status;
    proposal.note = note;
    store_status(dir, &proposal).map_err(ClaimError::Failed)?;
    Ok(proposal)
}

#[cfg(not(target_arch = "wasm32"))]
fn store_status(dir: &std::path::Path, proposal: &Proposal) -> Result<(), String> {
    write_proposal_to(&dir.join(format!("{}.json", proposal.id)), proposal)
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
        if proposal.status == ProposalStatus::Pending && !is_claimed_in(dir, proposal.id) {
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
    match end_unsent_in(dir, id, status, note) {
        Ok(_) => Ok(()),
        Err(ClaimError::Handled) => Err("the proposal has ended already".into()),
        Err(ClaimError::Failed(error)) => Err(error),
    }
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
        let Ok(proposal) = serde_json::from_str::<Proposal>(&text) else {
            continue;
        };
        // Without a readable time it would wait for ever: it counts as expired,
        // and is as old as its file.
        let created = DateTime::parse_from_rfc3339(&proposal.created_at)
            .ok()
            .map(|created| created.with_timezone(&Utc));
        let age = |since: DateTime<Utc>| now.signed_duration_since(since);
        let note = (proposal.kind == ProposalKind::Write).then(|| WRITE_EXPIRED.to_string());
        if proposal.status == ProposalStatus::Pending
            && created
                .is_none_or(|created| age(created).num_seconds() > PROPOSAL_TTL_SECS as i64)
            // One that was claimed meanwhile is not Expired: it may be running.
            && let Ok(proposal) = end_unsent_in(dir, proposal.id, ProposalStatus::Expired, note)
        {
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
                    agent: proposal.agent_key.map(|key| crate::mcp::audit::AuditAgent {
                        key,
                        name: proposal.client.clone().unwrap_or_default(),
                    }),
                };
                let _ = crate::mcp::audit::append(&record);
            }
            expired += 1;
        }
        let file_time = || {
            let changed = std::fs::metadata(&path).and_then(|meta| meta.modified());
            changed.ok().map(DateTime::<Utc>::from)
        };
        if created
            .or_else(file_time)
            .is_some_and(|since| age(since).num_hours() >= 24)
            && std::fs::remove_file(&path).is_ok()
        {
            let _ = std::fs::remove_file(claim_path(dir, proposal.id));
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
        agent_key: None,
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
    fn stored(dir: &std::path::Path) -> Proposal {
        let sql = Some("UPDATE t SET x = 1".to_string());
        let proposal = new_proposal(ProposalKind::Write, Uuid::new_v4(), None, sql);
        write_proposal_in(dir, &proposal).unwrap();
        proposal
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn said(dir: &std::path::Path, id: Uuid) -> (ProposalStatus, Option<String>) {
        let proposal = read_proposal_in(dir, id).unwrap().unwrap();
        (proposal.status, proposal.note)
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn only_one_of_many_gets_the_claim() {
        let dir = tempfile::tempdir().unwrap();
        for _ in 0..20 {
            let id = stored(dir.path()).id;
            let start = std::sync::Barrier::new(8);
            let won = std::thread::scope(|scope| {
                let tries: Vec<_> = (0..8)
                    .map(|_| {
                        scope.spawn(|| {
                            start.wait();
                            claim_in(dir.path(), id).is_ok()
                        })
                    })
                    .collect();
                tries
                    .into_iter()
                    .map(|t| t.join().unwrap())
                    .filter(|won| *won)
                    .count()
            });
            assert_eq!(won, 1);
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_claimed_change_is_never_pending_again() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        let id = stored(dir).id;
        claim_in(dir, id).unwrap();
        let started = (ProposalStatus::Opened, Some(WRITE_STARTED.to_string()));
        assert_eq!(said(dir, id), started);
        assert!(list_pending_in(dir).unwrap().is_empty());
        // Not by a clock that jumps, a decline elsewhere or another try.
        for hours in [-30, 1, 23] {
            sweep_expired_in(dir, Utc::now() + chrono::Duration::hours(hours));
        }
        assert_eq!(claim_in(dir, id), Err(ClaimError::Handled));
        assert!(update_status_in(dir, id, ProposalStatus::Rejected, None).is_err());
        assert_eq!(said(dir, id), started);

        end_claimed_in(dir, id, ProposalStatus::Executed, None).unwrap();
        assert!(update_status_in(dir, id, ProposalStatus::Rejected, None).is_err());
        assert_eq!(said(dir, id), (ProposalStatus::Executed, None));

        // Stopped between the claim and the note about it.
        let id = stored(dir).id;
        std::fs::write(claim_path(dir, id), "").unwrap();
        assert_eq!(said(dir, id), started);
        assert!(list_pending_in(dir).unwrap().is_empty());
        assert!(!is_open_in(dir, id));
        // Declined, and stopped before that was written.
        std::fs::write(claim_path(dir, id), "end \"rejected\"").unwrap();
        assert_eq!(said(dir, id), (ProposalStatus::Rejected, None));
        assert!(!is_open_in(dir, id));
    }

    /// Its answer got lost: that stays what the agent reads, and nobody sends
    /// it again, also after a restart, which only has these files.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_change_whose_answer_got_lost_keeps_that_end() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        let id = stored(dir).id;
        claim_in(dir, id).unwrap();
        end_claimed_in(dir, id, ProposalStatus::Opened, Some(WRITE_UNKNOWN.into())).unwrap();
        let unknown = (ProposalStatus::Opened, Some(WRITE_UNKNOWN.to_string()));
        for hours in [0, 1, 23] {
            let now = Utc::now() + chrono::Duration::hours(hours);
            assert_eq!(sweep_expired_in(dir, now), 0);
            assert_eq!(said(dir, id), unknown);
            assert!(list_pending_in(dir).unwrap().is_empty());
            assert!(!is_open_in(dir, id) && is_claimed_in(dir, id));
            assert_eq!(claim_in(dir, id), Err(ClaimError::Handled));
            let expired = end_unsent_in(dir, id, ProposalStatus::Expired, None);
            assert_eq!(expired.unwrap_err(), ClaimError::Handled);
        }
        // The claim goes with the proposal, never before it.
        sweep_expired_in(dir, Utc::now() + chrono::Duration::hours(25));
        assert_eq!(read_proposal_in(dir, id), Ok(None));
        assert_eq!(claim_in(dir, id), Err(ClaimError::Handled));
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn what_was_declined_or_has_expired_can_not_be_claimed() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        let id = stored(dir).id;
        update_status_in(dir, id, ProposalStatus::Rejected, Some("no".into())).unwrap();
        assert_eq!(claim_in(dir, id), Err(ClaimError::Handled));
        assert_eq!(said(dir, id), (ProposalStatus::Rejected, Some("no".into())));

        // By an older version, which makes no claim.
        let mut old = stored(dir);
        old.status = ProposalStatus::Executed;
        write_proposal_in(dir, &old).unwrap();
        assert_eq!(claim_in(dir, old.id), Err(ClaimError::Handled));
        assert_eq!(said(dir, old.id).0, ProposalStatus::Executed);
        assert_eq!(claim_in(dir, Uuid::new_v4()), Err(ClaimError::Handled));
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_proposal_without_a_time_expires_and_goes_with_its_claim() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        let mut proposal = stored(dir);
        proposal.created_at = "yesterday".into();
        write_proposal_in(dir, &proposal).unwrap();
        sweep_expired_in(dir, Utc::now());
        let expired = (ProposalStatus::Expired, Some(WRITE_EXPIRED.to_string()));
        assert_eq!(said(dir, proposal.id), expired);
        assert!(is_claimed_in(dir, proposal.id));
        sweep_expired_in(dir, Utc::now() + chrono::Duration::hours(25));
        assert_eq!(read_proposal_in(dir, proposal.id), Ok(None));
        assert!(!is_claimed_in(dir, proposal.id));
        assert_eq!(claim_in(dir, proposal.id), Err(ClaimError::Handled));
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_that_can_not_be_written_gives_no_claim() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let id = stored(dir.path()).id;
        let mode = |mode| {
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(mode)).unwrap()
        };
        mode(0o500);
        let claimed = claim_in(dir.path(), id);
        mode(0o700);
        assert!(matches!(claimed, Err(ClaimError::Failed(_))), "{claimed:?}");
        assert!(
            is_open_in(dir.path(), id),
            "nothing was sent, so it still waits"
        );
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
