//! Row-level security: tables, policies, policy scripts, and what a role
//! would see, decided by the Security Simulator.
//!
//! Rules of the statements: <https://www.postgresql.org/docs/current/sql-createpolicy.html>.

use std::collections::BTreeMap;
use std::sync::Arc;

use sqlly_core::ConnectionProfile;
use tokio_util::sync::CancellationToken;

use super::{cell, flag, ident, literal, names};
use crate::QueryExecutor;
use crate::security_simulator::{
    AccessRequest, BridgeProbePolicy, CancelToken, Decision, DiscoveryScope, HypotheticalChange,
    PolicyCommand, PolicyModality, PolicyRule, ProbeApproval, ProbeError, ProbeExecutionResult,
    ProbeKind, SecuritySnapshot, SessionContext, adapter_for, apply_hypothetical_overlay,
    execute_authorized_probe,
};
use crate::tool_read::{ErrorMask, ReadError, ToolTable};

pub const TABLES_SQL: &str = "SELECT n.nspname::text AS schema_name, c.relname::text AS table_name, \
c.relrowsecurity::text AS enabled, c.relforcerowsecurity::text AS forced, \
pg_get_userbyid(c.relowner)::text AS owner_name, \
(SELECT count(*) FROM pg_catalog.pg_policy p WHERE p.polrelid = c.oid)::text AS policies \
FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
WHERE c.relkind IN ('r', 'p') AND n.nspname !~ '^pg_' AND n.nspname <> 'information_schema' \
ORDER BY c.relrowsecurity DESC, 1, 2";

pub const ROLES_SQL: &str = "SELECT r.rolname::text AS name, \
(r.rolsuper OR r.rolbypassrls)::text AS bypasses \
FROM pg_catalog.pg_roles r WHERE r.rolname !~ '^pg_' ORDER BY 1";

