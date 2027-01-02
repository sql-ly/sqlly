use std::borrow::Cow;
#[cfg(not(target_arch = "wasm32"))]
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sqlly_core::ConnectionProfile;
use uuid::Uuid;

use crate::query::{QueryEvent, QueryExecutor};

use super::adapters::{CancelToken, ProbeError, ProbeKind, ProbePlan, SecurityAdapter};
use super::core::SimText;
use super::core::{
    AccessRequest, DataOutcome, NativeId, Outcome, SecuritySnapshot, VerificationLevel,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeApproval {
    pub approved_by_user: bool,
    pub allow_impersonation: bool,
    pub isolated_sandbox_confirmed_for_writes: bool,
    pub is_production_connection: bool,
}

impl Default for ProbeApproval {
    fn default() -> Self {
        Self {
            approved_by_user: false,
            allow_impersonation: false,
            isolated_sandbox_confirmed_for_writes: false,
            is_production_connection: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BridgeProbePolicy {
    pub allow_native_checks: bool,
    pub allow_bounded_reads: bool,
    pub allow_impersonation: bool,
    pub allow_sandbox_writes: bool,
    pub allowed_target_principals: Option<Vec<String>>,
}

impl Default for BridgeProbePolicy {
    fn default() -> Self {
        Self {
            allow_native_checks: true,
            allow_bounded_reads: true,
            allow_impersonation: false,
            allow_sandbox_writes: false,
            allowed_target_principals: None,
        }
    }
}

impl BridgeProbePolicy {
    pub fn check(&self, plan: &ProbePlan) -> Result<(), ProbeError> {
        match plan.kind {
            ProbeKind::NativePermissionCheck if !self.allow_native_checks => {
                return Err(ProbeError::BridgePolicyDenied {
                    reason:
                        "Bridge policy forbids simulator native permission checks on this target."
                            .to_string(),
                });
            }
            ProbeKind::BoundedRead if !self.allow_bounded_reads => {
                return Err(ProbeError::BridgePolicyDenied {
                    reason: "Bridge policy forbids simulator bounded read probes on this target."
                        .to_string(),
                });
            }
            ProbeKind::SandboxWrite if !self.allow_sandbox_writes => {
                return Err(ProbeError::BridgePolicyDenied {
                    reason: "Bridge policy forbids simulator sandbox write probes on this target."
                        .to_string(),
                });
            }
            _ => {}
        }
        if plan.requires_impersonation && !self.allow_impersonation {
            return Err(ProbeError::BridgePolicyDenied {
                reason: format!(
                    "Bridge policy denies impersonation or role switch to '{}' (no direct elevation fallback allowed).",
                    plan.target_principal
                ),
            });
        }
        if let Some(allowlist) = &self.allowed_target_principals
            && !allowlist
                .iter()
                .any(|p| p.eq_ignore_ascii_case(plan.target_principal.as_str()))
        {
            return Err(ProbeError::BridgePolicyDenied {
                reason: format!(
                    "Principal '{}' is not in the Bridge simulator target allowlist.",
                    plan.target_principal
                ),
            });
        }
        Ok(())
    }
}

/// Metadata-only verification log entry; never records row values or credentials.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeAuditRecord {
    pub probe_id: String,
    pub connection_id: String,
    pub actor_identity: String,
    pub target_principal: NativeId,
    pub target_resource: NativeId,
    pub probe_kind: ProbeKind,
    pub ephemeral_lane: String,
    pub session_disposed: bool,
    pub authorization_outcome: Outcome,
    pub row_outcome: DataOutcome,
    pub observed_row_count: Option<usize>,
    pub verification_level: VerificationLevel,
    pub error_code: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeExecutionResult {
    pub plan: ProbePlan,
    pub authorization_outcome: Outcome,
    pub row_outcome: DataOutcome,
    pub observed_row_count: usize,
    pub verification_level: VerificationLevel,
    pub session_disposed: bool,
    pub explanation: SimText,
    pub audit: ProbeAuditRecord,
}

/// Routines and table functions that reach outside the database (files, shell, network, jobs).
/// Matched as whole words anywhere in a statement, including inside string literals, so dynamic
/// SQL that names them is rejected too.
const UNSAFE_ROUTINES: &[&str] = &[
    "XP_CMDSHELL",
    "SP_OACREATE",
    "SP_OAMETHOD",
    "SP_EXECUTESQL",
    "OPENROWSET",
    "OPENDATASOURCE",
    "OPENQUERY",
    "PG_READ_FILE",
    "PG_READ_BINARY_FILE",
    "PG_LS_DIR",
    "PG_EXECUTE_SERVER_PROGRAM",
    "LO_IMPORT",
    "LO_EXPORT",
    "DBLINK",
    "LOAD_FILE",
    "UTL_HTTP",
    "UTL_FILE",
    "UTL_TCP",
    "DBMS_SCHEDULER",
    "DBMS_PIPE",
];

/// Statement keywords that change data, schema, permissions or session state; a read or
/// permission-check probe may not use any of them as code.
const READ_PROBE_FORBIDDEN_WORDS: &[&str] = &[
    "INSERT", "UPDATE", "DELETE", "DROP", "ALTER", "TRUNCATE", "CREATE", "MERGE", "GRANT",
    "REVOKE", "DO", "CALL", "INTO", "LOCK", "UPSERT", "REPLACE", "DENY", "KILL", "SHUTDOWN",
];

/// Statement shapes whose later words are arguments, not commands (the action name in
/// `CHECK GRANT UPDATE ON t` or `ACL DRYRUN u DEL k` is data).
const PERMISSION_CHECK_FORMS: &[[&str; 2]] =
    &[["CHECK", "GRANT"], ["SHOW", "GRANTS"], ["ACL", "DRYRUN"]];

#[derive(Debug, Clone, PartialEq, Eq)]
enum ProbeToken {
    /// Unquoted word, uppercased.
    Word(String),
    /// String literal or quoted identifier; its words are kept for the routine scan only.
    Quoted(Vec<String>),
    Symbol(char),
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '$' | '#' | '@')
}

fn words_of(text: &str) -> Vec<String> {
    text.split(|c: char| !is_word_char(c))
        .filter(|w| !w.is_empty())
        .map(str::to_ascii_uppercase)
        .collect()
}

/// Splits SQL into words, quoted runs and symbols. Newlines, parentheses, comments and other
/// punctuation all separate words, so `COPY\n`, `CREATE(` or `/**/DROP` cannot slip past.
/// Comments are scanned as code on purpose (MySQL runs `/*! ... */` comments).
fn tokenize_probe_sql(sql: &str) -> Vec<ProbeToken> {
    let mut tokens = Vec::new();
    let mut chars = sql.chars().peekable();
    while let Some(c) = chars.next() {
        if c.is_whitespace() {
            continue;
        }
        let close = match c {
            '\'' => Some('\''),
            '"' => Some('"'),
            '`' => Some('`'),
            '[' => Some(']'),
            _ => None,
        };
        if let Some(close) = close {
            let mut body = String::new();
            while let Some(n) = chars.next() {
                if n == close {
                    // Doubled closing quote is an escaped quote inside the run.
                    if chars.peek() == Some(&close) && close != ']' {
                        chars.next();
                        body.push(n);
                        continue;
                    }
                    break;
                }
                body.push(n);
            }
            tokens.push(ProbeToken::Quoted(words_of(&body)));
        } else if is_word_char(c) {
            let mut word = String::from(c);
            while let Some(&n) = chars.peek() {
                if !is_word_char(n) {
                    break;
                }
                word.push(n);
                chars.next();
            }
            tokens.push(ProbeToken::Word(word.to_ascii_uppercase()));
        } else {
            tokens.push(ProbeToken::Symbol(c));
        }
    }
    tokens
}

fn is_unsafe_routine(word: &str) -> bool {
    UNSAFE_ROUTINES
        .iter()
        .any(|r| word == *r || (*r == "DBLINK" && word.starts_with("DBLINK_")))
}

/// Returns the reason a single probe statement is unsafe, if it is.
fn unsafe_statement_reason(stmt: &str, kind: ProbeKind) -> Option<String> {
    let tokens = tokenize_probe_sql(stmt);
    let code_words: Vec<(usize, &str)> = tokens
        .iter()
        .enumerate()
        .filter_map(|(i, t)| match t {
            ProbeToken::Word(w) => Some((i, w.as_str())),
            _ => None,
        })
        .collect();
    let next_is = |i: usize, sym: char| tokens.get(i + 1) == Some(&ProbeToken::Symbol(sym));

    // External routines: code words and words inside literals / quoted names.
    for t in &tokens {
        let hit = match t {
            ProbeToken::Word(w) => is_unsafe_routine(w).then(|| w.clone()),
            ProbeToken::Quoted(ws) => ws.iter().find(|w| is_unsafe_routine(w)).cloned(),
            ProbeToken::Symbol(_) => None,
        };
        if let Some(w) = hit {
            return Some(format!("references disallowed routine '{w}'"));
        }
    }
    for (pos, &(i, w)) in code_words.iter().enumerate() {
        // ClickHouse/DuckDB table functions that fetch remote or local files.
        if matches!(
            w,
            "URL" | "S3" | "HDFS" | "FILE" | "REMOTE" | "READ_CSV" | "READ_PARQUET"
        ) && next_is(i, '(')
        {
            return Some(format!("references external table function '{w}('"));
        }
        if w == "INTO"
            && code_words
                .get(pos + 1)
                .is_some_and(|(_, n)| matches!(*n, "OUTFILE" | "DUMPFILE"))
        {
            return Some("writes to a server file (INTO OUTFILE/DUMPFILE)".to_string());
        }
        let starts_statement = i == 0 || tokens.get(i - 1) == Some(&ProbeToken::Symbol(';'));
        if starts_statement && w == "COPY" {
            return Some("uses COPY".to_string());
        }
    }

    if kind == ProbeKind::SandboxWrite {
        return None;
    }

    if tokens.contains(&ProbeToken::Symbol(';')) {
        return Some("a read probe statement must be a single statement".to_string());
    }
    let first_two: Vec<&str> = code_words.iter().take(2).map(|(_, w)| *w).collect();
    if PERMISSION_CHECK_FORMS
        .iter()
        .any(|form| first_two == form.as_slice())
    {
        return None;
    }
    for (pos, &(i, w)) in code_words.iter().enumerate() {
        if READ_PROBE_FORBIDDEN_WORDS.contains(&w) {
            // REPLACE(...) is a string function; only the statement form writes.
            if w == "REPLACE" && next_is(i, '(') {
                continue;
            }
            return Some(format!("a read probe cannot contain '{w}'"));
        }
        if matches!(w, "EXEC" | "EXECUTE") {
            let next = code_words.get(pos + 1).map(|(_, n)| *n);
            let after = code_words.get(pos + 2).map(|(_, n)| *n);
            let allowed = next == Some("AS")
                || next == Some("SP_SET_SESSION_CONTEXT")
                || (next == Some("SYS") && after == Some("SP_SET_SESSION_CONTEXT"));
            if !allowed {
                return Some(format!("a read probe cannot run '{w}' on arbitrary code"));
            }
        }
    }
    None
}

/// Validates that a planned probe contains no external/side-effecting calls or disallowed writes.
pub fn validate_probe_safety(
    snapshot: &SecuritySnapshot,
    plan: &ProbePlan,
    approval: &ProbeApproval,
    bridge_policy: Option<&BridgeProbePolicy>,
) -> Result<(), ProbeError> {
    if !approval.approved_by_user {
        return Err(ProbeError::ApprovalRequired {
            reason: "Live verification probes are opt-in and require explicit user confirmation."
                .to_string(),
        });
    }
    if plan.requires_impersonation && !approval.allow_impersonation {
        return Err(ProbeError::ApprovalRequired {
            reason: format!(
                "Impersonating or switching to '{}' requires explicit impersonation approval.",
                plan.target_principal
            ),
        });
    }
    if plan.kind == ProbeKind::SandboxWrite {
        if approval.is_production_connection {
            return Err(ProbeError::ProductionWriteBlocked {
                reason: "Write probes are blocked on production connections by default, even inside rollback transactions, because triggers, sequences, and external side effects may persist."
                    .to_string(),
            });
        }
        if !approval.isolated_sandbox_confirmed_for_writes {
            return Err(ProbeError::ApprovalRequired {
                reason: "Write probes require an explicitly confirmed disposable test environment."
                    .to_string(),
            });
        }
    }
    if let Some(bp) = bridge_policy {
        bp.check(plan)?;
    }

    if let Some(res) = snapshot.resource(&plan.target_resource) {
        let hit = words_of(&res.display_name)
            .into_iter()
            .chain(words_of(res.id.as_str()))
            .find(|w| is_unsafe_routine(w));
        if let Some(w) = hit {
            return Err(ProbeError::UnsafeRoutineOrSideEffect {
                detail: format!(
                    "Target resource '{}' matches restricted external/side-effecting routine '{w}'",
                    res.display_name
                ),
            });
        }
    }

    for stmt in plan.statements.iter().chain(&plan.cleanup_statements) {
        if let Some(reason) = unsafe_statement_reason(stmt, plan.kind) {
            return Err(ProbeError::UnsafeRoutineOrSideEffect {
                detail: format!("Probe statement {reason}"),
            });
        }
    }

    Ok(())
}

/// Executes an approved probe on an ephemeral physical lane that is never returned to any warm pool.
#[allow(clippy::too_many_arguments)]
pub async fn execute_authorized_probe(
    adapter: &dyn SecurityAdapter,
    executor: &dyn QueryExecutor,
    profile: &ConnectionProfile,
    snapshot: &SecuritySnapshot,
    request: &AccessRequest,
    kind: ProbeKind,
    approval: &ProbeApproval,
    bridge_policy: Option<&BridgeProbePolicy>,
    cancel: &CancelToken,
) -> Result<ProbeExecutionResult, ProbeError> {
    let (profile, plan) = fitted_to(profile, adapter.plan_probe(snapshot, request, kind)?);
    let profile = profile.as_ref();
    validate_probe_safety(snapshot, &plan, approval, bridge_policy)?;
    // A refusal by the connection's own settings is not an answer of the server.
    sqlly_intel::query::safety::check_connection_policy_for(profile, &plan.statements.join(";\n"))
        .map_err(|e| ProbeError::Unsupported {
            reason: e.to_string(),
        })?;

    let probe_id = Uuid::new_v4().to_string();
    let ephemeral_lane = format!("{PROBE_LANE_PREFIX}{probe_id}");

    let outcome = run_probe_statements(executor, profile, &plan, &ephemeral_lane, cancel).await;

    // Cleanup (REVERT / RESET ROLE) runs as its own step so a statement that fails mid-batch
    // cannot skip it. The lane is ephemeral, so the physical connection is dropped after every
    // call either way; cleanup is defence in depth for an executor that ignores the prefix.
    if !plan.cleanup_statements.is_empty() {
        run_cleanup(executor, profile, &plan, &ephemeral_lane).await;
    }

    outcome.map(|(auth, row, observed, explanation, error_code)| {
        let audit = ProbeAuditRecord {
            probe_id,
            connection_id: profile.id.0.to_string(),
            actor_identity: snapshot.collector_identity.clone(),
            target_principal: request.principal.clone(),
            target_resource: request.resource.clone(),
            probe_kind: plan.kind,
            ephemeral_lane,
            session_disposed: true,
            authorization_outcome: auth,
            row_outcome: row,
            observed_row_count: Some(observed),
            verification_level: plan.verification_level,
            error_code,
        };
        ProbeExecutionResult {
            authorization_outcome: auth,
            row_outcome: row,
            observed_row_count: observed,
            verification_level: plan.verification_level,
            session_disposed: true,
            explanation,
            audit,
            plan,
        }
    })
}

/// Opens the transaction of a bounded read on PostgreSQL.
pub(super) const READ_ONLY_TRANSACTION: &str = "BEGIN READ ONLY";

/// Some connection settings wrap a text in a transaction or let only SELECT
/// through. Both refuse a text with a transaction of its own, so there the read
/// gets one from the connection, which is never less strict than it was.
fn fitted_to(
    profile: &ConnectionProfile,
    mut plan: ProbePlan,
) -> (Cow<'_, ConnectionProfile>, ProbePlan) {
    let mut profile = Cow::Borrowed(profile);
    let only_reads = profile.enforces_read_only() || profile.selects_only();
    if plan.statements.first().map(String::as_str) != Some(READ_ONLY_TRANSACTION)
        || !(only_reads || profile.auto_wrap_rollback)
    {
        return (profile, plan);
    }
    plan.statements.pop();
    plan.cleanup_statements.clear();
    if only_reads {
        plan.statements.remove(0);
        if !profile.enforces_read_only() {
            profile.to_mut().enforce_read_only = true;
        }
    } else {
        plan.statements[0] =
            "SELECT pg_catalog.set_config('transaction_read_only', 'on', true)".to_string();
    }
    (profile, plan)
}

/// Lane prefix for probe sessions. It sits under `tds_pool::EPHEMERAL_LANE_PREFIX`, so every
/// warm pool refuses to check such a client in or out (asserted in the tests below).
pub const PROBE_LANE_PREFIX: &str = "ephemeral:security-probe-";

type ProbeOutcome = (Outcome, DataOutcome, usize, SimText, Option<String>);

/// Best-effort cleanup on the probe lane, bounded by a short timeout. Failures are logged and
/// never mask the probe's own result.
async fn run_cleanup(
    executor: &dyn QueryExecutor,
    profile: &ConnectionProfile,
    plan: &ProbePlan,
    lane: &str,
) {
    let sql = plan.cleanup_statements.join(";\n");
    let drain = async {
        match executor
            .execute_in_session(profile, Some(lane), &sql, 16)
            .await
        {
            Ok(mut handle) => {
                while let Some(ev) = handle.events.recv().await {
                    match ev {
                        QueryEvent::Error { message } => {
                            tracing::debug!(lane, %message, "security probe cleanup failed");
                            break;
                        }
                        QueryEvent::Completed { .. } | QueryEvent::Cancelled => break,
                        _ => {}
                    }
                }
            }
            Err(e) => tracing::debug!(lane, error = %e, "security probe cleanup not started"),
        }
    };
    #[cfg(not(target_arch = "wasm32"))]
    let _ = tokio::time::timeout(
        Duration::from_millis(plan.timeout_ms.clamp(100, 5_000)),
        drain,
    )
    .await;
    #[cfg(target_arch = "wasm32")]
    drain.await;
}

async fn run_probe_statements(
    executor: &dyn QueryExecutor,
    profile: &ConnectionProfile,
    plan: &ProbePlan,
    ephemeral_lane: &str,
    cancel: &CancelToken,
) -> Result<ProbeOutcome, ProbeError> {
    let batch_sql = plan.statements.join(";\n");

    let mut handle = executor
        .execute_in_session(
            profile,
            Some(ephemeral_lane),
            &batch_sql,
            plan.row_limit.max(16),
        )
        .await
        .map_err(|e| ProbeError::ExecutionFailed {
            detail: e.to_string(),
        })?;

    #[cfg(not(target_arch = "wasm32"))]
    let deadline = Duration::from_millis(plan.timeout_ms.max(100));
    let mut observed_rows = 0usize;
    let mut scalar_bool: Option<bool> = None;
    let mut stream_err: Option<String> = None;
    // Setting a session value with a SELECT returns a row of its own; only
    // the last SELECT of a bounded read touches the table.
    let first_counted = match plan.kind {
        ProbeKind::BoundedRead => plan
            .statements
            .iter()
            .filter(|sql| {
                sql.trim_start()
                    .get(..6)
                    .is_some_and(|word| word.eq_ignore_ascii_case("select"))
            })
            .count()
            .saturating_sub(1),
        _ => 0,
    };

    let collect_outcome = async {
        while let Some(ev) = handle.events.recv().await {
            if cancel.is_cancelled() {
                let _ = executor.cancel(&handle.task_id).await;
                return Err(ProbeError::Cancelled);
            }
            match ev {
                QueryEvent::Rows { index, .. } if index < first_counted => {}
                QueryEvent::Rows { rows, .. } => {
                    for r in &rows {
                        if scalar_bool.is_none()
                            && let Some(first) = r.first()
                        {
                            match first {
                                sqlly_core::CellValue::Bool(b) => scalar_bool = Some(*b),
                                sqlly_core::CellValue::I64(n)
                                    if plan.kind == ProbeKind::NativePermissionCheck =>
                                {
                                    scalar_bool = Some(*n > 0);
                                }
                                sqlly_core::CellValue::String(s)
                                    if plan.kind == ProbeKind::NativePermissionCheck =>
                                {
                                    if s.trim().eq_ignore_ascii_case("OK")
                                        || s.trim() == "1"
                                        || s.trim().eq_ignore_ascii_case("t")
                                    {
                                        scalar_bool = Some(true);
                                    } else if s.trim() == "0"
                                        || s.trim().eq_ignore_ascii_case("f")
                                        || s.to_ascii_lowercase().contains("no permission")
                                    {
                                        scalar_bool = Some(false);
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    observed_rows += rows.len();
                    if observed_rows >= plan.row_limit {
                        let _ = executor.cancel(&handle.task_id).await;
                        break;
                    }
                }
                QueryEvent::Error { message } => {
                    stream_err = Some(message);
                    break;
                }
                QueryEvent::Cancelled => {
                    return Err(ProbeError::Cancelled);
                }
                QueryEvent::Completed { .. } => break,
                _ => {}
            }
        }
        Ok(())
    };

    #[cfg(not(target_arch = "wasm32"))]
    let timed = tokio::time::timeout(deadline, collect_outcome).await;
    #[cfg(target_arch = "wasm32")]
    let timed: Result<Result<(), ProbeError>, ()> = Ok(collect_outcome.await);

    match timed {
        Err(_) => {
            let _ = executor.cancel(&handle.task_id).await;
            return Err(ProbeError::TimedOut {
                timeout_ms: plan.timeout_ms,
            });
        }
        Ok(Err(e)) => {
            let _ = executor.cancel(&handle.task_id).await;
            return Err(e);
        }
        Ok(Ok(())) => {}
    }

    if let Some(err_msg) = stream_err {
        let lower = err_msg.to_ascii_lowercase();
        // The connection may not take on the role or a session setting, which
        // says nothing about what the role may read.
        if lower.contains("permission denied to set ") {
            return Err(ProbeError::ExecutionFailed { detail: err_msg });
        }
        let is_perm_denial = lower.contains("permission denied")
            || lower.contains("permission was denied")
            || lower.contains("command denied")
            || lower.contains("ora-00942")
            || lower.contains("ora-01031")
            || lower.contains("not enough privileges")
            || lower.contains("noperm");

        if is_perm_denial {
            return Ok((
                Outcome::Denied,
                DataOutcome::NoRows,
                0,
                sim_text!(
                    "services.security_simulator.probes.result.observed_server_permission_denial_isolated_probe",
                    "Observed server permission denial on isolated probe session; ephemeral connection disposed."
                ),
                Some("permission_denied".to_string()),
            ));
        }

        return Err(ProbeError::ExecutionFailed { detail: err_msg });
    }

    let (auth_outcome, row_outcome, explanation): (Outcome, DataOutcome, SimText) = match plan.kind
    {
        ProbeKind::NativePermissionCheck => match scalar_bool {
            Some(true) => (
                Outcome::Allowed,
                DataOutcome::Unknown,
                sim_text!(
                    "services.security_simulator.probes.result.native_permission_check_returned_true_row",
                    "Native permission check returned true; row-level filtering remains separate from statement permission."
                ),
            ),
            Some(false) => (
                Outcome::Denied,
                DataOutcome::NoRows,
                sim_text!(
                    "services.security_simulator.probes.result.native_permission_check_returned_false",
                    "Native permission check returned false."
                ),
            ),
            None => (
                Outcome::Unknown,
                DataOutcome::Unknown,
                sim_text!(
                    "services.security_simulator.probes.result.native_permission_check_returned_inconclusive_scalar",
                    "Native permission check returned an inconclusive scalar."
                ),
            ),
        },
        ProbeKind::BoundedRead => {
            if observed_rows == 0 {
                (
                    Outcome::Allowed,
                    DataOutcome::NoRows,
                    sim_text!(
                        "services.security_simulator.probes.result.bounded_read_succeeded_zero_rows_returned",
                        "Bounded read succeeded with zero rows returned: statement execution is allowed, while row policies or empty data yielded zero visible rows."
                    ),
                )
            } else {
                (
                    Outcome::Allowed,
                    // One row came back. Nobody asked how many did not.
                    DataOutcome::Unknown,
                    sim_text!(
                        "services.security_simulator.probes.result.bounded_read_succeeded_observed_row_s",
                        "Bounded read succeeded and observed {observed_rows} row(s) (row values omitted from logs).",
                        observed_rows = observed_rows
                    ),
                )
            }
        }
        ProbeKind::SandboxWrite => (
            Outcome::Allowed,
            DataOutcome::FullRows,
            sim_text!(
                "services.security_simulator.probes.result.sandbox_write_probe_succeeded_isolated_test",
                "Sandbox write probe succeeded in isolated test environment."
            ),
        ),
    };

    Ok((auth_outcome, row_outcome, observed_rows, explanation, None))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn probe_lane_is_under_the_pool_ephemeral_prefix() {
        assert!(PROBE_LANE_PREFIX.starts_with(crate::tds_pool::EPHEMERAL_LANE_PREFIX));
    }

    #[test]
    fn tokenizer_splits_on_newlines_parens_and_comments() {
        let words: Vec<String> = tokenize_probe_sql("copy\n(x)/**/drop'insert'[update]")
            .into_iter()
            .filter_map(|t| match t {
                ProbeToken::Word(w) => Some(w),
                _ => None,
            })
            .collect();
        assert_eq!(words, ["COPY", "X", "DROP"]);
    }

    #[test]
    fn quoted_text_is_data_for_dml_but_checked_for_routines() {
        assert_eq!(
            unsafe_statement_reason("SELECT 'DELETE' AS a", ProbeKind::BoundedRead),
            None
        );
        assert!(
            unsafe_statement_reason("SELECT 'xp_cmdshell whoami'", ProbeKind::BoundedRead)
                .is_some()
        );
        // Doubled quotes stay inside the literal.
        assert_eq!(
            unsafe_statement_reason("SELECT 'it''s DROP' AS a", ProbeKind::BoundedRead),
            None
        );
    }

    #[test]
    fn sandbox_writes_may_modify_but_never_reach_outside() {
        assert_eq!(
            unsafe_statement_reason("INSERT INTO t VALUES (1)", ProbeKind::SandboxWrite),
            None
        );
        assert!(
            unsafe_statement_reason(
                "INSERT INTO t SELECT * FROM OPENROWSET(x)",
                ProbeKind::SandboxWrite
            )
            .is_some()
        );
    }
}
