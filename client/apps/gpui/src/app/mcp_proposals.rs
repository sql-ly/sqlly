use super::*;
use sqlly_services::mcp::proposals::{Proposal, ProposalKind, ProposalStatus};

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

pub(super) fn classify_proposal(
    proposal: &Proposal,
    access: McpAccess,
    profile_exists: bool,
) -> ProposalAction {
    if !profile_exists {
        return ProposalAction::Reject("connection no longer exists");
    }
    let write = proposal.kind == ProposalKind::Write;
    if access == McpAccess::Closed || (write && access == McpAccess::BreakGlass) {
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
    use sqlly_core::redact_sql;
    use sqlly_services::mcp::audit::{AuditOutcome, AuditRecord, append};

    let store = crate::connection::ConnectionStore::global();
    let profile = store.get(proposal.connection);
    let record = AuditRecord {
        ts: Utc::now(),
        tool: "proposal".into(),
        connection_id: Some(proposal.connection),
        connection_name: profile.as_ref().map(|profile| profile.name.clone()),
        database: proposal.database.clone(),
        sql_hash: proposal.sql.as_ref().map(|sql| sql_hash(sql)),
        sql_redacted: proposal
            .sql
            .as_ref()
            .map(|sql| redact_sql(sql).chars().take(2_000).collect()),
        duration_ms: None,
        rows: None,
        outcome: AuditOutcome::Ok,
        proposal_id: Some(proposal.id),
        approval: Some(approval),
        note,
    };
    let _ = append(&record);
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

impl AppView {
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn poll_mcp_proposals(&mut self, cx: &mut Context<Self>) {
        cx.spawn(async move |app, cx| {
            let (pending, active_sessions, active_break_glass, recent_activity, connected) = cx
                .background_executor()
                .spawn(async move {
                    use chrono::{Duration, Utc};
                    use sqlly_services::mcp::{audit, break_glass, heartbeat, presence, proposals};

                    let now = Utc::now();
                    let _ = heartbeat::touch();
                    let _ = proposals::sweep_expired(now);
                    let pending = proposals::list_pending().unwrap_or_default();
                    let active_sessions = proposals::list_active_sessions(now).len();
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
    fn apply_mcp_poll_snapshot(
        &mut self,
        pending: Vec<Proposal>,
        active_sessions: usize,
        active_break_glass: usize,
        recent_activity: bool,
        connected_clients: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        use chrono::Utc;
        use sqlly_services::mcp::audit::AuditApproval;
        use sqlly_services::mcp::proposals::{session_active, update_status};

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
        for proposal in pending {
            if self.mcp_taken.contains(&proposal.id) {
                continue;
            }
            if self
                .mcp_pending_write
                .as_ref()
                .is_some_and(|(id, _)| *id == proposal.id)
            {
                continue;
            }

            let profile = store.get(proposal.connection);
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
                    let _ = update_status(
                        proposal.id,
                        ProposalStatus::Rejected,
                        Some(reason.to_string()),
                    );
                    write_proposal_audit(&proposal, AuditApproval::Rejected, Some(reason.into()));
                    if is_production {
                        self.set_status(
                            StatusLevel::Error,
                            crate::localization::text("shell.mcp.production_rejected"),
                        );
                        cx.notify();
                    }
                }
                ProposalAction::Open => {
                    let Some(profile) = profile else {
                        continue;
                    };
                    self.mcp_taken.insert(proposal.id);
                    self.on_mcp_connection(
                        profile,
                        proposal.database.clone(),
                        cx,
                        move |app, cx| {
                            app.new_tab(cx, proposal.sql.clone());
                            app.finish_mcp_request(&proposal, "shell.mcp.query_opened", cx);
                        },
                    );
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
                    self.on_mcp_connection(
                        profile,
                        proposal.database.clone(),
                        cx,
                        move |app, cx| {
                            app.mcp_for_window.push(proposal);
                            cx.notify();
                        },
                    );
                }
                ProposalAction::Write => {
                    let Some(mut profile) = profile else {
                        continue;
                    };
                    if let Some(db) = proposal.database.clone().filter(|d| !d.is_empty()) {
                        profile.database = Some(db);
                    }
                    // On production every change is approved by itself.
                    if !is_production
                        && session_active(
                            proposal.connection,
                            proposal.client.as_deref(),
                            Utc::now(),
                        )
                    {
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
                let sim =
                    sqlly_services::mcp::simulate::simulate_write(&services_sim, &profile, &sql, 5)
                        .await;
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
        use sqlly_services::mcp::audit::AuditApproval;
        use sqlly_services::mcp::proposals::{
            grant_session, list_active_sessions, read_proposal, update_status,
        };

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
                    let _ = grant_session(proposal.connection, proposal.client.clone(), minutes);
                    self.mcp_active_sessions = list_active_sessions(chrono::Utc::now()).len();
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
                let _ = update_status(*proposal_id, ProposalStatus::Rejected, reason.clone());
                if let Ok(Some(proposal)) = read_proposal(*proposal_id) {
                    write_proposal_audit(&proposal, AuditApproval::Rejected, reason.clone());
                }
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
        &self,
        proposal_id: uuid::Uuid,
    ) -> Option<(Proposal, sqlly_core::ConnectionProfile)> {
        let proposal = sqlly_services::mcp::proposals::read_proposal(proposal_id).ok()??;
        let mut profile = crate::connection::ConnectionStore::global().get(proposal.connection)?;
        if let Some(db) = proposal.database.clone().filter(|d| !d.is_empty()) {
            profile.database = Some(db);
        }
        Some((proposal, profile))
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn review_next_pending_mcp_proposal(&mut self, cx: &mut Context<Self>) {
        self.mcp_drawer_open = false;
        let Ok(pending) = sqlly_services::mcp::proposals::list_pending() else {
            cx.notify();
            return;
        };
        let store = crate::connection::ConnectionStore::global();
        let policy =
            sqlly_services::mcp::host::PolicySource::load(&sqlly_services::mcp::host::FilePolicy);
        for proposal in pending {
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
            if let Some(db) = proposal.database.clone().filter(|d| !d.is_empty()) {
                profile.database = Some(db);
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

    /// Make `profile` and `database` the active connection, then run `then`.
    #[cfg(not(target_arch = "wasm32"))]
    fn on_mcp_connection(
        &mut self,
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
            self.connect_profile_then(profile, cx, then);
            return;
        }
        if let Some(database) = database
            && active.and_then(|p| p.database.as_deref()) != Some(database.as_str())
        {
            self.switch_database(database, cx);
        }
        then(self, cx);
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn finish_mcp_request(
        &mut self,
        proposal: &Proposal,
        status_key: &str,
        cx: &mut Context<Self>,
    ) {
        let _ = sqlly_services::mcp::proposals::update_status(
            proposal.id,
            ProposalStatus::Opened,
            None,
        );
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
            let _ = sqlly_services::mcp::proposals::update_status(
                proposal.id,
                ProposalStatus::Rejected,
                Some(reason.clone()),
            );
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
    fn present_mcp_result(
        &mut self,
        profile: sqlly_core::ConnectionProfile,
        proposal: Proposal,
        cx: &mut Context<Self>,
    ) {
        self.on_mcp_connection(profile, proposal.database.clone(), cx, move |app, cx| {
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
                    let _ = sqlly_services::mcp::proposals::update_status(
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
                    let _ = sqlly_services::mcp::proposals::update_status(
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

    /// Whether agents have full access to `profile` and it is production, so
    /// an approved change needs [`Self::mcp_write_unlock`] to run.
    #[cfg(not(target_arch = "wasm32"))]
    fn mcp_opens_production(profile: &sqlly_core::ConnectionProfile) -> bool {
        let store = crate::connection::ConnectionStore::global();
        let policy =
            sqlly_services::mcp::host::PolicySource::load(&sqlly_services::mcp::host::FilePolicy);
        policy.allows_full_production_access(profile.id.0)
            && crate::mutation_review::SafetyFeatures::effective_for_profile(profile, store)
                .is_production
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn execute_mcp_write_proposal(
        &mut self,
        profile: sqlly_core::ConnectionProfile,
        sql: String,
        proposal_id: uuid::Uuid,
        approval_note: Option<String>,
        cx: &mut Context<Self>,
    ) {
        use sqlly_services::mcp::audit::AuditApproval;

        self.mcp_pending_write = Some((proposal_id, String::new()));
        let needs_connect = self.active_profile.as_ref().map(|p| p.id) != Some(profile.id);
        let profile_for_grant = profile.clone();
        let run = move |app: &mut Self, cx: &mut Context<Self>| {
            if let Ok(Some(proposal)) = sqlly_services::mcp::proposals::read_proposal(proposal_id) {
                write_proposal_audit(&proposal, AuditApproval::Approved, approval_note);
            }
            app.agent_write_grant = Some(crate::agent_grant::WriteGrant::new(
                sql.as_str(),
                &profile_for_grant,
            ));
            app.new_tab(cx, Some(sql.clone()));
            let tab_id = app
                .tabs
                .get(app.active_tab)
                .map(|tab| tab.id.clone())
                .unwrap_or_default();
            app.mcp_pending_write = Some((proposal_id, tab_id.clone()));
            app.mcp_production_write = Self::mcp_opens_production(&profile_for_grant).then(|| {
                (
                    tab_id.clone(),
                    crate::agent_grant::WriteGrant::new(&sql, &profile_for_grant),
                )
            });
            app.execute_query_with_origin(
                app.active_tab,
                super::execute::ExecuteOrigin::AgentGrant { sql },
                cx,
            );
            if app
                .mcp_pending_write
                .as_ref()
                .is_some_and(|(_, id)| id == &tab_id)
                && app.pending.mutation_review.is_none()
                && app.agent_write_grant.is_none()
            {
                app.reject_mcp_pending_write_if_tab(&tab_id, "could not execute MCP proposal");
            }
        };
        if needs_connect {
            self.connect_profile_then(profile, cx, run);
        } else {
            run(self, cx);
        }
    }

    pub(super) fn reject_mcp_pending_write_if_tab(&mut self, tab_id: &str, note: &str) {
        self.mcp_production_write = None;
        #[cfg(not(target_arch = "wasm32"))]
        {
            use sqlly_services::mcp::audit::AuditApproval;
            use sqlly_services::mcp::proposals::{ProposalStatus, read_proposal, update_status};
            if self
                .mcp_pending_write
                .as_ref()
                .is_some_and(|(_, id)| id == tab_id)
                && let Some((proposal_id, _)) = self.mcp_pending_write.take()
            {
                let _ = update_status(
                    proposal_id,
                    ProposalStatus::Rejected,
                    Some(note.to_string()),
                );
                if let Ok(Some(proposal)) = read_proposal(proposal_id) {
                    write_proposal_audit(&proposal, AuditApproval::Rejected, Some(note.into()));
                }
            }
        }
        #[cfg(target_arch = "wasm32")]
        {
            let _ = (tab_id, note);
            self.mcp_pending_write = None;
        }
    }

    pub(super) fn complete_mcp_pending_write_if_tab(&mut self, tab_id: &str, note: Option<String>) {
        self.mcp_production_write = None;
        #[cfg(not(target_arch = "wasm32"))]
        {
            use sqlly_services::mcp::audit::AuditApproval;
            use sqlly_services::mcp::proposals::{ProposalStatus, read_proposal, update_status};
            if self
                .mcp_pending_write
                .as_ref()
                .is_some_and(|(_, id)| id == tab_id)
                && let Some((proposal_id, _)) = self.mcp_pending_write.take()
            {
                let _ = update_status(proposal_id, ProposalStatus::Executed, note.clone());
                if let Ok(Some(proposal)) = read_proposal(proposal_id) {
                    write_proposal_audit(&proposal, AuditApproval::Executed, note);
                }
            }
        }
        #[cfg(target_arch = "wasm32")]
        {
            let _ = (tab_id, note);
            self.mcp_pending_write = None;
        }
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
        assert_eq!(
            classify_proposal(&proposal, McpAccess::Closed, true),
            ProposalAction::Reject("MCP is not allowed to do this on a production connection")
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