/// `polpermissive` came with PostgreSQL 10; before, every policy was.
pub fn policies_sql(server_version: u32) -> String {
    let permissive = if server_version >= 100_000 {
        "p.polpermissive::text"
    } else {
        "'true'"
    };
    format!(
        "SELECT n.nspname::text AS schema_name, c.relname::text AS table_name, \
         p.polname::text AS name, p.polcmd::text AS cmd, {permissive} AS permissive, \
         (SELECT json_agg(CASE WHEN r.id = 0 THEN 'public' \
         ELSE pg_get_userbyid(r.id)::text END)::text FROM unnest(p.polroles) r(id)) AS roles, \
         pg_get_expr(p.polqual, p.polrelid) AS using_expr, \
         pg_get_expr(p.polwithcheck, p.polrelid) AS check_expr \
         FROM pg_catalog.pg_policy p JOIN pg_catalog.pg_class c ON c.oid = p.polrelid \
         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace ORDER BY 1, 2, 3"
    )
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RlsTable {
    pub schema: String,
    pub table: String,
    pub enabled: bool,
    /// Policies bind the owner too.
    pub forced: bool,
    pub owner: String,
    pub policies: u64,
}

pub fn read_tables(table: &ToolTable) -> Vec<RlsTable> {
    (0..table.rows.len())
        .filter_map(|row| {
            Some(RlsTable {
                schema: cell(table, row, "schema_name")?,
                table: cell(table, row, "table_name")?,
                enabled: flag(table, row, "enabled"),
                forced: flag(table, row, "forced"),
                owner: cell(table, row, "owner_name").unwrap_or_default(),
                policies: cell(table, row, "policies")
                    .and_then(|text| text.parse().ok())
                    .unwrap_or(0),
            })
        })
        .collect()
}

/// `(role, whether policies do not apply to it)`.
pub fn read_roles(table: &ToolTable) -> Vec<(String, bool)> {
    (0..table.rows.len())
        .filter_map(|row| Some((cell(table, row, "name")?, flag(table, row, "bypasses"))))
        .collect()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Policy {
    pub schema: String,
    pub table: String,
    pub name: String,
    pub command: PolicyCommand,
    pub permissive: bool,
    /// Empty: everyone.
    pub roles: Vec<String>,
    pub using: Option<String>,
    pub check: Option<String>,
}

pub fn read_policies(table: &ToolTable) -> Vec<Policy> {
    (0..table.rows.len())
        .filter_map(|row| {
            Some(Policy {
                schema: cell(table, row, "schema_name")?,
                table: cell(table, row, "table_name")?,
                name: cell(table, row, "name")?,
                command: match cell(table, row, "cmd")?.as_str() {
                    "r" => PolicyCommand::Select,
                    "a" => PolicyCommand::Insert,
                    "w" => PolicyCommand::Update,
                    "d" => PolicyCommand::Delete,
                    _ => PolicyCommand::All,
                },
                permissive: flag(table, row, "permissive"),
                roles: names(cell(table, row, "roles"))
                    .into_iter()
                    .filter(|role| role != "public")
                    .collect(),
                using: cell(table, row, "using_expr"),
                check: cell(table, row, "check_expr"),
            })
        })
        .collect()
}

pub fn command_sql(command: PolicyCommand) -> &'static str {
    match command {
        PolicyCommand::All => "ALL",
        PolicyCommand::Select => "SELECT",
        PolicyCommand::Insert => "INSERT",
        PolicyCommand::Update => "UPDATE",
        PolicyCommand::Delete => "DELETE",
    }
}

/// An INSERT has no rows to read yet.
pub fn takes_using(command: PolicyCommand) -> bool {
    command != PolicyCommand::Insert
}

/// SELECT and DELETE write no row.
pub fn takes_check(command: PolicyCommand) -> bool {
    !matches!(command, PolicyCommand::Select | PolicyCommand::Delete)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PolicyProblem {
    NoName,
    /// Neither expression is filled in.
    NoExpression,
    /// Unbalanced, with an open quote, or more than one expression.
    BadExpression,
    /// Restrictive policies need PostgreSQL 10.
    NeedsServer10,
}

/// Whether `text` stays inside the parentheses it is put in.
fn is_one_expression(text: &str) -> bool {
    let in_name = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'$') || !b.is_ascii();
    let bytes = text.as_bytes();
    let mut depth = Vec::new();
    let mut i = 0;
    let find = |from: usize, what: &str| text.get(from..).and_then(|rest| rest.find(what));
    while i < bytes.len() {
        match bytes[i] {
            quote @ (b'\'' | b'"') => {
                let escapes = quote == b'\''
                    && i > 0
                    && matches!(bytes[i - 1], b'e' | b'E')
                    && !(i > 1 && in_name(bytes[i - 2]));
                i += 1;
                loop {
                    match bytes.get(i) {
                        None => return false,
                        Some(b'\\') if escapes => i += 2,
                        Some(b) if *b == quote && bytes.get(i + 1) == Some(&quote) => i += 2,
                        Some(b) if *b == quote => break,
                        Some(_) => i += 1,
                    }
                }
                // A literal goes on after a line break, escapes included.
                if escapes {
                    let rest = text[i + 1..].trim_start();
                    if rest.starts_with('\'') || rest.starts_with("--") {
                        return false;
                    }
                }
            }
            b'-' if bytes.get(i + 1) == Some(&b'-') => match text[i..].find(['\n', '\r']) {
                Some(end) => i += end,
                // The closing parenthesis is on a line of its own.
                None => break,
            },
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                // Comments nest, so a nested one is refused.
                let Some(end) = find(i + 2, "*/") else {
                    return false;
                };
                if text[i + 2..i + 2 + end].contains("/*") {
                    return false;
                }
                i += end + 3;
            }
            b'$' => {
                let name = text[i + 1..]
                    .bytes()
                    .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_' || !b.is_ascii())
                    .count();
                if bytes.get(i + 1 + name) == Some(&b'$') {
                    // Part of a name, or a quote: servers differ.
                    if i > 0 && in_name(bytes[i - 1]) {
                        return false;
                    }
                    let tag = &text[i..i + name + 2];
                    let Some(end) = find(i + tag.len(), tag) else {
                        return false;
                    };
                    i += tag.len() + end + tag.len() - 1;
                }
            }
            b'(' => depth.push(b')'),
            b'[' => depth.push(b']'),
            close @ (b')' | b']') => {
                if depth.pop() != Some(close) {
                    return false;
                }
            }
            b';' => return false,
            _ => {}
        }
        i += 1;
    }
    depth.is_empty()
}

