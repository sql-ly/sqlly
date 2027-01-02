#[cfg(not(target_arch = "wasm32"))]
use super::connection::ConnectionFor;
use super::mcp_files::{self, read_proposal, update_status};
use super::*;
use sqlly_services::mcp::proposals::{
    ClaimError, Proposal, ProposalKind, ProposalStatus, WRITE_UNKNOWN,
};

/// The one approved change that is on its way. The next one waits until this
/// has ended, so that neither its question nor its result gets lost.
pub(super) struct AgentWrite {
    pub(super) id: uuid::Uuid,
    /// The text, connection and database that it was approved for.
    approved: crate::agent_grant::WriteGrant,
    /// None while its connection opens.
    pub(super) tab_id: Option<String>,
    /// Gone with the connect that failed.
    connecting: std::sync::Weak<()>,
    /// This app has the right to send it.
    claimed: bool,
    sent: bool,
    /// Someone stopped its run.
    stopped: bool,
    /// Polls that found it neither asking nor running.
    idle: u8,
}

const WRITE_NOT_APPROVED: &str = "SQLly did not send the change. It was approved for another connection, database or text than the one it would have run with.";
/// What an agent reads about a change that is not what was approved.
pub(super) fn not_approved_note(why: &crate::agent_grant::GrantError) -> String {
    let crate::agent_grant::GrantError::DatabaseMismatch { approved, .. } = why else {
        return WRITE_NOT_APPROVED.into();
    };
    let approved = match approved {
        Some(database) => format!("database \"{database}\""),
        None => "the default database".into(),
    };
    format!("SQLly did not send the change. It is for {approved}, but another database is open.")
}

const WRITE_NOT_SENT: &str = "SQLly did not send the change.";
pub(super) const SETTINGS_CHANGED: &str =
    "SQLly did not send the change. The settings of its connection were changed meanwhile.";

