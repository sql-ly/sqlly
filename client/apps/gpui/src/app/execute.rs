use super::*;
use crate::agent_grant::{GrantError, WriteGrant};
use std::ops::Range;

/// Whether [`AppView::execute_query`] is a fresh Run or the confirm path for an
/// armed mutation dialog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ExecuteOrigin {
    UserRun,
    AiRun,
    AgentGrant {
        sql: String,
    },
    MutationConfirm {
        sql: String,
    },
    AutoRefresh {
        sql: String,
    },
    /// A query an agent asked to show. The session is read-only whatever the
    /// connection allows.
    AgentRead,
    NotebookCell {
        cell_id: String,
        sql: String,
        target: crate::notebook::connection::CellRunTarget,
    },
}

impl ExecuteOrigin {
    /// Whether this run should bring a collapsed results pane back. Notebook
    /// cells render their own results inline, and auto-refresh ticks must
    /// not undo the user hiding the pane.
    pub(super) fn reveals_results(&self) -> bool {
        !matches!(self, Self::AutoRefresh { .. } | Self::NotebookCell { .. })
    }
}

/// Takes over the sign-in a run renewed or loaded, and nothing else: the
/// run's profile also carries what was meant for that run alone, such as a
/// notebook cell's read-only mode or timeout.
pub(super) fn keep_sign_in(active: &mut ConnectionProfile, run: &ConnectionProfile) {
    active.authentication = run.authentication.clone();
    active.redis_sentinel = run.redis_sentinel.clone();
    active.ssh_tunnel = run.ssh_tunnel.clone();
    active.runtime_entra_access_token = run.runtime_entra_access_token.clone();
    active.runtime_cloud_iam_token = run.runtime_cloud_iam_token.clone();
    active.runtime_database_user = run.runtime_database_user.clone();
}

/// What the Run action should do before executing SQL: proceed, or park the
/// batch behind the destructive-change confirmation dialog.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum RunGateDecision {
    Proceed,
    ConfirmMutation {
        bottom_line: String,
        has_unbounded: bool,
        ai_review_required: bool,
        production: bool,
        redis_wholesale: bool,
    },
    BlockProductionReadOnly {
        message: String,
    },
    BlockTenant {
        message: String,
    },
    BlockedPendingReview,
    BlockAutoRefresh,
}

/// Why something is not sent outside of a run.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum NotSent {
    /// Run would refuse it too, or ask first.
    Gate(RunGateDecision),
    /// The connection takes only queries, or only approved changes.
    OnlyReads,
}

/// Pure gate for [`AppView::execute_query`]: a batch needs confirmation only
/// when no review is already pending on this tab, a profile is active, and the
/// profile's effective safety features flag the analysis. Required tenant
/// scoping blocks when validation has already flagged a missing tenant
/// predicate — including on the mutation-confirm path.
#[allow(clippy::too_many_arguments)]
pub(super) fn run_gate_decision(
    sql: &str,
    origin: &ExecuteOrigin,
    tab_id: &str,
    pending_review: Option<&PendingMutationReview>,
    profile: Option<&ConnectionProfile>,
    tenant_execute_block: Option<&str>,
    store: &ConnectionStore,
    unlock: Option<&sqlly_intel::query::safety::WriteUnlock>,
    now: sqlly_intel::query::safety::Instant,
) -> RunGateDecision {
    if let Some(message) = tenant_execute_block {
        return RunGateDecision::BlockTenant {
            message: message.to_string(),
        };
    }
    // Redis text is commands, not SQL: the same gates are judged by the
    // command allowlist instead of the SELECT-only parser.
    let command_engine = profile.is_some_and(|p| p.database_type.is_command_engine());
    // Read as the target engine reads it (every execution unit, every lexical
    // reading); with no profile, as every engine would.
    let db = profile.map(|p| p.database_type);
    let reads_only = |sql: &str| {
        if command_engine {
            !sqlly_intel::query::safety::redis::has_write_command(sql)
        } else if let Some(db) = db {
            sqlly_intel::query::safety::classify_select_only_for(db, sql).select_only
        } else {
            sqlly_intel::query::safety::classify_select_only(sql).select_only
        }
    };
    if matches!(origin, ExecuteOrigin::AutoRefresh { .. }) && !reads_only(sql) {
        return RunGateDecision::BlockAutoRefresh;
    }
    match origin {
        ExecuteOrigin::MutationConfirm { .. } => return RunGateDecision::Proceed,
        ExecuteOrigin::UserRun
        | ExecuteOrigin::AiRun
        | ExecuteOrigin::AgentGrant { .. }
        | ExecuteOrigin::AgentRead
        | ExecuteOrigin::NotebookCell { .. }
        | ExecuteOrigin::AutoRefresh { .. } => {
            if pending_review.is_some_and(|review| review.tab_id == tab_id) {
                return RunGateDecision::BlockedPendingReview;
            }
        }
    }
    let Some(profile) = profile else {
        return RunGateDecision::Proceed;
    };
    let safety = crate::mutation_review::SafetyFeatures::effective_for_profile(profile, store);
    let production = safety.production_guard().decide(unlock, now);
    let writes = if command_engine {
        !reads_only(sql)
    } else {
        crate::mutation_review::contains_non_select_statement_for(profile.database_type, sql)
    };
    if writes && let Some(message) = crate::mutation_review::unknown_group_refusal(profile, store) {
        return RunGateDecision::BlockProductionReadOnly { message };
    }
    if production == sqlly_intel::query::safety::ProductionDecision::ReadOnly && writes {
        return RunGateDecision::BlockProductionReadOnly {
            message: crate::localization::text("shell.execute.production_read_only"),
        };
    }
    let analysis = if command_engine {
        crate::mutation_review::analyze_redis(sql)
    } else {
        crate::mutation_review::analyze_for(profile.database_type, sql)
    };
    match analysis {
        Some(analysis) if safety.requires_confirmation(&analysis, production) => {
            RunGateDecision::ConfirmMutation {
                bottom_line: analysis.bottom_line(),
                has_unbounded: analysis.has_dangerous_unbounded_change(),
                ai_review_required: safety.require_ai_review_for_data_changes,
                production: production
                    == sqlly_intel::query::safety::ProductionDecision::WritesUnlocked,
                redis_wholesale: analysis.always_confirm,
            }
        }
        // DDL, procedure calls and the like name no change of rows. What only
        // steers the session, such as ROLLBACK, is never held up.
        _ if production == sqlly_intel::query::safety::ProductionDecision::WritesUnlocked
            && if command_engine {
                writes
            } else {
                sqlly_intel::query::safety::acts_beyond_session(profile.database_type, sql)
            } =>
        {
            RunGateDecision::ConfirmMutation {
                bottom_line: crate::localization::text("results.mutation_review.more_than_reading"),
                has_unbounded: false,
                ai_review_required: safety.require_ai_review_for_data_changes,
                production: true,
                redis_wholesale: false,
            }
        }
        _ => RunGateDecision::Proceed,
    }
}

/// Per-target gate fold for Run on…
#[derive(Debug, PartialEq, Eq)]
pub(super) enum MultiRunGate {
    Proceed,
    Confirm {
        bottom_line: String,
        has_unbounded: bool,
        ai_review_required: bool,
        /// Whether one of them is a production connection.
        production: bool,
        target_names: Vec<String>,
    },
    Refuse {
        message: String,
    },
}

#[allow(clippy::too_many_arguments)]
pub(super) fn multi_run_gate_decision<'a>(
    sql: &str,
    origin: &ExecuteOrigin,
    tab_id: &str,
    pending_review: Option<&PendingMutationReview>,
    targets: &[ConnectionProfile],
    tenant_execute_block: Option<&str>,
    store: &ConnectionStore,
    unlock_for: impl Fn(&ConnectionProfile) -> Option<&'a sqlly_intel::query::safety::WriteUnlock>,
    now: sqlly_intel::query::safety::Instant,
) -> MultiRunGate {
    if targets.is_empty() {
        return MultiRunGate::Refuse {
            message: crate::localization::text("shell.execute.pick_connection"),
        };
    }
    if matches!(origin, ExecuteOrigin::MutationConfirm { .. }) {
        return MultiRunGate::Proceed;
    }
    if pending_review.is_some_and(|review| review.tab_id == tab_id) {
        return MultiRunGate::Refuse {
            message: crate::localization::text("shell.execute.multi_target_review_pending"),
        };
    }
    let mut target_names = Vec::new();
    let mut bottom_line = String::new();
    let mut has_unbounded = false;
    let mut ai_review_required = false;
    let mut production = false;
    for profile in targets {
        match run_gate_decision(
            sql,
            origin,
            tab_id,
            pending_review,
            Some(profile),
            tenant_execute_block,
            store,
            unlock_for(profile),
            now,
        ) {
            RunGateDecision::BlockTenant { message } => {
                return MultiRunGate::Refuse {
                    message: crate::localization::format(
                        "shell.execute.multi_target_tenant_refusal_with_profile",
                        &[("message", &message), ("profile", &profile.name)],
                    ),
                };
            }
            RunGateDecision::BlockProductionReadOnly { message } => {
                return MultiRunGate::Refuse {
                    message: crate::localization::format(
                        "shell.execute.multi_target_production_refusal",
                        &[("message", &message), ("profile", &profile.name)],
                    ),
                };
            }
            RunGateDecision::BlockedPendingReview => {
                return MultiRunGate::Refuse {
                    message: crate::localization::text("shell.execute.multi_target_review_pending"),
                };
            }
            RunGateDecision::ConfirmMutation {
                bottom_line: bl,
                has_unbounded: hu,
                ai_review_required: air,
                production: on_production,
                ..
            } => {
                if target_names.is_empty() {
                    bottom_line = bl;
                }
                has_unbounded |= hu;
                ai_review_required |= air;
                production |= on_production;
                target_names.push(profile.name.clone());
            }
            RunGateDecision::BlockAutoRefresh => {
                return MultiRunGate::Refuse {
                    message: crate::localization::text("shell.execute.auto_refresh_multi_target"),
                };
            }
            RunGateDecision::Proceed => {}
        }
    }
    if !target_names.is_empty() {
        MultiRunGate::Confirm {
            bottom_line,
            has_unbounded,
            ai_review_required,
            production,
            target_names,
        }
    } else {
        MultiRunGate::Proceed
    }
}

/// SQL to execute for this origin: the snapshotted batch on confirm, otherwise
/// the buffer-derived batch the caller already resolved.
pub(super) fn sql_for_execute_origin<'a>(
    origin: &'a ExecuteOrigin,
    buffer_sql: &'a str,
) -> &'a str {
    match origin {
        ExecuteOrigin::MutationConfirm { sql }
        | ExecuteOrigin::AutoRefresh { sql }
        | ExecuteOrigin::NotebookCell { sql, .. } => sql.as_str(),
        ExecuteOrigin::UserRun
        | ExecuteOrigin::AiRun
        | ExecuteOrigin::AgentGrant { .. }
        | ExecuteOrigin::AgentRead => buffer_sql,
    }
}

/// Inputs for [`resolve_buffer_sql`]: how Run picks SQL from the editor before
/// origin substitution and parameter replacement.
pub(super) struct BufferSqlInput<'a> {
    /// The tab's engine runs one command per line (Redis): "current
    /// statement" is the caret's line, never a SQL statement span.
    pub command_lines: bool,
    /// The tab's engine, when its statements are not SQL either.
    pub document_store: Option<sqlly_core::DatabaseType>,
    pub origin: &'a ExecuteOrigin,
    pub proc_mode_active: bool,
    pub selection_range: Option<Range<usize>>,
    pub buffer_text: &'a str,
    pub cursor_offset: usize,
    pub run_current_statement: bool,
    pub forced_statement_offset: Option<usize>,
    pub selected_batch: Option<(&'a str, usize)>,
    pub dialect: sqlly_lang::sqlmodel::Dialect,
}

/// The span "run current statement" executes at `offset`: the SQL statement
/// for SQL engines, the whole line for command engines.
fn statement_span_for_input(input: &BufferSqlInput<'_>, offset: usize) -> (usize, usize) {
    if input.command_lines {
        crate::mutation_review::command_line_span_at(input.buffer_text, offset)
    } else if let Some(db) = input.document_store {
        document_statement_at(db, input.buffer_text, offset)
    } else {
        crate::mutation_review::statement_span_at_for(input.buffer_text, offset, input.dialect)
    }
}

/// The document-store statement at `offset`: the one it is in, else the one
/// before it, else the first. Empty text has an empty one.
fn document_statement_at(
    db: sqlly_core::DatabaseType,
    text: &str,
    offset: usize,
) -> (usize, usize) {
    let spans = sqlly_lang::docstore::statement_spans(db, text);
    spans
        .iter()
        .rev()
        .find(|(start, _)| *start <= offset)
        .or(spans.first())
        .copied()
        .unwrap_or((0, 0))
}

/// SSMS convention: selection wins, else current statement or whole buffer.
/// Procedure mode always uses the full buffer; mutation confirm leaves buffer
/// empty so [`sql_for_execute_origin`] supplies the snapshotted batch.
/// Returns the SQL to run and its start byte offset in the editor buffer.
pub(super) fn resolve_buffer_sql(input: &BufferSqlInput<'_>) -> (String, usize) {
    if matches!(
        input.origin,
        ExecuteOrigin::MutationConfirm { .. }
            | ExecuteOrigin::AutoRefresh { .. }
            | ExecuteOrigin::NotebookCell { .. }
    ) {
        return (String::new(), 0);
    }
    if input.proc_mode_active {
        return (input.buffer_text.to_string(), 0);
    }
    if let Some((batch, start)) = input.selected_batch {
        return (batch.to_string(), start);
    }
    if let Some(offset) = input.forced_statement_offset {
        let (start, end) = statement_span_for_input(input, offset);
        return (input.buffer_text[start..end].to_string(), start);
    }
    if let Some(range) = input.selection_range.clone().filter(|range| {
        input
            .buffer_text
            .get(range.clone())
            .is_some_and(|text| !text.trim().is_empty())
    }) {
        return (input.buffer_text[range.clone()].to_string(), range.start);
    }
    if input.run_current_statement {
        let (start, end) = statement_span_for_input(input, input.cursor_offset);
        return (input.buffer_text[start..end].to_string(), start);
    }
    (input.buffer_text.to_string(), 0)
}