impl Policy {
    fn table_sql(&self) -> String {
        format!("{}.{}", ident(&self.schema), ident(&self.table))
    }

    fn resource_id(&self) -> String {
        format!("{}.{}", self.schema, self.table)
    }

    fn policy_id(&self) -> String {
        format!("{}:{}", self.resource_id(), self.name)
    }

    /// Without the expressions its command does not take.
    pub fn normalized(mut self) -> Self {
        let keep = |text: Option<String>, allowed: bool| {
            text.map(|t| t.trim().to_string())
                .filter(|t| allowed && !t.is_empty())
        };
        self.using = keep(self.using, takes_using(self.command));
        self.check = keep(self.check, takes_check(self.command));
        self
    }

    pub fn problem(&self, server_version: u32) -> Option<PolicyProblem> {
        if self.name.is_empty() {
            return Some(PolicyProblem::NoName);
        }
        if self.using.is_none() && self.check.is_none() {
            return Some(PolicyProblem::NoExpression);
        }
        let mut expressions = self.using.iter().chain(&self.check);
        if !expressions.all(|text| is_one_expression(text)) {
            return Some(PolicyProblem::BadExpression);
        }
        (!self.permissive && server_version < 100_000).then_some(PolicyProblem::NeedsServer10)
    }

    /// ` TO … USING (…) WITH CHECK (…)`
    fn clauses(&self) -> String {
        let roles = if self.roles.is_empty() {
            "PUBLIC".to_string()
        } else {
            self.roles
                .iter()
                .map(|role| ident(role))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let mut sql = format!("\n  TO {roles}");
        if let Some(using) = &self.using {
            sql.push_str(&format!("\n  USING (\n    {using}\n  )"));
        }
        if let Some(check) = &self.check {
            sql.push_str(&format!("\n  WITH CHECK (\n    {check}\n  )"));
        }
        sql
    }

    fn rule(&self) -> PolicyRule {
        PolicyRule {
            id: self.policy_id().into(),
            name: self.name.clone(),
            resource: self.resource_id().into(),
            enabled: true,
            modality: if self.permissive {
                PolicyModality::Permissive
            } else {
                PolicyModality::Restrictive
            },
            command: self.command,
            sql_server_kind: None,
            target_roles: self.roles.iter().map(|role| role.as_str().into()).collect(),
            using_predicate: self.using.clone(),
            check_predicate: self.check.clone(),
            context_requirements: Vec::new(),
            provenance: None,
        }
    }
}

pub fn create_script(policy: &Policy, server_version: u32) -> Result<String, PolicyProblem> {
    if let Some(problem) = policy.problem(server_version) {
        return Err(problem);
    }
    let kind = match (server_version >= 100_000, policy.permissive) {
        (false, _) => "",
        (true, true) => " AS PERMISSIVE",
        (true, false) => " AS RESTRICTIVE",
    };
    Ok(format!(
        "CREATE POLICY {} ON {}{kind}\n  FOR {}{};\n",
        ident(&policy.name),
        policy.table_sql(),
        command_sql(policy.command),
        policy.clauses()
    ))
}

pub fn drop_policy_script(policy: &Policy) -> String {
    format!(
        "DROP POLICY {} ON {};\n",
        ident(&policy.name),
        policy.table_sql()
    )
}

/// `Ok(None)` when nothing changed. ALTER POLICY changes neither the command
/// nor the kind, and cannot take an expression away: then the policy is
/// replaced, in one transaction so no session runs without it.
pub fn edit_script(
    before: &Policy,
    after: &Policy,
    server_version: u32,
) -> Result<Option<String>, PolicyProblem> {
    if let Some(problem) = after.problem(server_version) {
        return Err(problem);
    }
    if before == after {
        return Ok(None);
    }
    let removes = |old: &Option<String>, new: &Option<String>| old.is_some() && new.is_none();
    if before.command != after.command
        || before.permissive != after.permissive
        || removes(&before.using, &after.using)
        || removes(&before.check, &after.check)
    {
        return Ok(Some(format!(
            "{ROLLBACK_HINT}BEGIN;\n{}{}COMMIT;\n",
            drop_policy_script(before),
            create_script(after, server_version)?
        )));
    }
    let rename = (before.name != after.name).then(|| {
        format!(
            "ALTER POLICY {} ON {} RENAME TO {};\n",
            ident(&before.name),
            after.table_sql(),
            ident(&after.name)
        )
    });
    let body_changed =
        before.roles != after.roles || before.using != after.using || before.check != after.check;
    let alter = body_changed.then(|| {
        format!(
            "ALTER POLICY {} ON {}{};\n",
            ident(&after.name),
            after.table_sql(),
            after.clauses()
        )
    });
    Ok(match (rename, alter) {
        (Some(rename), Some(alter)) => {
            Some(format!("{ROLLBACK_HINT}BEGIN;\n{rename}{alter}COMMIT;\n"))
        }
        (one, other) => one.or(other),
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RlsSwitch {
    Enable,
    Disable,
    Force,
    NoForce,
}

pub fn switch_script(table: &RlsTable, switch: RlsSwitch) -> String {
    let what = match switch {
        RlsSwitch::Enable => "ENABLE",
        RlsSwitch::Disable => "DISABLE",
        RlsSwitch::Force => "FORCE",
        RlsSwitch::NoForce => "NO FORCE",
    };
    format!(
        "ALTER TABLE {}.{} {what} ROW LEVEL SECURITY;\n",
        ident(&table.schema),
        ident(&table.table)
    )
}

/// Session settings a policy reads with `current_setting`, as typed:
/// `app.tenant_id=42`, one a line. `Err` holds the line that is not one.
pub fn parse_settings(text: &str) -> Result<BTreeMap<String, String>, String> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| {
            let (name, value) = line.split_once('=').ok_or_else(|| line.to_string())?;
            let name = name.trim();
            let valid = name.contains('.')
                && name.split('.').all(|part| {
                    part.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
                        && part
                            .chars()
                            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
                });
            if !valid {
                return Err(line.to_string());
            }
            Ok((name.to_string(), value.trim().to_string()))
        })
        .collect()
}

/// A transaction of a script stays open when a statement in it fails.
const ROLLBACK_HINT: &str = "-- If a statement fails, run ROLLBACK to leave the transaction.\n";

/// Reads as the role, then undoes the role. The connection's own role must
/// be allowed to take it on.
pub fn preview_script(table: &RlsTable, role: &str, settings: &BTreeMap<String, String>) -> String {
    let settings: String = settings
        .iter()
        .map(|(name, value)| {
            let name = name.split('.').map(ident).collect::<Vec<_>>().join(".");
            format!("SET LOCAL {name} = {};\n", literal(value))
        })
        .collect();
    format!(
        "{ROLLBACK_HINT}BEGIN READ ONLY;\nSET LOCAL ROLE {};\n{settings}SELECT * FROM {}.{} LIMIT 100;\nROLLBACK;\n",
        ident(role),
        ident(&table.schema),
        ident(&table.table)
    )
}

/// Read the security catalogs; [`check_role`] then decides locally.
pub async fn load_snapshot(
    executor: Arc<dyn QueryExecutor>,
    profile: ConnectionProfile,
    cancel: CancellationToken,
) -> Result<SecuritySnapshot, ReadError> {
    let adapter = adapter_for(profile.database_type);
    let scope = DiscoveryScope::for_profile(&profile);
    let stop = CancelToken::new();
    tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            stop.cancel();
            Err(ReadError::Cancelled)
        }
        snapshot = adapter.discover(&*executor, &profile, &scope, &stop) => Ok(snapshot),
    }
}