/// What the person sees when a change is not sent.
fn not_claimed(why: ClaimError) -> String {
    match why {
        ClaimError::Handled => crate::localization::text("shell.mcp.already_handled"),
        ClaimError::Failed(error) => {
            crate::localization::format("shell.mcp.claim_failed", &[("error", &error)])
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ProposalAction {
    Reject(&'static str),
    Open,
    Write,
    /// Run one read-only query and show only its result.
    Results,
    /// A diagram or an app command, which need the main window.
    Window,
}

/// What the user lets agents do with a proposal's connection now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum McpAccess {
    /// Not production, or production the user opened fully.
    Full,
    /// Production while a break-glass grant lasts: reading only.
    BreakGlass,
    /// Production.
    Closed,
}

#[cfg(not(target_arch = "wasm32"))]
fn mcp_access(
    policy: &sqlly_services::mcp::policy::McpPolicy,
    connection: uuid::Uuid,
    is_production: bool,
) -> McpAccess {
    if !is_production || policy.allows_full_production_access(connection) {
        McpAccess::Full
    } else if sqlly_services::mcp::broker::production_open(policy, connection) {
        McpAccess::BreakGlass
    } else {
        McpAccess::Closed
    }
}

/// What an MCP client reads when its change was not sent to production.
pub(super) const PRODUCTION_NEEDS_FULL_ACCESS: &str = "SQLly did not send the change. This connection is marked Production. Ask the user to give MCP clients full access to this connection under Settings > AI > MCP. The user then approves each change. Unlocking production writes in the SQLly window does not count for MCP clients.";

pub(super) fn classify_proposal(
    proposal: &Proposal,
    access: McpAccess,
    profile_exists: bool,
) -> ProposalAction {
    if !profile_exists {
        return ProposalAction::Reject("connection no longer exists");
    }
    let write = proposal.kind == ProposalKind::Write;
    if write && access != McpAccess::Full {
        return ProposalAction::Reject(PRODUCTION_NEEDS_FULL_ACCESS);
    }
    if access == McpAccess::Closed {
        return ProposalAction::Reject("MCP is not allowed to do this on a production connection");
    }
    match proposal.kind {
        ProposalKind::Open => ProposalAction::Open,
        ProposalKind::Write => ProposalAction::Write,
        ProposalKind::Results => ProposalAction::Results,
        ProposalKind::Diagram | ProposalKind::Command => ProposalAction::Window,
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn sql_hash(sql: &str) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    sql.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

#[cfg(not(target_arch = "wasm32"))]
pub(super) fn write_proposal_audit(
    proposal: &Proposal,
    approval: sqlly_services::mcp::audit::AuditApproval,
    note: Option<String>,
) {
    use chrono::Utc;
    use sqlly_services::mcp::audit::{AuditOutcome, AuditRecord};

    let store = crate::connection::ConnectionStore::global();
    let profile = store.get(proposal.connection);
    let record = AuditRecord {
        ts: Utc::now(),
        tool: "proposal".into(),
        connection_id: Some(proposal.connection),
        connection_name: profile.as_ref().map(|profile| profile.name.clone()),
        database: proposal.database.clone(),
        sql_hash: proposal.sql.as_ref().map(|sql| sql_hash(sql)),
        // Without the connection nobody knows what in the text is a value.
        sql_redacted: proposal
            .sql
            .as_ref()
            .zip(profile.as_ref())
            .and_then(|(sql, on)| sqlly_core::strip_statement_values(sql, on.database_type))
            .map(|sql| sql.chars().take(2_000).collect()),
        duration_ms: None,
        rows: None,
        outcome: AuditOutcome::Ok,
        proposal_id: Some(proposal.id),
        approval: Some(approval),
        note,
        agent: proposal
            .agent_key
            .map(|key| sqlly_services::mcp::audit::AuditAgent {
                key,
                name: proposal.client.clone().unwrap_or_default(),
            }),
    };
    mcp_files::append_audit(&record);
    super::production_rules::note_proposal(profile.as_ref(), &record, proposal.sql.as_deref());
}

/// What to add after an error that the database answered with.
fn applied_in_part(sql: &str, engine: sqlly_core::DatabaseType) -> Option<&'static str> {
    use sqlly_lang::sqlmodel::ConnectionKind::{MySqlWire, Tds};
    if matches!(engine.connection_kind(), Tds | MySqlWire) {
        // SQL Server undoes only the statement that failed, and the error can
        // come from a trigger after it. On MySQL a table without transactions
        // keeps the rows changed before the error.
        Some(" This change, or part of it, may have been applied.")
    } else if !is_one_statement(sql, engine) {
        Some(" Earlier statements of this change may have been applied.")
    } else {
        None
    }
}

/// Whether `sql` is surely one statement. T-SQL needs nothing between two, a
/// command line is one, and a procedure or block has its own in it.
fn is_one_statement(sql: &str, engine: sqlly_core::DatabaseType) -> bool {
    const CHANGES: [&str; 18] = [
        "insert", "update", "delete", "merge", "replace", "truncate", "create", "alter", "drop",
        "grant", "revoke", "exec", "execute", "call", "do", "begin", "declare", "copy",
    ];
    const OWN: [&str; 6] = ["exec", "execute", "call", "do", "begin", "declare"];
    if crate::editor::statements::statement_spans_for(sql, engine.family()).len() != 1 {
        return false;
    }
    if engine.is_command_engine() {
        return sql.trim().lines().count() == 1;
    }
    let words = sql.split(|c: char| !c.is_alphanumeric() && c != '_');
    let changes: Vec<String> = words
        .map(str::to_ascii_lowercase)
        .filter(|word| CHANGES.contains(&word.as_str()))
        .collect();
    changes.len() < 2 && !changes.iter().any(|word| OWN.contains(&word.as_str()))
}

/// The note on an approved change that ended with `error`, after the words
/// that say what that means. It goes to the agent and into files, so it has no
/// masked values in it.
#[cfg(not(target_arch = "wasm32"))]
fn failed_write_note(
    begins: &str,
    profile: &sqlly_core::ConnectionProfile,
    sql: &str,
    error: &str,
) -> String {
    use sqlly_services::mcp::rules::{FileRules, error_without_masked_values};
    // Tests go by the built-in rules, not by the file of whoever runs them.
    let rules = if cfg!(test) {
        Some(Default::default())
    } else {
        FileRules::readable_masking()
    };
    if rules.is_none() && begins != "failed:" {
        return begins.into();
    }
    let told = error_without_masked_values(rules.as_ref(), profile, sql, error);
    format!("{begins} {told}")
}

/// Answers even when sign-in fails and the callback is dropped, so the agent
/// is not left waiting.
#[cfg(not(target_arch = "wasm32"))]
struct ReadReply {
    dir: std::path::PathBuf,
    id: uuid::Uuid,
    answer: sqlly_services::mcp::broker::ReadAnswer,
}

#[cfg(not(target_arch = "wasm32"))]
impl ReadReply {
    fn send(mut self, answer: sqlly_services::mcp::broker::ReadAnswer) {
        self.answer = answer;
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl Drop for ReadReply {
    fn drop(&mut self) {
        sqlly_services::mcp::broker::write_answer(&self.dir, self.id, &self.answer);
    }
}

/// Give `profile` the database of a stored request, after the check that the
/// MCP server made as well: the request comes from a file.
#[cfg(not(target_arch = "wasm32"))]
fn settle_database(
    proposal: &mut Proposal,
    profile: &mut sqlly_core::ConnectionProfile,
) -> Result<(), String> {
    let database = proposal.database.take();
    if let Some(database) = database.filter(|name| !name.trim().is_empty()) {
        let chosen = sqlly_services::mcp::agent_database::chosen(profile, &database)?;
        profile.database = Some(chosen.clone());
        proposal.database = Some(chosen);
    }
    Ok(())
}

impl AppView {
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn poll_mcp_proposals(&mut self, cx: &mut Context<Self>) {
        cx.spawn(async move |app, cx| {
            let dir = mcp_files::dir();
            let (pending, active_sessions, active_break_glass, recent_activity, connected) = cx
                .background_executor()
                .spawn(async move {
                    use chrono::{Duration, Utc};
                    use sqlly_services::mcp::{audit, break_glass, heartbeat, presence, proposals};

                    let now = Utc::now();
                    let _ = heartbeat::touch();
                    let _ = proposals::sweep_expired_in(&dir, now);
                    let pending = proposals::list_pending_in(&dir).unwrap_or_default();
                    let active_sessions = proposals::list_active_sessions_in(&dir, now).len();
                    let active_break_glass = break_glass::list_active_break_glass(now).len();
                    let cutoff = now - Duration::minutes(5);
                    let recent_activity = audit::read_recent(1)
                        .ok()
                        .and_then(|records| records.into_iter().next())
                        .is_some_and(|record| record.ts >= cutoff);
                    (
                        pending,
                        active_sessions,
                        active_break_glass,
                        recent_activity,
                        presence::list_connected(),
                    )
                })
                .await;

            let _ = app.update(cx, |this, cx| {
                this.apply_mcp_poll_snapshot(
                    pending,
                    active_sessions,
                    active_break_glass,
                    recent_activity,
                    connected,
                    cx,
                );
            });
        })
        .detach();
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn apply_mcp_poll_snapshot(
        &mut self,
        pending: Vec<Proposal>,
        active_sessions: usize,
        active_break_glass: usize,
        recent_activity: bool,
        connected_clients: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        use chrono::Utc;

        let pending_ids: std::collections::HashSet<uuid::Uuid> =
            pending.iter().map(|p| p.id).collect();
        self.mcp_dismissed_proposals
            .retain(|id| pending_ids.contains(id));

        let mut remaining_pending_writes = 0usize;
        let store = crate::connection::ConnectionStore::global();
        let policy =
            sqlly_services::mcp::host::PolicySource::load(&sqlly_services::mcp::host::FilePolicy);
        self.mcp_taken
            .retain(|id| pending.iter().any(|proposal| proposal.id == *id));
        for mut proposal in pending {
            if self.mcp_taken.contains(&proposal.id) {
                continue;
            }
            let is_on_its_way = self.mcp_pending_write.as_ref().map(|write| write.id);
            // The list was read a while ago, and it may have ended since.
            if is_on_its_way == Some(proposal.id) || !mcp_files::is_open(proposal.id) {
                continue;
            }

            let mut profile = store.get(proposal.connection);
            if let Some(profile) = profile.as_mut()
                && let Err(why) = settle_database(&mut proposal, profile)
            {
                self.end_proposal_unsent(proposal.id, Some(why));
                continue;
            }
            let profile_exists = profile.is_some();
            let is_production = profile.as_ref().is_some_and(|profile| {
                crate::mutation_review::SafetyFeatures::effective_for_profile(profile, store)
                    .is_production
            });

            match classify_proposal(
                &proposal,
                mcp_access(&policy, proposal.connection, is_production),
                profile_exists,
            ) {
                ProposalAction::Reject(reason) => {
                    self.end_proposal_unsent(proposal.id, Some(reason.into()));
                    if is_production {
                        self.set_status(
                            StatusLevel::Error,
                            crate::localization::text(if reason == PRODUCTION_NEEDS_FULL_ACCESS {
                                "shell.mcp.production_needs_full_access"
                            } else {
                                "shell.mcp.production_rejected"
                            }),
                        );
                        cx.notify();
                    }
                }
                ProposalAction::Open => {
                    let Some(profile) = profile else {
                        continue;
                    };
                    self.mcp_taken.insert(proposal.id);
                    self.open_mcp_tab(profile, proposal, cx);
                }
                ProposalAction::Results => {
                    let Some(profile) = profile else {
                        continue;
                    };
                    self.mcp_taken.insert(proposal.id);
                    self.show_mcp_result(profile, proposal, cx);
                }
                ProposalAction::Window => {
                    let Some(profile) = profile else {
                        continue;
                    };
                    self.mcp_taken.insert(proposal.id);
                    self.take_mcp_window_request(profile, proposal, cx);
                }
                ProposalAction::Write => {
                    let Some(profile) = profile else {
                        continue;
                    };
                    // On production every change is approved by itself.
                    if !is_production
                        && mcp_files::is_from_this_run(&proposal)
                        && !self.mcp_dismissed_proposals.contains(&proposal.id)
                        && mcp_files::session_active(&proposal, Utc::now())
                    {
                        if self.agent_write_must_wait() {
                            remaining_pending_writes += 1;
                            continue;
                        }
                        let sql = proposal.sql.clone().unwrap_or_default();
                        let proposal_id = proposal.id;
                        self.execute_mcp_write_proposal(
                            profile,
                            sql,
                            proposal_id,
                            Some("approved via active session".into()),
                            cx,
                        );
                        continue;
                    }

                    remaining_pending_writes += 1;

                    let already_open = self
                        .mcp_approval_modal
                        .as_ref()
                        .is_some_and(|m| m.read(cx).proposal_id() == proposal.id)
                        || self
                            .pending_mcp_approval
                            .as_ref()
                            .is_some_and(|(p, _)| p.id == proposal.id);

                    if !already_open
                        && !self.agent_write_must_wait()
                        && !self.mcp_dismissed_proposals.contains(&proposal.id)
                        && self.mcp_approval_modal.is_none()
                        && self.pending_mcp_approval.is_none()
                    {
                        self.pending_mcp_approval = Some((proposal, profile));
                        cx.notify();
                    }
                }
            }
        }

        let status_changed = self.mcp_pending_proposals != remaining_pending_writes
            || self.mcp_active_sessions != active_sessions
            || self.mcp_active_break_glass != active_break_glass
            || self.mcp_recent_activity != recent_activity
            || self.mcp_connected_clients != connected_clients;
        self.mcp_pending_proposals = remaining_pending_writes;
        self.mcp_active_sessions = active_sessions;
        self.mcp_active_break_glass = active_break_glass;
        self.mcp_recent_activity = recent_activity;
        self.mcp_connected_clients = connected_clients;
        if status_changed {
            cx.notify();
        }
    }

    #[cfg(target_arch = "wasm32")]
    pub(super) fn poll_mcp_proposals(&mut self, _cx: &mut Context<Self>) {}

    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn open_mcp_approval_modal(
        &mut self,
        proposal: Proposal,
        profile: sqlly_core::ConnectionProfile,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !mcp_files::is_open(proposal.id) {
            return;
        }
        let sql = proposal.sql.clone().unwrap_or_default();
        let is_production = crate::mutation_review::SafetyFeatures::effective_for_profile(
            &profile,
            crate::connection::ConnectionStore::global(),
        )
        .is_production;
        let modal = cx.new(|cx| {
            crate::mcp_approval_modal::McpApprovalModalView::new(
                &proposal,
                profile.name.clone(),
                profile.database_type,
                !is_production,
                window,
                cx,
            )
        });
        cx.subscribe(&modal, Self::handle_mcp_approval_event)
            .detach();
        self.mcp_approval_modal = Some(modal.clone());

        let services_pf = self.services_for_profile(&profile);
        let mut profile_pf = profile.clone();
        profile_pf.block_all_but_select = true;
        let sql_pf = sql.clone();
        let modal_pf = modal.downgrade();
        cx.spawn(async move |_app, cx| {
            let preflight =
                crate::mcp_preflight::run_preflight(&services_pf, &profile_pf, &sql_pf).await;
            let _ = modal_pf.update(cx, |view, cx| {
                view.set_preflight(preflight, cx);
            });
        })
        .detach();

        if is_production {
            modal.update(cx, |view, cx| {
                view.set_simulation(
                    sqlly_services::mcp::simulate::WriteSimulationResult {
                        supported: false,
                        rolled_back: false,
                        affected_rows: None,
                        error: Some(
                            "Dry-run simulation is disabled for production connections.".into(),
                        ),
                        sample_columns: Vec::new(),
                        sample_rows: Vec::new(),
                        notes: Vec::new(),
                        duration_ms: 0,
                    },
                    cx,
                );
            });
        } else {
            let services_sim = self.services_for_profile(&profile);
            let profile = crate::mutation_review::with_approved_changes_policy(profile);
            let modal_sim = modal.downgrade();
            cx.spawn(async move |_app, cx| {
                let mut sim =
                    sqlly_services::mcp::simulate::simulate_write(&services_sim, &profile, &sql, 5)
                        .await;
                // The reason is written for the agent; the window has its own.
                if !sim.supported {
                    sim.error = None;
                }
                let _ = modal_sim.update(cx, |view, cx| {
                    view.set_simulation(sim, cx);
                });
            })
            .detach();
        }
        cx.notify();
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn handle_mcp_approval_event(
        &mut self,
        _view: Entity<crate::mcp_approval_modal::McpApprovalModalView>,
        event: &crate::mcp_approval_modal::McpApprovalModalEvent,
        cx: &mut Context<Self>,
    ) {
        use crate::mcp_approval_modal::McpApprovalModalEvent;
        match event {
            McpApprovalModalEvent::ApproveOnce { proposal_id, sql } => {
                self.mcp_approval_modal = None;
                self.mcp_dismissed_proposals.remove(proposal_id);
                if let Some((_proposal, profile)) = self.resolve_mcp_proposal_profile(*proposal_id)
                {
                    self.execute_mcp_write_proposal(profile, sql.clone(), *proposal_id, None, cx);
                }
                self.mcp_pending_proposals = self.mcp_pending_proposals.saturating_sub(1);
                cx.notify();
            }
            McpApprovalModalEvent::ApproveSession {
                proposal_id,
                sql,
                duration_secs,
            } => {
                self.mcp_approval_modal = None;
                self.mcp_dismissed_proposals.remove(proposal_id);
                if let Some((proposal, profile)) = self.resolve_mcp_proposal_profile(*proposal_id) {
                    let minutes = ((*duration_secs).saturating_add(59) / 60).max(1) as u32;
                    mcp_files::grant_session(&proposal, minutes);
                    self.mcp_active_sessions =
                        sqlly_services::mcp::proposals::list_active_sessions_in(
                            &mcp_files::dir(),
                            chrono::Utc::now(),
                        )
                        .len();
                    self.execute_mcp_write_proposal(
                        profile,
                        sql.clone(),
                        *proposal_id,
                        Some(format!("approved with {minutes}m session")),
                        cx,
                    );
                }
                self.mcp_pending_proposals = self.mcp_pending_proposals.saturating_sub(1);
                cx.notify();
            }
            McpApprovalModalEvent::Deny {
                proposal_id,
                reason,
            } => {
                self.mcp_approval_modal = None;
                self.mcp_dismissed_proposals.remove(proposal_id);
                self.end_proposal_unsent(*proposal_id, reason.clone());
                self.mcp_pending_proposals = self.mcp_pending_proposals.saturating_sub(1);
                self.restore_editor_focus(cx);
                cx.notify();
            }
            McpApprovalModalEvent::Dismiss => {
                if let Some(modal) = self.mcp_approval_modal.take() {
                    self.mcp_dismissed_proposals
                        .insert(modal.read(cx).proposal_id());
                }
                self.restore_editor_focus(cx);
                cx.notify();
            }
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn resolve_mcp_proposal_profile(
        &mut self,
        proposal_id: uuid::Uuid,
    ) -> Option<(Proposal, sqlly_core::ConnectionProfile)> {
        if !mcp_files::is_open(proposal_id) {
            self.set_status(StatusLevel::Info, not_claimed(ClaimError::Handled));
            return None;
        }
        let mut proposal = read_proposal(proposal_id).ok()??;
        let mut profile = crate::connection::ConnectionStore::global().get(proposal.connection)?;
        settle_database(&mut proposal, &mut profile).ok()?;
        Some((proposal, profile))
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn review_next_pending_mcp_proposal(&mut self, cx: &mut Context<Self>) {
        self.mcp_drawer_open = false;
        if self.says_one_change_at_a_time(cx) {
            return;
        }
        let Ok(pending) = mcp_files::list_pending() else {
            cx.notify();
            return;
        };
        let store = crate::connection::ConnectionStore::global();
        let policy =
            sqlly_services::mcp::host::PolicySource::load(&sqlly_services::mcp::host::FilePolicy);
        for mut proposal in pending {
            if proposal.kind != ProposalKind::Write {
                continue;
            }
            let Some(mut profile) = store.get(proposal.connection) else {
                continue;
            };
            let is_production =
                crate::mutation_review::SafetyFeatures::effective_for_profile(&profile, store)
                    .is_production;
            if mcp_access(&policy, proposal.connection, is_production) != McpAccess::Full {
                continue;
            }
            if settle_database(&mut proposal, &mut profile).is_err() {
                continue;
            }
            self.mcp_dismissed_proposals.remove(&proposal.id);
            self.pending_mcp_approval = Some((proposal, profile));
            break;
        }
        cx.notify();
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn revoke_all_mcp_grants(&mut self, cx: &mut Context<Self>) {
        let _ = sqlly_services::mcp::proposals::revoke_all_sessions();
        let _ = sqlly_services::mcp::break_glass::revoke_all_break_glass();
        self.mcp_active_sessions = 0;
        self.mcp_active_break_glass = 0;
        self.mcp_drawer_open = false;
        self.set_status(
            StatusLevel::Info,
            crate::localization::text("status_bar.mcp.kill_switch_confirmed"),
        );
        cx.notify();
    }

    /// Make `profile` and `database` the active connection, then run `then`,
    /// which opens a tab of its own if `tab` says so.
    #[cfg(not(target_arch = "wasm32"))]
    fn on_mcp_connection(
        &mut self,
        tab: ConnectionFor,
        mut profile: sqlly_core::ConnectionProfile,
        database: Option<String>,
        cx: &mut Context<Self>,
        then: impl FnOnce(&mut Self, &mut Context<Self>) + 'static,
    ) {
        let database = database.filter(|name| !name.is_empty());
        let active = self.active_profile.as_ref();
        if active.map(|p| p.id) != Some(profile.id) {
            if database.is_some() {
                profile.database = database;
            }
            self.connect_profile_for(tab, profile, cx, then);
            return;
        }
        if let Some(database) = database
            && active.and_then(|p| p.database.as_deref()) != Some(database.as_str())
        {
            self.switch_database_for(tab, Some(database), cx);
        }
        then(self, cx);
    }

    /// Put the text of an agent into a tab of its own. It does not run: that
    /// is up to the person, and the agent only hears that the tab is open.
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn open_mcp_tab(
        &mut self,
        profile: sqlly_core::ConnectionProfile,
        proposal: Proposal,
        cx: &mut Context<Self>,
    ) {
        let database = proposal.database.clone();
        let next = ConnectionFor::NextTab;
        self.on_mcp_connection(next, profile, database, cx, move |app, cx| {
            app.new_tab(cx, proposal.sql.clone());
            app.finish_mcp_request(&proposal, "shell.mcp.query_opened", cx);
        });
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn finish_mcp_request(
        &mut self,
        proposal: &Proposal,
        status_key: &str,
        cx: &mut Context<Self>,
    ) {
        let _ = update_status(proposal.id, ProposalStatus::Opened, None);
        self.set_status(StatusLevel::Info, crate::localization::text(status_key));
        cx.notify();
    }

    /// Run the query of a result-window request read-only and show the result
    /// in a window of its own. The query keeps a tab, so closing the window
    /// puts the result back where the user can read the SQL behind it.
    #[cfg(not(target_arch = "wasm32"))]
    fn show_mcp_result(
        &mut self,
        profile: sqlly_core::ConnectionProfile,
        proposal: Proposal,
        cx: &mut Context<Self>,
    ) {
        use sqlly_services::mcp::broker::{ReadRequest, authorize};
        use sqlly_services::mcp::host::{FilePolicy, FileStore, PolicySource, StoreSource};

        // The server checked this already; the app does not take its word.
        let request = ReadRequest {
            id: proposal.id,
            connection: proposal.connection,
            database: proposal.database.clone().unwrap_or_default(),
            sql: proposal.sql.clone().unwrap_or_default(),
        };
        let allowed = FileStore
            .load()
            .and_then(|store| authorize(&store, &FilePolicy.load(), &request));
        if let Err(reason) = allowed {
            let _ = update_status(proposal.id, ProposalStatus::Rejected, Some(reason.clone()));
            write_proposal_audit(
                &proposal,
                sqlly_services::mcp::audit::AuditApproval::Rejected,
                Some(reason),
            );
            return;
        }
        self.present_mcp_result(profile, proposal, cx);
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn present_mcp_result(
        &mut self,
        profile: sqlly_core::ConnectionProfile,
        proposal: Proposal,
        cx: &mut Context<Self>,
    ) {
        let database = proposal.database.clone();
        let next = ConnectionFor::NextTab;
        self.on_mcp_connection(next, profile, database, cx, move |app, cx| {
            app.new_tab(cx, proposal.sql.clone());
            if let Some(tab) = app.tabs.get_mut(app.active_tab) {
                if let Some(title) = proposal.title.as_deref().map(str::trim)
                    && !title.is_empty()
                {
                    tab.name = title.chars().take(80).collect();
                    tab.auto_named = false;
                }
                tab.results
                    .update(cx, |results, cx| results.set_bare(true, cx));
            }
            app.execute_query_with_origin(
                app.active_tab,
                super::execute::ExecuteOrigin::AgentRead,
                cx,
            );
            app.detach_results(cx);
            app.finish_mcp_request(&proposal, "shell.mcp.result_opened", cx);
        });
    }

    /// Keep a diagram or app command until the main window draws next.
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn take_mcp_window_request(
        &mut self,
        profile: sqlly_core::ConnectionProfile,
        proposal: Proposal,
        cx: &mut Context<Self>,
    ) {
        // A command opens no tab, it acts on the window as it is.
        let tab = if proposal.kind == ProposalKind::Diagram {
            ConnectionFor::NextTab
        } else {
            ConnectionFor::TabInFront
        };
        let database = proposal.database.clone();
        self.on_mcp_connection(tab, profile, database, cx, move |app, cx| {
            app.mcp_for_window.push(proposal);
            cx.notify();
        });
    }

    /// The requests that need the main window: diagrams and app commands.
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn run_mcp_window_request(
        &mut self,
        proposal: Proposal,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match proposal.kind {
            ProposalKind::Diagram => {
                let Some(profile) = self.active_profile.clone() else {
                    let _ = update_status(
                        proposal.id,
                        ProposalStatus::Rejected,
                        Some("connection is not active in SQLLY".into()),
                    );
                    return;
                };
                self.open_diagram_studio(
                    super::explorer::DiagramTarget {
                        database: proposal
                            .database
                            .clone()
                            .or_else(|| profile.database.clone()),
                        profile: Some(profile),
                        title: proposal.title.clone(),
                        tables: proposal.tables.clone(),
                        include_related: proposal.include_related,
                        ..Default::default()
                    },
                    window,
                    cx,
                );
                self.finish_mcp_request(&proposal, "shell.mcp.diagram_opened", cx);
            }
            ProposalKind::Command => {
                let command = proposal.command.clone().unwrap_or_default();
                // The list is checked here too: the file could name anything.
                if sqlly_services::mcp::app_commands::is_allowed(&command) {
                    self.finish_mcp_request(&proposal, "shell.mcp.command_run", cx);
                    self.execute_command(&command, window, cx);
                } else {
                    let _ = update_status(
                        proposal.id,
                        ProposalStatus::Rejected,
                        Some("not a command agents can run".into()),
                    );
                }
            }
            _ => {}
        }
    }

    /// Run one read for the MCP server on a connection only the app can open.
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn answer_mcp_read(
        &mut self,
        request: sqlly_services::mcp::broker::ReadRequest,
        cx: &mut Context<Self>,
    ) {
        use sqlly_services::mcp::broker::{authorize, reads_dir};
        use sqlly_services::mcp::host::{FilePolicy, FileStore, PolicySource, StoreSource};

        let reply = ReadReply {
            dir: reads_dir(),
            id: request.id,
            answer: Err("SQLLY could not sign in to this connection; connect to it once in SQLLY and try again".into()),
        };
        let profile = FileStore
            .load()
            .and_then(|store| authorize(&store, &FilePolicy.load(), &request))
            .and_then(|()| {
                crate::connection::ConnectionStore::global()
                    .get(request.connection)
                    .ok_or_else(|| "unknown connection".to_string())
            });
        let profile = match profile {
            Ok(profile) => profile,
            Err(reason) => {
                reply.send(Err(reason));
                return;
            }
        };
        self.serve_mcp_read(profile, request, reply, cx);
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn serve_mcp_read(
        &mut self,
        profile: sqlly_core::ConnectionProfile,
        request: sqlly_services::mcp::broker::ReadRequest,
        reply: ReadReply,
        cx: &mut Context<Self>,
    ) {
        self.with_entra_sql_token(profile, cx, move |app, profile, _cx| {
            let services = app.services_for_profile(&profile);
            crate::tokio_handle().spawn(async move {
                let answer = sqlly_services::mcp::broker::serve(&services, profile, &request).await;
                reply.send(answer);
            });
        });
    }

    /// Whether this tab holds a change that an MCP client proposed.
    pub(super) fn tab_has_mcp_change(&self, tab_id: &str) -> bool {
        self.mcp_pending_write
            .as_ref()
            .is_some_and(|write| write.tab_id.as_deref() == Some(tab_id))
    }

    /// Whether agents have full access to `profile` and it is production, so
    /// an approved change needs [`Self::mcp_write_unlock`] to run.
    #[cfg(not(target_arch = "wasm32"))]
    fn mcp_opens_production(&self, profile: &sqlly_core::ConnectionProfile) -> bool {
        let store = crate::connection::ConnectionStore::global();
        #[cfg(test)]
        let full_access = self.mcp_full_access == Some(profile.id.0);
        #[cfg(not(test))]
        let full_access =
            sqlly_services::mcp::host::PolicySource::load(&sqlly_services::mcp::host::FilePolicy)
                .allows_full_production_access(profile.id.0);
        full_access
            && crate::mutation_review::SafetyFeatures::effective_for_profile(profile, store)
                .is_production
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn execute_mcp_write_proposal(
        &mut self,
        mut profile: sqlly_core::ConnectionProfile,
        sql: String,
        proposal_id: uuid::Uuid,
        approval_note: Option<String>,
        cx: &mut Context<Self>,
    ) {
        use sqlly_services::mcp::audit::AuditApproval;

        // A second click on the same one.
        if self.mcp_pending_write.as_ref().map(|write| write.id) == Some(proposal_id) {
            return;
        }
        if self.says_one_change_at_a_time(cx) {
            return;
        }
        use crate::connection::ConnectionStore;
        // Connecting says what is wrong with a tunnel that is not there.
        let _ = ConnectionStore::resolve_tunnel_profile(&mut profile);
        let connecting = std::sync::Arc::new(());
        self.mcp_pending_write = Some(AgentWrite {
            id: proposal_id,
            approved: crate::agent_grant::WriteGrant::new(&sql, &profile),
            tab_id: None,
            connecting: std::sync::Arc::downgrade(&connecting),
            claimed: false,
            sent: false,
            stopped: false,
            idle: 0,
        });
        let needs_connect = !self.is_open_for(&profile);
        let profile_for_grant = profile.clone();
        let run = move |app: &mut Self, cx: &mut Context<Self>| {
            let _connecting = connecting;
            // Given up while its connection opened.
            if app.mcp_pending_write.as_ref().map(|write| write.id) != Some(proposal_id) {
                return;
            }
            // Read once more: it may have ended while the connection opened.
            let proposal = match read_proposal(proposal_id) {
                Ok(Some(proposal)) if mcp_files::is_open(proposal_id) => proposal,
                _ => {
                    app.mcp_pending_write = None;
                    app.set_status(StatusLevel::Info, not_claimed(ClaimError::Handled));
                    cx.notify();
                    return;
                }
            };
            if app.agent_was_withdrawn(proposal_id, cx) {
                return;
            }
            write_proposal_audit(&proposal, AuditApproval::Approved, approval_note);
            app.new_tab(cx, Some(sql.clone()));
            let tab_id = app
                .tabs
                .get(app.active_tab)
                .map(|tab| tab.id.clone())
                .unwrap_or_default();
            if let Some(write) = app.mcp_pending_write.as_mut() {
                write.tab_id = Some(tab_id.clone());
                app.agent_write_grant = Some((tab_id.clone(), write.approved.clone()));
            }
            app.mcp_production_write = app.mcp_opens_production(&profile_for_grant).then(|| {
                (
                    tab_id.clone(),
                    crate::agent_grant::WriteGrant::new(&sql, &profile_for_grant),
                )
            });
            let refused = app.execute_or_refusal(
                app.active_tab,
                super::execute::ExecuteOrigin::AgentGrant { sql },
                cx,
            );
            if !app.agent_write_goes_on(cx) {
                let why = refused.as_deref().unwrap_or(WRITE_NOT_SENT);
                app.mcp_write_not_sent(&tab_id, why);
            }
        };
        if needs_connect {
            self.connect_profile_for(ConnectionFor::NextTab, profile, cx, run);
            self.end_agent_write_without_connection();
        } else {
            run(self, cx);
        }
    }

    /// Whether the open connection is `profile` and leads where it does. One
    /// that is open can still lead to where it was saved before.
    pub(super) fn is_open_for(&self, profile: &sqlly_core::ConnectionProfile) -> bool {
        use crate::connection::server_and_login;
        // A relay session can have ended, or be another device's.
        if crate::service_router::relay_way(profile).is_some()
            && !self.service_router.has_session(profile)
        {
            return false;
        }
        let active = self.active_profile.as_ref();
        active.is_some_and(|active| {
            active.id == profile.id && server_and_login(active) == server_and_login(profile)
        })
    }

    /// One change at a time, and none over a question that is open: the next
    /// question would take its place.
    fn agent_write_must_wait(&self) -> bool {
        self.mcp_pending_write.is_some() || self.pending.mutation_review.is_some()
    }

    /// `true` when another change has to end first; the status bar says so.
    #[cfg(not(target_arch = "wasm32"))]
    fn says_one_change_at_a_time(&mut self, cx: &mut Context<Self>) -> bool {
        if !self.agent_write_must_wait() {
            return false;
        }
        self.set_status(
            StatusLevel::Info,
            crate::localization::text("shell.mcp.one_at_a_time"),
        );
        cx.notify();
        true
    }

    /// Whether the change on its way still asks, waits or runs.
    fn agent_write_goes_on(&self, cx: &gpui::App) -> bool {
        let Some(write) = &self.mcp_pending_write else {
            return false;
        };
        let Some(tab_id) = &write.tab_id else {
            return write.connecting.strong_count() > 0;
        };
        let review = self.pending.mutation_review.as_ref();
        self.tab_index_by_id(tab_id).is_some_and(|index| {
            let tab = &self.tabs[index];
            review.is_some_and(|review| review.tab_id == *tab_id)
                || self.is_under_way(index, &tab.results, cx)
                || tab.can_cancel()
        })
    }

    fn end_agent_write_without_connection(&mut self) {
        let failed = self
            .mcp_pending_write
            .as_ref()
            .is_some_and(|write| write.tab_id.is_none() && write.connecting.strong_count() == 0);
        if failed {
            self.end_agent_write(
                ProposalStatus::Rejected,
                Some("SQLly could not connect. The change was not sent.".into()),
            );
        }
    }

    /// With every poll: nothing that ended without a word blocks the next
    /// change, and no question stays open that was answered elsewhere.
    pub(super) fn tend_agent_writes(&mut self, cx: &mut Context<Self>) {
        self.end_agent_write_without_connection();
        // Expired or answered in another window while it asked or waited.
        let write = self.mcp_pending_write.as_ref();
        if write.is_some_and(|write| !write.claimed && !mcp_files::is_open(write.id)) {
            self.forget_agent_write();
            self.set_status(StatusLevel::Info, not_claimed(ClaimError::Handled));
            cx.notify();
        }
        let goes_on = self.agent_write_goes_on(cx);
        if let Some(write) = self.mcp_pending_write.as_mut() {
            write.idle = if goes_on { 0 } else { write.idle + 1 };
            // Twice, because the end of a run arrives a moment after it.
            if write.idle >= 2 {
                if write.sent {
                    self.end_agent_write_unknown();
                } else {
                    self.end_agent_write(ProposalStatus::Rejected, Some(WRITE_NOT_SENT.into()));
                }
            }
        }
        let modal = self.mcp_approval_modal.as_ref();
        if modal.is_some_and(|modal| !mcp_files::is_open(modal.read(cx).proposal_id())) {
            self.mcp_approval_modal = None;
            self.restore_editor_focus(cx);
            cx.notify();
        }
    }

    /// A run in this tab is about to be sent. Answers with the proposal if it
    /// is the approved change; any other run there takes its place.
    pub(super) fn agent_write_to_send(
        &mut self,
        tab_id: &str,
        approved: bool,
    ) -> Option<uuid::Uuid> {
        let write = self.mcp_pending_write.as_ref()?;
        if write.tab_id.as_deref() != Some(tab_id) || write.claimed {
            return None;
        }
        if approved {
            return Some(write.id);
        }
        self.mcp_write_not_sent(tab_id, "replaced by another run in its tab");
        None
    }

    /// What the change that waits was approved for.
    pub(super) fn agent_write_approval(
        &self,
        id: uuid::Uuid,
    ) -> Option<&crate::agent_grant::WriteGrant> {
        let write = self.mcp_pending_write.as_ref();
        write
            .filter(|write| write.id == id)
            .map(|write| &write.approved)
    }

    /// Whether the change of this tab still waits to be sent.
    pub(super) fn agent_write_waits(&self, tab_id: &str) -> bool {
        let write = self.mcp_pending_write.as_ref();
        write.is_some_and(|w| w.tab_id.as_deref() == Some(tab_id) && !w.claimed)
    }

    /// Its answer got lost, so it neither worked nor was it declined.
    fn end_agent_write_unknown(&mut self) {
        self.end_agent_write(ProposalStatus::Opened, Some(WRITE_UNKNOWN.into()));
    }

    /// Cancelled on its way to the server or while it ran there.
    pub(super) fn agent_write_run_lost(&mut self, tab_id: &str) {
        let write = self.mcp_pending_write.as_ref();
        if write.is_some_and(|w| w.sent && w.tab_id.as_deref() == Some(tab_id)) {
            self.end_agent_write_unknown();
        }
    }

    /// Whether the agent lost its right to change this connection since it
    /// asked. Its change ends here then, not sent.
    pub(super) fn agent_was_withdrawn(&mut self, id: uuid::Uuid, cx: &mut Context<Self>) -> bool {
        let withdrawn = match read_proposal(id) {
            Ok(Some(proposal)) => proposal.agent_key.and_then(|key| {
                sqlly_services::agent_hub::HubStore::default()
                    .may_still_change(key, proposal.connection, chrono::Utc::now())
                    .err()
            }),
            // The claim says what became of it.
            _ => None,
        };
        let Some(why) = withdrawn else {
            return false;
        };
        self.end_agent_write(ProposalStatus::Rejected, Some(why));
        self.set_status(
            StatusLevel::Error,
            crate::localization::text("workbench.agent_hub.change_withdrawn"),
        );
        cx.notify();
        true
    }

    /// Takes the right to send it, which there is once for all windows and
    /// processes. On an error nothing may be sent.
    pub(super) fn claim_agent_write(&mut self, id: uuid::Uuid) -> Result<(), String> {
        let write = self.mcp_pending_write.as_mut();
        let Some(write) = write.filter(|write| write.id == id && !write.claimed) else {
            return Err(not_claimed(ClaimError::Handled));
        };
        match mcp_files::claim(id) {
            Ok(()) => {
                write.claimed = true;
                Ok(())
            }
            Err(why) => {
                // Not by itself again, only if the person asks for it.
                self.mcp_dismissed_proposals.insert(id);
                self.forget_agent_write();
                Err(not_claimed(why))
            }
        }
    }

    /// A run starts in this tab. The first after the claim is the agent's;
    /// after a second one the result of the first is not heard any more.
    pub(super) fn agent_write_run_starts(&mut self, tab_id: &str) {
        let write = self.mcp_pending_write.as_mut();
        let Some(write) = write.filter(|w| w.tab_id.as_deref() == Some(tab_id) && w.claimed) else {
            return;
        };
        if write.sent {
            self.end_agent_write_unknown();
        } else {
            write.sent = true;
        }
    }

    /// The run of this tab is over.
    pub(super) fn agent_write_run_ended(&mut self, tab_id: &str, note: Option<String>) {
        let write = self.mcp_pending_write.as_ref();
        if write.is_some_and(|w| w.sent && w.tab_id.as_deref() == Some(tab_id)) {
            self.end_agent_write(ProposalStatus::Executed, note);
        }
    }

    /// The run of this tab is being stopped.
    pub(super) fn agent_write_run_stopped(&mut self, tab_id: &str) {
        let write = self.mcp_pending_write.as_mut();
        if let Some(write) = write.filter(|w| w.tab_id.as_deref() == Some(tab_id)) {
            write.stopped = true;
        }
    }

    /// What an agent has to know about a change that worked and may not last.
    pub(super) fn agent_write_is_kept_note(
        &self,
        tab_id: &str,
        profile: &sqlly_core::ConnectionProfile,
        open: bool,
    ) -> Option<&'static str> {
        let tab = self.tabs.get(self.tab_index_by_id(tab_id)?)?;
        if tab.manual_tx.is_some() || open {
            Some("Not committed yet: the person still has to commit it.")
        } else if profile.auto_wrap_rollback {
            Some(
                "This connection is set to roll back every run, so the change may not have been kept.",
            )
        } else {
            None
        }
    }

    /// The run of this tab ended with `error`.
    pub(super) fn agent_write_run_failed(
        &mut self,
        tab_id: &str,
        mut failure: Option<sqlly_services::RunFailure>,
        profile: &sqlly_core::ConnectionProfile,
        sql: &str,
        error: &str,
    ) {
        use sqlly_services::RunFailure;
        let write = self.mcp_pending_write.as_ref();
        let write = write.filter(|w| w.sent && w.tab_id.as_deref() == Some(tab_id));
        let Some(write) = write else {
            return;
        };
        if write.stopped && failure == Some(RunFailure::Answered) {
            // The answer to the stop, not to the change.
            failure = Some(RunFailure::Unknown);
        }
        let (status, begins) = match failure {
            Some(RunFailure::Answered) => (ProposalStatus::Executed, "failed:"),
            Some(RunFailure::NotSent) => (ProposalStatus::Rejected, WRITE_NOT_SENT),
            Some(RunFailure::Unknown) | None => (ProposalStatus::Opened, WRITE_UNKNOWN),
        };
        let mut note = failed_write_note(begins, profile, sql, error);
        if failure == Some(RunFailure::Answered)
            && let Some(part) = applied_in_part(sql, profile.database_type)
        {
            if !note.ends_with(['.', '!', '?']) {
                note.push('.');
            }
            note.push_str(part);
        }
        self.end_agent_write(status, Some(note));
    }

    /// A write of this tab was stopped or refused before it was sent.
    pub(super) fn mcp_write_not_sent(&mut self, tab_id: &str, note: &str) {
        let write = self.mcp_pending_write.as_ref();
        if write.is_some_and(|w| !w.sent && w.tab_id.as_deref() == Some(tab_id)) {
            self.end_agent_write(ProposalStatus::Rejected, Some(note.into()));
        }
    }

    pub(super) fn reject_mcp_pending_write_if_tab(&mut self, tab_id: &str, note: &str) {
        self.mcp_write_not_sent(tab_id, note);
    }

    /// Its question, its grant and its way into production go with it.
    fn forget_agent_write(&mut self) -> Option<AgentWrite> {
        let write = self.mcp_pending_write.take()?;
        let is_its = |tab: &String| write.tab_id.as_ref() == Some(tab);
        self.agent_write_grant.take_if(|(tab, _)| is_its(tab));
        self.mcp_production_write.take_if(|(tab, _)| is_its(tab));
        let review = self.pending.mutation_review.as_ref();
        if review.is_some_and(|review| Some(&review.tab_id) == write.tab_id.as_ref()) {
            self.pending.mutation_review = None;
        }
        Some(write)
    }

    fn end_agent_write(&mut self, status: ProposalStatus, note: Option<String>) {
        let Some(write) = self.forget_agent_write() else {
            return;
        };
        if !write.claimed {
            self.end_proposal_unsent(write.id, note);
            return;
        }
        if let Ok(proposal) = mcp_files::end_claimed(write.id, status, note.clone()) {
            self.record_agent_write_end(&proposal, note);
        }
    }

    /// Rejects a proposal, unless it was sent or ended already.
    fn end_proposal_unsent(&mut self, id: uuid::Uuid, note: Option<String>) {
        match mcp_files::end_unsent(id, ProposalStatus::Rejected, note.clone()) {
            Ok(proposal) => self.record_agent_write_end(&proposal, note),
            Err(why) => self.set_status(StatusLevel::Info, not_claimed(why)),
        }
    }

    fn record_agent_write_end(&mut self, proposal: &Proposal, note: Option<String>) {
        use sqlly_services::mcp::audit::AuditApproval;
        // One without an answer was sent, and its note says the rest.
        let executed = proposal.status != ProposalStatus::Rejected;
        #[cfg(test)]
        if let Some(ends) = self.mcp_write_ends.as_mut() {
            ends.push((executed, note.clone().unwrap_or_default()));
        }
        let approval = if executed {
            AuditApproval::Executed
        } else {
            AuditApproval::Rejected
        };
        write_proposal_audit(proposal, approval, note);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_services::mcp::proposals::{ProposalKind, new_proposal};
    use uuid::Uuid;

    #[test]
    fn classify_missing_profile_rejects() {
        let proposal = new_proposal(
            ProposalKind::Open,
            Uuid::new_v4(),
            None,
            Some("SELECT 1".into()),
        );
        assert_eq!(
            classify_proposal(&proposal, McpAccess::Full, false),
            ProposalAction::Reject("connection no longer exists")
        );
    }

    #[test]
    fn classify_production_rejects() {
        let proposal = new_proposal(
            ProposalKind::Write,
            Uuid::new_v4(),
            None,
            Some("UPDATE t SET x = 1".into()),
        );
        for access in [McpAccess::Closed, McpAccess::BreakGlass] {
            assert_eq!(
                classify_proposal(&proposal, access, true),
                ProposalAction::Reject(PRODUCTION_NEEDS_FULL_ACCESS)
            );
        }
        assert_eq!(
            classify_proposal(&proposal, McpAccess::Full, true),
            ProposalAction::Write
        );
    }

    /// The workbench connected to a two-table SQLite shop.
    fn connected_app(
        cx: &mut gpui::TestAppContext,
    ) -> (
        tempfile::TempDir,
        Entity<AppView>,
        sqlly_core::ConnectionProfile,
        &mut gpui::VisualTestContext,
    ) {
        crate::ensure_test_tokio_runtime();
        cx.dispatcher.allow_parking();
        cx.update(|cx| {
            if cx.try_global::<gpui_component::Theme>().is_none() {
                gpui_component::init(cx);
            }
            let status = crate::update_status::handle(cx);
            status.update(cx, |s, _| {
                s.state = crate::update_status::UpdateCheckState::Checking;
            });
        });
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shop.sqlite");
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute_batch(
                "CREATE TABLE customers(id INTEGER PRIMARY KEY, name TEXT);
                 CREATE TABLE orders(id INTEGER PRIMARY KEY, customer_id INTEGER REFERENCES customers(id));
                 CREATE TABLE unrelated(id INTEGER PRIMARY KEY);
                 INSERT INTO customers VALUES (1,'Ada'),(2,'Bo');",
            )
            .unwrap();
        let secret = sqlly_core::SecretRef {
            provider: sqlly_core::SecretProvider::InMemory,
            key: "k".to_string(),
        };
        let mut profile = sqlly_core::ConnectionProfile::sql_login("shop", "", "", secret);
        profile.database_type = sqlly_core::DatabaseType::Sqlite;
        profile.server = path.to_string_lossy().into_owned();
        profile.database = Some(profile.server.clone());
        let (root, cx) = cx.add_window_view(|window, cx| {
            let app = cx.new(|cx| AppView::new(sqlly_services::Services::new(), window, cx));
            gpui_component::Root::new(app, window, cx)
        });
        let app = cx.update(|_, cx| {
            let app = root.read(cx).view().clone();
            app.downcast::<AppView>().expect("root hosts the AppView")
        });
        app.update(cx, |app, _| app.active_profile = Some(profile.clone()));
        (dir, app, profile, cx)
    }

    fn wait_for(
        cx: &mut gpui::VisualTestContext,
        what: &str,
        mut done: impl FnMut(&mut gpui::VisualTestContext) -> bool,
    ) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        loop {
            cx.run_until_parked();
            if done(cx) {
                return;
            }
            assert!(std::time::Instant::now() < deadline, "timed out: {what}");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    #[gpui::test]
    fn a_result_window_shows_the_result_without_any_bars(cx: &mut gpui::TestAppContext) {
        let (_dir, app, profile, cx) = connected_app(cx);
        let windows = cx.windows().len();
        let mut proposal = new_proposal(
            ProposalKind::Results,
            profile.id.0,
            None,
            Some("-- sqlly view: grid\nSELECT name FROM customers ORDER BY id".into()),
        );
        proposal.title = Some("Our customers".into());
        app.update(cx, |app, cx| app.present_mcp_result(profile, proposal, cx));

        let results = app.read_with(cx, |app, _| {
            let tab = &app.tabs[app.active_tab];
            assert_eq!(tab.name, "Our customers");
            tab.results.clone()
        });
        wait_for(cx, "the rows", |cx| {
            results.read_with(cx, |results, _| !results.is_pristine())
                && results.read_with(cx, |results, _| results.total_rows() == 2)
        });
        wait_for(cx, "the window", |cx| cx.windows().len() == windows + 1);
        assert!(!results.read_with(cx, |results, _| results.results_chrome_visible()));

        // Putting the result back in the main window brings its bars back.
        app.update(cx, |app, cx| app.reattach_results(cx));
        assert!(results.read_with(cx, |results, _| results.results_chrome_visible()));
    }

    #[gpui::test]
    fn a_result_window_cannot_change_data(cx: &mut gpui::TestAppContext) {
        let (dir, app, profile, cx) = connected_app(cx);
        let proposal = new_proposal(
            ProposalKind::Results,
            profile.id.0,
            None,
            Some("DELETE FROM customers".into()),
        );
        app.update(cx, |app, cx| app.present_mcp_result(profile, proposal, cx));
        for _ in 0..20 {
            cx.run_until_parked();
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let left: i64 = rusqlite::Connection::open(dir.path().join("shop.sqlite"))
            .unwrap()
            .query_row("SELECT COUNT(*) FROM customers", [], |row| row.get(0))
            .unwrap();
        assert_eq!(left, 2);
    }

    /// The table lists do not look at the text of such a tab, because it does
    /// not run and nothing of it goes back to the agent.
    #[gpui::test]
    fn a_tab_that_an_agent_opens_does_not_run(cx: &mut gpui::TestAppContext) {
        let (dir, app, profile, cx) = connected_app(cx);
        let tabs = app.read_with(cx, |app, _| app.tabs.len());
        let sql = "CREATE TABLE it_ran(id INTEGER); SELECT name FROM customers";
        let proposal = new_proposal(ProposalKind::Open, profile.id.0, None, Some(sql.into()));
        app.update(cx, |app, cx| app.open_mcp_tab(profile, proposal, cx));
        for _ in 0..50 {
            cx.run_until_parked();
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        app.read_with(cx, |app, cx| {
            assert_eq!(app.tabs.len(), tabs + 1);
            let tab = &app.tabs[app.active_tab];
            assert_eq!(tab.editor.read(cx).text().to_string(), sql);
            assert!(tab.results.read(cx).is_pristine(), "it ran");
        });
        let ran: i64 = rusqlite::Connection::open(dir.path().join("shop.sqlite"))
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name = 'it_ran'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(ran, 0);
    }

    #[gpui::test]
    fn the_app_answers_a_read_for_the_mcp_server(cx: &mut gpui::TestAppContext) {
        use sqlly_services::mcp::broker::{ReadAnswer, ReadRequest};

        let (dir, app, profile, cx) = connected_app(cx);
        let request = ReadRequest {
            id: uuid::Uuid::new_v4(),
            connection: profile.id.0,
            database: profile.server.clone(),
            sql: "SELECT name FROM customers ORDER BY id".into(),
        };
        let reply = ReadReply {
            dir: dir.path().into(),
            id: request.id,
            answer: Err("not served".into()),
        };
        let answer_file = dir.path().join(format!("{}.answer.json", request.id));
        app.update(cx, |app, cx| {
            app.serve_mcp_read(profile, request, reply, cx)
        });
        wait_for(cx, "the answer", |_| answer_file.exists());
        let answer: ReadAnswer =
            serde_json::from_slice(&std::fs::read(&answer_file).unwrap()).unwrap();
        assert_eq!(answer.expect("the read succeeds")[0].rows.len(), 2);
    }

    #[gpui::test]
    fn a_diagram_holds_only_the_tables_asked_for(cx: &mut gpui::TestAppContext) {
        let (_dir, app, profile, cx) = connected_app(cx);
        let mut proposal = new_proposal(ProposalKind::Diagram, profile.id.0, None, None);
        proposal.tables = vec!["main.orders".into(), "main.customers".into()];
        app.update_in(cx, |app, window, cx| {
            app.run_mcp_window_request(proposal, window, cx);
        });
        let host = app.read_with(cx, |app, _| {
            app.tabs[app.active_tab]
                .diagram
                .clone()
                .expect("a diagram tab")
        });
        wait_for(cx, "the tables", |cx| {
            host.read_with(cx, |host, cx| host.entity_names(cx).len() == 2)
        });
        let mut names = host.read_with(cx, |host, cx| host.entity_names(cx));
        names.sort();
        assert_eq!(names, ["customers", "orders"]);
    }

    #[gpui::test]
    fn only_listed_commands_run(cx: &mut gpui::TestAppContext) {
        let (_dir, app, profile, cx) = connected_app(cx);
        let tabs = app.read_with(cx, |app, _| app.tabs.len());
        for (command, opened) in [("file.newQuery", 1), ("file.closeTab", 1)] {
            let mut proposal = new_proposal(ProposalKind::Command, profile.id.0, None, None);
            proposal.command = Some(command.into());
            app.update_in(cx, |app, window, cx| {
                app.run_mcp_window_request(proposal, window, cx);
            });
            assert_eq!(app.read_with(cx, |app, _| app.tabs.len()), tabs + opened);
        }
    }

    #[test]
    fn production_follows_the_access_the_user_gave() {
        let kinds = [
            (ProposalKind::Open, ProposalAction::Open),
            (ProposalKind::Results, ProposalAction::Results),
            (ProposalKind::Diagram, ProposalAction::Window),
            (ProposalKind::Command, ProposalAction::Window),
        ];
        for (kind, action) in kinds {
            let proposal = new_proposal(kind, Uuid::new_v4(), None, None);
            assert!(matches!(
                classify_proposal(&proposal, McpAccess::Closed, true),
                ProposalAction::Reject(_)
            ));
            for access in [McpAccess::BreakGlass, McpAccess::Full] {
                assert_eq!(classify_proposal(&proposal, access, true), action);
            }
        }
        let write = new_proposal(ProposalKind::Write, Uuid::new_v4(), None, None);
        for access in [McpAccess::BreakGlass, McpAccess::Closed] {
            assert!(matches!(
                classify_proposal(&write, access, true),
                ProposalAction::Reject(_)
            ));
        }
        assert_eq!(
            classify_proposal(&write, McpAccess::Full, true),
            ProposalAction::Write
        );
    }

    #[test]
    fn every_agent_command_is_one_the_app_dispatches() {
        for (id, _) in sqlly_services::mcp::app_commands::APP_COMMANDS {
            assert!(AppView::PALETTE_DISPATCH_IDS.contains(id), "{id}");
        }
    }

    /// A stored request is a file, so the app checks its database again.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_stored_request_does_not_open_another_file() {
        let secret = sqlly_core::SecretRef {
            provider: sqlly_core::SecretProvider::InMemory,
            key: "k".into(),
        };
        let mut own = sqlly_core::ConnectionProfile::sql_login("shop", "/data/shop.db", "", secret);
        own.database_type = sqlly_core::DatabaseType::Sqlite;
        let ask = |database: &str| {
            let database = Some(database.to_string());
            let mut proposal = new_proposal(ProposalKind::Open, own.id.0, database, None);
            let mut profile = own.clone();
            let said = settle_database(&mut proposal, &mut profile);
            (said.is_ok(), proposal.database, profile.database)
        };
        let main = Some("main".to_string());
        assert_eq!(ask("main"), (true, main.clone(), main));
        assert_eq!(ask("  "), (true, None, None));
        assert_eq!(ask("/data/other.db"), (false, None, None));
    }

    #[test]
    fn classify_open_opens() {
        let proposal = new_proposal(
            ProposalKind::Open,
            Uuid::new_v4(),
            None,
            Some("SELECT 1".into()),
        );
        assert_eq!(
            classify_proposal(&proposal, McpAccess::Full, true),
            ProposalAction::Open
        );
    }

    #[test]
    fn classify_write_writes() {
        let proposal = new_proposal(
            ProposalKind::Write,
            Uuid::new_v4(),
            None,
            Some("UPDATE t SET x = 1".into()),
        );
        assert_eq!(
            classify_proposal(&proposal, McpAccess::Full, true),
            ProposalAction::Write
        );
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn terminal_transitions_write_audit() {
        use sqlly_services::mcp::audit::{AuditApproval, read_recent_in};
        use sqlly_services::mcp::proposals::ProposalStatus;

        let dir = tempfile::tempdir().unwrap();
        // SAFETY: test-only env override; restored before return.
        unsafe {
            std::env::set_var("SQLLY_MCP_AUDIT_DIR", dir.path());
        }

        let proposal = new_proposal(
            ProposalKind::Write,
            Uuid::new_v4(),
            Some("app".into()),
            Some("UPDATE t SET x = 1".into()),
        );
        write_proposal_audit(&proposal, AuditApproval::Approved, None);
        write_proposal_audit(&proposal, AuditApproval::Rejected, Some("declined".into()));
        write_proposal_audit(
            &sqlly_services::mcp::proposals::Proposal {
                status: ProposalStatus::Executed,
                ..proposal
            },
            AuditApproval::Executed,
            None,
        );

        let records = read_recent_in(dir.path(), 10).expect("audit readable");
        assert_eq!(records.len(), 3);
        assert!(records.iter().all(|record| record.tool == "proposal"));
        unsafe {
            std::env::remove_var("SQLLY_MCP_AUDIT_DIR");
        }
    }
}