/// Byte span of the buffer that [`resolve_buffer_sql`] will run, for the
/// result-source highlight. `None` in procedure mode / confirm path (whole
/// buffer or snapshot — nothing to single out).
pub(super) fn executed_buffer_span(input: &BufferSqlInput<'_>) -> Option<(usize, usize)> {
    if matches!(
        input.origin,
        ExecuteOrigin::MutationConfirm { .. }
            | ExecuteOrigin::AutoRefresh { .. }
            | ExecuteOrigin::NotebookCell { .. }
    ) || input.proc_mode_active
    {
        return None;
    }
    if let Some((batch, start)) = input.selected_batch {
        let end = start + batch.len();
        return Some((start, end.min(input.buffer_text.len())));
    }
    if let Some(offset) = input.forced_statement_offset {
        return Some(statement_span_for_input(input, offset));
    }
    if let Some(range) = input.selection_range.clone().filter(|range| {
        input
            .buffer_text
            .get(range.clone())
            .is_some_and(|text| !text.trim().is_empty())
    }) {
        return Some((range.start, range.end));
    }
    if input.run_current_statement {
        return Some(statement_span_for_input(input, input.cursor_offset));
    }
    Some((0, input.buffer_text.len()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RunLabelInput {
    pub running: bool,
    pub proc_mode: bool,
    pub has_selection: bool,
    pub run_current_statement: bool,
    pub statement_count: usize,
    pub file_backed: bool,
}

/// `(button label, tooltip)` for the query toolbar Run control.
pub(crate) fn run_label(input: RunLabelInput) -> (String, String) {
    let key = if input.running {
        "toolbar.run.cancel"
    } else if input.proc_mode {
        "toolbar.run.procedure"
    } else if input.has_selection {
        "toolbar.run.selection"
    } else if input.run_current_statement {
        "toolbar.run.statement"
    } else if input.file_backed && input.statement_count <= 1 {
        "toolbar.run.file"
    } else if input.statement_count > 1 {
        "toolbar.run.all"
    } else {
        "toolbar.run.default"
    };
    if input.statement_count > 1 && key == "toolbar.run.all" {
        return (
            crate::localization::format(
                "toolbar.run.all_label",
                &[("count", &input.statement_count.to_string())],
            ),
            crate::localization::format(
                "toolbar.run.all_tooltip",
                &[("count", &input.statement_count.to_string())],
            ),
        );
    }
    (
        crate::localization::text(&format!("{key}_label")),
        crate::localization::text(&format!("{key}_tooltip")),
    )
}

/// Where the SQL that will run sits in the editor buffer, and whether
/// undeclared `:name` / `?` / `$1` placeholders are filled in.
#[derive(Clone, Copy)]
pub(super) struct ParamRegion {
    /// Byte offset of the run's SQL in the buffer: plain `?` placeholders
    /// before it count toward the numbering, so a statement run on its own
    /// reads `?` the way the whole-buffer strip lists it.
    pub start: usize,
    pub detect_placeholders: bool,
}

/// Apply `${var}` variables, `:name` / `?` / `$1` placeholders, and
/// `-- sqlly param:` substitution from the full buffer into the SQL that will
/// run. Skipped in procedure mode and on the mutation-confirm path. Only the
/// placeholders in the SQL being run need values, so an empty row for
/// another statement never blocks this one.
pub(super) fn apply_query_param_substitution(
    origin: &ExecuteOrigin,
    proc_mode_active: bool,
    user_sql: &str,
    full_buffer: &str,
    region: ParamRegion,
    db_type: sqlly_core::DatabaseType,
    param_values: &[(String, String)],
) -> Result<String, crate::query_params::ParamRunError> {
    if proc_mode_active
        || matches!(
            origin,
            ExecuteOrigin::MutationConfirm { .. }
                | ExecuteOrigin::AutoRefresh { .. }
                | ExecuteOrigin::NotebookCell { .. }
        )
    {
        return Ok(user_sql.to_string());
    }
    let vars = crate::query_params::parse_set_directives(full_buffer);
    let user_sql = if vars.is_empty() {
        user_sql.to_string()
    } else {
        crate::query_params::substitute_variables(db_type, user_sql, &vars)
    };
    if db_type.is_kql()
        && let Some(bound) = crate::query_params::bind_kql_parameters(&user_sql, param_values)
    {
        return bound;
    }
    let specs = crate::query_params::parse_param_directives(full_buffer);
    let user_sql = if region.detect_placeholders {
        let before = crate::query_params::positional_before(db_type, full_buffer, region.start);
        let placeholders =
            crate::query_params::find_placeholders_after(db_type, &user_sql, before, full_buffer);
        let replaced = crate::query_params::substitute_placeholders(
            db_type,
            &user_sql,
            &placeholders,
            &specs,
            param_values,
        )?;
        if db_type.connection_kind() == sqlly_lang::sqlmodel::ConnectionKind::ClickHouseHttp {
            crate::query_params::bind_clickhouse_named_params(&replaced, param_values)?
        } else {
            replaced
        }
    } else {
        user_sql
    };
    if !specs.iter().any(|spec| spec.name.starts_with('@')) {
        return Ok(user_sql);
    }
    crate::query_params::substitute_params(db_type, &user_sql, &specs, param_values).map_err(
        |message| crate::query_params::ParamRunError {
            focus: crate::query_params::first_unresolved(&specs, param_values),
            message,
        },
    )
}

/// Whether a confirmed `DatabaseChanged { name }` should retarget the tab away
/// from `current`. The engine already decided the session moved — SQL Server
/// ignoring case, MySQL comparing exactly, since `Sales` and `sales` are two
/// databases on a case-sensitive server — so only an identical name is a
/// no-op here. Folding case again would keep the picker on `sales` while the
/// session runs in `SALES`.
pub(super) fn database_change_retargets(current: Option<&str>, name: &str) -> bool {
    current != Some(name)
}

/// The 0-based line of a byte offset.
fn run_sql_line(text: &str, offset: usize) -> usize {
    text[..offset.min(text.len())].matches('\n').count()
}

/// Clear the procedure-mode running flag; returns whether it was set.
pub(super) fn take_proc_mode_running(running: &mut bool) -> bool {
    let was = *running;
    if was {
        *running = false;
    }
    was
}

/// Apply the Include Statistics session-counter wrap after the run gate clears.
/// Returns the SQL to execute and, when wrapped, which dialect's filter to use.
pub(super) fn apply_include_statistics(
    sql: &str,
    kind: sqlly_lang::sqlmodel::ConnectionKind,
    include: bool,
    proc_mode_active: bool,
) -> (String, Option<crate::session_stats::StatsDialect>) {
    if !include || proc_mode_active {
        return (sql.to_string(), None);
    }
    match kind {
        sqlly_lang::sqlmodel::ConnectionKind::Tds => {
            if sqlly_intel::query::safety::should_skip_statistics_wrap(sql) {
                (sql.to_string(), None)
            } else {
                (
                    crate::session_stats::wrap_tds_session_stats(sql),
                    Some(crate::session_stats::StatsDialect::Tds),
                )
            }
        }
        sqlly_lang::sqlmodel::ConnectionKind::MySqlWire => (
            crate::session_stats::wrap_mysql_session_stats(sql),
            Some(crate::session_stats::StatsDialect::MySql),
        ),
        _ => (sql.to_string(), None),
    }
}

fn count_wrap_error_message(err: crate::count_query::CountWrapError) -> String {
    match err {
        crate::count_query::CountWrapError::NotSelectOnly(reason) => {
            if reason.is_empty() {
                crate::localization::text("shell.execute.not_select_only")
            } else {
                reason
            }
        }
        crate::count_query::CountWrapError::NotSingleStatement => {
            crate::localization::text("shell.execute.count_single_statement")
        }
        crate::count_query::CountWrapError::CteUnsupported => {
            crate::localization::text("shell.execute.count_cte_unsupported")
        }
    }
}

fn parse_count_from_event(event: &sqlly_services::QueryEvent) -> Option<u64> {
    let sqlly_services::QueryEvent::Rows { rows, .. } = event else {
        return None;
    };
    let cell = rows.first()?.first()?;
    match cell {
        sqlly_core::CellValue::I64(n) if *n >= 0 => Some(*n as u64),
        sqlly_core::CellValue::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

fn mcp_write_unlock(
    approved: Option<&(String, crate::agent_grant::WriteGrant)>,
    tab_id: &str,
    sql: &str,
    profile: &ConnectionProfile,
) -> Option<sqlly_intel::query::safety::WriteUnlock> {
    let (tab, grant) = approved?;
    (tab == tab_id && grant.clone().consume(sql, profile).is_ok()).then(|| {
        sqlly_intel::query::safety::WriteUnlock::start(
            sqlly_intel::query::safety::UnlockWindow::OneMinute,
            sqlly_intel::query::safety::Instant::now(),
        )
    })
}

impl AppView {
    /// Opens production for one run: the exact statement, tab and connection of
    /// an agent change the user approved.
    fn mcp_write_unlock(
        &self,
        tab_id: &str,
        sql: &str,
        profile: &ConnectionProfile,
    ) -> Option<sqlly_intel::query::safety::WriteUnlock> {
        mcp_write_unlock(self.mcp_production_write.as_ref(), tab_id, sql, profile)
    }

    /// The SQL or the connection is not the one the user approved.
    pub(super) fn say_agent_grant_mismatch(&mut self) {
        self.set_status(
            StatusLevel::Error,
            crate::localization::text("shell.execute.agent_grant_mismatch"),
        );
    }

    /// Takes the approval of the agent's change in this tab, if it is for this
    /// text, connection and database.
    fn take_agent_write_grant(
        &mut self,
        tab_id: &str,
        sql: &str,
        profile: &ConnectionProfile,
    ) -> Result<WriteGrant, GrantError> {
        let grant = self.agent_write_grant.take_if(|(tab, _)| tab == tab_id);
        let (_, grant) = grant.ok_or(GrantError::NoApproval)?;
        grant.check(sql, profile).map(|()| grant)
    }

    /// Ends an agent's change of this tab that is not what was approved.
    pub(super) fn refuse_agent_write(&mut self, tab_id: &str, why: &GrantError) {
        let review = self.pending.mutation_review.as_ref();
        if review.is_some_and(|review| review.tab_id == tab_id) {
            self.pending.mutation_review = None;
        }
        let person = match why {
            GrantError::DatabaseMismatch { approved, open } => {
                let name = |database: &Option<String>| {
                    database.clone().unwrap_or_else(|| {
                        crate::localization::text("shell.execute.log_default_database")
                    })
                };
                crate::localization::format(
                    "shell.execute.agent_grant_database",
                    &[("approved", &name(approved)), ("open", &name(open))],
                )
            }
            _ => crate::localization::text("shell.execute.agent_grant_mismatch"),
        };
        #[cfg(not(target_arch = "wasm32"))]
        self.mcp_write_not_sent(tab_id, &super::mcp_proposals::not_approved_note(why));
        self.set_status(StatusLevel::Error, person);
    }

    /// A tab that shows a saved result has nothing to run.
    pub(super) fn say_snapshot_is_read_only(&mut self) {
        self.set_status(
            StatusLevel::Info,
            crate::localization::text("shell.execute.snapshot_read_only"),
        );
    }

    /// The change waits for an answer in the review dialog.
    pub(super) fn say_review_is_open(&mut self, waits_for_ai: bool) {
        if waits_for_ai {
            self.set_status(
                StatusLevel::Busy,
                crate::localization::text("shell.execute.generating_ai_review"),
            );
        } else {
            self.set_status(
                StatusLevel::Info,
                crate::localization::text("shell.execute.confirm_mutation"),
            );
        }
    }

    pub(super) fn query_cancelled_status(&mut self, _cx: &mut Context<Self>) {
        self.set_status(
            StatusLevel::Info,
            crate::localization::text("shell.execute.query_cancelled"),
        );
    }

    pub(super) fn cancel_query_no_window(&mut self, cx: &mut Context<Self>) {
        if self.cancel_tab_query(self.active_tab, cx) {
            self.query_cancelled_status(cx);
            cx.notify();
        }
    }

    pub(super) fn cancel_tab_query(&mut self, index: usize, cx: &mut Context<Self>) -> bool {
        let notebook_stopped = self.cancel_notebook_queries(index, cx);
        #[cfg(not(target_arch = "wasm32"))]
        let lance_stopped = self
            .tabs
            .get(index)
            .and_then(|tab| tab.lance_view.clone())
            .is_some_and(|view| view.update(cx, |view, cx| view.cancel_all_operations(cx)));
        #[cfg(target_arch = "wasm32")]
        let lance_stopped = false;
        let task_id = self
            .tabs
            .get_mut(index)
            .and_then(|tab| tab.active_query_id.take());
        let multi_run = self
            .tabs
            .get_mut(index)
            .and_then(|tab| tab.active_multi_run.take());
        let proc_was_running = self
            .tabs
            .get_mut(index)
            .is_some_and(|tab| take_proc_mode_running(&mut tab.proc_mode.running));
        let manual_cancel = self
            .tabs
            .get(index)
            .is_some_and(|tab| tab.transaction_mode == crate::tabs::TransactionMode::Manual);
        let starting = self
            .tabs
            .get_mut(index)
            .map(|tab| std::mem::take(&mut tab.starting_runs))
            .unwrap_or_default();
        starting.iter().for_each(crate::tabs::StartingRun::stop);
        #[cfg(not(target_arch = "wasm32"))]
        let begin_stopped = self.stop_beginning_run(index);
        #[cfg(target_arch = "wasm32")]
        let begin_stopped = false;
        let wait_stopped = self
            .tabs
            .get_mut(index)
            .is_some_and(|tab| tab.stop_waiting_runs(|_| true));
        if wait_stopped || begin_stopped {
            let tab_id = self.tabs[index].id.clone();
            self.forget_database_rename(&tab_id);
            #[cfg(not(target_arch = "wasm32"))]
            self.mcp_write_not_sent(&tab_id, "user declined");
        }
        if task_id.is_none() && multi_run.is_none() && !proc_was_running && starting.is_empty() {
            return notebook_stopped || lance_stopped || begin_stopped || wait_stopped;
        }
        let transaction = self.tabs.get(index).and_then(|tab| tab.manual_tx.as_ref());
        let services = if let Some(tx) = transaction {
            // The tab may point elsewhere by now.
            self.services_for_profile(&tx.profile)
        } else if index == self.active_tab {
            self.active_profile
                .as_ref()
                .map(|p| self.services_for_profile(p))
                .unwrap_or_else(|| self.services.clone())
        } else if let Some(tab) = self.tabs.get(index) {
            if let Some(target) = &tab.connection_target {
                self.active_profile
                    .as_ref()
                    .filter(|p| p.id.0 == target.profile_id)
                    .map(|p| self.services_for_profile(p))
                    .unwrap_or_else(|| self.services.clone())
            } else {
                self.active_profile
                    .as_ref()
                    .map(|p| self.services_for_profile(p))
                    .unwrap_or_else(|| self.services.clone())
            }
        } else {
            self.services.clone()
        };
        if let Some(task_id) = task_id {
            cx.background_spawn(async move {
                crate::tokio_handle()
                    .spawn(async move {
                        let _ = services.queries.cancel(&task_id).await;
                    })
                    .await
                    .ok();
            })
            .detach();
        }
        if let Some(multi_run) = multi_run {
            multi_run
                .stop
                .store(true, std::sync::atomic::Ordering::SeqCst);
            let task_ids = multi_run.task_ids;
            let services = multi_run.services;
            cx.background_spawn(async move {
                crate::tokio_handle()
                    .spawn(async move {
                        let cancel_jobs: Vec<(usize, String)> = task_ids
                            .lock()
                            .unwrap()
                            .iter()
                            .enumerate()
                            .filter_map(|(i, id)| id.as_ref().map(|id| (i, id.clone())))
                            .collect();
                        for (i, id) in cancel_jobs {
                            if let Some(executor) = services.get(i) {
                                let _ = executor.queries.cancel(&id).await;
                            }
                        }
                    })
                    .await
                    .ok();
            })
            .detach();
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let tab_id = self.tabs[index].id.clone();
            self.agent_write_run_stopped(&tab_id);
        }
        if manual_cancel {
            self.note_manual_tx_cancel(index, cx);
        }
        true
    }

    /// Editor + results for this origin. Notebook cells (and mutation confirm
    /// that started from a notebook cell) use the cell pair; otherwise the
    /// tab's hidden/canonical pair. `MutationConfirm` reads `pending.mutation_review.notebook_cell`
    /// because confirm re-enters with `MutationConfirm { sql }` only.
    fn run_targets_for(
        &self,
        tab_idx: usize,
        origin: &ExecuteOrigin,
        cx: &App,
    ) -> Option<(Entity<SqlEditor>, Entity<ResultsView>)> {
        let tab = self.tabs.get(tab_idx)?;
        let cell_id = match origin {
            ExecuteOrigin::NotebookCell { cell_id, .. } => Some(cell_id.as_str()),
            ExecuteOrigin::MutationConfirm { .. } => self
                .pending
                .mutation_review
                .as_ref()
                .and_then(|r| r.notebook_cell.as_deref()),
            _ => None,
        };
        if let Some(id) = cell_id
            && let Some(nb) = &tab.notebook
            && let Some(pair) = nb.read(cx).cell_run_targets(id, &tab.editor)
        {
            return Some(pair);
        }
        Some((tab.editor.clone(), tab.results.clone()))
    }

    /// `fallback_db_type` stands in for the active connection's engine when
    /// there is none — a multi-target run needs no active connection, only
    /// the engine to substitute query parameters for.
    fn current_user_sql(
        &mut self,
        tab_idx: usize,
        origin: &ExecuteOrigin,
        fallback_db_type: Option<sqlly_lang::sqlmodel::DatabaseType>,
        cx: &mut Context<Self>,
    ) -> Option<(String, usize)> {
        let database_type = self
            .active_profile
            .as_ref()
            .map(|profile| profile.database_type)
            .or(fallback_db_type)?;
        if let ExecuteOrigin::NotebookCell { sql, .. } = origin {
            if sql.trim().is_empty() {
                return None;
            }
            return Some((sql.clone(), 0));
        }
        let editor_entity = self.tabs.get(tab_idx)?.editor.clone();
        let proc_mode_active = self
            .tabs
            .get(tab_idx)
            .is_some_and(|tab| tab.proc_mode.enabled);
        let run_current_statement = self.toolbar.run_current_statement;
        let forced_statement_offset = self.pending.run_statement_offset.take();
        let selected_batch = self.pending.run_statement_selection.take();
        let (buffer_sql, region_start, executed_span) = {
            let editor = editor_entity.read(cx);
            let dialect = editor.database_type().family();
            // A Kusto script is split into queries at blank lines, not at
            // the `;` of a SQL statement.
            let selected_batch = selected_batch.or_else(|| {
                let at = forced_statement_offset.or_else(|| {
                    let selected = editor.selection_range().is_some_and(|range| {
                        editor
                            .text()
                            .get(range)
                            .is_some_and(|text| !text.trim().is_empty())
                    });
                    (run_current_statement && !selected).then(|| editor.cursor())
                })?;
                if !editor.database_type().is_kql() || proc_mode_active {
                    return None;
                }
                let (start, end) = sqlly_intel::kql::query_range_at(editor.text(), at)?;
                Some((editor.text()[start..end].to_string(), start))
            });
            let input = BufferSqlInput {
                command_lines: editor.database_type().is_command_engine(),
                document_store: Some(editor.database_type()).filter(|db| db.is_document_store()),
                origin,
                proc_mode_active,
                selection_range: editor.selection_range(),
                buffer_text: editor.text(),
                cursor_offset: editor.cursor(),
                run_current_statement,
                forced_statement_offset,
                selected_batch: selected_batch
                    .as_ref()
                    .map(|(sql, start)| (sql.as_str(), *start)),
                dialect,
            };
            let executed_span = executed_buffer_span(&input);
            let (buffer_sql, region_start) = resolve_buffer_sql(&input);
            (buffer_sql, region_start, executed_span)
        };
        if let Some(span) = executed_span
            && let Some(tab) = self.tabs.get_mut(tab_idx)
        {
            tab.last_executed_span = Some(span);
        }
        let user_sql = sql_for_execute_origin(origin, &buffer_sql).to_string();
        if user_sql.trim().is_empty() {
            return None;
        }
        // SQLCMD commands are expanded here, on the client: the run gate and
        // the server see only the T-SQL they produce.
        let typed_run = matches!(origin, ExecuteOrigin::UserRun | ExecuteOrigin::AiRun);
        let tds = database_type.connection_kind() == sqlly_lang::sqlmodel::ConnectionKind::Tds;
        let sqlcmd_on = tds && self.tabs.get(tab_idx).is_some_and(|tab| tab.sqlcmd_mode);
        if typed_run && let Some(tab) = self.tabs.get_mut(tab_idx) {
            tab.sqlcmd_run = None;
        }
        if typed_run && sqlcmd_on && !proc_mode_active {
            let file = self.tabs.get(tab_idx).and_then(|tab| tab.file_path.clone());
            let (server, database) = self
                .active_profile
                .as_ref()
                .map(|profile| (profile.server.clone(), profile.database.clone()))
                .unwrap_or_default();
            return match crate::sqlcmd_mode::expand_for_run(
                &user_sql,
                file.as_deref(),
                &server,
                database.as_deref(),
            ) {
                Ok(run) => {
                    let expanded = run.expanded.clone();
                    if let Some(tab) = self.tabs.get_mut(tab_idx) {
                        tab.sqlcmd_run = Some(run);
                    }
                    Some((expanded, region_start))
                }
                Err(message) => {
                    self.set_status(StatusLevel::Error, message);
                    cx.notify();
                    None
                }
            };
        }
        // Sent as T-SQL these lines fail on the server, after the batches
        // before them already ran.
        if typed_run && tds && !proc_mode_active && sqlly_lang::sqlcmd::looks_like_sqlcmd(&user_sql)
        {
            self.set_status(
                StatusLevel::Error,
                crate::localization::text("shell.sqlcmd.needs_mode"),
            );
            cx.notify();
            return None;
        }
        let full_buffer = editor_entity.read(cx).text().to_string();
        let param_values = self
            .tabs
            .get(tab_idx)
            .map(|tab| tab.query_params.values())
            .unwrap_or_default();
        let region = ParamRegion {
            start: region_start,
            detect_placeholders: self.detect_query_placeholders(),
        };
        match apply_query_param_substitution(
            origin,
            proc_mode_active,
            &user_sql,
            &full_buffer,
            region,
            database_type,
            &param_values,
        ) {
            Ok(substituted) => {
                let mut history_changed = false;
                for (name, value) in &param_values {
                    // A positional `?1` / `$1` names a slot, not a meaning,
                    // so its values are not offered to other queries.
                    let positional = name.starts_with(['?', '$']);
                    if !positional
                        && !value.trim().is_empty()
                        && self.param_history.remember(name, value)
                    {
                        history_changed = true;
                    }
                }
                if history_changed {
                    self.param_history.save();
                }
                Some((substituted, region_start))
            }
            Err(crate::query_params::ParamRunError { message, focus }) => {
                if let Some(name) = focus
                    && let Some(tab) = self.tabs.get_mut(tab_idx)
                {
                    tab.query_params.pending_focus = Some(name);
                }
                self.set_status(StatusLevel::Error, message);
                cx.notify();
                None
            }
        }
    }
    /// The tab's whole buffer with its parameters filled in, for surfaces
    /// that send the buffer as one script (Explain, query plans). A missing
    /// or invalid value is reported and focused the way Run reports it.
    pub(super) fn buffer_sql_with_params(
        &mut self,
        tab_idx: usize,
        db_type: sqlly_core::DatabaseType,
        cx: &mut Context<Self>,
    ) -> Option<String> {
        let tab = self.tabs.get(tab_idx)?;
        let (target_sql, buffer, region_start) = {
            let editor = tab.editor.read(cx);
            let full = editor.text().to_string();
            if let Some(range) = editor.selection_range()
                && !range.is_empty()
                && range.end <= full.len()
                && !full[range.clone()].trim().is_empty()
            {
                (full[range.clone()].to_string(), full, range.start)
            } else {
                (full.clone(), full, 0)
            }
        };
        // SQLCMD mode: the plan is for the T-SQL the script expands to.
        if tab.sqlcmd_mode && db_type.connection_kind() == sqlly_lang::sqlmodel::ConnectionKind::Tds
        {
            let file = tab.file_path.clone();
            let (server, database) = self
                .active_profile
                .as_ref()
                .map(|profile| (profile.server.clone(), profile.database.clone()))
                .unwrap_or_default();
            return match crate::sqlcmd_mode::expand_for_run(
                &target_sql,
                file.as_deref(),
                &server,
                database.as_deref(),
            ) {
                Ok(run) => Some(run.expanded),
                Err(message) => {
                    self.set_status(StatusLevel::Error, message);
                    cx.notify();
                    None
                }
            };
        }
        let values = tab.query_params.values();
        let region = ParamRegion {
            start: region_start,
            detect_placeholders: self.detect_query_placeholders(),
        };
        match apply_query_param_substitution(
            &ExecuteOrigin::UserRun,
            tab.proc_mode.enabled,
            &target_sql,
            &buffer,
            region,
            db_type,
            &values,
        ) {
            Ok(sql) => Some(sql),
            Err(crate::query_params::ParamRunError { message, focus }) => {
                if let Some(tab) = self.tabs.get_mut(tab_idx) {
                    tab.query_params.pending_focus = focus;
                }
                self.set_status(StatusLevel::Error, message);
                cx.notify();
                None
            }
        }
    }

    pub(super) fn execute_query(&mut self, tab_idx: usize, cx: &mut Context<Self>) {
        self.execute_query_with_origin(tab_idx, ExecuteOrigin::UserRun, cx);
    }

    pub(super) fn execute_query_keep_results(&mut self, tab_idx: usize, cx: &mut Context<Self>) {
        if let Some(tab) = self.tabs.get(tab_idx) {
            tab.results
                .update(cx, |results, _cx| results.keep_results_on_next_run());
        }
        self.execute_query(tab_idx, cx);
    }

    /// Runs `origin` and returns the error it put in the status line, never
    /// one that was there before.
    pub(super) fn execute_or_refusal(
        &mut self,
        tab_idx: usize,
        origin: ExecuteOrigin,
        cx: &mut Context<Self>,
    ) -> Option<String> {
        self.refusal_of(|app| app.execute_query_with_origin(tab_idx, origin, cx))
    }

    /// The rules that `profile` takes from its client, project and environment,
    /// and the unlocks that are active. Whatever is sent for the user needs
    /// them, since the drivers go by the profile alone.
    pub(super) fn apply_effective_rules(&self, profile: &mut ConnectionProfile) {
        let unlock = self.production_unlock(profile).copied();
        self.apply_rules_with(profile, unlock.as_ref());
    }

    /// The same with this unlock for production, or none.
    fn apply_rules_with(
        &self,
        profile: &mut ConnectionProfile,
        production_unlock: Option<&sqlly_intel::query::safety::WriteUnlock>,
    ) {
        let now = sqlly_intel::query::safety::Instant::now();
        // Its own, whatever connection is active by now.
        let read_only_unlock = self.read_only_unlocks.get(&profile.id.0.to_string());
        crate::mutation_review::apply_read_only_unlock(profile, read_only_unlock, now);
        crate::mutation_review::apply_inherited_execution_policy(
            profile,
            ConnectionStore::global(),
            production_unlock,
            now,
        );
    }

    /// What opens production for a run. A change from an MCP client runs on
    /// its own approval, not on what the person unlocked for themselves.
    fn unlock_for_run(
        &self,
        tab_id: &str,
        sql: &str,
        profile: &ConnectionProfile,
        from_mcp: bool,
    ) -> Option<sqlly_intel::query::safety::WriteUnlock> {
        let own = self.mcp_write_unlock(tab_id, sql, profile);
        if from_mcp {
            return own;
        }
        own.or_else(|| self.production_unlock(profile).copied())
    }

    /// The profile to send `sql` with outside of a run, or why it is not to be
    /// sent.
    pub(super) fn profile_to_send(
        &self,
        tab_idx: Option<usize>,
        mut profile: ConnectionProfile,
        sql: &str,
        cx: &App,
    ) -> Result<ConnectionProfile, NotSent> {
        let tab = tab_idx.and_then(|at| self.tabs.get(at));
        let tenant = tab.and_then(|tab| {
            crate::tenant_scoping::execute_block_for_fail_closed(
                &profile,
                tab.editor.read(cx).validation_diagnostics(),
            )
        });
        let decision = run_gate_decision(
            sql,
            &ExecuteOrigin::UserRun,
            tab.map_or("", |tab| tab.id.as_str()),
            self.pending.mutation_review.as_ref(),
            Some(&profile),
            tenant.as_deref(),
            ConnectionStore::global(),
            self.production_unlock(&profile),
            sqlly_intel::query::safety::Instant::now(),
        );
        self.apply_effective_rules(&mut profile);
        let read = sqlly_intel::query::safety::classify_select_only_for(profile.database_type, sql);
        let refuses = profile.selects_only() && !read.select_only;
        match decision {
            // A change is asked about first, but would then be refused.
            RunGateDecision::Proceed | RunGateDecision::ConfirmMutation { .. } if refuses => {
                Err(NotSent::OnlyReads)
            }
            RunGateDecision::Proceed => Ok(profile),
            _ => Err(NotSent::Gate(decision)),
        }
    }

    pub(super) fn execute_query_with_origin(
        &mut self,
        tab_idx: usize,
        origin: ExecuteOrigin,
        cx: &mut Context<Self>,
    ) {
        if self.tabs.get(tab_idx).is_some_and(|tab| tab.is_lance()) {
            self.pending.run_statement_offset = None;
            self.set_status(
                StatusLevel::Info,
                crate::engine_form::lance_read_only_breadcrumb(),
            );
            cx.notify();
            return;
        }
        // Tool tabs (DDL view, Security Simulator, Fabric Studio, the SQL to
        // KQL translator, Extent X-ray) have no SQL to run here: Run and
        // Ctrl+Enter do nothing there.
        if self.tabs.get(tab_idx).is_some_and(|tab| tab.is_tool_tab()) {
            self.pending.run_statement_offset = None;
            return;
        }
        if self.tabs.get(tab_idx).is_some_and(|tab| tab.snapshot_only) {
            self.pending.run_statement_offset = None;
            self.say_snapshot_is_read_only();
            cx.notify();
            return;
        }
        // Translated KQL never goes to a connection that does not speak it.
        // One with its own connection does not go to the window's anyway.
        if self.other_connection(tab_idx, cx).is_none()
            && self.refuse_kql_tab_on_foreign_connection(tab_idx, cx)
        {
            return;
        }
        // A timer set on another engine must not start billed runs after the
        // connection changes to a warehouse.
        if matches!(origin, ExecuteOrigin::AutoRefresh { .. })
            && self.refuse_warehouse_auto_refresh(tab_idx, cx)
        {
            return;
        }
        // Dismiss any open completion popup and re-resolve natural-language
        // dates ("yesterday") against today before reading the text.
        if let Some(tab) = self.tabs.get(tab_idx) {
            let editor = tab.editor.clone();
            editor.update(cx, |ed, cx| {
                ed.close_completions(cx);
                ed.refresh_dates_before_run(cx);
            });
        }
        // Check for a pending resume connection confirmation. Mirrors Swift
        // `executeQuery()` (line 3029): only prompt when the app is
        // *disconnected* (no active profile). If already connected, skip the
        // prompt and proceed with the current connection. A tab whose
        // connection was deleted waits for the person to choose one.
        if self.pending.resume_confirmation.is_none()
            && !self.connection_is_gone(tab_idx, cx)
            && let Some(tab) = self.tabs.get(tab_idx)
            && tab.has_pending_resume_confirmation
            && let Some(ref pending_conn) = tab.pending_resume_connection
        {
            if self.active_profile.is_none() {
                // Disconnected — prompt or auto-switch.
                if tab.suppress_resume_connection_confirmation {
                    self.activate_remembered_connection(tab_idx, cx);
                } else {
                    self.pending.resume_confirmation = Some(PendingResumeConnectionConfirmation {
                        tab_idx,
                        server: pending_conn.server.clone(),
                        database: pending_conn.database.clone(),
                    });
                    self.set_status(
                        StatusLevel::Info,
                        crate::localization::format(
                            "shell.execute.resume_switch_prompt",
                            &[
                                ("server", &pending_conn.server),
                                (
                                    "database",
                                    &pending_conn.database.clone().unwrap_or_else(|| {
                                        crate::localization::text(
                                            "shell.execute.resume_switch_default_database",
                                        )
                                    }),
                                ),
                            ],
                        ),
                    );
                    cx.notify();
                    return;
                }
            } else {
                // Already connected — clear the pending flag.
                if let Some(tab) = self.tabs.get_mut(tab_idx) {
                    tab.has_pending_resume_confirmation = false;
                }
            }
        }

        if self.keeps_run_from_other_connection(tab_idx, &origin, cx) {
            return;
        }
        // Its own connection, opened just now, may not speak KQL either.
        if self.refuse_kql_tab_on_foreign_connection(tab_idx, cx) {
            return;
        }

        // A notebook cell runs on its own target (another profile, or the
        // tab's with the database's read-only mode); everything else on the
        // active connection.
        let notebook_target = match &origin {
            ExecuteOrigin::NotebookCell { target, .. } => Some(target.clone()),
            ExecuteOrigin::MutationConfirm { .. } => self
                .pending
                .mutation_review
                .as_ref()
                .and_then(|r| r.notebook_target.clone()),
            _ => None,
        };
        let mut profile = match &notebook_target {
            Some(target) => match self.notebook_cell_profile(tab_idx, target, cx) {
                Ok(profile) => profile,
                Err(message) => {
                    self.set_status(StatusLevel::Error, message);
                    cx.notify();
                    return;
                }
            },
            None => match self.active_profile.clone() {
                Some(p) => p,
                None => {
                    self.pending.run_statement_offset = None;
                    self.set_status(
                        StatusLevel::Error,
                        crate::localization::text("shell.execute.no_active_connection"),
                    );
                    cx.notify();
                    return;
                }
            },
        };
        let ai_sql = matches!(origin, ExecuteOrigin::AiRun);
        if ai_sql {
            // It may have waited for a sign-in since the click.
            let tab_id = self.tabs[tab_idx].id.clone();
            if self.ai_sql_goes_elsewhere(&tab_id, &profile, cx) {
                self.pending.run_statement_offset = None;
                return;
            }
        }
        if matches!(origin, ExecuteOrigin::AgentRead) {
            profile.block_all_but_select = true;
            profile.enforce_read_only = true;
        }
        let notebook_read_only = notebook_target.as_ref().is_some_and(|t| t.read_only);

        let Some((editor_entity, results_entity)) = self.run_targets_for(tab_idx, &origin, cx)
        else {
            self.pending.run_statement_offset = None;
            return;
        };

        // Auto format (query-toolbar "Fmt" toggle): format the buffer right
        // before running, through the same command Format Active Query uses —
        // one undo step, so ⌘Z restores the pre-format text. Skipped while a
        // selection is active: rewriting the buffer would invalidate the
        // selection offsets that pick what runs. Also skipped on the mutation-
        // confirm path — the snapshotted SQL must not be replaced — and for a
        // database rename, which is SQLly's own text.
        if self.toolbar.auto_format
            && !self.is_database_rename(tab_idx)
            && matches!(origin, ExecuteOrigin::UserRun)
            && self.pending.mutation_review.is_none()
            && self.pending.run_statement_offset.is_none()
            && self.pending.run_statement_selection.is_none()
            && !editor_entity.read(cx).has_selection()
            && !editor_entity.read(cx).database_type().is_command_engine()
            && !editor_entity.read(cx).database_type().is_document_store()
        {
            editor_entity.update(cx, |ed, cx| ed.format_sql_buffer_before_run(cx));
        }

        let proc_mode_active = self
            .tabs
            .get(tab_idx)
            .is_some_and(|tab| tab.proc_mode.enabled);
        let Some((user_sql, region_start)) =
            self.current_user_sql(tab_idx, &origin, Some(profile.database_type), cx)
        else {
            return;
        };
        // SUBSCRIBE / PSUBSCRIBE / SSUBSCRIBE / MONITOR would hold a query
        // tab's connection forever, so the engine refuses them. A run the
        // user started offers the live tool built for it instead, and
        // nothing in the script runs.
        #[cfg(not(target_arch = "wasm32"))]
        if matches!(origin, ExecuteOrigin::UserRun)
            && notebook_target.is_none()
            && profile.database_type.is_command_engine()
            && let Some(redirect) = crate::redis_live_redirect::live_tool_redirect(&user_sql)
        {
            self.offer_redis_live_tool(redirect, cx);
            return;
        }
        // A read-only Fabric item: nothing in the script is sent.
        let lines_before = editor_entity
            .read(cx)
            .text()
            .get(..region_start)
            .map_or(0, |before| before.matches('\n').count());
        if self.refuse_fabric_write(&profile, &user_sql, lines_before, cx) {
            return;
        }
        if matches!(origin, ExecuteOrigin::AutoRefresh { .. })
            && self.refuse_external_ai_refresh(tab_idx, &profile, &user_sql, cx)
        {
            return;
        }
        #[cfg(not(target_arch = "wasm32"))]
        if matches!(origin, ExecuteOrigin::AutoRefresh { .. })
            && self.refuse_paid_model_refresh(tab_idx, &profile, &user_sql, cx)
        {
            return;
        }
        // A warehouse run is checked against the connection's spend caps.
        #[cfg(not(target_arch = "wasm32"))]
        if self.hold_for_spend(tab_idx, &profile, &user_sql, region_start, &origin, cx) {
            return;
        }
        // A query billed by the gigabytes it scans is asked about first.
        #[cfg(not(target_arch = "wasm32"))]
        if matches!(origin, ExecuteOrigin::UserRun)
            && notebook_target.is_none()
            && self.hold_for_scan_cost(tab_idx, &profile, &user_sql, region_start, cx)
        {
            return;
        }
        // A new Kusto run drops the previous run's error underline and fixes.
        if profile.database_type.is_kql() {
            editor_entity.update(cx, |e, cx| e.clear_kql_run_error(cx));
        }
        let run_region = crate::execution_error::RunRegion {
            start: region_start,
            revision: editor_entity.read(cx).content_revision(),
        };
        let run_sql_for_locate = user_sql.clone();
        // Procedure mode with a parseable header switches Run to the deploy +
        // invoke sequence. A header that no longer parses (or a buffer that
        // stopped being a procedure script) falls back to running the script
        // verbatim — the script may be intentionally partial.
        let proc_header = if proc_mode_active {
            let proc_dialect = self.active_proc_dialect();
            if let Some(tab) = self.tabs.get_mut(tab_idx) {
                tab.proc_mode
                    .refresh_from_script_for(&user_sql, proc_dialect);
            }
            self.tabs
                .get(tab_idx)
                .and_then(|tab| tab.proc_mode.parsed.clone())
                .and_then(|parsed| parsed.ok())
        } else {
            None
        };

        let tenant_execute_block = crate::tenant_scoping::execute_block_for_fail_closed(
            &profile,
            editor_entity.read(cx).validation_diagnostics(),
        );

        let store = ConnectionStore::global();
        let tab_id = self.tabs[tab_idx].id.clone();
        let review = self.pending.mutation_review.as_ref();
        let agents = match &origin {
            ExecuteOrigin::AgentGrant { .. } => true,
            ExecuteOrigin::MutationConfirm { .. } => {
                review.is_some_and(|review| review.agents && review.tab_id == tab_id)
            }
            _ => false,
        };
        #[cfg(not(target_arch = "wasm32"))]
        let from_mcp = matches!(origin, ExecuteOrigin::AgentRead)
            || agents && self.tab_has_mcp_change(&tab_id);
        #[cfg(target_arch = "wasm32")]
        let from_mcp = false;
        match run_gate_decision(
            &user_sql,
            &origin,
            &tab_id,
            self.pending.mutation_review.as_ref(),
            Some(&profile),
            tenant_execute_block.as_deref(),
            store,
            self.unlock_for_run(&tab_id, &user_sql, &profile, from_mcp)
                .as_ref(),
            sqlly_intel::query::safety::Instant::now(),
        ) {
            RunGateDecision::ConfirmMutation {
                bottom_line,
                has_unbounded,
                ai_review_required,
                production,
                redis_wholesale,
            } => {
                // A question of the person's own in the tab of an agent's change.
                #[cfg(not(target_arch = "wasm32"))]
                self.agent_write_to_send(
                    &tab_id,
                    matches!(origin, ExecuteOrigin::AgentGrant { .. }),
                );
                self.mutation_review_generation += 1;
                let generation = self.mutation_review_generation;
                // A notebook cell's review names the connection it writes to.
                let bottom_line = if notebook_target.is_some() {
                    crate::localization::format(
                        "notebook.shell.safety.review_target",
                        &[
                            ("connection_name", profile.name.as_str()),
                            (
                                "environment",
                                &crate::localization::text(
                                    crate::notebook::connection::environment_label_key(
                                        profile.environment,
                                    ),
                                ),
                            ),
                            ("bottom_line", bottom_line.as_str()),
                        ],
                    )
                } else {
                    bottom_line
                };
                self.pending.mutation_review = Some(PendingMutationReview {
                    sql: user_sql.clone(),
                    tab_id: self.tabs[tab_idx].id.clone(),
                    bottom_line,
                    has_unbounded,
                    ai_review_required,
                    production,
                    ai_explanation: None,
                    ai_generation: generation,
                    agents: matches!(origin, ExecuteOrigin::AgentGrant { .. }),
                    notebook_cell: match &origin {
                        ExecuteOrigin::NotebookCell { cell_id, .. } => Some(cell_id.clone()),
                        _ => None,
                    },
                    notebook_target: notebook_target.clone(),
                    run_on: Some(super::own_connection::AskedFor::of(&profile)),
                    places: vec![super::own_connection::place_on(&profile)],
                    debugger: false,
                    multi_targets: None,
                    redis_wholesale,
                    skip_flush: false,
                    profile_id: redis_wholesale.then_some(profile.id.0),
                });
                self.say_review_is_open(ai_review_required);
                if ai_review_required {
                    self.spawn_ai_mutation_review(user_sql.clone(), generation, cx);
                }
                cx.notify();
                return;
            }
            RunGateDecision::BlockTenant { message } => {
                self.set_status(StatusLevel::Error, message);
                cx.notify();
                return;
            }
            RunGateDecision::BlockProductionReadOnly { message } => {
                self.note_refused_write(&profile, &user_sql, cx);
                #[cfg(not(target_arch = "wasm32"))]
                let message = if from_mcp {
                    self.mcp_write_not_sent(
                        &tab_id,
                        super::mcp_proposals::PRODUCTION_NEEDS_FULL_ACCESS,
                    );
                    crate::localization::text("shell.mcp.production_needs_full_access")
                } else {
                    message
                };
                self.set_status(StatusLevel::Error, message);
                cx.notify();
                return;
            }
            RunGateDecision::BlockedPendingReview => {
                self.set_status(
                    StatusLevel::Info,
                    crate::localization::text("shell.execute.review_pending"),
                );
                cx.notify();
                return;
            }
            RunGateDecision::BlockAutoRefresh => {
                if let Some(tab) = self.tabs.get_mut(tab_idx) {
                    tab.auto_refresh_secs = None;
                }
                self.set_status(
                    StatusLevel::Info,
                    crate::localization::text("shell.execute.auto_refresh_disabled_not_select"),
                );
                cx.notify();
                return;
            }
            RunGateDecision::Proceed => {}
        }

        // An agent's change runs only with its approval, which belongs to this
        // tab. Without one there is nothing that allows it.
        let mut approved_for = None;
        if agents {
            match self.take_agent_write_grant(&tab_id, &user_sql, &profile) {
                Ok(grant) => approved_for = Some(grant),
                Err(why) => {
                    self.refuse_agent_write(&tab_id, &why);
                    cx.notify();
                    return;
                }
            }
        }

        // "Include statistics": applied only after the run gate so SELECT-only
        // and mutation confirmation see the user's SQL. SQL Server and
        // MySQL/MariaDB wrap the run in session-counter snapshots whose
        // sentinel result sets the event filter peels back out.
        let (sql, stats_dialect) = apply_include_statistics(
            &user_sql,
            profile.database_type.connection_kind(),
            self.toolbar.include_statistics,
            proc_mode_active,
        );

        if let Some(ref profile) = self.active_profile {
            self.log.log_verbose(
                "query",
                &crate::localization::format(
                    "shell.execute.log_executing",
                    &[
                        ("count", &sql.len().to_string()),
                        ("server", &profile.server),
                        (
                            "database",
                            &profile.database.clone().unwrap_or_else(|| {
                                crate::localization::text("shell.execute.log_default_database")
                            }),
                        ),
                    ],
                ),
            );
        }

        self.keep_database_rename_for(&tab_id, &user_sql, profile.id.0);

        // All-time tally shown by the free-tier pay dialog. Sits with the
        // history log: per-run bookkeeping written once the run has cleared
        // every gate above (connection, empty buffer, mutation review).
        crate::license::increment_query_count();
        self.maybe_show_nag_after_query(cx);
        if origin.reveals_results() {
            self.show_results();
        }

        // Ensure the Azure SQL token is fresh (re-minting if the previous one
        // has expired) before running the query. On a live session with a
        // valid cached token this runs synchronously; for non-Entra
        // connections it is an immediate pass-through.
        // Consume the one-shot rollback-wrap bypass here, at the last gate
        // before dispatch, so a mutation-review round-trip (which re-enters
        // execute_query) does not drop it. The active profile is left
        // untouched — only the profile handed to this run drops the wrap.
        let bypass_rollback = std::mem::take(&mut self.execute_rollback_bypass_once);
        let confirmed = matches!(origin, ExecuteOrigin::MutationConfirm { .. });
        #[cfg(not(target_arch = "wasm32"))]
        let approved = confirmed || matches!(origin, ExecuteOrigin::AgentGrant { .. });
        let by_person =
            confirmed || matches!(origin, ExecuteOrigin::UserRun | ExecuteOrigin::AiRun);
        let history_provenance = match origin {
            ExecuteOrigin::AiRun | ExecuteOrigin::AgentRead => {
                crate::query_history::HistoryProvenance::Ai
            }
            _ => crate::query_history::HistoryProvenance::Manual,
        };
        let tab_id = self.tabs[tab_idx].id.clone();
        let question_tab = tab_id.clone();
        let results = results_entity.clone();
        #[cfg(not(target_arch = "wasm32"))]
        let proposal = self.agent_write_to_send(&tab_id, approved);
        #[allow(unused_mut)]
        let mut held = self.hold_run(tab_idx, &results, profile.id.0, cx);
        #[cfg(not(target_arch = "wasm32"))]
        {
            held.proposal = proposal;
        }
        held.approved_for = approved_for;
        let saved_as = super::own_connection::SavedAs::now(profile.id.0);
        // What the person runs is for the connection the tab has now.
        let chosen = self
            .connection_choice(tab_idx)
            .filter(|_| by_person && !agents && notebook_target.is_none());
        let then = move |app: &mut Self, mut profile: ConnectionProfile, cx: &mut Context<Self>| {
            // The token mint may have gone async (Entra browser/device-code,
            // cloud IAM), and a stopped warehouse asks first: re-resolve the
            // tab by its stable id so a close or reorder during the
            // round-trip cannot retarget another tab.
            let Some(tab_idx) = app.tab_index_by_id(&tab_id) else {
                app.set_status(
                    StatusLevel::Info,
                    crate::localization::text("shell.execute.tab_closed_before_token"),
                );
                cx.notify();
                return;
            };
            if app.settings_are_old(&profile, saved_as.as_ref(), cx) {
                #[cfg(not(target_arch = "wasm32"))]
                app.mcp_write_not_sent(&tab_id, super::mcp_proposals::SETTINGS_CHANGED);
                return;
            }
            if chosen.is_some() && app.connection_choice(tab_idx) != chosen {
                app.say_connection_changed(cx);
                return;
            }
            if ai_sql && app.ai_sql_goes_elsewhere(&tab_id, &profile, cx) {
                return;
            }
            // Keep the active profile's token fresh for later reads
            // (completion refresh, database switch) — but only if the user
            // hasn't switched connections during an async re-mint.
            if let Some(active) = app.active_profile.as_mut()
                && active.id == profile.id
            {
                keep_sign_in(active, &profile);
            }
            if bypass_rollback && profile.auto_wrap_rollback {
                profile.auto_wrap_rollback = false;
                app.set_status(
                    StatusLevel::Info,
                    crate::localization::text("shell.execute.rollback_bypassed"),
                );
            }
            let unlock = app.unlock_for_run(&tab_id, &run_sql_for_locate, &profile, from_mcp);
            if app
                .mcp_write_unlock(&tab_id, &run_sql_for_locate, &profile)
                .is_some()
            {
                app.mcp_production_write = None;
            }
            app.apply_rules_with(&mut profile, unlock.as_ref());
            app.toolbar.apply_to_run_profile(&mut profile);
            if notebook_read_only {
                crate::notebook::connection::apply_read_only(&mut profile);
            }
            let is_manual = app
                .tabs
                .get(tab_idx)
                .is_some_and(|t| t.transaction_mode == crate::tabs::TransactionMode::Manual);
            if is_manual && proc_header.is_some() {
                app.set_status(
                    StatusLevel::Error,
                    crate::localization::text("shell.transactions.procedure_outside"),
                );
                cx.notify();
                return;
            }
            if is_manual {
                if let Some(reason) = app.manual_mode_availability(tab_idx).reason() {
                    app.set_status(StatusLevel::Error, reason);
                    cx.notify();
                    return;
                }
                // The database's own read-only mode wraps a run in a transaction
                // that is rolled back, and the tab's changes would go with it.
                if profile.enforces_read_only() {
                    let refusal = super::transactions::read_only_run(notebook_read_only);
                    app.set_status(StatusLevel::Error, refusal);
                    cx.notify();
                    return;
                }
                profile.auto_wrap_rollback = false;
                app.run_with_manual_transaction_if_needed(
                    tab_idx,
                    profile,
                    &results_entity.clone(),
                    by_person,
                    cx,
                    move |app, profile, cx| {
                        app.spawn_query_execution(
                            tab_idx,
                            sql,
                            profile,
                            results_entity,
                            stats_dialect,
                            history_provenance,
                            run_sql_for_locate,
                            run_region,
                            cx,
                        );
                    },
                );
                return;
            }
            if let Some(header) = proc_header {
                app.execute_proc_query(tab_idx, sql, header, profile, results_entity, cx);
            } else {
                app.spawn_query_execution(
                    tab_idx,
                    sql,
                    profile,
                    results_entity,
                    stats_dialect,
                    history_provenance,
                    run_sql_for_locate,
                    run_region,
                    cx,
                );
            }
        };
        // Policy and write unlocks are read inside `then`, after any answer:
        // an unlock that ends while the question is open no longer counts.
        let sent_sql = user_sql.clone();
        self.with_entra_sql_token(profile, cx, move |app, profile, cx| {
            app.with_running_warehouse(profile, question_tab, cx, move |app, profile, cx| {
                held.sends = Some((sent_sql, profile.clone()));
                app.go_on(held, cx, move |app, cx| then(app, profile, cx));
            });
        });
        self.note_waiting_run(tab_idx, &results, confirmed);
    }

    #[allow(clippy::too_many_arguments)]
    fn underline_execution_error(
        &mut self,
        tab_idx: usize,
        run_sql: &str,
        region: crate::execution_error::RunRegion,
        db_type: sqlly_core::DatabaseType,
        auto_wrap_rollback: bool,
        message: &str,
        cx: &mut Context<Self>,
    ) -> bool {
        if db_type.is_kql() {
            return self.underline_kql_error(tab_idx, run_sql, region, message, cx);
        }
        let location = if db_type.is_dax() {
            sqlly_lang::dax::error_span(message, run_sql).map(|(start, end)| {
                crate::execution_error::ErrorLocation {
                    start,
                    end,
                    line: run_sql_line(run_sql, start),
                }
            })
        } else {
            crate::execution_error::locate(&crate::execution_error::LocateInput {
                db_type,
                auto_wrap_rollback,
                run_sql,
                message,
            })
        };
        let Some(location) = location else {
            return false;
        };
        let Some(tab) = self.tabs.get(tab_idx) else {
            return false;
        };
        // A SQLCMD run's offsets are in the expanded text.
        let location = match tab
            .sqlcmd_run
            .as_ref()
            .filter(|run| run.expanded == run_sql)
        {
            Some(run) => match run.source_span(location.start, location.end) {
                Some((start, end)) => crate::execution_error::ErrorLocation {
                    start,
                    end,
                    line: run_sql_line(&run.source, start),
                },
                None => return false,
            },
            None => location,
        };
        let editor = tab.editor.clone();
        let results = tab.results.clone();
        if editor.read(cx).content_revision() != region.revision {
            return false;
        }
        let text = editor.read(cx).text().to_string();
        let start = region.start.saturating_add(location.start);
        let end = region.start.saturating_add(location.end);
        if start > text.len() {
            return false;
        }
        let clamped_start = start.min(text.len());
        let clamped_end = end.min(text.len()).max(clamped_start);
        let line = text[..clamped_start].matches('\n').count();
        let diagnostic = crate::editor::ValidationDiagnostic {
            severity: crate::editor::DiagnosticSeverity::Error,
            source: crate::editor::DiagnosticSource::Execution,
            message: message.lines().next().unwrap_or(message).to_string(),
            line,
            identifier: None,
            start_byte: clamped_start,
            end_byte: clamped_end,
            explainer: None,
            fix: None,
        };
        editor.update(cx, |e, cx| e.set_execution_error(diagnostic, cx));
        results.update(cx, |r, cx| {
            r.set_execution_error_offset(Some(clamped_start), cx)
        });
        true
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn spawn_query_execution(
        &mut self,
        tab_idx: usize,
        sql: String,
        profile: ConnectionProfile,
        results_entity: Entity<ResultsView>,
        stats_dialect: Option<crate::session_stats::StatsDialect>,
        history_provenance: crate::query_history::HistoryProvenance,
        run_sql: String,
        run_region: crate::execution_error::RunRegion,
        cx: &mut Context<Self>,
    ) {
        // `sql` may carry the counters of Include Statistics around it.
        self.note_manual_tx_run(tab_idx, &run_sql);
        let history_sql = self
            .notebook_history_redactions
            .remove(&run_sql)
            .unwrap_or_else(|| sql.clone());
        // The connection this run executes against — used to guard a late
        // `DatabaseChanged` from retargeting the db picker after the user has
        // already switched to a different connection.
        let run_profile_id = profile.id;
        let tab_id = self
            .tabs
            .get(tab_idx)
            .map(|tab| tab.id.clone())
            .unwrap_or_default();
        #[cfg(not(target_arch = "wasm32"))]
        self.agent_write_run_starts(&tab_id);
        // The run stamp ties every event this pump forwards to THIS run: if
        // the user re-runs while this query is still draining, the stale
        // pump's events (Rows, SpillWindow, SpillManifest, ...) are dropped
        // by `handle_event_for_run` instead of landing in the new run's view.
        let services = self.services_for_profile(&profile);
        let row_edit_block = self.row_edit_connection_block();
        let formula_variables = self
            .tabs
            .get(tab_idx)
            .map(|tab| {
                crate::computed_columns::formula_variables(
                    tab.editor.read(cx).text(),
                    &tab.query_params.values(),
                )
            })
            .unwrap_or_default();
        let source_fabric = self
            .fabric_connection_for(&profile)
            .map(|f| f.context.surface);
        // The loaded schema describes the active connection only.
        let source_model = (self.active_profile.as_ref().map(Self::datamodel_key)
            == Some(Self::datamodel_key(&profile)))
        .then(|| self.completion_snapshot.clone());
        let run = results_entity.update(cx, |r, cx| {
            r.set_formula_variables(formula_variables);
            r.set_query_sql(&sql, cx);
            r.note_session_names(&profile, &sql);
            r.set_row_edit_connection_block(row_edit_block);
            r.set_source_db_type(profile.database_type);
            r.set_source_schema(source_model, source_fabric);
            r.set_layout_scope(Some(crate::column_layout::LayoutScope::from_profile(
                &profile,
            )));
            r.set_fk_label_context(Some(profile.clone()), Some(services));
            r.set_masking_sources([&profile]);
            r.start_query(cx);
            r.run_generation()
        });
        self.database_rename_begins(tab_idx, run);
        self.show_restrictions(&profile, &results_entity, cx);
        let profile_for_pump = profile.clone();
        // Seal a Run version off the UI thread so dispatch never blocks on
        // disk I/O or atomic-rename fsyncs. The version id is parked on the tab
        // (or attached immediately if the query already completed while the
        // background seal was in flight).
        #[cfg(not(target_arch = "wasm32"))]
        {
            if let Some(tab) = self.tabs.get_mut(tab_idx) {
                tab.pending_run_version_id = None;
            }
            if self.query_history_prefs.enabled
                && let Some(tab) = self.tabs.get(tab_idx)
            {
                let history_tab_id = Self::history_tab_id(&self.history_session_id, tab);
                let key = crate::query_version_history::VersionStore::store_key(
                    &history_tab_id,
                    tab.file_path.as_deref(),
                );
                let dir = crate::query_version_history::VersionStore::base_dir().join(&key);
                let caps = self.query_history_prefs.caps();
                let seal_sql = history_sql.clone();
                let now = chrono::Utc::now().timestamp_millis();
                let seal_tab_id = tab_id.clone();
                let seal_results = results_entity.clone();
                cx.spawn(async move |this, cx| {
                    let result = cx
                        .background_executor()
                        .spawn(async move {
                            let mut store =
                                crate::query_version_history::VersionStore::open(dir, caps).ok()?;
                            let sealed = match store.seal(
                                crate::query_version_history::VersionKind::Run,
                                &seal_sql,
                                now,
                            ) {
                                Ok(crate::query_version_history::SealOutcome::Sealed(id)) => {
                                    Some(id)
                                }
                                _ => None,
                            };
                            Some((store, sealed))
                        })
                        .await;
                    if let Some((store, sealed)) = result {
                        let _ = this.update(cx, |this, cx| {
                            this.history_stores.insert(key, store);
                            let Some(tab_idx) = this.tab_index_by_id(&seal_tab_id) else {
                                return;
                            };
                            if seal_results.read(cx).run_generation() == run
                                && let Some(version_id) = sealed
                            {
                                if seal_results.read(cx).current_run_facts().succeeded {
                                    if this.query_history_prefs.enabled
                                        && this.query_history_prefs.store_results
                                        && let Some(done) = seal_results.read(cx).completed_run(cx)
                                    {
                                        this.attach_run_results_snapshot(
                                            tab_idx, version_id, &done, cx,
                                        );
                                    }
                                } else if let Some(tab) = this.tabs.get_mut(tab_idx) {
                                    tab.pending_run_version_id = Some(version_id);
                                }
                            }
                            this.refresh_history_panel(tab_idx, cx);
                        });
                    }
                })
                .detach();
            }
        }
        if let Some(tab) = self.tabs.get_mut(tab_idx) {
            tab.last_run_sql = Some(sql.clone());
        }
        self.set_status(
            StatusLevel::Busy,
            crate::localization::text("shell.execute.query_running"),
        );
        // Only this tab's review is answered by this run starting; a query
        // starting in another tab (a background notebook, auto-refresh)
        // leaves that review open.
        if self
            .pending
            .mutation_review
            .as_ref()
            .is_some_and(|review| review.tab_id == tab_id)
        {
            self.pending.mutation_review = None;
        }

        // A notebook cell runs into its own results view, side by side with
        // the notebook's other cells: its query id is kept per cell, and only
        // the cell's own earlier run is superseded.
        let notebook_cell = self
            .tabs
            .get(tab_idx)
            .and_then(|t| t.notebook.clone())
            .and_then(|nb| {
                let id = nb.read(cx).cell_for_results(&results_entity)?;
                Some((nb, id))
            });
        let starting = crate::tabs::StartingRun {
            results: results_entity.entity_id(),
            run,
            stop: Default::default(),
        };
        let stop_when_started = starting.stop.clone();
        if let Some(tab) = self.tabs.get_mut(tab_idx) {
            tab.starting_runs.retain(|earlier| {
                let replaced = earlier.results == starting.results;
                if replaced {
                    earlier.stop();
                }
                !replaced
            });
            tab.starting_runs.push(starting);
        }
        #[cfg(not(target_arch = "wasm32"))]
        self.refresh_manual_tx(tab_idx, false, cx);
        let prior_query = match &notebook_cell {
            Some((nb, _)) => nb.read(cx).cell_query(results_entity.entity_id()),
            None => self
                .tabs
                .get_mut(tab_idx)
                .and_then(|t| t.active_query_id.take()),
        };
        let row_limit = super::production_rules::RowLimit::of(
            &profile,
            &history_sql,
            self.tabs
                .get(tab_idx)
                .is_some_and(|t| t.transaction_mode == crate::tabs::TransactionMode::Manual),
        );
        let caps = row_limit.capper(
            notebook_cell
                .as_ref()
                .map(|(nb, id)| nb.read(cx).run_caps(id)),
        );
        let statement = super::production_rules::Statement::new(&profile, &history_sql);
        let started = statement.clone();
        let cap_services = self.services_for_profile(&profile);

        // A superseded run's producer would otherwise keep streaming from the
        // server (and spilling to disk) until it completes on its own —
        // cancel it now that its events can no longer land anywhere.
        if let Some(prior) = prior_query {
            // Route the cancel to the same services that started the prior run:
            // a Via-Relay run's cancel must reach the relay-backed executor, not
            // the in-process one. (For Direct this resolves to `self.services`.)
            let services = self.services_for_profile(&profile);
            cx.background_spawn(async move {
                crate::tokio_handle()
                    .spawn(async move {
                        let _ = services.queries.cancel(&prior).await;
                    })
                    .await
                    .ok();
            })
            .detach();
        }
        if let Some(count_id) = self
            .tabs
            .get_mut(tab_idx)
            .and_then(|t| t.total_count_query_id.take())
        {
            let services = self.services_for_profile(&profile);
            cx.background_spawn(async move {
                crate::tokio_handle()
                    .spawn(async move {
                        let _ = services.queries.cancel(&count_id).await;
                    })
                    .await
                    .ok();
            })
            .detach();
        }

        // Execution routing: Via-Relay profiles run through the remote-backed
        // services (when a relay session is established); Direct profiles use the
        // in-process services exactly as before.
        let services = self.services_for_profile(&profile);
        let route_services = services.clone();
        #[cfg(not(target_arch = "wasm32"))]
        let spend_log = super::spend_gate::RunRecorder::new(
            &profile,
            self.tabs.get(tab_idx).map(|tab| tab.name.as_str()),
            &run_sql,
        );
        let history_engine = Some(profile.database_type);
        let history_server = profile.server.clone();
        let history_database = profile.database.clone();
        // Sealed at dispatch for the completion summary: the pump only sees
        // events, not the run plan, and re-splitting at completion could
        // disagree with what actually ran if the buffer changed meanwhile.
        // A command engine (Redis and its kin) runs one command per line, as
        // the editor's Run All count does; its replies are not "rows
        // affected", so the summary counts commands and reply rows only.
        let command_engine = profile.database_type.is_command_engine();
        // Kusto reports each result's row count the way SQL reports a DONE
        // count; a KQL read changes nothing, so it is never "affected".
        let kql_engine = profile.database_type.is_kql() || profile.database_type.is_dax();
        let statement_count = if command_engine {
            crate::mutation_review::command_line_spans(&sql).len()
        } else if profile.database_type.is_document_store() {
            sqlly_lang::docstore::statement_spans(profile.database_type, &sql).len()
        } else if profile.database_type.is_dax() {
            sqlly_lang::dax::queries(&sql).len()
        } else if kql_engine {
            // `declare` and `let` belong to the query below them.
            sqlly_lang::kql::queries::requests(&sql).len()
        } else {
            crate::editor::statements::statement_spans_for(&sql, profile.database_type.family())
                .len()
        }
        .max(1);
        // DDL anywhere in the batch (CREATE TABLE, ALTER TABLE ... ADD/DROP
        // COLUMN, DROP VIEW, ...) leaves the explorer and IntelliSense stale.
        let changes_schema =
            sqlly_intel::query::safety::changes_schema_for(profile.database_type, &sql);
        let locate_sql = std::sync::Arc::<str>::from(run_sql);
        #[cfg(not(target_arch = "wasm32"))]
        let agent_profile = profile.clone();
        let locate_region = run_region;
        let locate_db_type = profile.database_type;
        let locate_auto_wrap = profile.auto_wrap_rollback;
        let row_buffer = 256usize;
        // Per-tab warm-connection lane: each tab reuses its own warm client
        // across runs; tabs never share sessions (temp tables, SET options,
        // SESSION_CONTEXT stay tab-local), matching the engine's
        // `connection_key` isolation.
        // Cells in one notebook session group share a lane of their own.
        // In manual mode they all run in the tab's one transaction.

        let tab_lane = self.tabs.get(tab_idx).map(|tab| {
            if tab.transaction_mode == crate::tabs::TransactionMode::Manual {
                return Self::tab_session(tab);
            }
            match notebook_cell
                .as_ref()
                .and_then(|(nb, id)| nb.read(cx).session_lane(id))
            {
                Some(group) => format!("{}#{group}", tab.id),
                None => tab.id.clone(),
            }
        });
        let (tx, mut rx) = tokio::sync::mpsc::channel::<sqlly_services::QueryEvent>(64);
        // `execute` mints the cancellation task id; route it back to the tab
        // so `query.cancel` has something to act on.
        let (id_tx, id_rx) = tokio::sync::oneshot::channel::<String>();
        // Whether a statement that failed may have been carried out.
        #[cfg(not(target_arch = "wasm32"))]
        let (failure_tx, mut failure_rx) =
            tokio::sync::oneshot::channel::<Option<sqlly_services::RunFailure>>();
        #[cfg(not(target_arch = "wasm32"))]
        let engine_kind = profile.database_type.connection_kind();
        // Set when the statement could not be put on record, before its error
        // is sent.
        let unsent = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let set_unsent = unsent.clone();
        // Whether a run that worked still has to be committed.
        #[cfg(not(target_arch = "wasm32"))]
        let (open_tx, mut open_rx) = tokio::sync::oneshot::channel::<bool>();

        cx.background_spawn(async move {
            crate::tokio_handle()
                .spawn(async move {
                    // `started` puts it on record, and its end.
                    let queries = sqlly_services::query::recorded_by_caller(&services.queries);
                    let run =
                        queries.execute_for_grid(&profile, tab_lane.as_deref(), &sql, row_buffer);
                    match started.run(run).await {
                        Ok(handle) => {
                            let _ = id_tx.send(handle.task_id.clone());
                            let mut events = handle.events;
                            #[cfg(not(target_arch = "wasm32"))]
                            let mut failure_tx = Some(failure_tx);
                            // Include Statistics: peel the sentinel snapshot
                            // sets and emit the counter-delta summary as a
                            // message.
                            let mut stats_filter =
                                stats_dialect.map(crate::session_stats::SessionStatsFilter::new);
                            'pump: while let Some(event) = events.recv().await {
                                #[cfg(not(target_arch = "wasm32"))]
                                if matches!(event, sqlly_services::QueryEvent::Error { .. })
                                    && let Some(tx) = failure_tx.take()
                                {
                                    let _ = tx.send(services.queries.run_failure(&handle.task_id));
                                }
                                let outputs = match &mut stats_filter {
                                    Some(filter) => filter.process(event),
                                    None => vec![event],
                                };
                                for out in outputs {
                                    if tx.send(out).await.is_err() {
                                        break 'pump;
                                    }
                                }
                            }
                            #[cfg(not(target_arch = "wasm32"))]
                            let _ = open_tx.send(tab_lane.as_deref().is_some_and(|lane| {
                                services.queries.leaves_transaction_open(&profile, lane)
                            }));
                        }
                        Err(e) => {
                            if matches!(e, super::production_rules::NotRun::NotRecorded(_)) {
                                set_unsent.store(true, std::sync::atomic::Ordering::SeqCst);
                            }
                            #[cfg(not(target_arch = "wasm32"))]
                            let _ = failure_tx.send(Some(match &e {
                                super::production_rules::NotRun::NotRecorded(_) => {
                                    sqlly_services::RunFailure::NotSent
                                }
                                super::production_rules::NotRun::Failed(e) => {
                                    sqlly_services::RunFailure::of(e, engine_kind)
                                }
                            }));
                            let _ = tx
                                .send(sqlly_services::QueryEvent::Error {
                                    message: e.to_string(),
                                })
                                .await;
                        }
                    }
                })
                .await
                .ok();
        })
        .detach();

        let async_cx = cx.to_async();
        let weak_self = cx.weak_entity();
        let log = self.log.clone();
        let tab_id_for_pump = tab_id.clone();
        let connection_at_start = self.connection_choice(tab_idx);
        let pump_notebook = notebook_cell.as_ref().map(|(nb, _)| nb.clone());
        let pump_cell = notebook_cell.map(|(_, id)| id);
        cx.spawn(async move |_this, _cx| {
            let mut pump_task_id: Option<String> = None;
            // Store the task id for cancellation — but only while this run is
            // still current, so a slow superseded pump can't clobber the id
            // of the run that replaced it.
            let started = id_rx.await;
            let mut cx = async_cx.clone();
            weak_self
                .update(&mut cx, |this, _| {
                    if let Some(tab_idx) = this.tab_index_by_id(&tab_id_for_pump) {
                        let results = results_entity.entity_id();
                        this.tabs[tab_idx]
                            .starting_runs
                            .retain(|start| (start.results, start.run) != (results, run));
                    }
                })
                .ok();
            if let Ok(task_id) = started {
                let stopped = stop_when_started.load(std::sync::atomic::Ordering::SeqCst);
                if stopped {
                    let queries = route_services.queries.clone();
                    let task_id = task_id.clone();
                    crate::tokio_handle().spawn(async move {
                        let _ = queries.cancel(&task_id).await;
                    });
                }
                weak_self
                    .update(&mut cx, |this, cx| {
                        if stopped {
                            return;
                        }
                        let Some(tab_idx) = this.tab_index_by_id(&tab_id_for_pump) else {
                            return;
                        };
                        if results_entity.read(cx).run_generation() != run {
                            return;
                        }
                        if let Some(nb) = pump_notebook.as_ref() {
                            nb.update(cx, |nb, _| {
                                nb.set_cell_query(
                                    results_entity.entity_id(),
                                    Some(task_id.clone()),
                                );
                                nb.route_query(&task_id, route_services.clone());
                            });
                        } else if let Some(tab) = this.tabs.get_mut(tab_idx) {
                            tab.active_query_id = Some(task_id.clone());
                        }
                    })
                    .ok();
                pump_task_id = Some(task_id);
            }
            let pump_started = chrono::Utc::now();
            let mut capper = caps;
            let mut hold = row_limit.hold();
            // A row cap hit by a result set past the spill threshold: the
            // query is canceled and its end reported as cut short.
            let mut spill_cap: Option<crate::notebook::local::Truncation> = None;
            let mut completed_ms: Option<u64> = None;
            let mut last_error: Option<String> = None;
            let mut saw_cancel = false;
            let mut affected_rows: Option<u64> = None;
            let mut tally = super::production_rules::RowTally::default();
            let mut located = false;
            const MAX_EVENT_BATCH: usize = 64;
            let mut raw_batch: Vec<sqlly_services::QueryEvent> =
                Vec::with_capacity(MAX_EVENT_BATCH);
            let mut yielded_first_rows = false;
            while let Some(first_event) = rx.recv().await {
                raw_batch.clear();
                let mut batch_has_rows =
                    matches!(
                        &first_event,
                        sqlly_services::QueryEvent::Rows { rows, .. } if !rows.is_empty()
                    ) || matches!(&first_event, sqlly_services::QueryEvent::SpillWindow { .. });
                raw_batch.push(first_event);
                while raw_batch.len() < MAX_EVENT_BATCH {
                    // On the very first rows batch, flush immediately so GPUI
                    // can paint the first rows instead of starving first paint
                    // until the full stream drains.
                    if !yielded_first_rows && batch_has_rows {
                        break;
                    }
                    match rx.try_recv() {
                        Ok(next) => {
                            if matches!(
                                &next,
                                sqlly_services::QueryEvent::Rows { rows, .. } if !rows.is_empty()
                            ) || matches!(&next, sqlly_services::QueryEvent::SpillWindow { .. })
                            {
                                batch_has_rows = true;
                            }
                            raw_batch.push(next);
                        }
                        Err(_) => break,
                    }
                }
                let mut ui_events: Vec<sqlly_services::QueryEvent> =
                    Vec::with_capacity(raw_batch.len());
                let mut logged_any = false;
                let mut error_messages: Vec<String> = Vec::new();
                let mut db_changed: Option<String> = None;
                let mut underline_texts: Vec<String> = Vec::new();
                let mut mark_truncated: Option<crate::notebook::local::Truncation> = None;
                let mut cancel_task = false;
                let mut stop_pump = false;

                for mut event in raw_batch.drain(..) {
                    // A run the production limit may not stop: only its rows
                    // past the limit are dropped.
                    if let Some(hold) = hold.as_mut()
                        && let Some(text) = hold.pass(&mut event)
                    {
                        row_limit.held(&text);
                        mark_truncated = Some(hold.truncation());
                        ui_events.push(sqlly_services::QueryEvent::Message { text });
                    }
                    // A cell's row or download cap: rows past it never reach the
                    // grid, and the run stops there as cut short.
                    let mut capped = None;
                    let mut spill_capped = None;
                    if let Some(capper) = capper.as_mut() {
                        match &mut event {
                            sqlly_services::QueryEvent::Rows { index, rows } => {
                                capped = capper.admit(*index, rows);
                            }
                            sqlly_services::QueryEvent::SpillWindow {
                                index,
                                rows_available,
                                ..
                            } => {
                                spill_capped = capper.observe(*index, *rows_available as u64);
                                *rows_available = capper.clamp(*rows_available);
                            }
                            sqlly_services::QueryEvent::RowsProgress { index, rows_seen } => {
                                spill_capped = capper.observe(*index, *rows_seen as u64);
                                *rows_seen = capper.clamp(*rows_seen);
                            }
                            sqlly_services::QueryEvent::SpillManifest { manifest } => {
                                for set in &mut manifest.result_sets {
                                    spill_capped = spill_capped
                                        .or(capper
                                            .observe(set.result_set_index, set.row_count as u64));
                                    set.row_count = capper.clamp(set.row_count);
                                }
                            }
                            _ => {}
                        }
                    }
                    if let Some(truncation) = spill_capped
                        && spill_cap.is_none()
                    {
                        spill_cap = Some(truncation);
                        mark_truncated = Some(truncation);
                        cancel_task = true;
                    }
                    if let Some(truncation) = spill_cap
                        && matches!(
                            event,
                            sqlly_services::QueryEvent::Cancelled
                                | sqlly_services::QueryEvent::Completed { .. }
                        )
                    {
                        let elapsed = (chrono::Utc::now() - pump_started)
                            .num_milliseconds()
                            .max(0) as u128;
                        let note = row_limit.note(truncation);
                        ui_events.push(sqlly_services::QueryEvent::Message { text: note });
                        event = sqlly_services::QueryEvent::Completed {
                            elapsed_ms: elapsed,
                        };
                    }
                    tally.note(&event);
                    match &event {
                        sqlly_services::QueryEvent::Error { message } => {
                            log.log_error("query", message);
                            logged_any = true;
                            error_messages.push(message.clone());
                            last_error = Some(message.clone());
                            underline_texts.push(message.clone());
                        }
                        sqlly_services::QueryEvent::Message { text } => {
                            underline_texts.push(text.clone());
                        }
                        sqlly_services::QueryEvent::Completed { elapsed_ms } => {
                            log.log_verbose(
                                "query",
                                &crate::localization::format(
                                    "shell.execute.log_completed",
                                    &[("milliseconds", &elapsed_ms.to_string())],
                                ),
                            );
                            logged_any = true;
                            completed_ms = Some(u64::try_from(*elapsed_ms).unwrap_or(u64::MAX));
                        }
                        sqlly_services::QueryEvent::Cancelled => {
                            log.log_verbose(
                                "query",
                                &crate::localization::text("shell.execute.log_cancelled"),
                            );
                            logged_any = true;
                            saw_cancel = true;
                        }
                        sqlly_services::QueryEvent::DatabaseChanged { name } => {
                            log.log_verbose(
                                "query",
                                &crate::localization::format(
                                    "shell.execute.log_database_changed",
                                    &[("database", name)],
                                ),
                            );
                            logged_any = true;
                            db_changed = Some(name.clone());
                        }
                        #[cfg(not(target_arch = "wasm32"))]
                        sqlly_services::QueryEvent::ServerStatistics { statistics } => {
                            spend_log.note(statistics);
                        }
                        sqlly_services::QueryEvent::RowCount { rows_affected, .. } => {
                            affected_rows =
                                Some(affected_rows.unwrap_or(0).saturating_add(*rows_affected));
                        }
                        _ => {}
                    }
                    // Coalesce consecutive `Rows` (and `RowsProgress`) events
                    // targeting the same result set so a multi-batch drain calls
                    // `refresh_grid_data` / `append_rows` once per tick instead
                    // of up to `MAX_EVENT_BATCH` times.
                    match (ui_events.last_mut(), event) {
                        (
                            Some(sqlly_services::QueryEvent::Rows {
                                index: prev_idx,
                                rows: prev_rows,
                            }),
                            sqlly_services::QueryEvent::Rows { index, rows },
                        ) if *prev_idx == index => {
                            prev_rows.extend(rows);
                        }
                        (
                            Some(sqlly_services::QueryEvent::RowsProgress {
                                index: prev_idx,
                                rows_seen: prev_seen,
                            }),
                            sqlly_services::QueryEvent::RowsProgress { index, rows_seen },
                        ) if *prev_idx == index => {
                            *prev_seen = (*prev_seen).max(rows_seen);
                        }
                        (_, event) => ui_events.push(event),
                    }
                    if let Some(truncation) = capped {
                        let elapsed = (chrono::Utc::now() - pump_started)
                            .num_milliseconds()
                            .max(0) as u128;
                        completed_ms = Some(elapsed as u64);
                        let note = row_limit.note(truncation);
                        mark_truncated = Some(truncation);
                        ui_events.push(sqlly_services::QueryEvent::Message { text: note });
                        ui_events.push(sqlly_services::QueryEvent::Completed {
                            elapsed_ms: elapsed,
                        });
                        cancel_task = true;
                        stop_pump = true;
                        break;
                    }
                }

                if cancel_task && let Some(task) = pump_task_id.clone() {
                    let services = cap_services.clone();
                    async_cx
                        .background_spawn(async move {
                            crate::tokio_handle()
                                .spawn(async move {
                                    let _ = services.queries.cancel(&task).await;
                                })
                                .await
                                .ok();
                        })
                        .detach();
                }

                let mut cx = async_cx.clone();
                if weak_self
                    .update(&mut cx, |this, cx| {
                        if let Some(truncation) = mark_truncated
                            && let (Some(nb), Some(cell)) =
                                (pump_notebook.as_ref(), pump_cell.as_ref())
                        {
                            nb.update(cx, |nb, cx| nb.mark_truncated(cell, truncation, cx));
                        }
                        results_entity.update(cx, |r, cx| {
                            for event in ui_events {
                                r.handle_event_for_run(run, event, cx);
                            }
                        });
                        if logged_any {
                            this.log_console.update(cx, |view, cx| view.refresh(cx));
                        }
                        if !located
                            && !underline_texts.is_empty()
                            && let Some(tab_idx) = this.tab_index_by_id(&tab_id_for_pump)
                        {
                            for text in &underline_texts {
                                if this.underline_execution_error(
                                    tab_idx,
                                    &locate_sql,
                                    locate_region,
                                    locate_db_type,
                                    locate_auto_wrap,
                                    text,
                                    cx,
                                ) {
                                    located = true;
                                    break;
                                }
                            }
                        }
                        for message in error_messages {
                            this.refresh_explorer_after_run = false;
                            this.fail_pending_database_rename(&tab_id_for_pump, run, &message);
                            this.arm_firewall_prompt(&message, None, cx);
                        }
                        if let Some(name) = &db_changed
                            && results_entity.read(cx).run_generation() == run
                        {
                            results_entity.update(cx, |results, _| {
                                results.note_rows_database(name.clone());
                            });
                        }
                        // Retarget the session db — but only while this run
                        // is still current, still on the connection it started
                        // on, the completing tab is still focused, and the
                        // database actually differs.
                        if let Some(name) = db_changed
                            && results_entity.read(cx).run_generation() == run
                            && this.active_profile.as_ref().map(|p| p.id) == Some(run_profile_id)
                            && this
                                .tabs
                                .get(this.active_tab)
                                .is_some_and(|t| t.id == tab_id_for_pump)
                            // The person's later choice stays.
                            && this.connection_choice(this.active_tab) == connection_at_start
                            && database_change_retargets(
                                this.active_profile
                                    .as_ref()
                                    .and_then(|p| p.database.as_deref()),
                                &name,
                            )
                        {
                            let by_script = super::connection::ConnectionFor::Return;
                            this.switch_database_for(by_script, Some(name), cx);
                        }
                    })
                    .is_err()
                {
                    break;
                }
                if stop_pump {
                    break;
                }
                if !yielded_first_rows && batch_has_rows {
                    yielded_first_rows = true;
                    // Yield one turn so GPUI paints the first rows immediately
                    // before the pump drains subsequent streaming batches.
                    async_cx
                        .background_executor()
                        .timer(std::time::Duration::ZERO)
                        .await;
                }
            }
            let mut cx = async_cx.clone();
            weak_self
                .update(&mut cx, |this, cx| {
                    let history_outcome = if last_error.is_some() {
                        crate::query_history::HistoryOutcome::Failed
                    } else if saw_cancel {
                        crate::query_history::HistoryOutcome::Cancelled
                    } else {
                        crate::query_history::HistoryOutcome::Succeeded
                    };
                    #[cfg(not(target_arch = "wasm32"))]
                    {
                        let history = std::sync::Arc::clone(&this.query_history);
                        let sql = history_sql.clone();
                        let server = history_server.clone();
                        let database = history_database.clone();
                        cx.background_executor()
                            .spawn(async move {
                                history.log(&crate::query_history::HistoryRecord {
                                    sql: &sql,
                                    engine: history_engine,
                                    server: &server,
                                    database: database.as_deref(),
                                    duration_ms: completed_ms,
                                    outcome: history_outcome,
                                    provenance: history_provenance,
                                    affected_rows,
                                    rollback_sql: None,
                                });
                            })
                            .detach();
                    }
                    #[cfg(target_arch = "wasm32")]
                    this.query_history
                        .log(&crate::query_history::HistoryRecord {
                            sql: &history_sql,
                            engine: history_engine,
                            server: &history_server,
                            database: history_database.as_deref(),
                            duration_ms: completed_ms,
                            outcome: history_outcome,
                            provenance: history_provenance,
                            affected_rows,
                            rollback_sql: None,
                        });
                    #[cfg(not(target_arch = "wasm32"))]
                    let failure = failure_rx.try_recv().ok().flatten();
                    #[cfg(not(target_arch = "wasm32"))]
                    let surely_failed = matches!(
                        failure,
                        Some(
                            sqlly_services::RunFailure::Answered
                                | sqlly_services::RunFailure::NotSent
                        )
                    );
                    #[cfg(target_arch = "wasm32")]
                    let surely_failed = true;
                    let logged = super::production_rules::known_outcome(
                        history_outcome,
                        completed_ms.is_some(),
                        surely_failed,
                    );
                    let rows = affected_rows.unwrap_or_else(|| tally.total());
                    // What never started has no end either.
                    if !unsent.load(std::sync::atomic::Ordering::SeqCst) {
                        this.statement_finished(statement, logged, rows, cx);
                    }
                    // Even a failed or cancelled batch may have committed
                    // its DDL before stopping, so refresh regardless.
                    if changes_schema {
                        this.refresh_schema_after_change(run_profile_id.0, cx);
                    }
                    // A superseded pump ending late must not clear the id (or
                    // rewrite the status) of the run that replaced it.
                    if results_entity.read(cx).run_generation() == run {
                        if let Some(nb) = pump_notebook.as_ref() {
                            nb.update(cx, |nb, _| {
                                nb.set_cell_query(results_entity.entity_id(), None)
                            });
                            if let Some(tab_idx) = this.tab_index_by_id(&tab_id_for_pump) {
                                this.touch_manual_tx(tab_idx, cx);
                            }
                        } else if let Some(tab_idx) = this.tab_index_by_id(&tab_id_for_pump)
                            && let Some(tab) = this.tabs.get_mut(tab_idx)
                        {
                            tab.active_query_id = None;
                            this.touch_manual_tx(tab_idx, cx);
                        }
                        if let Some(ref message) = last_error {
                            this.refresh_explorer_after_run = false;
                            this.fail_pending_database_rename(&tab_id_for_pump, run, message);
                            // Remember the failure together with the SQL that
                            // produced it, so "Explain with AI" seeds the drawer
                            // with the pair that actually failed — not whatever
                            // the (possibly edited or different) active tab
                            // holds when the command runs later.
                            this.last_query_error = Some(crate::app::ai::LastQueryError {
                                error: message.clone(),
                                sql: history_sql.clone(),
                                tab_id: tab_id_for_pump.clone(),
                                profile: profile_for_pump.clone(),
                                source: results_entity.read(cx).current_run_facts().source,
                            });
                            // The flat "Query complete" used to overwrite the
                            // Busy status even after a failed run, masking the
                            // failure everywhere but the results pane.
                            this.notifications.push(
                                crate::notification_center::NotificationKind::QueryFailed,
                                message.clone(),
                                chrono::Utc::now(),
                            );
                            if !this.window_is_active && this.os_notify.enabled {
                                crate::notification_center::notify_system(
                                    &crate::localization::text("shell.execute.query_failed_title"),
                                    message,
                                    cx,
                                );
                            }
                            let headline = kql_engine
                                .then(|| crate::kql_productivity::run_error_headline(message))
                                .flatten();
                            this.set_run_status(
                                &tab_id_for_pump,
                                StatusLevel::Error,
                                headline.unwrap_or_else(|| message.clone()),
                            );
                        } else if saw_cancel {
                            this.refresh_explorer_after_run = false;
                            this.take_database_rename(&tab_id_for_pump, run);
                            #[cfg(not(target_arch = "wasm32"))]
                            this.agent_write_run_lost(&tab_id_for_pump);
                            this.query_cancelled_status(cx);
                        } else {
                            let rows = results_entity.read(cx).total_rows();
                            let message = match completed_ms {
                                Some(ms) if command_engine => {
                                    command_run_summary(statement_count, rows, ms)
                                }
                                Some(ms) => run_summary(
                                    statement_count,
                                    affected_rows.filter(|_| !kql_engine),
                                    rows,
                                    ms,
                                ),
                                None => crate::localization::text("shell.execute.query_complete"),
                            };
                            // A successful run supersedes any recorded failure:
                            // "Explain Last Error" must never pair an old error
                            // with SQL that now runs.
                            this.last_query_error = None;
                            // Without an end the answer got lost, and nobody knows.
                            if let Some(rename) = this.take_database_rename(&tab_id_for_pump, run)
                                && completed_ms.is_some()
                            {
                                this.apply_database_rename(&rename, cx);
                            }
                            if this.refresh_explorer_after_run {
                                this.refresh_explorer_after_run = false;
                                this.sidebar
                                    .update(cx, |sidebar, cx| sidebar.refresh_connections(cx));
                            }
                            // A run long enough that the user plausibly
                            // looked away also lands in the bell.
                            if crate::notification_center::completion_is_noteworthy(completed_ms) {
                                this.notifications.push(
                                    crate::notification_center::NotificationKind::QueryCompleted,
                                    message.clone(),
                                    chrono::Utc::now(),
                                );
                                if !this.window_is_active && this.os_notify.enabled {
                                    crate::notification_center::notify_system(
                                        "SQLLY", &message, cx,
                                    );
                                }
                            }
                            let (level, message) = row_limit.status(message);
                            this.set_run_status(&tab_id_for_pump, level, message);
                        }
                        // MCP pending-write bookkeeping is a native-only feature
                        // (the `mcp_proposals` module is not built for wasm).
                        #[cfg(not(target_arch = "wasm32"))]
                        if let Some(error) = &last_error {
                            this.agent_write_run_failed(
                                &tab_id_for_pump,
                                failure,
                                &agent_profile,
                                &locate_sql,
                                error,
                            );
                        } else if completed_ms.is_none() {
                            // No end and no error: the answer got lost.
                            this.agent_write_run_lost(&tab_id_for_pump);
                        } else if !saw_cancel {
                            let note = affected_rows.map(|rows| {
                                crate::localization::format(
                                    if rows == 1 {
                                        "shell.execute.row_affected_note"
                                    } else {
                                        "shell.execute.rows_affected_note"
                                    },
                                    &[("count", &rows.to_string())],
                                )
                            });
                            let kept = this.agent_write_is_kept_note(
                                &tab_id_for_pump,
                                &agent_profile,
                                open_rx.try_recv().unwrap_or(false),
                            );
                            let note = match (note, kept) {
                                (Some(rows), Some(kept)) => Some(format!("{rows}. {kept}")),
                                (rows, kept) => rows.or(kept.map(Into::into)),
                            };
                            this.agent_write_run_ended(&tab_id_for_pump, note);
                        }
                        cx.notify();
                    }
                })
                .ok();
        })
        .detach();
    }

    pub(super) fn execute_query_on_targets(
        &mut self,
        tab_idx: usize,
        target_ids: Vec<String>,
        origin: ExecuteOrigin,
        cx: &mut Context<Self>,
    ) {
        if self.tabs.get(tab_idx).is_some_and(|tab| tab.is_lance()) {
            self.set_status(
                StatusLevel::Info,
                crate::engine_form::lance_read_only_breadcrumb(),
            );
            cx.notify();
            return;
        }
        // The SQL to KQL translator only translates and Extent X-ray loads
        // through its own buttons: Run and Ctrl+Enter do nothing there.
        if self.tabs.get(tab_idx).is_some_and(|tab| {
            tab.sql_to_kql.is_some()
                || tab.is_extent_xray()
                || tab.is_kusto_studio()
                || tab.is_workbench()
                || tab.model_explorer.is_some()
        }) {
            self.pending.run_statement_offset = None;
            return;
        }
        if self.tabs.get(tab_idx).is_some_and(|tab| tab.snapshot_only) {
            self.set_status(
                StatusLevel::Info,
                crate::localization::text("shell.execute.multi_target_snapshot_read_only"),
            );
            cx.notify();
            return;
        }
        if self
            .tabs
            .get(tab_idx)
            .is_some_and(|tab| tab.transaction_mode == crate::tabs::TransactionMode::Manual)
        {
            self.set_status(
                StatusLevel::Error,
                crate::localization::text("shell.execute.multi_target_manual_unavailable"),
            );
            cx.notify();
            return;
        }
        if self
            .tabs
            .get(tab_idx)
            .is_some_and(|tab| tab.proc_mode.enabled)
        {
            self.set_status(
                StatusLevel::Info,
                crate::localization::text("shell.execute.multi_target_procedure_unavailable"),
            );
            cx.notify();
            return;
        }

        let results_entity = match self.tabs.get(tab_idx) {
            Some(tab) => tab.results.clone(),
            None => return,
        };

        let store = ConnectionStore::global();
        let mut targets: Vec<ConnectionProfile> = Vec::new();
        let all_profiles: std::collections::HashMap<_, _> = store
            .list()
            .into_iter()
            .map(|p| (p.id.0.to_string(), p))
            .collect();
        for id in &target_ids {
            if let Some(profile) = all_profiles.get(id) {
                targets.push(profile.clone());
            }
        }
        // Translated KQL never goes to a connection that does not speak it.
        if self.tabs.get(tab_idx).is_some_and(|tab| {
            targets.iter().any(|p| {
                super::sql_to_kql::kql_text_on_foreign_connection(
                    tab.language_override,
                    Some(p.database_type),
                )
            })
        }) {
            self.report_kql_tab_needs_kusto_connection(cx);
            return;
        }
        // One question cannot speak for several warehouses or their caps.
        #[cfg(not(target_arch = "wasm32"))]
        if targets.iter().any(super::spend_gate::is_guarded) {
            self.set_status(
                StatusLevel::Info,
                crate::localization::text("workbench.spend.gate.multi_target_refused"),
            );
            cx.notify();
            return;
        }
        if targets.iter().any(crate::warehouse_start::needs_check) {
            self.set_status(
                StatusLevel::Info,
                crate::localization::text("warehouse.start.multi_target_refused"),
            );
            cx.notify();
            return;
        }
        let missing = target_ids.len().saturating_sub(targets.len());
        if missing > 0 {
            results_entity.update(cx, |r, cx| {
                r.push_message(
                    crate::localization::format(
                        if missing == 1 {
                            "shell.execute.unknown_connection_singular"
                        } else {
                            "shell.execute.unknown_connection_plural"
                        },
                        &[("count", &missing.to_string())],
                    ),
                    cx,
                );
            });
        }
        if targets.is_empty() {
            self.set_status(
                StatusLevel::Error,
                crate::localization::text("shell.execute.no_valid_connections"),
            );
            cx.notify();
            return;
        }

        let fallback_db_type = targets.first().map(|p| p.database_type);
        let Some((sql, _)) = self.current_user_sql(tab_idx, &origin, fallback_db_type, cx) else {
            return;
        };
        if targets
            .iter()
            .any(|target| self.refuse_fabric_write(target, &sql, 0, cx))
        {
            return;
        }

        let tenant_execute_block = self.active_profile.as_ref().and_then(|profile| {
            let editor = self.tabs.get(tab_idx)?.editor.clone();
            crate::tenant_scoping::execute_block_for_fail_closed(
                profile,
                editor.read(cx).validation_diagnostics(),
            )
        });
        let tab_id = self.tabs[tab_idx].id.clone();
        match multi_run_gate_decision(
            &sql,
            &origin,
            &tab_id,
            self.pending.mutation_review.as_ref(),
            &targets,
            tenant_execute_block.as_deref(),
            store,
            |target| self.production_unlock(target),
            sqlly_intel::query::safety::Instant::now(),
        ) {
            MultiRunGate::Confirm {
                bottom_line,
                has_unbounded,
                ai_review_required,
                production,
                target_names,
            } => {
                self.mutation_review_generation += 1;
                let generation = self.mutation_review_generation;
                let n = target_names.len();
                let places = targets
                    .iter()
                    .map(super::own_connection::place_on)
                    .collect();
                self.pending.mutation_review = Some(PendingMutationReview {
                    sql: sql.clone(),
                    tab_id: self.tabs[tab_idx].id.clone(),
                    bottom_line: crate::localization::format(
                        "shell.execute.multi_target_bottom_line",
                        &[
                            ("bottom_line", &bottom_line),
                            ("count", &n.to_string()),
                            ("targets", &target_names.join(", ")),
                        ],
                    ),
                    has_unbounded,
                    ai_review_required,
                    production,
                    ai_explanation: None,
                    ai_generation: generation,
                    agents: false,
                    notebook_cell: None,
                    notebook_target: None,
                    run_on: None,
                    places,
                    redis_wholesale: false,
                    skip_flush: false,
                    profile_id: None,
                    debugger: false,
                    multi_targets: Some(
                        targets
                            .iter()
                            .map(super::own_connection::AskedFor::of)
                            .collect(),
                    ),
                });
                if ai_review_required {
                    self.set_status(
                        StatusLevel::Busy,
                        crate::localization::text(
                            "shell.execute.multi_target_generating_ai_review",
                        ),
                    );
                    self.spawn_ai_mutation_review(sql.clone(), generation, cx);
                } else {
                    self.set_status(
                        StatusLevel::Info,
                        crate::localization::text("shell.execute.multi_target_confirm_mutation"),
                    );
                }
                cx.notify();
                return;
            }
            MultiRunGate::Refuse { message } => {
                self.set_status(StatusLevel::Error, message);
                cx.notify();
                return;
            }
            MultiRunGate::Proceed => {}
        }

        if let Some(tab) = self.tabs.get_mut(tab_idx) {
            tab.last_multi_target_ids = target_ids.clone();
        }
        crate::license::increment_query_count();
        self.maybe_show_nag_after_query(cx);
        if origin.reveals_results() {
            self.show_results();
        }

        let mut name_counts = std::collections::HashMap::<String, usize>::new();
        for p in &targets {
            *name_counts.entry(p.name.clone()).or_default() += 1;
        }
        let display_name = |p: &ConnectionProfile| -> String {
            let mut name = p.name.clone();
            if name_counts.get(&p.name).copied().unwrap_or(0) > 1
                && let Some(db) = p.database.as_deref().filter(|d| !d.is_empty())
            {
                name = format!("{name} / {db}");
            }
            name
        };

        let tab_lane_id = self.tabs.get(tab_idx).map(|tab| tab.id.clone());
        let now = sqlly_intel::query::safety::Instant::now();
        let mut specs = Vec::new();
        let mut services_list = Vec::new();
        let mut display_names = Vec::new();
        for (target_index, mut profile) in targets.into_iter().enumerate() {
            let unlock = self.production_unlock(&profile);
            crate::mutation_review::apply_inherited_execution_policy(
                &mut profile,
                store,
                unlock,
                now,
            );
            self.toolbar.apply_to_run_profile(&mut profile);
            let services = self.services_for_profile(&profile);
            services_list.push(services.clone());
            let label = display_name(&profile);
            display_names.push(label.clone());
            specs.push(sqlly_services::MultiTargetSpec {
                target_index,
                display_name: label,
                profile,
                executor: services.queries.clone(),
                session: tab_lane_id
                    .as_ref()
                    .map(|id| format!("{id}#{target_index}")),
            });
        }

        let first_services = specs.first().map(|s| self.services_for_profile(&s.profile));
        let row_edit_block = self.row_edit_connection_block();
        let formula_variables = self
            .tabs
            .get(tab_idx)
            .map(|tab| {
                crate::computed_columns::formula_variables(
                    tab.editor.read(cx).text(),
                    &tab.query_params.values(),
                )
            })
            .unwrap_or_default();
        let run = results_entity.update(cx, |r, cx| {
            r.set_formula_variables(formula_variables);
            r.set_query_sql(&sql, cx);
            for spec in &specs {
                r.note_session_names(&spec.profile, &sql);
            }
            r.set_row_edit_connection_block(row_edit_block);
            r.set_source_db_types(specs.iter().map(|spec| spec.profile.database_type));
            r.set_source_schema(None, None);
            // Several connections share these results; one chip cannot speak
            // for all of them.
            r.set_restriction_source(None);
            if let Some(spec) = specs.first() {
                r.set_layout_scope(Some(crate::column_layout::LayoutScope::from_profile(
                    &spec.profile,
                )));
                r.set_fk_label_context(Some(spec.profile.clone()), first_services.clone());
            }
            r.set_masking_sources(specs.iter().map(|spec| &spec.profile));
            r.start_query(cx);
            r.run_generation()
        });
        self.set_status(
            StatusLevel::Busy,
            crate::localization::text("shell.execute.multi_target_query_running"),
        );
        if self
            .pending
            .mutation_review
            .as_ref()
            .is_some_and(|review| Some(&review.tab_id) == tab_lane_id.as_ref())
        {
            self.pending.mutation_review = None;
        }

        if let Some(prior) = self
            .tabs
            .get_mut(tab_idx)
            .and_then(|t| t.active_query_id.take())
            && let Some(first) = specs.first()
        {
            let services = self.services_for_profile(&first.profile);
            cx.background_spawn(async move {
                crate::tokio_handle()
                    .spawn(async move {
                        let _ = services.queries.cancel(&prior).await;
                    })
                    .await
                    .ok();
            })
            .detach();
        }
        if let Some(prior) = self
            .tabs
            .get_mut(tab_idx)
            .and_then(|t| t.active_multi_run.take())
        {
            prior.stop.store(true, std::sync::atomic::Ordering::SeqCst);
            let task_ids = prior.task_ids;
            let services = prior.services;
            cx.background_spawn(async move {
                crate::tokio_handle()
                    .spawn(async move {
                        let cancel_jobs: Vec<(usize, String)> = task_ids
                            .lock()
                            .unwrap()
                            .iter()
                            .enumerate()
                            .filter_map(|(i, id)| id.as_ref().map(|id| (i, id.clone())))
                            .collect();
                        for (i, id) in cancel_jobs {
                            if let Some(executor) = services.get(i) {
                                let _ = executor.queries.cancel(&id).await;
                            }
                        }
                    })
                    .await
                    .ok();
            })
            .detach();
        }

        let row_buffer = 256usize;
        let history_targets: Vec<(String, Option<String>, sqlly_core::DatabaseType)> = specs
            .iter()
            .map(|s| {
                (
                    s.profile.server.clone(),
                    s.profile.database.clone(),
                    s.profile.database_type,
                )
            })
            .collect();
        let only_reads: Vec<bool> = specs
            .iter()
            .map(|s| {
                sqlly_intel::query::safety::classify_select_only_for(s.profile.database_type, &sql)
                    .select_only
            })
            .collect();
        let target_profiles: Vec<ConnectionProfile> =
            specs.iter().map(|spec| spec.profile.clone()).collect();
        let (handle, driver, was_cut) =
            super::production_rules::run_targets(specs, sql.clone(), row_buffer, 4);
        let task_ids = handle.task_ids.clone();
        if let Some(tab) = self.tabs.get_mut(tab_idx) {
            tab.active_multi_run = Some(crate::tabs::ActiveMultiRun {
                task_ids: task_ids.clone(),
                services: services_list.clone(),
                stop: handle.stop.clone(),
            });
        }

        cx.background_spawn(async move {
            crate::tokio_handle().spawn(driver).await.ok();
        })
        .detach();

        let async_cx = cx.to_async();
        let weak_self = cx.weak_entity();
        let log = self.log.clone();
        let tab_id_for_pump = tab_id.clone();
        let history_sql = sql.clone();
        let mut events = handle.events;
        cx.spawn(async move |_this, _cx| {
            let started = std::time::Instant::now();
            let mut result_set_counts = vec![0usize; display_names.len()];
            let mut failures = 0usize;
            // The message, and the target it came from.
            let mut first_error: Option<(String, usize)> = None;
            let mut saw_cancel = false;
            while let Some(event) = events.recv().await {
                match event {
                    sqlly_services::MultiTargetEvent::Target {
                        target_index,
                        event,
                    } => {
                        if let sqlly_services::QueryEvent::ResultSet { index, .. } = &event {
                            let local = index % sqlly_services::INDEX_STRIDE;
                            let label = if local == 0 {
                                display_names.get(target_index).cloned().unwrap_or_else(|| {
                                    crate::localization::format(
                                        "shell.execute.target_fallback",
                                        &[("number", &(target_index + 1).to_string())],
                                    )
                                })
                            } else {
                                let base =
                                    display_names.get(target_index).cloned().unwrap_or_else(|| {
                                        crate::localization::text("shell.execute.target_name")
                                    });
                                crate::localization::format(
                                    "shell.execute.result_set_label",
                                    &[("name", &base), ("number", &(local + 1).to_string())],
                                )
                            };
                            let remapped = *index;
                            let mut cx = async_cx.clone();
                            if weak_self
                                .update(&mut cx, |_this, cx| {
                                    if results_entity.read(cx).run_generation() != run {
                                        return;
                                    }
                                    results_entity.update(cx, |r, cx| {
                                        r.set_index_label(remapped, label, cx);
                                    });
                                })
                                .is_err()
                            {
                                break;
                            }
                            if let Some(slot) = result_set_counts.get_mut(target_index) {
                                *slot = slot.saturating_add(1);
                            }
                        }
                        if let sqlly_services::QueryEvent::Error { message } = &event {
                            let name =
                                display_names.get(target_index).cloned().unwrap_or_else(|| {
                                    crate::localization::text("shell.execute.target_name")
                                });
                            let msg = format!("[{name}] {message}");
                            log.log_error("query", &msg);
                            if first_error.is_none() {
                                first_error = Some((msg.clone(), target_index));
                            }
                            let mut cx = async_cx.clone();
                            if weak_self
                                .update(&mut cx, |this, cx| {
                                    if results_entity.read(cx).run_generation() != run {
                                        return;
                                    }
                                    results_entity.update(cx, |r, cx| r.push_message(msg, cx));
                                    this.arm_firewall_prompt(message, None, cx);
                                    this.log_console.update(cx, |view, cx| view.refresh(cx));
                                })
                                .is_err()
                            {
                                break;
                            }
                        } else {
                            let should_refresh_log = matches!(
                                &event,
                                sqlly_services::QueryEvent::Completed { .. }
                                    | sqlly_services::QueryEvent::Cancelled
                                    | sqlly_services::QueryEvent::DatabaseChanged { .. }
                            );
                            let mut cx = async_cx.clone();
                            if weak_self
                                .update(&mut cx, |this, cx| {
                                    if results_entity.read(cx).run_generation() != run {
                                        return;
                                    }
                                    results_entity.update(cx, |r, cx| {
                                        r.handle_event_for_run(run, event, cx);
                                    });
                                    if should_refresh_log {
                                        this.log_console.update(cx, |view, cx| view.refresh(cx));
                                    }
                                })
                                .is_err()
                            {
                                break;
                            }
                        }
                    }
                    sqlly_services::MultiTargetEvent::TargetFinished {
                        target_index,
                        outcome,
                    } => {
                        let name = display_names.get(target_index).cloned().unwrap_or_else(|| {
                            crate::localization::text("shell.execute.target_name")
                        });
                        let msg = match &outcome {
                            sqlly_services::TargetOutcome::Completed { elapsed_ms } => {
                                crate::localization::format(
                                    "shell.execute.target_completed",
                                    &[("name", &name), ("milliseconds", &elapsed_ms.to_string())],
                                )
                            }
                            sqlly_services::TargetOutcome::Failed { message } => {
                                failures += 1;
                                if first_error.is_none() {
                                    first_error =
                                        Some((format!("[{name}] {message}"), target_index));
                                }
                                format!("[{name}] {message}")
                            }
                            sqlly_services::TargetOutcome::Cancelled => {
                                saw_cancel = true;
                                crate::localization::format(
                                    if only_reads.get(target_index).copied().unwrap_or_default() {
                                        "shell.execute.target_cancelled"
                                    } else {
                                        "shell.execute.target_outcome_unknown"
                                    },
                                    &[("name", &name)],
                                )
                            }
                            sqlly_services::TargetOutcome::NotRun => {
                                saw_cancel = true;
                                crate::localization::format(
                                    "shell.execute.target_not_run",
                                    &[("name", &name)],
                                )
                            }
                        };
                        let mut cx = async_cx.clone();
                        results_entity.update(&mut cx, |r, cx| r.push_message(msg.clone(), cx));
                        // What was never sent is not in the history.
                        if outcome != sqlly_services::TargetOutcome::NotRun
                            && let Some((server, database, engine)) =
                                history_targets.get(target_index)
                        {
                            let engine = Some(*engine);
                            let history_outcome = match &outcome {
                                sqlly_services::TargetOutcome::Completed { .. } => {
                                    crate::query_history::HistoryOutcome::Succeeded
                                }
                                sqlly_services::TargetOutcome::Failed { .. } => {
                                    crate::query_history::HistoryOutcome::Failed
                                }
                                sqlly_services::TargetOutcome::Cancelled
                                    if only_reads
                                        .get(target_index)
                                        .copied()
                                        .unwrap_or_default() =>
                                {
                                    crate::query_history::HistoryOutcome::Cancelled
                                }
                                sqlly_services::TargetOutcome::Cancelled
                                | sqlly_services::TargetOutcome::NotRun => {
                                    crate::query_history::HistoryOutcome::Unknown
                                }
                            };
                            let _ = weak_self.update(&mut cx, |this, cx| {
                                #[cfg(not(target_arch = "wasm32"))]
                                {
                                    let history = std::sync::Arc::clone(&this.query_history);
                                    let sql = history_sql.clone();
                                    let server = server.clone();
                                    let database = database.clone();
                                    cx.background_executor()
                                        .spawn(async move {
                                            history.log(&crate::query_history::HistoryRecord {
                                                sql: &sql,
                                                engine,
                                                server: &server,
                                                database: database.as_deref(),
                                                duration_ms: None,
                                                outcome: history_outcome,
                                                provenance:
                                                    crate::query_history::HistoryProvenance::Manual,
                                                affected_rows: None,
                                                rollback_sql: None,
                                            });
                                        })
                                        .detach();
                                }
                                #[cfg(target_arch = "wasm32")]
                                {
                                    let _ = cx;
                                    this.query_history
                                        .log(&crate::query_history::HistoryRecord {
                                            sql: &history_sql,
                                            engine,
                                            server,
                                            database: database.as_deref(),
                                            duration_ms: None,
                                            outcome: history_outcome,
                                            provenance:
                                                crate::query_history::HistoryProvenance::Manual,
                                            affected_rows: None,
                                            rollback_sql: None,
                                        });
                                }
                            });
                        }
                    }
                    sqlly_services::MultiTargetEvent::TargetStarted { .. } => {}
                    sqlly_services::MultiTargetEvent::AllFinished { any_cancelled, .. } => {
                        saw_cancel |= any_cancelled;
                        break;
                    }
                }
            }
            let n = display_names.len();
            let mut cx = async_cx.clone();
            let _ = weak_self.update(&mut cx, |this, cx| {
                if results_entity.read(cx).run_generation() != run {
                    return;
                }
                if let Some(tab_idx) = this.tab_index_by_id(&tab_id_for_pump)
                    && let Some(tab) = this.tabs.get_mut(tab_idx)
                {
                    tab.active_multi_run = None;
                }
                // The runner swallows each target's terminal event (it turns
                // them into `TargetFinished`), so end the run on the results
                // view here — otherwise its footer keeps counting "Running"
                // and pivot/chart stay "Loading…" after every target is done.
                results_entity.update(cx, |r, cx| {
                    if r.is_running() {
                        let terminal = if saw_cancel {
                            sqlly_services::QueryEvent::Cancelled
                        } else {
                            sqlly_services::QueryEvent::Completed {
                                elapsed_ms: started.elapsed().as_millis(),
                            }
                        };
                        r.handle_event_for_run(run, terminal, cx);
                    }
                });
                let status = if failures > 0 {
                    StatusLevel::Error
                } else if saw_cancel {
                    StatusLevel::Info
                } else {
                    StatusLevel::Success
                };
                let message = if saw_cancel && failures == 0 {
                    crate::localization::text("shell.execute.multi_target_query_cancelled")
                } else {
                    let key = match (n, failures) {
                        (1, 0) => "shell.execute.summary_one_success",
                        (1, 1) => "shell.execute.summary_one_failure",
                        (_, 0) => "shell.execute.summary_many_success",
                        (_, 1) => "shell.execute.summary_many_one_failure",
                        _ => "shell.execute.summary_many_failures",
                    };
                    match (n, failures) {
                        (1, 0 | 1) => crate::localization::text(key),
                        (_, 0 | 1) => {
                            crate::localization::format(key, &[("count", &n.to_string())])
                        }
                        _ => crate::localization::format(
                            key,
                            &[
                                ("count", &n.to_string()),
                                ("failures", &failures.to_string()),
                            ],
                        ),
                    }
                };
                if failures > 0
                    && let Some((err, target)) = &first_error
                {
                    this.notifications.push(
                        crate::notification_center::NotificationKind::QueryFailed,
                        err.clone(),
                        chrono::Utc::now(),
                    );
                    if let Some(profile) = target_profiles.get(*target) {
                        this.last_query_error = Some(crate::app::ai::LastQueryError {
                            error: err.clone(),
                            sql: history_sql.clone(),
                            tab_id: tab_id_for_pump.clone(),
                            profile: profile.clone(),
                            source: results_entity.read(cx).current_run_facts().source,
                        });
                    }
                }
                // Results cut by the production limit must not read as complete.
                let (status, message) = match was_cut.get() {
                    Some(note) if failures == 0 => (StatusLevel::Warning, note.clone()),
                    _ => (status, message),
                };
                this.set_status(status, message);
                cx.notify();
            });
        })
        .detach();
    }

    #[allow(dead_code)]
    fn cancel_query(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.cancel_query_no_window(cx);
    }

    pub(super) fn set_active_auto_refresh(&mut self, secs: Option<u64>, cx: &mut Context<Self>) {
        let results = self.tabs.get_mut(self.active_tab).map(|tab| {
            tab.auto_refresh_secs = secs;
            tab.results.clone()
        });
        if let Some(results) = results {
            results.update(cx, |view, cx| view.set_auto_refresh_secs(secs, cx));
        }
        self.ensure_auto_refresh_ticker(cx);
        cx.notify();
    }

    pub(super) fn clear_auto_refresh_on_disconnect(&mut self, cx: &mut Context<Self>) {
        let views: Vec<_> = self
            .tabs
            .iter_mut()
            .map(|tab| {
                tab.auto_refresh_secs = None;
                tab.results.clone()
            })
            .collect();
        for results in views {
            results.update(cx, |view, cx| view.set_auto_refresh_secs(None, cx));
        }
        self.auto_refresh_ticker = None;
    }

    pub(super) fn spawn_total_count(
        &mut self,
        tab_idx: usize,
        slot: usize,
        sql: String,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.tabs.get(tab_idx) else {
            return;
        };
        let tab_id = tab.id.clone();
        let results = tab.results.clone();
        if let Some(pin) = self.other_connection(tab_idx, cx) {
            let refused = crate::results::TotalCount::Failed(self.elsewhere_text(&pin, cx));
            results.update(cx, |view, cx| view.set_total_row_count(slot, refused, cx));
            return;
        }
        let Some(profile) = self.active_profile.clone() else {
            results.update(cx, |view, cx| {
                view.set_total_row_count(
                    slot,
                    crate::results::TotalCount::Failed(crate::localization::text(
                        "shell.execute.not_connected",
                    )),
                    cx,
                );
            });
            return;
        };
        if self
            .pending
            .mutation_review
            .as_ref()
            .is_some_and(|review| review.tab_id == tab_id)
        {
            results.update(cx, |view, cx| {
                view.set_total_row_count(
                    slot,
                    crate::results::TotalCount::Failed(crate::localization::text(
                        "shell.execute.count_review_pending",
                    )),
                    cx,
                );
            });
            return;
        }
        let wrapped = match crate::count_query::count_wrapper_sql(profile.database_type, &sql) {
            Ok(sql) => sql,
            Err(err) => {
                results.update(cx, |view, cx| {
                    view.set_total_row_count(
                        slot,
                        crate::results::TotalCount::Failed(count_wrap_error_message(err)),
                        cx,
                    );
                });
                return;
            }
        };
        self.with_running_warehouse(profile, tab_id.clone(), cx, move |app, profile, cx| {
            app.start_total_count(tab_id, slot, wrapped, profile, results, cx);
        });
    }

    fn start_total_count(
        &mut self,
        tab_id: String,
        slot: usize,
        wrapped: String,
        profile: ConnectionProfile,
        results: Entity<ResultsView>,
        cx: &mut Context<Self>,
    ) {
        let Some(tab_idx) = self.tab_index_by_id(&tab_id) else {
            return;
        };
        if let Some(prior) = self
            .tabs
            .get_mut(tab_idx)
            .and_then(|tab| tab.total_count_query_id.take())
        {
            let services = self.services_for_profile(&profile);
            cx.background_spawn(async move {
                crate::tokio_handle()
                    .spawn(async move {
                        let _ = services.queries.cancel(&prior).await;
                    })
                    .await
                    .ok();
            })
            .detach();
        }
        results.update(cx, |view, cx| {
            view.set_total_row_count(slot, crate::results::TotalCount::Pending, cx);
        });
        let services = self.services_for_profile(&profile);
        let (tx, mut rx) = tokio::sync::mpsc::channel::<sqlly_services::QueryEvent>(16);
        let (id_tx, id_rx) = tokio::sync::oneshot::channel::<String>();
        cx.background_spawn(async move {
            crate::tokio_handle()
                .spawn(async move {
                    match services
                        .queries
                        .execute_in_session(&profile, None, &wrapped, 8)
                        .await
                    {
                        Ok(handle) => {
                            let _ = id_tx.send(handle.task_id.clone());
                            let mut events = handle.events;
                            while let Some(event) = events.recv().await {
                                if tx.send(event).await.is_err() {
                                    break;
                                }
                            }
                        }
                        Err(e) => {
                            let _ = tx
                                .send(sqlly_services::QueryEvent::Error {
                                    message: e.to_string(),
                                })
                                .await;
                        }
                    }
                })
                .await
                .ok();
        })
        .detach();

        let async_cx = cx.to_async();
        let weak_self = cx.weak_entity();
        cx.spawn(async move |_this, _cx| {
            let mut task_id: Option<String> = None;
            if let Ok(id) = id_rx.await {
                let mut cx = async_cx.clone();
                weak_self
                    .update(&mut cx, |this, _cx| {
                        if let Some(idx) = this.tab_index_by_id(&tab_id)
                            && let Some(tab) = this.tabs.get_mut(idx)
                        {
                            tab.total_count_query_id = Some(id.clone());
                        }
                    })
                    .ok();
                task_id = Some(id);
            }
            let mut parsed: Option<u64> = None;
            let mut failed: Option<String> = None;
            let mut cancelled = false;
            while let Some(event) = rx.recv().await {
                if parsed.is_none()
                    && let Some(n) = parse_count_from_event(&event)
                {
                    parsed = Some(n);
                }
                match event {
                    sqlly_services::QueryEvent::Error { message } => {
                        failed = Some(message);
                    }
                    sqlly_services::QueryEvent::Cancelled => {
                        cancelled = true;
                    }
                    _ => {}
                }
            }
            let mut cx = async_cx.clone();
            weak_self
                .update(&mut cx, |this, cx| {
                    let Some(idx) = this.tab_index_by_id(&tab_id) else {
                        return;
                    };
                    if let Some(tab) = this.tabs.get_mut(idx) {
                        if task_id
                            .as_ref()
                            .is_some_and(|id| tab.total_count_query_id.as_ref() != Some(id))
                        {
                            return;
                        }
                        tab.total_count_query_id = None;
                    }
                    let results = this.tabs.get(idx).map(|tab| tab.results.clone());
                    let Some(results) = results else {
                        return;
                    };
                    results.update(cx, |view, cx| {
                        if cancelled && parsed.is_none() && failed.is_none() {
                            view.clear_total_row_count(slot, cx);
                            return;
                        }
                        if let Some(message) = failed {
                            view.set_total_row_count(
                                slot,
                                crate::results::TotalCount::Failed(message),
                                cx,
                            );
                        } else if let Some(n) = parsed {
                            view.set_total_row_count(
                                slot,
                                crate::results::TotalCount::Ready(n),
                                cx,
                            );
                        } else {
                            view.set_total_row_count(
                                slot,
                                crate::results::TotalCount::Failed(crate::localization::text(
                                    "shell.execute.no_count_returned",
                                )),
                                cx,
                            );
                        }
                    });
                })
                .ok();
        })
        .detach();
    }

    pub(super) fn cancel_total_count(&mut self, tab_idx: usize, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get_mut(tab_idx) else {
            return;
        };
        let task_id = tab.total_count_query_id.take();
        let results = tab.results.clone();
        results.update(cx, |view, cx| view.clear_pending_total_counts(cx));
        let Some(task_id) = task_id else {
            return;
        };
        let services = if let Some(profile) = self.active_profile.as_ref() {
            self.services_for_profile(profile)
        } else {
            self.services.clone()
        };
        cx.background_spawn(async move {
            crate::tokio_handle()
                .spawn(async move {
                    let _ = services.queries.cancel(&task_id).await;
                })
                .await
                .ok();
        })
        .detach();
    }

    pub(super) fn ensure_auto_refresh_ticker(&mut self, cx: &mut Context<Self>) {
        if self.auto_refresh_ticker.is_some() {
            return;
        }
        if !self.tabs.iter().any(|tab| tab.auto_refresh_secs.is_some()) {
            return;
        }
        let weak = cx.weak_entity();
        let async_cx = cx.to_async();
        self.auto_refresh_ticker = Some(cx.spawn(async move |_this, _cx| {
            loop {
                async_cx
                    .background_executor()
                    .timer(std::time::Duration::from_secs(1))
                    .await;
                let mut cx = async_cx.clone();
                match weak.update(&mut cx, |this, cx| this.auto_refresh_tick(cx)) {
                    Ok(true) => {}
                    Ok(false) | Err(_) => break,
                }
            }
        }));
    }

    pub(super) fn auto_refresh_tick(&mut self, cx: &mut Context<Self>) -> bool {
        if !self.tabs.iter().any(|tab| tab.auto_refresh_secs.is_some()) {
            self.auto_refresh_ticker = None;
            return false;
        }
        let idx = self.active_tab;
        let Some(tab) = self.tabs.get(idx) else {
            return true;
        };
        let input = crate::auto_refresh::TickInput {
            interval_secs: tab.auto_refresh_secs,
            tab_is_active: true,
            run_in_flight: tab.can_cancel() || tab.results.read(cx).is_running(),
            mutation_review_pending: self
                .pending
                .mutation_review
                .as_ref()
                .is_some_and(|review| review.tab_id == tab.id),
            tab_snapshot_only: tab.snapshot_only,
            last_sql_is_select_only: tab.last_run_sql.as_deref().is_some_and(|sql| {
                match self.active_profile.as_ref().map(|p| p.database_type) {
                    Some(db) if db.is_command_engine() => {
                        !sqlly_intel::query::safety::redis::has_write_command(sql)
                    }
                    Some(db) => {
                        sqlly_intel::query::safety::classify_select_only_for(db, sql).select_only
                    }
                    None => sqlly_intel::query::safety::classify_select_only(sql).select_only,
                }
            }),
            secs_since_last_completion: tab.last_run_completed_at.map(|t| t.elapsed().as_secs()),
        };
        if crate::auto_refresh::tick_decision(input) == crate::auto_refresh::TickDecision::Refresh {
            self.execute_auto_refresh(idx, cx);
        }
        true
    }

    fn execute_auto_refresh(&mut self, tab_idx: usize, cx: &mut Context<Self>) {
        let Some(sql) = self
            .tabs
            .get(tab_idx)
            .and_then(|tab| tab.last_run_sql.clone())
        else {
            return;
        };
        self.execute_query_with_origin(tab_idx, ExecuteOrigin::AutoRefresh { sql }, cx);
    }
}

#[cfg(test)]
mod run_gate_tests {
    use super::{
        ExecuteOrigin, PendingMutationReview, RunGateDecision, run_gate_decision,
        sql_for_execute_origin,
    };
    use sqlly_core::{ConnectionEnvironment, SecretProvider, SecretRef};
    use sqlly_intel::query::safety::{UnlockWindow, WriteUnlock};

    fn now() -> std::time::Instant {
        std::time::Instant::now()
    }

    fn profile() -> sqlly_core::ConnectionProfile {
        sqlly_core::ConnectionProfile::sql_login(
            "local",
            "localhost",
            "sa",
            SecretRef {
                provider: SecretProvider::InMemory,
                key: "password".to_string(),
            },
        )
    }

    fn empty_store() -> crate::connection::ConnectionStore {
        let dir = tempfile::tempdir().expect("tempdir");
        crate::connection::ConnectionStore::from_path(dir.path().join("conns.json"))
    }

    fn production_store() -> crate::connection::ConnectionStore {
        let store = empty_store();
        let mut production = store
            .environments()
            .into_iter()
            .find(|e| e.name == "Production")
            .expect("built-in Production environment");
        production.safety.is_production = true;
        store.upsert_environment(production);
        store
    }

    fn production_profile() -> sqlly_core::ConnectionProfile {
        let mut p = profile();
        p.environment = ConnectionEnvironment::Production;
        p
    }

    fn pending_review(tab_id: &str, sql: &str) -> PendingMutationReview {
        PendingMutationReview {
            sql: sql.to_string(),
            tab_id: tab_id.to_string(),
            bottom_line: "delete".to_string(),
            has_unbounded: false,
            ai_review_required: false,
            production: false,
            ai_explanation: None,
            ai_generation: 1,
            agents: false,
            notebook_cell: None,
            notebook_target: None,
            run_on: None,
            places: Vec::new(),
            debugger: false,
            multi_targets: None,
            redis_wholesale: false,
            skip_flush: false,
            profile_id: None,
        }
    }

    #[test]
    fn user_run_blocks_while_review_pending_on_same_tab() {
        let mut p = profile();
        p.confirm_data_changes = true;
        let store = empty_store();
        let review = pending_review("tab-a", "DELETE FROM t");
        assert_eq!(
            run_gate_decision(
                "DELETE FROM t",
                &ExecuteOrigin::UserRun,
                "tab-a",
                Some(&review),
                Some(&p),
                None,
                &store,
                None,
                now(),
            ),
            RunGateDecision::BlockedPendingReview
        );
    }

    #[test]
    fn auto_refresh_blocked_when_not_select_only() {
        let p = profile();
        let store = empty_store();
        assert_eq!(
            run_gate_decision(
                "DELETE FROM t",
                &ExecuteOrigin::AutoRefresh {
                    sql: "DELETE FROM t".to_string(),
                },
                "tab-a",
                None,
                Some(&p),
                None,
                &store,
                None,
                now(),
            ),
            RunGateDecision::BlockAutoRefresh
        );
    }

    #[test]
    fn auto_refresh_blocked_while_review_pending() {
        let mut p = profile();
        p.confirm_data_changes = true;
        let store = empty_store();
        let review = pending_review("tab-a", "DELETE FROM t");
        assert_eq!(
            run_gate_decision(
                "SELECT 1",
                &ExecuteOrigin::AutoRefresh {
                    sql: "SELECT 1".to_string(),
                },
                "tab-a",
                Some(&review),
                Some(&p),
                None,
                &store,
                None,
                now(),
            ),
            RunGateDecision::BlockedPendingReview
        );
    }

    #[test]
    fn user_run_on_other_tab_does_not_bypass_confirmation() {
        let mut p = profile();
        p.confirm_data_changes = true;
        let store = empty_store();
        let review = pending_review("tab-a", "DELETE FROM t");
        match run_gate_decision(
            "DELETE FROM t",
            &ExecuteOrigin::UserRun,
            "tab-b",
            Some(&review),
            Some(&p),
            None,
            &store,
            None,
            now(),
        ) {
            RunGateDecision::ConfirmMutation { .. } => {}
            other => panic!("expected ConfirmMutation, got {other:?}"),
        }
    }

    #[test]
    fn mutation_confirm_uses_snapshotted_sql_not_buffer() {
        let buffer = "DELETE FROM edited";
        let review_sql = "DELETE FROM reviewed";
        assert_eq!(
            sql_for_execute_origin(
                &ExecuteOrigin::MutationConfirm {
                    sql: review_sql.to_string(),
                },
                buffer,
            ),
            review_sql
        );
    }

    #[test]
    fn notebook_cell_origin_uses_snapshotted_sql() {
        assert_eq!(
            sql_for_execute_origin(
                &ExecuteOrigin::NotebookCell {
                    cell_id: "cell_1".into(),
                    sql: "SELECT 1 AS x".into(),
                    target: crate::notebook::connection::CellRunTarget {
                        profile_id: None,
                        read_only: true,
                        timeout_seconds: None,
                        local: false,
                    },
                },
                "SELECT buffer",
            ),
            "SELECT 1 AS x"
        );
    }

    #[test]
    fn notebook_cell_origin_still_requires_confirmation_for_writes() {
        let mut p = profile();
        p.confirm_data_changes = true;
        let store = empty_store();
        match run_gate_decision(
            "DELETE FROM t",
            &ExecuteOrigin::NotebookCell {
                cell_id: "cell_1".into(),
                sql: "DELETE FROM t".into(),
                target: crate::notebook::connection::CellRunTarget {
                    profile_id: None,
                    read_only: true,
                    timeout_seconds: None,
                    local: false,
                },
            },
            "tab-a",
            None,
            Some(&p),
            None,
            &store,
            None,
            now(),
        ) {
            RunGateDecision::ConfirmMutation { .. } => {}
            other => panic!("expected ConfirmMutation, got {other:?}"),
        }
    }

    #[test]
    fn tenant_block_wins_on_mutation_confirm() {
        let mut p = profile();
        p.confirm_data_changes = true;
        let store = empty_store();
        match run_gate_decision(
            "DELETE FROM t",
            &ExecuteOrigin::MutationConfirm {
                sql: "DELETE FROM t".to_string(),
            },
            "tab-a",
            None,
            Some(&p),
            Some(
                "`orders` is tenant-scoped by `tenant_id`, but the statement has no `tenant_id` filter",
            ),
            &store,
            None,
            now(),
        ) {
            RunGateDecision::BlockTenant { .. } => {}
            other => panic!("expected BlockTenant, got {other:?}"),
        }
    }

    #[test]
    fn proc_header_parsed_still_confirms_mutations() {
        let mut p = profile();
        p.confirm_data_changes = true;
        let store = empty_store();
        match run_gate_decision(
            "DELETE FROM t",
            &ExecuteOrigin::UserRun,
            "tab-a",
            None,
            Some(&p),
            None,
            &store,
            None,
            now(),
        ) {
            RunGateDecision::ConfirmMutation { .. } => {}
            other => panic!("expected ConfirmMutation, got {other:?}"),
        }
    }

    #[test]
    fn required_tenant_block_refuses_proceed() {
        let mut p = profile();
        p.confirm_data_changes = true;
        let store = empty_store();
        match run_gate_decision(
            "SELECT 1",
            &ExecuteOrigin::UserRun,
            "tab-a",
            None,
            Some(&p),
            Some(
                "`orders` is tenant-scoped by `tenant_id`, but the statement has no `tenant_id` filter",
            ),
            &store,
            None,
            now(),
        ) {
            RunGateDecision::BlockTenant { .. } => {}
            other => panic!("expected BlockTenant, got {other:?}"),
        }
    }

    #[test]
    fn no_active_profile_proceeds() {
        let store = empty_store();
        assert_eq!(
            run_gate_decision(
                "DELETE FROM t",
                &ExecuteOrigin::UserRun,
                "tab-a",
                None,
                None,
                None,
                &store,
                None,
                now(),
            ),
            RunGateDecision::Proceed
        );
    }

    #[test]
    fn confirm_data_changes_requires_confirmation_for_delete() {
        let mut p = profile();
        p.confirm_data_changes = true;
        let store = empty_store();
        match run_gate_decision(
            "DELETE FROM t WHERE id = 1",
            &ExecuteOrigin::UserRun,
            "tab-a",
            None,
            Some(&p),
            None,
            &store,
            None,
            now(),
        ) {
            RunGateDecision::ConfirmMutation { has_unbounded, .. } => {
                assert!(!has_unbounded);
            }
            other => panic!("expected ConfirmMutation, got {other:?}"),
        }
        assert_eq!(
            run_gate_decision(
                "SELECT 1",
                &ExecuteOrigin::UserRun,
                "tab-a",
                None,
                Some(&p),
                None,
                &store,
                None,
                now(),
            ),
            RunGateDecision::Proceed
        );
    }

    #[test]
    fn block_all_but_select_requires_confirmation_for_delete() {
        let mut p = profile();
        p.block_all_but_select = true;
        let store = empty_store();
        match run_gate_decision(
            "DELETE FROM t",
            &ExecuteOrigin::UserRun,
            "tab-a",
            None,
            Some(&p),
            None,
            &store,
            None,
            now(),
        ) {
            RunGateDecision::ConfirmMutation { .. } => {}
            other => panic!("expected ConfirmMutation, got {other:?}"),
        }
    }

    #[test]
    fn unbounded_update_proceeds_by_default() {
        // Unbounded-statement protections are opt-in: a fresh profile allows
        // an UPDATE with no WHERE clause straight through.
        let p = profile();
        let store = empty_store();
        assert_eq!(
            run_gate_decision(
                "UPDATE t SET a = 1",
                &ExecuteOrigin::UserRun,
                "tab-a",
                None,
                Some(&p),
                None,
                &store,
                None,
                now(),
            ),
            RunGateDecision::Proceed
        );
    }

    #[test]
    fn redis_flush_confirmation_survives_the_permissive_default_profile() {
        let mut p = profile();
        p.database_type = sqlly_core::DatabaseType::Redis;
        let store = empty_store();
        let decision = run_gate_decision(
            "FLUSHDB",
            &ExecuteOrigin::UserRun,
            "tab-a",
            None,
            Some(&p),
            None,
            &store,
            None,
            now(),
        );
        assert!(
            matches!(
                decision,
                RunGateDecision::ConfirmMutation {
                    redis_wholesale: true,
                    has_unbounded: true,
                    ..
                }
            ),
            "{decision:?}"
        );

        p.confirm_redis_flush_commands = false;
        assert_eq!(
            run_gate_decision(
                "FLUSHDB",
                &ExecuteOrigin::UserRun,
                "tab-a",
                None,
                Some(&p),
                None,
                &store,
                None,
                now(),
            ),
            RunGateDecision::Proceed
        );
    }

    #[test]
    fn unbounded_update_confirms_when_protection_opted_in() {
        let mut p = profile();
        p.allow_unbounded_mutations = false;
        let store = empty_store();
        match run_gate_decision(
            "UPDATE t SET a = 1",
            &ExecuteOrigin::UserRun,
            "tab-a",
            None,
            Some(&p),
            None,
            &store,
            None,
            now(),
        ) {
            RunGateDecision::ConfirmMutation {
                has_unbounded: true,
                ..
            } => {}
            other => panic!("expected ConfirmMutation with unbounded, got {other:?}"),
        }
    }

    #[test]
    fn allow_unbounded_mutations_skips_confirmation() {
        let mut p = profile();
        p.allow_unbounded_mutations = true;
        let store = empty_store();
        assert_eq!(
            run_gate_decision(
                "UPDATE t SET a = 1",
                &ExecuteOrigin::UserRun,
                "tab-a",
                None,
                Some(&p),
                None,
                &store,
                None,
                now(),
            ),
            RunGateDecision::Proceed
        );
    }

    #[test]
    fn entity_only_select_only_still_requires_confirmation_at_gate() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = crate::connection::ConnectionStore::from_path(dir.path().join("conns.json"));
        store.upsert_client(crate::connection::ClientEntity {
            id: uuid::Uuid::new_v4(),
            name: "Acme".to_string(),
            color_hex: None,
            image_path: None,
            safety: crate::connection::SafetyFeatures {
                only_allow_select: true,
                ..Default::default()
            },
        });
        let mut p = profile();
        p.client = Some("Acme".to_string());
        match run_gate_decision(
            "DELETE FROM t",
            &ExecuteOrigin::UserRun,
            "tab-a",
            None,
            Some(&p),
            None,
            &store,
            None,
            now(),
        ) {
            RunGateDecision::ConfirmMutation { .. } => {}
            other => panic!("expected ConfirmMutation, got {other:?}"),
        }
    }

    #[test]
    fn production_locked_blocks_write_at_gate() {
        let p = production_profile();
        let store = production_store();
        match run_gate_decision(
            "UPDATE t SET a=1 WHERE id=1",
            &ExecuteOrigin::UserRun,
            "tab-a",
            None,
            Some(&p),
            None,
            &store,
            None,
            now(),
        ) {
            RunGateDecision::BlockProductionReadOnly { .. } => {}
            other => panic!("expected BlockProductionReadOnly, got {other:?}"),
        }
    }

    #[test]
    fn production_locked_allows_select() {
        let p = production_profile();
        let store = production_store();
        assert_eq!(
            run_gate_decision(
                "SELECT 1",
                &ExecuteOrigin::UserRun,
                "tab-a",
                None,
                Some(&p),
                None,
                &store,
                None,
                now(),
            ),
            RunGateDecision::Proceed
        );
    }

    #[test]
    fn kql_and_dax_queries_run_on_production_and_changes_do_not() {
        let decide = |profile: &sqlly_core::ConnectionProfile, text: &str| {
            let origin = ExecuteOrigin::UserRun;
            let store = production_store();
            run_gate_decision(
                text,
                &origin,
                "tab-a",
                None,
                Some(profile),
                None,
                &store,
                None,
                now(),
            )
        };
        let mut production = production_profile();
        production.database_type = sqlly_core::DatabaseType::Kusto;
        let refused =
            |decision| matches!(decision, RunGateDecision::BlockProductionReadOnly { .. });
        assert_eq!(
            decide(&production, "Events | take 2"),
            RunGateDecision::Proceed
        );
        assert!(refused(decide(&production, ".drop table Events")));

        let mut model = production.clone();
        model.database_type = sqlly_core::DatabaseType::AnalysisServices;
        for query in [
            "EVALUATE ROW(\"Sales\", [Total Sales])",
            "DEFINE MEASURE Sales[Twice] = 2 * [Total Sales] EVALUATE ROW(\"n\", [Twice])",
            "SELECT * FROM $SYSTEM.TMSCHEMA_TABLES",
            "SELECT [Measures].[Total Sales] ON COLUMNS FROM [Model]",
            "WITH MEMBER [Measures].[Twice] AS 2 SELECT [Measures].[Twice] ON COLUMNS FROM [Model]",
        ] {
            assert_eq!(decide(&model, query), RunGateDecision::Proceed, "{query}");
        }
        for change in [
            "ALTER CUBE CURRENTCUBE UPDATE DIMENSION x",
            "EVALUATE Sales; DROP TABLE Sales",
            r#"{"refresh": {"type": "full", "objects": [{"database": "Shop"}]}}"#,
            r#"<Process xmlns="http://schemas.microsoft.com/analysisservices/2003/engine"/>"#,
        ] {
            assert!(refused(decide(&model, change)), "{change}");
        }

        let mut asks = profile();
        asks.database_type = production.database_type;
        asks.confirm_data_changes = true;
        assert_eq!(decide(&asks, "Events | take 2"), RunGateDecision::Proceed);
        assert!(matches!(
            decide(&asks, ".drop table Events"),
            RunGateDecision::ConfirmMutation { .. }
        ));
    }

    #[test]
    fn production_unlocked_requires_confirmation_even_with_where() {
        let p = production_profile();
        let store = production_store();
        let unlock = WriteUnlock::start(UnlockWindow::FiveMinutes, now());
        match run_gate_decision(
            "UPDATE t SET a=1 WHERE id=1",
            &ExecuteOrigin::UserRun,
            "tab-a",
            None,
            Some(&p),
            None,
            &store,
            Some(&unlock),
            now(),
        ) {
            RunGateDecision::ConfirmMutation { production, .. } => {
                assert!(production);
            }
            other => panic!("expected ConfirmMutation, got {other:?}"),
        }
    }

    #[test]
    fn production_unlock_expired_blocks_again() {
        let p = production_profile();
        let store = production_store();
        let t0 = now();
        let unlock = WriteUnlock::start(UnlockWindow::OneMinute, t0);
        let expired = t0 + std::time::Duration::from_secs(61);
        match run_gate_decision(
            "UPDATE t SET a=1 WHERE id=1",
            &ExecuteOrigin::UserRun,
            "tab-a",
            None,
            Some(&p),
            None,
            &store,
            Some(&unlock),
            expired,
        ) {
            RunGateDecision::BlockProductionReadOnly { .. } => {}
            other => panic!("expected BlockProductionReadOnly, got {other:?}"),
        }
    }

    #[test]
    fn mutation_confirm_origin_still_proceeds_on_production() {
        let p = production_profile();
        let store = production_store();
        let unlock = WriteUnlock::start(UnlockWindow::FiveMinutes, now());
        assert_eq!(
            run_gate_decision(
                "UPDATE t SET a=1 WHERE id=1",
                &ExecuteOrigin::MutationConfirm {
                    sql: "UPDATE t SET a=1 WHERE id=1".to_string(),
                },
                "tab-a",
                None,
                Some(&p),
                None,
                &store,
                Some(&unlock),
                now(),
            ),
            RunGateDecision::Proceed
        );
    }

    #[test]
    fn tenant_block_wins_over_production() {
        let p = production_profile();
        let store = production_store();
        let unlock = WriteUnlock::start(UnlockWindow::FiveMinutes, now());
        match run_gate_decision(
            "UPDATE t SET a=1 WHERE id=1",
            &ExecuteOrigin::MutationConfirm {
                sql: "UPDATE t SET a=1 WHERE id=1".to_string(),
            },
            "tab-a",
            None,
            Some(&p),
            Some(
                "`orders` is tenant-scoped by `tenant_id`, but the statement has no `tenant_id` filter",
            ),
            &store,
            Some(&unlock),
            now(),
        ) {
            RunGateDecision::BlockTenant { .. } => {}
            other => panic!("expected BlockTenant, got {other:?}"),
        }
    }

    #[test]
    fn agent_grant_update_still_requires_mutation_confirmation() {
        let mut p = profile();
        p.confirm_data_changes = true;
        let store = empty_store();
        match run_gate_decision(
            "UPDATE t SET a = 1 WHERE id = 1",
            &ExecuteOrigin::AgentGrant {
                sql: "UPDATE t SET a = 1 WHERE id = 1".into(),
            },
            "tab-a",
            None,
            Some(&p),
            None,
            &store,
            None,
            now(),
        ) {
            RunGateDecision::ConfirmMutation { .. } => {}
            other => panic!("expected ConfirmMutation, got {other:?}"),
        }
    }

    #[test]
    fn an_approved_agent_change_opens_production_for_that_statement_only() {
        let p = production_profile();
        let store = production_store();
        let sql = "UPDATE t SET a = 1 WHERE id = 1";
        let approved = (
            "tab-a".to_string(),
            crate::agent_grant::WriteGrant::new(sql, &p),
        );
        let gate = |tab: &str, sql: &str| {
            let unlock = super::mcp_write_unlock(Some(&approved), tab, sql, &p);
            run_gate_decision(
                sql,
                &ExecuteOrigin::UserRun,
                tab,
                None,
                Some(&p),
                None,
                &store,
                unlock.as_ref(),
                now(),
            )
        };
        assert!(matches!(
            gate("tab-a", sql),
            RunGateDecision::ConfirmMutation {
                production: true,
                ..
            }
        ));
        for (tab, sql) in [("tab-a", "DELETE FROM t"), ("tab-b", sql)] {
            assert!(matches!(
                gate(tab, sql),
                RunGateDecision::BlockProductionReadOnly { .. }
            ));
        }
        let mut other = production_profile();
        other.id = sqlly_core::ConnectionId(uuid::Uuid::from_u128(99));
        assert!(super::mcp_write_unlock(Some(&approved), "tab-a", sql, &other).is_none());
    }

    #[test]
    fn override_false_profile_on_production_env_is_not_gated() {
        let mut p = production_profile();
        p.production_override = Some(false);
        let store = production_store();
        assert_eq!(
            run_gate_decision(
                "UPDATE t SET a=1 WHERE id=1",
                &ExecuteOrigin::UserRun,
                "tab-a",
                None,
                Some(&p),
                None,
                &store,
                None,
                now(),
            ),
            RunGateDecision::Proceed
        );
    }

    /// Unlocked production asks before everything that does more than read,
    /// and before nothing else.
    #[test]
    fn unlocked_production_asks_before_more_than_a_read() {
        use sqlly_core::DatabaseType as D;
        let store = production_store();
        let unlock = WriteUnlock::start(UnlockWindow::FiveMinutes, now());
        let gate = |db: D, environment: ConnectionEnvironment, sql: &str| {
            let mut to = profile();
            to.database_type = db;
            to.environment = environment;
            let origin = ExecuteOrigin::UserRun;
            let unlock = Some(&unlock);
            run_gate_decision(
                sql,
                &origin,
                "tab-a",
                None,
                Some(&to),
                None,
                &store,
                unlock,
                now(),
            )
        };
        for (db, sql) in [
            (D::SqlServer, "DROP TABLE t"),
            (D::SqlServer, "EXEC dbo.close_month"),
            (D::SqlServer, "SELECT * INTO copy FROM t"),
            (D::SqlServer, "CREATE PROCEDURE p AS SELECT 1"),
            (D::Postgres, "ALTER TABLE t ADD c int"),
            (D::Postgres, "GRANT SELECT ON t TO someone"),
            (D::MySql, "CALL close_month()"),
            (D::Sqlite, "SELECT 1; DROP TABLE t"),
            (D::Postgres, "BEGIN; DROP TABLE t; COMMIT"),
            (D::MySql, "SET GLOBAL max_connections = 5"),
        ] {
            match gate(db, ConnectionEnvironment::Production, sql) {
                RunGateDecision::ConfirmMutation { production, .. } => {
                    assert!(production, "{db:?}: {sql}")
                }
                other => panic!("{db:?}: {sql}: {other:?}"),
            }
            let elsewhere = gate(db, ConnectionEnvironment::Dev, sql);
            assert_eq!(elsewhere, RunGateDecision::Proceed, "{db:?}: {sql}");
        }
        for (db, sql) in [
            (D::SqlServer, "SELECT 1"),
            (D::SqlServer, "SET NOCOUNT ON; SELECT 1"),
            (D::Postgres, "WITH a AS (SELECT 1) SELECT * FROM a"),
            (D::Postgres, "-- nothing to run"),
            (D::SqlServer, "USE sales"),
            (D::SqlServer, "COMMIT"),
            (D::SqlServer, "ROLLBACK"),
            (D::Postgres, "SET search_path TO sales"),
            (D::MySql, "ROLLBACK"),
            (D::MySql, "SHOW TABLES"),
        ] {
            let read = gate(db, ConnectionEnvironment::Production, sql);
            assert_eq!(read, RunGateDecision::Proceed, "{db:?}: {sql}");
        }
    }

    #[test]
    fn multi_gate_refuses_empty_targets() {
        let store = empty_store();
        match super::multi_run_gate_decision(
            "SELECT 1",
            &ExecuteOrigin::UserRun,
            "tab-a",
            None,
            &[],
            None,
            &store,
            |_| None,
            now(),
        ) {
            super::MultiRunGate::Refuse { .. } => {}
            other => panic!("expected Refuse, got {other:?}"),
        }
    }

    #[test]
    fn multi_gate_single_select_on_dev_and_test_proceeds() {
        let mut dev = profile();
        dev.environment = ConnectionEnvironment::Dev;
        let mut test = profile();
        test.name = "test-db".into();
        test.environment = ConnectionEnvironment::Test;
        let store = empty_store();
        assert_eq!(
            super::multi_run_gate_decision(
                "SELECT 1",
                &ExecuteOrigin::UserRun,
                "tab-a",
                None,
                &[dev, test],
                None,
                &store,
                |_| None,
                now(),
            ),
            super::MultiRunGate::Proceed
        );
    }

    /// The warning about a missing WHERE, the production lock and "Run on
    /// several connections" find a change in parentheses, whatever the rest
    /// of the statement looks like.
    #[test]
    fn a_change_inside_a_with_meets_the_run_gate() {
        use sqlly_core::DatabaseType as D;
        let unbounded = [
            "WITH a AS (DELETE FROM t RETURNING *) SELECT count(*) FROM a;",
            "WITH a AS (UPDATE t SET x = 1 RETURNING *) SELECT count(*) FROM a WHERE id = 1;",
            "WITH a AS (UPDATE t SET x = 1 RETURNING id) UPDATE u SET x = 2 WHERE id = 1;",
            "INSERT INTO log SELECT id FROM (DELETE FROM t OUTPUT deleted.id) AS x WHERE id = 1;",
        ];
        let bounded = "WITH a AS (UPDATE t SET x = 1 WHERE id = 2 RETURNING id) UPDATE t SET x = 2 WHERE id = 1;";
        let store = production_store();
        for db in [
            D::Postgres,
            D::SqlServer,
            D::Sqlite,
            D::LibSql,
            D::DuckDb,
            D::MySql,
            D::Redshift,
        ] {
            let mut asks = profile();
            asks.database_type = db;
            asks.confirm_data_changes = true;
            let mut production = asks.clone();
            production.environment = ConnectionEnvironment::Production;
            let gate = |sql: &str, targets: &[sqlly_core::ConnectionProfile]| {
                super::multi_run_gate_decision(
                    sql,
                    &ExecuteOrigin::UserRun,
                    "tab-a",
                    None,
                    targets,
                    None,
                    &store,
                    |_| None,
                    now(),
                )
            };
            for sql in unbounded.into_iter().chain([bounded]) {
                match gate(sql, std::slice::from_ref(&asks)) {
                    super::MultiRunGate::Confirm { has_unbounded, .. } => {
                        assert_eq!(has_unbounded, sql != bounded, "{db:?}: {sql}");
                    }
                    other => panic!("{db:?}: {sql}: {other:?}"),
                }
                let locked = gate(sql, &[asks.clone(), production.clone()]);
                assert!(
                    matches!(locked, super::MultiRunGate::Refuse { .. }),
                    "{db:?}, production: {sql}: {locked:?}"
                );
            }
        }
    }

    #[test]
    fn multi_gate_delete_on_any_target_confirms_and_lists_names() {
        let mut a = profile();
        a.name = "alpha".into();
        a.confirm_data_changes = true;
        let mut b = profile();
        b.name = "beta".into();
        b.confirm_data_changes = true;
        let store = empty_store();
        match super::multi_run_gate_decision(
            "DELETE FROM t",
            &ExecuteOrigin::UserRun,
            "tab-a",
            None,
            &[a, b],
            None,
            &store,
            |_| None,
            now(),
        ) {
            super::MultiRunGate::Confirm { target_names, .. } => {
                assert_eq!(target_names, vec!["alpha", "beta"]);
            }
            other => panic!("expected Confirm, got {other:?}"),
        }
    }

    #[test]
    fn multi_gate_production_target_requires_confirm_for_data_change() {
        let mut prod = production_profile();
        prod.confirm_data_changes = true;
        let store = production_store();
        let unlock = WriteUnlock::start(UnlockWindow::FiveMinutes, now());
        match super::multi_run_gate_decision(
            "DELETE FROM t",
            &ExecuteOrigin::UserRun,
            "tab-a",
            None,
            &[prod],
            None,
            &store,
            |_| Some(&unlock),
            now(),
        ) {
            super::MultiRunGate::Confirm { .. } => {}
            other => panic!("expected Confirm, got {other:?}"),
        }
    }

    #[test]
    fn multi_gate_tenant_block_refuses_whole_run() {
        let mut a = profile();
        a.name = "alpha".into();
        let mut b = profile();
        b.name = "beta".into();
        let store = empty_store();
        match super::multi_run_gate_decision(
            "SELECT 1",
            &ExecuteOrigin::UserRun,
            "tab-a",
            None,
            &[a, b],
            Some(
                "`orders` is tenant-scoped by `tenant_id`, but the statement has no `tenant_id` filter",
            ),
            &store,
            |_| None,
            now(),
        ) {
            super::MultiRunGate::Refuse { .. } => {}
            other => panic!("expected Refuse, got {other:?}"),
        }
    }

    #[test]
    fn multi_gate_mutation_confirm_origin_proceeds() {
        let mut a = profile();
        a.confirm_data_changes = true;
        let store = empty_store();
        assert_eq!(
            super::multi_run_gate_decision(
                "DELETE FROM t",
                &ExecuteOrigin::MutationConfirm {
                    sql: "DELETE FROM t".into(),
                },
                "tab-a",
                None,
                &[a],
                None,
                &store,
                |_| None,
                now(),
            ),
            super::MultiRunGate::Proceed
        );
    }
}

#[cfg(test)]
mod apply_include_statistics_tests {
    use super::apply_include_statistics;
    use crate::session_stats::{StatsDialect, wrap_mysql_session_stats, wrap_tds_session_stats};
    use sqlly_lang::sqlmodel::ConnectionKind;

    #[test]
    fn tds_select_is_wrapped_when_enabled() {
        let (sql, dialect) = apply_include_statistics("SELECT 1", ConnectionKind::Tds, true, false);
        assert_eq!(dialect, Some(StatsDialect::Tds));
        assert!(sql.contains("@@SPID"), "{sql}");
        assert!(sql.contains("SELECT 1"), "{sql}");
    }

    #[test]
    fn tds_batch_lead_ddl_is_not_wrapped() {
        let sql_text = "CREATE PROCEDURE dbo.p AS SELECT 1";
        let (sql, dialect) = apply_include_statistics(sql_text, ConnectionKind::Tds, true, false);
        assert_eq!(dialect, None);
        assert_eq!(sql, sql_text);
    }

    #[test]
    fn mysql_select_is_wrapped_when_enabled() {
        let (sql, dialect) =
            apply_include_statistics("SELECT 1", ConnectionKind::MySqlWire, true, false);
        assert_eq!(dialect, Some(StatsDialect::MySql));
        assert_eq!(sql, wrap_mysql_session_stats("SELECT 1"));
    }

    #[test]
    fn disabled_or_postgres_leaves_sql_unchanged() {
        let (sql, dialect) =
            apply_include_statistics("SELECT 1", ConnectionKind::Tds, false, false);
        assert_eq!(dialect, None);
        assert_eq!(sql, "SELECT 1");

        let (sql, dialect) =
            apply_include_statistics("SELECT 1", ConnectionKind::PostgresWire, true, false);
        assert_eq!(dialect, None);
        assert_eq!(sql, "SELECT 1");
    }

    #[test]
    fn tds_wrap_matches_session_stats_helper() {
        let (sql, _) = apply_include_statistics("SELECT 1", ConnectionKind::Tds, true, false);
        assert_eq!(sql, wrap_tds_session_stats("SELECT 1"));
    }

    #[test]
    fn proc_mode_active_skips_statistics_wrap() {
        let sql_text = "SELECT 1";
        let (sql, dialect) = apply_include_statistics(sql_text, ConnectionKind::Tds, true, true);
        assert_eq!(dialect, None);
        assert_eq!(sql, sql_text);
    }
}

#[cfg(test)]
mod execute_sql_resolution_tests {
    use super::{
        BufferSqlInput, ExecuteOrigin, ParamRegion, apply_query_param_substitution,
        executed_buffer_span, resolve_buffer_sql, sql_for_execute_origin,
    };
    use sqlly_core::DatabaseType;

    #[test]
    fn user_runs_reveal_results_but_background_runs_do_not() {
        let sql = "SELECT 1".to_string();
        assert!(ExecuteOrigin::UserRun.reveals_results());
        assert!(ExecuteOrigin::AiRun.reveals_results());
        assert!(ExecuteOrigin::MutationConfirm { sql: sql.clone() }.reveals_results());
        assert!(ExecuteOrigin::AgentGrant { sql: sql.clone() }.reveals_results());
        assert!(!ExecuteOrigin::AutoRefresh { sql: sql.clone() }.reveals_results());
        assert!(
            !ExecuteOrigin::NotebookCell {
                cell_id: "c1".into(),
                sql,
                target: crate::notebook::connection::CellRunTarget {
                    profile_id: None,
                    read_only: true,
                    timeout_seconds: None,
                    local: false,
                },
            }
            .reveals_results()
        );
    }

    #[test]
    fn selection_nonempty_wins_over_buffer() {
        let buffer = "SELECT 1;\nSELECT 2;";
        let start = buffer.find("SELECT 2").unwrap();
        let (sql, region_start) = resolve_buffer_sql(&BufferSqlInput {
            command_lines: false,
            document_store: None,
            origin: &ExecuteOrigin::UserRun,
            proc_mode_active: false,
            selection_range: Some(start..buffer.len()),
            buffer_text: buffer,
            cursor_offset: 0,
            run_current_statement: false,
            forced_statement_offset: None,
            selected_batch: None,
            dialect: sqlly_lang::sqlmodel::Dialect::SqlServer,
        });
        assert_eq!(sql, "SELECT 2;");
        assert_eq!(region_start, start);
    }

    // Regression: https://github.com/pawelsalawa/sqlitestudio/issues/5546 (a
    // default "run only the statement under the cursor" stranded a
    // BEGIN … COMMIT batch so it never executed as a unit).
    #[test]
    fn default_run_sends_a_whole_transaction_batch() {
        let buffer = "BEGIN TRANSACTION;\nCREATE TABLE t (id INTEGER);\n\
                      INSERT INTO t VALUES (1);\nCOMMIT TRANSACTION;";
        let defaults = crate::app::toolbar::QueryToolbarState::default();
        assert!(!defaults.run_current_statement);
        let cursor = buffer.find("INSERT").unwrap();
        let (sql, start) = resolve_buffer_sql(&BufferSqlInput {
            command_lines: false,
            document_store: None,
            origin: &ExecuteOrigin::UserRun,
            proc_mode_active: false,
            selection_range: None,
            buffer_text: buffer,
            cursor_offset: cursor,
            run_current_statement: defaults.run_current_statement,
            forced_statement_offset: None,
            selected_batch: None,
            dialect: sqlly_lang::sqlmodel::Dialect::Sqlite,
        });
        assert_eq!(sql, buffer);
        assert_eq!(start, 0);
    }

    #[test]
    fn empty_selection_falls_through_to_buffer_or_statement() {
        let buffer = "SELECT 1;\nSELECT 2;";
        let (whole, whole_start) = resolve_buffer_sql(&BufferSqlInput {
            command_lines: false,
            document_store: None,
            origin: &ExecuteOrigin::UserRun,
            proc_mode_active: false,
            selection_range: Some(0..0),
            buffer_text: buffer,
            cursor_offset: 0,
            run_current_statement: false,
            forced_statement_offset: None,
            selected_batch: None,
            dialect: sqlly_lang::sqlmodel::Dialect::SqlServer,
        });
        assert_eq!(whole, buffer);
        assert_eq!(whole_start, 0);

        let cursor = buffer.find("SELECT 2").unwrap();
        let (statement, statement_start) = resolve_buffer_sql(&BufferSqlInput {
            command_lines: false,
            document_store: None,
            origin: &ExecuteOrigin::UserRun,
            proc_mode_active: false,
            selection_range: None,
            buffer_text: buffer,
            cursor_offset: cursor,
            run_current_statement: true,
            forced_statement_offset: None,
            selected_batch: None,
            dialect: sqlly_lang::sqlmodel::Dialect::SqlServer,
        });
        // The dialect-aware splitter tiles the buffer and assigns the newline
        // after a terminator to the preceding statement, so the current
        // statement is "SELECT 2;" starting just past "SELECT 1;\n".
        assert_eq!(statement, "SELECT 2;");
        assert_eq!(statement_start, "SELECT 1;\n".len());
    }

    /// The "current statement" option goes by the caret; the play button and
    /// "Run Statement" by the offset they pass, without the option.
    #[test]
    fn a_statement_with_a_change_inside_runs_whole() {
        let statement = "WITH a AS (\n  UPDATE t SET note = 'first' WHERE id = 2 RETURNING id\n)\n\
             UPDATE t SET note = 'changed' WHERE id = 1;";
        let buffer = format!("SELECT 1;\n{statement}");
        let start = "SELECT 1;\n".len();
        for at in [start, start + 20, buffer.len() - 5, buffer.len()] {
            for (option, forced) in [(true, None), (false, Some(at))] {
                let input = BufferSqlInput {
                    command_lines: false,
                    document_store: None,
                    origin: &ExecuteOrigin::UserRun,
                    proc_mode_active: false,
                    selection_range: None,
                    buffer_text: &buffer,
                    cursor_offset: at,
                    run_current_statement: option,
                    forced_statement_offset: forced,
                    selected_batch: None,
                    dialect: sqlly_lang::sqlmodel::Dialect::Postgres,
                };
                let (sql, _) = resolve_buffer_sql(&input);
                assert_eq!(sql.trim(), statement, "at {at}, option {option}");
            }
        }
    }

    #[test]
    fn forced_statement_offset_wins_over_cursor() {
        let buffer = "SELECT 1;\nSELECT 2;";
        let start = buffer.find("SELECT 2").unwrap();
        let (sql, region_start) = resolve_buffer_sql(&BufferSqlInput {
            command_lines: false,
            document_store: None,
            origin: &ExecuteOrigin::UserRun,
            proc_mode_active: false,
            selection_range: Some(0..buffer.len()),
            buffer_text: buffer,
            cursor_offset: 0,
            run_current_statement: false,
            forced_statement_offset: Some(start),
            selected_batch: None,
            dialect: sqlly_lang::sqlmodel::Dialect::SqlServer,
        });
        let (expected_start, expected_end) =
            crate::mutation_review::statement_span_at(buffer, start);
        assert_eq!(sql, buffer[expected_start..expected_end]);
        assert_eq!(region_start, expected_start);
        assert!(sql.contains("SELECT 2"));
        assert!(!sql.contains("SELECT 1"));
    }

    #[test]
    fn executed_buffer_span_reports_selection_then_statement_then_whole() {
        let buffer = "SELECT 1;\nSELECT 2;";
        let sel_start = buffer.find("SELECT 2").unwrap();
        let selection = executed_buffer_span(&BufferSqlInput {
            command_lines: false,
            document_store: None,
            origin: &ExecuteOrigin::UserRun,
            proc_mode_active: false,
            selection_range: Some(sel_start..buffer.len()),
            buffer_text: buffer,
            cursor_offset: 0,
            run_current_statement: false,
            forced_statement_offset: None,
            selected_batch: None,
            dialect: sqlly_lang::sqlmodel::Dialect::SqlServer,
        });
        assert_eq!(selection, Some((sel_start, buffer.len())));

        let cursor = sel_start;
        let statement = executed_buffer_span(&BufferSqlInput {
            command_lines: false,
            document_store: None,
            origin: &ExecuteOrigin::UserRun,
            proc_mode_active: false,
            selection_range: None,
            buffer_text: buffer,
            cursor_offset: cursor,
            run_current_statement: true,
            forced_statement_offset: None,
            selected_batch: None,
            dialect: sqlly_lang::sqlmodel::Dialect::SqlServer,
        });
        assert_eq!(
            statement,
            Some(crate::mutation_review::statement_span_at(buffer, cursor))
        );

        let whole = executed_buffer_span(&BufferSqlInput {
            command_lines: false,
            document_store: None,
            origin: &ExecuteOrigin::UserRun,
            proc_mode_active: false,
            selection_range: None,
            buffer_text: buffer,
            cursor_offset: 0,
            run_current_statement: false,
            forced_statement_offset: None,
            selected_batch: None,
            dialect: sqlly_lang::sqlmodel::Dialect::SqlServer,
        });
        assert_eq!(whole, Some((0, buffer.len())));

        let confirm = executed_buffer_span(&BufferSqlInput {
            command_lines: false,
            document_store: None,
            origin: &ExecuteOrigin::MutationConfirm {
                sql: "SELECT 1".into(),
            },
            proc_mode_active: false,
            selection_range: None,
            buffer_text: buffer,
            cursor_offset: 0,
            run_current_statement: false,
            forced_statement_offset: None,
            selected_batch: None,
            dialect: sqlly_lang::sqlmodel::Dialect::SqlServer,
        });
        assert_eq!(confirm, None);
    }

    #[test]
    fn notebook_cell_resolve_buffer_sql_is_empty() {
        let (sql, start) = resolve_buffer_sql(&BufferSqlInput {
            command_lines: false,
            document_store: None,
            origin: &ExecuteOrigin::NotebookCell {
                cell_id: "cell_1".into(),
                sql: "SELECT 1".into(),
                target: crate::notebook::connection::CellRunTarget {
                    profile_id: None,
                    read_only: true,
                    timeout_seconds: None,
                    local: false,
                },
            },
            proc_mode_active: false,
            selection_range: None,
            buffer_text: "SELECT buffer",
            cursor_offset: 0,
            run_current_statement: false,
            forced_statement_offset: None,
            selected_batch: None,
            dialect: sqlly_lang::sqlmodel::Dialect::SqlServer,
        });
        assert_eq!(sql, "");
        assert_eq!(start, 0);
    }

    #[test]
    fn proc_mode_ignores_selection() {
        let buffer = "CREATE PROC dbo.p AS SELECT 1";
        let start = buffer.find("SELECT 1").unwrap();
        let (sql, region_start) = resolve_buffer_sql(&BufferSqlInput {
            command_lines: false,
            document_store: None,
            origin: &ExecuteOrigin::UserRun,
            proc_mode_active: true,
            selection_range: Some(start..buffer.len()),
            buffer_text: buffer,
            cursor_offset: 0,
            run_current_statement: false,
            forced_statement_offset: None,
            selected_batch: None,
            dialect: sqlly_lang::sqlmodel::Dialect::SqlServer,
        });
        assert_eq!(sql, buffer);
        assert_eq!(region_start, 0);
    }

    #[test]
    fn mutation_confirm_leaves_buffer_empty_for_origin_override() {
        let buffer = "DELETE FROM edited";
        let (resolved, region_start) = resolve_buffer_sql(&BufferSqlInput {
            command_lines: false,
            document_store: None,
            origin: &ExecuteOrigin::MutationConfirm {
                sql: "DELETE FROM snapshotted".to_string(),
            },
            proc_mode_active: false,
            selection_range: None,
            buffer_text: buffer,
            cursor_offset: 0,
            run_current_statement: false,
            forced_statement_offset: None,
            selected_batch: None,
            dialect: sqlly_lang::sqlmodel::Dialect::SqlServer,
        });
        assert!(resolved.is_empty());
        assert_eq!(region_start, 0);
        assert_eq!(
            sql_for_execute_origin(
                &ExecuteOrigin::MutationConfirm {
                    sql: "DELETE FROM snapshotted".to_string(),
                },
                &resolved,
            ),
            "DELETE FROM snapshotted"
        );
    }

    #[test]
    fn auto_refresh_uses_remembered_sql_not_buffer() {
        let buffer = "SELECT 'from buffer'";
        let remembered = "SELECT 'from last run'";
        let (resolved, region_start) = resolve_buffer_sql(&BufferSqlInput {
            command_lines: false,
            document_store: None,
            origin: &ExecuteOrigin::AutoRefresh {
                sql: remembered.to_string(),
            },
            proc_mode_active: false,
            selection_range: Some(0..buffer.len()),
            buffer_text: buffer,
            cursor_offset: 0,
            run_current_statement: false,
            forced_statement_offset: None,
            selected_batch: None,
            dialect: sqlly_lang::sqlmodel::Dialect::SqlServer,
        });
        assert!(resolved.is_empty());
        assert_eq!(region_start, 0);
        assert_eq!(
            sql_for_execute_origin(
                &ExecuteOrigin::AutoRefresh {
                    sql: remembered.to_string(),
                },
                &resolved,
            ),
            remembered
        );
        let substituted = apply_query_param_substitution(
            &ExecuteOrigin::AutoRefresh {
                sql: remembered.to_string(),
            },
            false,
            remembered,
            "-- sqlly param: @id int\nSELECT @id",
            ParamRegion {
                start: 0,
                detect_placeholders: true,
            },
            DatabaseType::SqlServer,
            &[("@id".into(), "7".into())],
        )
        .unwrap();
        assert_eq!(substituted, remembered);
    }

    #[test]
    fn param_substitution_applies_to_selection_using_full_buffer_specs() {
        let buffer = "-- sqlly param: @id int\nSELECT @id;\nSELECT 99;";
        let selection = "SELECT @id;";
        let out = apply_query_param_substitution(
            &ExecuteOrigin::UserRun,
            false,
            selection,
            buffer,
            ParamRegion {
                start: 0,
                detect_placeholders: true,
            },
            DatabaseType::SqlServer,
            &[("@id".into(), "7".into())],
        )
        .unwrap();
        assert_eq!(out, "SELECT 7;");
    }

    fn run_placeholders(
        user_sql: &str,
        buffer: &str,
        start: usize,
        db: DatabaseType,
        values: &[(&str, &str)],
    ) -> Result<String, crate::query_params::ParamRunError> {
        let values: Vec<(String, String)> = values
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        apply_query_param_substitution(
            &ExecuteOrigin::UserRun,
            false,
            user_sql,
            buffer,
            ParamRegion {
                start,
                detect_placeholders: true,
            },
            db,
            &values,
        )
    }

    // Chat2DB #2944 (its author reported the same gap to us): `:id` used to
    // reach MariaDB as written and fail with a syntax error near `:id`.
    #[test]
    fn named_placeholder_runs_with_its_value_on_mariadb() {
        let sql = "SELECT *\nFROM beneficiaries\nWHERE id = :id;";
        let out = run_placeholders(sql, sql, 0, DatabaseType::MariaDb, &[(":id", "42")]).unwrap();
        assert_eq!(out, "SELECT *\nFROM beneficiaries\nWHERE id = 42;");
        let out =
            run_placeholders(sql, sql, 0, DatabaseType::MariaDb, &[(":id", "O'Brien")]).unwrap();
        assert_eq!(out, "SELECT *\nFROM beneficiaries\nWHERE id = 'O''Brien';");
    }

    #[test]
    fn missing_placeholder_value_blocks_and_focuses_its_row() {
        let sql = "SELECT * FROM t WHERE client_id = :client_id AND status = :status";
        let err =
            run_placeholders(sql, sql, 0, DatabaseType::MySql, &[(":client_id", "7")]).unwrap_err();
        assert_eq!(err.focus.as_deref(), Some(":status"));
        assert!(err.message.contains(":status"), "{}", err.message);
    }

    #[test]
    fn positional_placeholders_keep_whole_buffer_numbering_for_one_statement() {
        let buffer = "SELECT * FROM a WHERE x = ?;\nSELECT * FROM b WHERE y = ? AND z = ?;";
        let start = buffer.find("SELECT * FROM b").unwrap();
        let out = run_placeholders(
            &buffer[start..],
            buffer,
            start,
            DatabaseType::MySql,
            &[("?2", "5"), ("?3", "active")],
        )
        .unwrap();
        assert_eq!(out, "SELECT * FROM b WHERE y = 5 AND z = 'active';");
    }

    #[test]
    fn an_empty_row_for_another_statement_does_not_block_this_one() {
        let buffer = "SELECT :a;\nSELECT :b;";
        let start = buffer.find("SELECT :b").unwrap();
        let out = run_placeholders(
            &buffer[start..],
            buffer,
            start,
            DatabaseType::MySql,
            &[(":b", "1")],
        )
        .unwrap();
        assert_eq!(out, "SELECT 1;");
    }

    #[test]
    fn placeholder_detection_off_sends_sql_as_written() {
        let sql = "SELECT * FROM t WHERE id = :id";
        let out = apply_query_param_substitution(
            &ExecuteOrigin::UserRun,
            false,
            sql,
            sql,
            ParamRegion {
                start: 0,
                detect_placeholders: false,
            },
            DatabaseType::MySql,
            &[],
        )
        .unwrap();
        assert_eq!(out, sql);
    }

    #[test]
    fn directive_types_a_colon_placeholder() {
        let buffer = "-- sqlly param: :since date\nSELECT * FROM t WHERE created >= :since";
        let start = buffer.find("SELECT").unwrap();
        let err = run_placeholders(
            &buffer[start..],
            buffer,
            start,
            DatabaseType::Postgres,
            &[(":since", "soon")],
        )
        .unwrap_err();
        assert_eq!(err.focus.as_deref(), Some(":since"));
        let out = run_placeholders(
            &buffer[start..],
            buffer,
            start,
            DatabaseType::Postgres,
            &[(":since", "2026-11-01")],
        )
        .unwrap();
        assert_eq!(out, "SELECT * FROM t WHERE created >= '2026-11-01'");
    }

    #[test]
    fn param_substitution_skipped_in_proc_mode_and_mutation_confirm() {
        let buffer = "-- sqlly param: @id int\nSELECT @id";
        let proc_sql = apply_query_param_substitution(
            &ExecuteOrigin::UserRun,
            true,
            "SELECT @id",
            buffer,
            ParamRegion {
                start: 0,
                detect_placeholders: true,
            },
            DatabaseType::SqlServer,
            &[("@id".into(), "7".into())],
        )
        .unwrap();
        assert_eq!(proc_sql, "SELECT @id");

        let confirm_sql = apply_query_param_substitution(
            &ExecuteOrigin::MutationConfirm {
                sql: "SELECT @id".to_string(),
            },
            false,
            "SELECT @id",
            buffer,
            ParamRegion {
                start: 0,
                detect_placeholders: true,
            },
            DatabaseType::SqlServer,
            &[],
        )
        .unwrap();
        assert_eq!(confirm_sql, "SELECT @id");
    }

    #[test]
    fn cancel_clears_proc_running_flag() {
        use super::take_proc_mode_running;
        let mut running = true;
        assert!(take_proc_mode_running(&mut running));
        assert!(!running);
        assert!(!take_proc_mode_running(&mut running));
    }

    #[test]
    fn selected_batch_beats_selection_and_toggle() {
        let buffer = "SELECT 1;\nSELECT 2;";
        let batch = "SELECT 2;";
        let start = buffer.find(batch).unwrap();
        let (sql, region_start) = resolve_buffer_sql(&BufferSqlInput {
            command_lines: false,
            document_store: None,
            origin: &ExecuteOrigin::UserRun,
            proc_mode_active: false,
            selection_range: Some(0..buffer.len()),
            buffer_text: buffer,
            cursor_offset: 0,
            run_current_statement: true,
            forced_statement_offset: None,
            selected_batch: Some((batch, start)),
            dialect: sqlly_lang::sqlmodel::Dialect::SqlServer,
        });
        assert_eq!(sql, batch);
        assert_eq!(region_start, start);
    }
}

#[cfg(test)]
mod run_label_tests {
    use super::{RunLabelInput, run_label};

    #[test]
    fn label_cancel_wins() {
        let (text, _) = run_label(RunLabelInput {
            running: true,
            proc_mode: false,
            has_selection: true,
            run_current_statement: true,
            statement_count: 5,
            file_backed: true,
        });
        assert_eq!(text, "Cancel");
    }

    #[test]
    fn label_selection_beats_statement() {
        let (text, _) = run_label(RunLabelInput {
            running: false,
            proc_mode: false,
            has_selection: true,
            run_current_statement: true,
            statement_count: 3,
            file_backed: false,
        });
        assert_eq!(text, "Run selection");
    }

    #[test]
    fn label_all_counts_statements() {
        let (text, tip) = run_label(RunLabelInput {
            running: false,
            proc_mode: false,
            has_selection: false,
            run_current_statement: false,
            statement_count: 4,
            file_backed: false,
        });
        assert_eq!(text, "Run all (4)");
        assert!(tip.contains('4'));
    }

    #[test]
    fn label_file() {
        let (text, _) = run_label(RunLabelInput {
            running: false,
            proc_mode: false,
            has_selection: false,
            run_current_statement: false,
            statement_count: 1,
            file_backed: true,
        });
        assert_eq!(text, "Run file");
    }

    #[test]
    fn label_single_statement_is_run() {
        let (text, _) = run_label(RunLabelInput {
            running: false,
            proc_mode: false,
            has_selection: false,
            run_current_statement: false,
            statement_count: 1,
            file_backed: false,
        });
        assert_eq!(text, "Run");
    }
}

impl AppView {
    pub(super) fn confirm_mutation(&mut self, cx: &mut Context<Self>) {
        // Leave the review in place while re-entering execute_query: its
        // confirmation gate only fires when `pending.mutation_review` is
        // None, so taking it here would re-analyze the SQL and pop the same
        // dialog again (Execute would never actually execute). The review is
        // cleared in spawn_query_execution once the query is really running.
        if let Some(review) = self.pending.mutation_review.clone() {
            // Fail closed: a required review that has not been generated yet
            // (or failed — which dismisses the dialog) can never be confirmed
            // past. The Execute button is disabled in that state too; this
            // guards the keyboard/palette path.
            if review.ai_review_required && review.ai_explanation.is_none() {
                self.set_status(
                    StatusLevel::Info,
                    crate::localization::text("shell.execute.waiting_for_required_ai_review"),
                );
                cx.notify();
                return;
            }
            if self.drops_review_for_other_connection(&review, cx) {
                return;
            }
            self.log.log_error(
                "mutation",
                &format!("User confirmed mutation: {}", review.bottom_line),
            );
            if review.redis_wholesale
                && review.skip_flush
                && let Some(id) = review.profile_id
            {
                let store = crate::connection::ConnectionStore::global();
                if let Some(mut profile) = store.get(id) {
                    profile.confirm_redis_flush_commands = false;
                    store.update(id, profile);
                }
            }
            if review.debugger {
                self.pending.mutation_review = None;
                #[cfg(not(target_arch = "wasm32"))]
                if let Some(tab_idx) = self.tab_index_by_id(&review.tab_id) {
                    self.answer_debug_review(tab_idx, review.sql, Ok(()), cx);
                }
                cx.notify();
                return;
            }
            if let Some(tab_idx) = self.tab_index_by_id(&review.tab_id) {
                let mut refused = None;
                if let Some(targets) = &review.multi_targets {
                    let target_ids = targets.iter().map(|to| to.connection().to_string());
                    let target_ids: Vec<String> = target_ids.collect();
                    self.execute_query_on_targets(
                        tab_idx,
                        target_ids,
                        ExecuteOrigin::MutationConfirm {
                            sql: review.sql.clone(),
                        },
                        cx,
                    );
                } else {
                    refused = self.execute_or_refusal(
                        tab_idx,
                        ExecuteOrigin::MutationConfirm {
                            sql: review.sql.clone(),
                        },
                        cx,
                    );
                }
                self.notebook_review_confirmed(tab_idx, &review, refused, cx);
            }
        }
    }

    /// A notebook cell's review closed without running it: the cell did
    /// not start, so its notebook moves on instead of waiting for it.
    pub(super) fn notebook_review_dropped(
        &mut self,
        review: &PendingMutationReview,
        message: sqlly_core::DisplayMessage,
        cx: &mut Context<Self>,
    ) {
        let Some(cell) = review.notebook_cell.clone() else {
            return;
        };
        let Some(nb) = self
            .tab_index_by_id(&review.tab_id)
            .and_then(|i| self.tabs.get(i))
            .and_then(|t| t.notebook.clone())
        else {
            return;
        };
        nb.update(cx, |nb, cx| {
            nb.dispatch_result(
                &cell,
                crate::notebook::view::DispatchOutcome::NotStarted(message),
                cx,
            )
        });
    }

    /// A confirmed notebook cell is now running: tell its notebook, so the
    /// cell leaves Awaiting approval and the cells held behind it go ahead.
    fn notebook_review_confirmed(
        &mut self,
        tab_idx: usize,
        review: &PendingMutationReview,
        refused: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let Some(cell) = review.notebook_cell.clone() else {
            return;
        };
        let Some((nb, editor)) = self
            .tabs
            .get(tab_idx)
            .and_then(|t| Some((t.notebook.clone()?, t.editor.clone())))
        else {
            return;
        };
        let results = nb
            .read(cx)
            .cell_run_targets(&cell, &editor)
            .map(|(_, results)| results);
        let outcome = if results.is_some_and(|r| self.is_under_way(tab_idx, &r, cx)) {
            crate::notebook::view::DispatchOutcome::Started
        } else if self.tabs[tab_idx].transaction_mode == crate::tabs::TransactionMode::Manual
            && let Some(reason) = refused
        {
            // Execute there would now run the cell outside the notebook's run.
            self.pending.mutation_review = None;
            // As on Cancel: not for the next, unrelated run.
            self.execute_rollback_bypass_once = false;
            crate::notebook::view::DispatchOutcome::NotStarted(sqlly_core::DisplayMessage::raw(
                reason,
            ))
        } else {
            return;
        };
        nb.update(cx, |nb, cx| nb.dispatch_result(&cell, outcome, cx));
    }

    /// Generate the ADR-008 AI review for an armed mutation dialog on the
    /// local AI runtime. Fail-closed: any failure (unreachable runtime, bad
    /// model, timeout, empty review) dismisses the dialog and the query does
    /// not run. Stale completions (dialog cancelled or re-armed) are dropped
    /// by the generation token.
    pub(super) fn spawn_ai_mutation_review(
        &mut self,
        sql: String,
        generation: u64,
        cx: &mut Context<Self>,
    ) {
        let sql = super::fk_follow::without_followed_keys(None, &sql);
        let model = self.ai_summary_model.clone();
        let (tx, rx) = tokio::sync::oneshot::channel::<Result<String, String>>();
        cx.background_spawn(async move {
            crate::tokio_handle()
                .spawn(async move {
                    let result = crate::ai_review::generate_review(
                        &crate::query_ai_summary::local_runtime_base_url(),
                        &model,
                        &sql,
                    )
                    .await;
                    let _ = tx.send(result);
                })
                .await
                .ok();
        })
        .detach();

        let async_cx = cx.to_async();
        let weak_self = cx.weak_entity();
        cx.spawn(async move |_this, _cx| {
            let Ok(result) = rx.await else { return };
            let mut cx = async_cx.clone();
            weak_self
                .update(&mut cx, |this, cx| {
                    let still_mutation = this
                        .pending
                        .mutation_review
                        .as_ref()
                        .is_some_and(|r| r.ai_generation == generation);
                    let still_staged = this
                        .pending
                        .staged_save
                        .as_ref()
                        .is_some_and(|r| r.ai_generation == generation);
                    if !still_mutation && !still_staged {
                        return;
                    }
                    match result {
                        Ok(explanation) => {
                            if still_mutation
                                && let Some(review) = this.pending.mutation_review.as_mut()
                            {
                                review.ai_explanation = Some(explanation.clone());
                            }
                            if still_staged {
                                if let Some(save) = this.pending.staged_save.as_mut() {
                                    save.ai_explanation = Some(explanation);
                                }
                                this.set_status(
                                    StatusLevel::Info,
                                    crate::localization::text("shell.execute.ai_review_ready_save"),
                                );
                            } else {
                                this.set_status(
                                    StatusLevel::Info,
                                    crate::localization::text("shell.execute.ai_review_ready_run"),
                                );
                            }
                        }
                        Err(e) => {
                            if still_mutation
                                && let Some(review) = this.pending.mutation_review.take()
                            {
                                // As on Cancel.
                                this.execute_rollback_bypass_once = false;
                                this.forget_database_rename(&review.tab_id);
                                this.notebook_review_dropped(
                                    &review,
                                    sqlly_core::DisplayMessage::raw(e.clone()),
                                    cx,
                                );
                            }
                            if still_staged {
                                this.pending.staged_save = None;
                            }
                            this.set_status(
                                StatusLevel::Error,
                                crate::localization::format(
                                    "shell.execute.ai_review_unavailable",
                                    &[("error", &e)],
                                ),
                            );
                        }
                    }
                    cx.notify();
                })
                .ok();
        })
        .detach();
    }

    pub(super) fn cancel_mutation(&mut self, cx: &mut Context<Self>) {
        let tab_id = self
            .pending
            .mutation_review
            .as_ref()
            .map(|review| review.tab_id.clone());
        if let Some(tab_id) = tab_id {
            self.forget_database_rename(&tab_id);
            // MCP pending-write rejection is native-only (`mcp_proposals`).
            #[cfg(not(target_arch = "wasm32"))]
            self.reject_mcp_pending_write_if_tab(&tab_id, "user declined");
        }
        let review = self.pending.mutation_review.take();
        // A bypass armed for this run must not survive a cancel and silently
        // disable the rollback wrap on the next, unrelated run.
        self.execute_rollback_bypass_once = false;
        if let Some(review) = &review
            && let Some(cell) = review.notebook_cell.clone()
            && let Some(nb) = self
                .tab_index_by_id(&review.tab_id)
                .and_then(|i| self.tabs.get(i))
                .and_then(|t| t.notebook.clone())
        {
            let message = crate::localization::deferred_text("shell.execute.mutation_cancelled");
            nb.update(cx, |nb, cx| {
                nb.dispatch_result(
                    &cell,
                    crate::notebook::view::DispatchOutcome::NotStarted(message),
                    cx,
                )
            });
        }
        self.set_status(
            StatusLevel::Info,
            crate::localization::text("shell.execute.mutation_cancelled"),
        );
        cx.notify();
    }
}

/// One-line status-bar summary of a finished script run, e.g.
/// `"1 statement · 42 rows · 0.12 s"` or
/// `"3 statements · 128 rows affected · 0.42 s"`. `rows_affected` is `None`
/// when no DML ran; a zero `rows_returned` with no affected count omits the
/// rows part entirely rather than reporting "0 rows".
pub fn run_summary(
    statements: usize,
    rows_affected: Option<u64>,
    rows_returned: usize,
    elapsed_ms: u64,
) -> String {
    let lead = crate::localization::format(
        if statements == 1 {
            "shell.execute.summary_statement"
        } else {
            "shell.execute.summary_statements"
        },
        &[("count", &statements.to_string())],
    );
    summary_parts(lead, rows_affected, rows_returned, elapsed_ms)
}

/// The same summary for a Redis-style script: `"5 commands · 7 rows ·
/// 0.01 s"`. Each line is a command, and the rows are the replies the
/// result tabs show; nothing reports "rows affected" (a reply's row count
/// is not a count of changed keys).
pub fn command_run_summary(commands: usize, rows_returned: usize, elapsed_ms: u64) -> String {
    let lead = crate::localization::format(
        if commands == 1 {
            "shell.execute.summary_command"
        } else {
            "shell.execute.summary_commands"
        },
        &[("count", &commands.to_string())],
    );
    summary_parts(lead, None, rows_returned, elapsed_ms)
}

fn summary_parts(
    lead: String,
    rows_affected: Option<u64>,
    rows_returned: usize,
    elapsed_ms: u64,
) -> String {
    let mut parts = vec![lead];
    if rows_returned > 0 {
        parts.push(crate::localization::format(
            if rows_returned == 1 {
                "shell.execute.summary_row"
            } else {
                "shell.execute.summary_rows"
            },
            &[("count", &rows_returned.to_string())],
        ));
    }
    if let Some(affected) = rows_affected {
        parts.push(crate::localization::format(
            if affected == 1 {
                "shell.execute.summary_row_affected"
            } else {
                "shell.execute.summary_rows_affected"
            },
            &[("count", &affected.to_string())],
        ));
    }
    parts.push(crate::localization::format(
        "shell.execute.summary_seconds",
        &[("seconds", &format!("{:.2}", elapsed_ms as f64 / 1000.0))],
    ));
    parts.join(" · ")
}

#[cfg(test)]
mod run_summary_tests {
    use super::{command_run_summary, run_summary};

    #[test]
    fn a_redis_script_counts_commands_and_reply_rows_only() {
        // MULTI, three writes and EXEC: five commands, never "1 statement"
        // and never "rows affected".
        let script = "MULTI\nHINCRBY user:1001 orders 1\nZINCRBY leaderboard:weekly 50 user:1001\n\nINCR stats:visits:today\nEXEC\n";
        let commands = crate::mutation_review::command_line_spans(script).len();
        assert_eq!(commands, 5);
        assert_eq!(
            command_run_summary(commands, 7, 12),
            "5 commands · 7 rows · 0.01 s"
        );
        assert_eq!(
            command_run_summary(1, 1, 1000),
            "1 command · 1 row · 1.00 s"
        );
        assert_eq!(command_run_summary(2, 0, 0), "2 commands · 0.00 s");
    }

    #[test]
    fn run_summary_singular_plural() {
        assert_eq!(
            run_summary(1, None, 42, 120),
            "1 statement · 42 rows · 0.12 s"
        );
        assert_eq!(
            run_summary(3, Some(128), 0, 420),
            "3 statements · 128 rows affected · 0.42 s"
        );
        assert_eq!(
            run_summary(1, Some(1), 1, 1000),
            "1 statement · 1 row · 1 row affected · 1.00 s"
        );
    }

    #[test]
    fn run_summary_omits_missing_parts() {
        // No result sets and no DML: statements and time only, never "0 rows".
        assert_eq!(run_summary(2, None, 0, 50), "2 statements · 0.05 s");
        // Both parts appear when both exist.
        assert_eq!(
            run_summary(2, Some(7), 10, 2500),
            "2 statements · 10 rows · 7 rows affected · 2.50 s"
        );
    }
}

/// The `with_entra_sql_token` continuation in `execute_query_with_origin`
/// captures the tab's stable id and re-resolves the index once the token
/// arrives. Driving the async mint itself needs a fake token provider harness
/// that doesn't exist here; the part that breaks — resolving a captured id
/// after tabs changed — is pure, so it is pinned directly. The async path was
/// verified by review.
#[cfg(test)]
mod token_mint_retargeting_tests {
    use super::super::tab_index_of;

    #[test]
    fn tab_closed_during_token_mint_resolves_to_none() {
        // Tab "b" started a run, then was closed while the Entra/cloud-IAM
        // token round-trip was in flight. The continuation must abort, not run
        // on whichever tab now occupies the captured index.
        let before: [&str; 3] = ["a", "b", "c"];
        let after_close: [&str; 2] = ["a", "c"];
        assert_eq!(tab_index_of(before.iter().copied(), "b"), Some(1));
        assert_eq!(tab_index_of(after_close.iter().copied(), "b"), None);
    }

    #[test]
    fn tabs_changed_during_token_mint_still_resolve_to_the_original_tab() {
        // A tab opened/closed/reordered during the mint shifts indices; the id
        // still finds the originating tab at its new position.
        let after_changes: [&str; 3] = ["new", "c", "b"];
        assert_eq!(tab_index_of(after_changes.iter().copied(), "b"), Some(2));
    }
}

#[cfg(test)]
mod database_change_retarget_tests {
    use super::database_change_retargets;

    #[test]
    fn a_name_differing_only_in_case_retargets() {
        // On a case-sensitive MySQL server these are two databases; the engine
        // reported the move, so the picker must follow it.
        assert!(database_change_retargets(
            Some("sqlly_pr1571"),
            "SQLLY_PR1571"
        ));
    }

    #[test]
    fn the_same_name_does_not_retarget() {
        assert!(!database_change_retargets(Some("sales"), "sales"));
    }

    #[test]
    fn a_different_name_or_no_current_database_retargets() {
        assert!(database_change_retargets(Some("sales"), "archive"));
        assert!(database_change_retargets(None, "sales"));
    }
}