/// A policy as it would be after the script ran: `(before, after)`.
pub type PolicyChange<'a> = (Option<&'a Policy>, &'a Policy);

fn request(
    table: &RlsTable,
    role: &str,
    command: PolicyCommand,
    settings: &BTreeMap<String, String>,
) -> AccessRequest {
    AccessRequest::new(
        role,
        format!("{}.{}", table.schema, table.table),
        command_sql(command),
    )
    .with_session(SessionContext {
        attributes: settings.clone(),
        ..SessionContext::default()
    })
}

/// What `role` could read and write, with `change` applied if there is one.
pub fn check_role(
    snapshot: &SecuritySnapshot,
    table: &RlsTable,
    role: &str,
    settings: &BTreeMap<String, String>,
    change: Option<PolicyChange<'_>>,
) -> Vec<(PolicyCommand, Decision)> {
    let overlay = change.map(|(before, after)| {
        let mut changes = Vec::new();
        if let Some(before) = before {
            changes.push(HypotheticalChange::RemovePolicy {
                policy_id: before.policy_id().into(),
            });
        }
        changes.push(HypotheticalChange::UpsertPolicy {
            policy: after.rule(),
        });
        apply_hypothetical_overlay(snapshot, &changes)
    });
    let snapshot = overlay.as_ref().unwrap_or(snapshot);
    let adapter = adapter_for(snapshot.database_type);
    [
        PolicyCommand::Select,
        PolicyCommand::Insert,
        PolicyCommand::Update,
        PolicyCommand::Delete,
    ]
    .into_iter()
    .map(|command| {
        let request = request(table, role, command, settings);
        (command, adapter.evaluate(snapshot, &request))
    })
    .collect()
}

