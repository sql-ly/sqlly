//! The proposals of agents on disk, as the app reads and ends them. Tests keep
//! theirs in a folder of their own.

use std::path::PathBuf;

use chrono::{DateTime, Utc};
use sqlly_services::mcp::audit::AuditRecord;
use sqlly_services::mcp::proposals::{self, ClaimError, Proposal, ProposalStatus};
use uuid::Uuid;

#[cfg(test)]
thread_local! {
    static TEST_DIR: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

/// Until dropped, this thread's app keeps proposals and the audit log here.
#[cfg(test)]
pub(super) struct TestFiles(pub(super) tempfile::TempDir);

#[cfg(test)]
impl TestFiles {
    pub(super) fn new() -> Self {
        let dir = tempfile::tempdir().expect("a folder");
        TEST_DIR.set(Some(dir.path().into()));
        Self(dir)
    }
}

#[cfg(test)]
impl Drop for TestFiles {
    fn drop(&mut self) {
        TEST_DIR.set(None);
    }
}

pub(super) fn dir() -> PathBuf {
    #[cfg(test)]
    return TEST_DIR
        .with_borrow(Clone::clone)
        .unwrap_or_else(|| crate::test_home().join("no-proposals"));
    #[cfg(not(test))]
    proposals::proposals_dir()
}

pub(super) fn audit_dir() -> PathBuf {
    #[cfg(test)]
    if let Some(dir) = TEST_DIR.with_borrow(Clone::clone) {
        return dir.join("audit");
    }
    sqlly_services::mcp::audit::audit_dir()
}

/// When this app started. A proposal from before may have been sent by the one
/// that ran then, so it needs a click.
pub(super) fn started() -> DateTime<Utc> {
    static STARTED: std::sync::LazyLock<DateTime<Utc>> = std::sync::LazyLock::new(Utc::now);
    *STARTED
}

pub(super) fn is_from_this_run(proposal: &Proposal) -> bool {
    DateTime::parse_from_rfc3339(&proposal.created_at).is_ok_and(|created| created >= started())
}

pub(super) fn read_proposal(id: Uuid) -> Result<Option<Proposal>, String> {
    proposals::read_proposal_in(&dir(), id)
}

pub(super) fn list_pending() -> Result<Vec<Proposal>, String> {
    proposals::list_pending_in(&dir())
}

pub(super) fn update_status(
    id: Uuid,
    status: ProposalStatus,
    note: Option<String>,
) -> Result<(), String> {
    proposals::update_status_in(&dir(), id, status, note)
}

pub(super) fn is_open(id: Uuid) -> bool {
    proposals::is_open_in(&dir(), id)
}

pub(super) fn claim(id: Uuid) -> Result<(), ClaimError> {
    proposals::claim_in(&dir(), id)
}

pub(super) fn end_claimed(
    id: Uuid,
    status: ProposalStatus,
    note: Option<String>,
) -> Result<Proposal, String> {
    proposals::end_claimed_in(&dir(), id, status, note)
}

pub(super) fn end_unsent(
    id: Uuid,
    status: ProposalStatus,
    note: Option<String>,
) -> Result<Proposal, ClaimError> {
    proposals::end_unsent_in(&dir(), id, status, note)
}

pub(super) fn session_active(proposal: &Proposal, now: DateTime<Utc>) -> bool {
    proposals::session_active_in(&dir(), proposal.connection, proposal.client.as_deref(), now)
}

pub(super) fn grant_session(proposal: &Proposal, minutes: u32) {
    let client = proposal.client.clone();
    let _ = proposals::grant_session_in(&dir(), proposal.connection, client, minutes, Utc::now());
}

pub(super) fn append_audit(record: &AuditRecord) {
    let _ = sqlly_services::mcp::audit::append_in(&audit_dir(), record);
}