/// Ask the server: take the role on in a session of its own and read at most
/// one row. `subject` is the role and its session settings. The caller has
/// the user's yes to both.
// Each argument is a different thing the check needs.
#[allow(clippy::too_many_arguments)]
pub async fn probe_role(
    executor: Arc<dyn QueryExecutor>,
    profile: ConnectionProfile,
    snapshot: SecuritySnapshot,
    table: RlsTable,
    (role, settings): (String, BTreeMap<String, String>),
    is_production: bool,
    mask: ErrorMask,
    cancel: CancellationToken,
) -> Result<ProbeExecutionResult, ProbeError> {
    // A policy may read any column, and the statement does not name it.
    let known = format!("{role} {} {}", table.schema, table.table);
    let masked = |error: ProbeError| match error {
        ProbeError::ExecutionFailed { detail } => ProbeError::ExecutionFailed {
            detail: mask.text_of_any_read(&known, &detail),
        },
        other => other,
    };
    let stop = CancelToken::new();
    let stopped = stop.clone();
    // A task of its own: dropped halfway, nothing would end the statement on
    // the server. Left alone it does so itself, at the latest at its timeout.
    let probe = tokio::spawn(async move {
        let adapter = adapter_for(profile.database_type);
        let bridge = matches!(profile.route, sqlly_core::ConnectionRoute::ViaRelay { .. })
            .then(BridgeProbePolicy::default);
        execute_authorized_probe(
            adapter.as_ref(),
            &*executor,
            &profile,
            &snapshot,
            &request(&table, &role, PolicyCommand::Select, &settings),
            ProbeKind::BoundedRead,
            &ProbeApproval {
                approved_by_user: true,
                allow_impersonation: true,
                isolated_sandbox_confirmed_for_writes: false,
                is_production_connection: is_production,
            },
            bridge.as_ref(),
            &stopped,
        )
        .await
    });
    tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            stop.cancel();
            Err(ProbeError::Cancelled)
        }
        done = probe => done
            .unwrap_or_else(|error| {
                Err(ProbeError::ExecutionFailed { detail: error.to_string() })
            })
            .map_err(masked),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use sqlly_core::CellValue;

    use super::super::test_support::{assert_read, table};
    use super::*;
    use crate::QueryEvent;
    use crate::security_simulator::{DataOutcome, Outcome};

    fn policy() -> Policy {
        read_policies(&table(
            &[
                "schema_name",
                "table_name",
                "name",
                "cmd",
                "permissive",
                "roles",
                "using_expr",
                "check_expr",
            ],
            &[&[
                Some("app"),
                Some("docs"),
                Some("own rows"),
                Some("*"),
                Some("true"),
                Some("[\"public\"]"),
                Some("(owner = CURRENT_USER)"),
                None,
            ]],
        ))
        .remove(0)
    }

    fn docs() -> RlsTable {
        RlsTable {
            schema: "app".into(),
            table: "docs".into(),
            enabled: true,
            forced: false,
            owner: "app".into(),
            policies: 1,
        }
    }

    #[test]
    fn reads_pass_the_gate_on_old_and_new_servers() {
        assert_read(TABLES_SQL);
        assert_read(ROLES_SQL);
        assert_read(&policies_sql(160_000));
        assert!(!policies_sql(90_600).contains("polpermissive"));
    }

    #[test]
    fn an_expression_cannot_leave_its_parentheses() {
        for good in [
            "a = 'it''s )' AND (b OR c[1] = 2)",
            "x = $t$ ) ; $t$",
            "\"a)\" = 1 -- )",
            "a = E'\\')'",
            "a /* ) */ = 1",
            "a = E'it''s \\')' AND b",
            "a -- one )\r\n AND b",
        ] {
            assert!(is_one_expression(good), "{good}");
        }
        for bad in [
            "true); DROP TABLE t; --",
            "true) WITH CHECK (true",
            "(a",
            "'open",
            "true; SELECT 1",
            "$t$ open",
            "/* open",
            "[1)",
            "a = E'x''\\'' ); DROP TABLE t; --'",
            "a = E'x'\n'\\'' ); DROP TABLE t; --'",
            "true -- \r); DROP TABLE t; --",
            "é$x$ ); DROP TABLE t; --$x$",
            "a$$x$ ); DROP TABLE t; --$x$",
        ] {
            assert!(!is_one_expression(bad), "{bad}");
        }
    }

    #[test]
    fn an_edit_alters_when_it_can_and_replaces_when_it_must() {
        let before = policy();
        assert!(before.roles.is_empty(), "public means everyone");
        assert_eq!(edit_script(&before, &before, 160_000), Ok(None));

        let mut roles = before.clone();
        roles.roles = vec!["app user".into()];
        let sql = edit_script(&before, &roles, 160_000).unwrap().unwrap();
        assert!(
            sql.starts_with("ALTER POLICY \"own rows\" ON \"app\".\"docs\"\n  TO \"app user\"")
        );

        let mut renamed = before.clone();
        renamed.name = "mine".into();
        assert_eq!(
            edit_script(&before, &renamed, 160_000).unwrap().unwrap(),
            "ALTER POLICY \"own rows\" ON \"app\".\"docs\" RENAME TO \"mine\";\n"
        );

        let mut narrowed = before.clone();
        narrowed.command = PolicyCommand::Select;
        let sql = edit_script(&before, &narrowed, 160_000).unwrap().unwrap();
        assert!(sql.starts_with(ROLLBACK_HINT));
        assert!(sql.contains("\nBEGIN;\nDROP POLICY") && sql.ends_with("COMMIT;\n"));
        assert!(sql.contains("AS PERMISSIVE\n  FOR SELECT"));
    }

    #[test]
    fn a_policy_keeps_only_what_its_command_takes() {
        let mut insert = policy();
        insert.command = PolicyCommand::Insert;
        let insert = insert.normalized();
        assert_eq!(insert.using, None);
        assert_eq!(insert.problem(160_000), Some(PolicyProblem::NoExpression));
        let mut old = policy();
        old.permissive = false;
        assert_eq!(old.problem(90_600), Some(PolicyProblem::NeedsServer10));
    }

    #[test]
    fn settings_are_quoted_and_checked() {
        let settings = parse_settings("app.tenant = o'x\n\n").unwrap();
        let sql = preview_script(&docs(), "r\"x", &settings);
        assert!(sql.starts_with(ROLLBACK_HINT));
        assert!(sql.contains("SET LOCAL ROLE \"r\"\"x\";"));
        assert!(sql.contains("SET LOCAL \"app\".\"tenant\" = 'o''x';"));
        assert!(parse_settings("role=postgres").is_err());
        assert!(parse_settings("a.b c=1").is_err());
        assert!(parse_settings("nothing").is_err());
    }

    /// Answers a live test: one result set per entry, then `error`.
    struct Server {
        sets: Vec<Vec<Vec<CellValue>>>,
        error: Option<&'static str>,
        /// Never finishes.
        hangs: bool,
        sent: Mutex<Vec<String>>,
        cancelled: AtomicUsize,
    }

    impl Server {
        fn new(rows_per_set: &[usize], error: Option<&'static str>) -> Self {
            Self {
                sets: rows_per_set
                    .iter()
                    .map(|rows| vec![vec![CellValue::String("42".into())]; *rows])
                    .collect(),
                error,
                hangs: false,
                sent: Mutex::default(),
                cancelled: AtomicUsize::new(0),
            }
        }
    }

    #[async_trait::async_trait]
    impl QueryExecutor for Server {
        async fn execute(
            &self,
            _: &ConnectionProfile,
            sql: &str,
            _: usize,
        ) -> sqlly_core::StudioResult<crate::QueryHandle> {
            self.sent.lock().unwrap().push(sql.to_string());
            let (tx, events) = tokio::sync::mpsc::channel(32);
            for (index, rows) in self.sets.iter().cloned().enumerate() {
                tx.send(QueryEvent::Rows { index, rows }).await.unwrap();
            }
            let last = match self.error {
                Some(message) => QueryEvent::Error {
                    message: message.to_string(),
                },
                None => QueryEvent::Completed { elapsed_ms: 1 },
            };
            if self.hangs {
                tokio::spawn(async move {
                    while tx.send(QueryEvent::Started).await.is_ok() {
                        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                    }
                });
            } else {
                tx.send(last).await.unwrap();
            }
            Ok(crate::QueryHandle {
                task_id: "probe".to_string(),
                events,
            })
        }

        async fn cancel(&self, _: &str) -> sqlly_core::StudioResult<()> {
            self.cancelled.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    async fn ask(
        server: &Arc<Server>,
        identity: &str,
        settings: &str,
        cancel: CancellationToken,
    ) -> Result<ProbeExecutionResult, ProbeError> {
        let mut profile = ConnectionProfile::sql_login(
            "test",
            "127.0.0.1",
            "app",
            sqlly_core::SecretRef {
                provider: sqlly_core::SecretProvider::InMemory,
                key: "k".to_string(),
            },
        );
        profile.database_type = sqlly_core::DatabaseType::Postgres;
        let mut snapshot = crate::security_simulator::demo_postgres_snapshot();
        snapshot.collector_identity = identity.to_string();
        let subject = ("reader".to_string(), parse_settings(settings).unwrap());
        let server: Arc<dyn QueryExecutor> = server.clone();
        let mask = ErrorMask::new(Default::default(), &profile);
        probe_role(
            server,
            profile,
            snapshot,
            docs(),
            subject,
            false,
            mask,
            cancel,
        )
        .await
    }

    #[tokio::test]
    async fn a_live_test_counts_only_rows_of_the_table() {
        let settings = "app.tenant=42\napp.region=eu";
        // Each setting answers with a row of its own.
        let empty = Arc::new(Server::new(&[1, 1, 0], None));
        let result = ask(&empty, "app", settings, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(result.observed_row_count, 0);
        assert_eq!(result.row_outcome, DataOutcome::NoRows);

        let one = Arc::new(Server::new(&[1, 1, 1], None));
        let result = ask(&one, "app", settings, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(result.observed_row_count, 1);

        let denied = Arc::new(Server::new(
            &[1, 1],
            Some("permission denied for table docs"),
        ));
        let result = ask(&denied, "app", settings, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(result.authorization_outcome, Outcome::Denied);
    }

    #[tokio::test]
    async fn a_role_the_connection_may_not_take_on_is_not_a_denied_read() {
        let server = Arc::new(Server::new(
            &[],
            Some("ERROR: permission denied to set role \"reader\""),
        ));
        let result = ask(&server, "app", "", CancellationToken::new()).await;
        assert!(matches!(result, Err(ProbeError::ExecutionFailed { .. })));
    }

    #[tokio::test]
    async fn an_error_of_a_policy_shows_no_stored_value() {
        let said = "invalid input syntax for type integer: \"hunter2\"";
        let server = Arc::new(Server::new(&[], Some(said)));
        let result = ask(&server, "app", "", CancellationToken::new()).await;
        let Err(ProbeError::ExecutionFailed { detail }) = result else {
            panic!("{result:?}");
        };
        assert!(!detail.contains("hunter2"), "{detail}");
        assert!(detail.contains("invalid input syntax"), "{detail}");
    }

    #[tokio::test]
    async fn the_role_is_set_unless_the_connection_already_runs_as_it() {
        for (identity, sets_role) in [
            ("reader", false),
            ("app", true),
            ("reader (current_user: app)", true),
        ] {
            let server = Arc::new(Server::new(&[0], None));
            ask(&server, identity, "", CancellationToken::new())
                .await
                .unwrap();
            let sent = server.sent.lock().unwrap();
            assert_eq!(
                sent[0].contains("SET LOCAL ROLE \"reader\""),
                sets_role,
                "{identity}"
            );
        }
    }

    #[tokio::test]
    async fn a_cancelled_live_test_still_ends_on_the_server() {
        let mut server = Server::new(&[], None);
        server.hangs = true;
        let server = Arc::new(server);
        let cancel = CancellationToken::new();
        let stop = cancel.clone();
        let (result, ()) = tokio::join!(ask(&server, "app", "", cancel), async {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            stop.cancel();
        });
        assert!(matches!(result, Err(ProbeError::Cancelled)));
        for _ in 0..500 {
            if server.cancelled.load(Ordering::SeqCst) > 0 {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("nothing cancelled the statement");
    }

    #[test]
    fn a_draft_changes_the_decision_and_not_the_snapshot() {
        let snapshot = crate::security_simulator::demo_postgres_snapshot();
        let known = snapshot.policies.len();
        let mut draft = policy();
        draft.name = "draft".into();
        let decisions = check_role(
            &snapshot,
            &docs(),
            "nobody",
            &BTreeMap::new(),
            Some((None, &draft)),
        );
        assert_eq!(decisions.len(), 4);
        assert_eq!(snapshot.policies.len(), known);
    }
}
