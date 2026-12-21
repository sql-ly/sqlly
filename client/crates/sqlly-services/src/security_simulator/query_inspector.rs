use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use sqlly_core::DatabaseType;

use super::adapters::redis::redis_command_operations;
use super::adapters::{NamePart, split_qualified_parts};
use super::core::SimText;
use super::core::{
    AccessRequest, Decision, ExecutionSecurityMode, NativeAction, NativeId, Outcome, ResourceKind,
    SecuritySnapshot, SessionContext,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequiredPrivilege {
    pub resource: Option<NativeId>,
    pub raw_object_ref: String,
    pub action: NativeAction,
    pub columns: Vec<String>,
    pub is_implicit_read: bool,
    pub resolved_via: SimText,
    pub decision: Option<Decision>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionContextTransition {
    pub through_resource: NativeId,
    pub from_principal: NativeId,
    pub to_principal: NativeId,
    pub roles_disabled: bool,
    pub note: SimText,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueryAuthorizationReport {
    pub sql: String,
    pub principal: NativeId,
    pub overall_outcome: Outcome,
    pub required_privileges: Vec<RequiredPrivilege>,
    pub context_transitions: Vec<ExecutionContextTransition>,
    pub dynamic_sql_warnings: Vec<SimText>,
    pub search_path_notes: Vec<SimText>,
    pub advisory_notice: SimText,
}

/// Statically inspects SQL or command text, resolving identifiers, implicit reads, synonyms, and context transitions without executing SQL.
pub fn inspect_query_authorization(
    snapshot: &SecuritySnapshot,
    principal: &NativeId,
    session: &SessionContext,
    search_path: &[String],
    sql: &str,
    evaluate: impl Fn(&SecuritySnapshot, &AccessRequest) -> Decision,
) -> QueryAuthorizationReport {
    if is_redis_family(snapshot.database_type) {
        return inspect_redis_commands(snapshot, principal, session, sql, evaluate);
    }

    let tokens = lex_sql_words(sql);
    let mut required_privileges = Vec::new();
    let mut context_transitions = Vec::new();
    let mut dynamic_sql_warnings: Vec<SimText> = Vec::new();
    let mut search_path_notes: Vec<SimText> = Vec::new();

    if let Some(cs) = &session.current_schema {
        search_path_notes.push(sim_text!(
            "services.security_simulator.query_inspector.search_path.unqualified_object_names_resolve_against_session",
            "Unqualified object names resolve against session schema '{schema}' without altering authenticated identity '{principal}'.",
            schema = cs,
            principal = principal
        ));
    } else if !search_path.is_empty() {
        search_path_notes.push(sim_text!(
            "services.security_simulator.query_inspector.search_path.unqualified_object_names_resolve_along_search",
            "Unqualified object names resolve along search path: {search_path_list}.",
            search_path_list = search_path.join(", ")
        ));
    }

    // Detect dynamic SQL patterns that static analysis cannot prove.
    let upper = sql.to_ascii_uppercase();
    if upper.contains("SP_EXECUTESQL")
        || upper.contains("EXECUTE IMMEDIATE")
        || upper.contains("DBMS_SQL")
        || contains_exec_variable(&tokens)
    {
        dynamic_sql_warnings.push(
            sim_text!(
                "services.security_simulator.query_inspector.dynamic_sql.dynamic_sql_detected_sp_executesql_execute",
                "Dynamic SQL detected (sp_executesql / EXECUTE IMMEDIATE / variable EXEC): runtime object targets cannot be statically proven and may break ownership chaining."
            ),
        );
    }

    let refs = extract_object_operations(&tokens);
    for r in refs {
        let (resolved_res, resolved_via) =
            resolve_object_reference(snapshot, &r.object_name, principal, session, search_path);

        let decision = resolved_res.as_ref().map(|res_id| {
            let mut req = AccessRequest::new(principal.clone(), res_id.clone(), r.action.clone())
                .with_session(session.clone());
            if r.columns.len() == 1 {
                req.column = Some(r.columns[0].clone());
            }
            evaluate(snapshot, &req)
        });

        if let Some(res_id) = &resolved_res
            && let Some(res) = snapshot.resource(res_id)
        {
            match &res.attributes.security_mode {
                Some(ExecutionSecurityMode::Definer {
                    run_as,
                    roles_disabled,
                }) => {
                    context_transitions.push(ExecutionContextTransition {
                        through_resource: res_id.clone(),
                        from_principal: principal.clone(),
                        to_principal: run_as.clone(),
                        roles_disabled: *roles_disabled,
                        note: sim_text!(
                            "services.security_simulator.query_inspector.note.object_switches_execution_context_roles_disabled",
                            "Object '{res_name}' switches execution context from '{principal}' to '{run_as}' (roles_disabled={roles_disabled}).",
                            res_name = res.display_name,
                            principal = principal,
                            run_as = run_as,
                            roles_disabled = roles_disabled
                        ),
                    });
                }
                Some(ExecutionSecurityMode::OwnerChained) => {
                    if let Some(owner) = &res.attributes.owner {
                        context_transitions.push(ExecutionContextTransition {
                            through_resource: res_id.clone(),
                            from_principal: principal.clone(),
                            to_principal: owner.clone(),
                            roles_disabled: false,
                            note: sim_text!(
                                "services.security_simulator.query_inspector.note.object_participates_ownership_chaining_under_owner",
                                "Object '{res_name}' participates in ownership chaining under owner '{owner}'.",
                                res_name = res.display_name,
                                owner = owner
                            ),
                        });
                    }
                }
                _ => {}
            }
            if res.attributes.has_dynamic_sql {
                dynamic_sql_warnings.push(sim_text!(
                    "services.security_simulator.query_inspector.dynamic_sql.referenced_routine_executes_internal_dynamic_sql",
                    "Referenced routine '{res_name}' executes internal dynamic SQL; underlying table permissions are checked against caller or EXECUTE AS context at runtime.",
                    res_name = res.display_name
                ));
            }
        }

        required_privileges.push(RequiredPrivilege {
            resource: resolved_res,
            raw_object_ref: r.object_name,
            action: r.action,
            columns: r.columns,
            is_implicit_read: r.is_implicit_read,
            resolved_via,
            decision,
        });
    }

    let overall_outcome = compute_overall_outcome(&required_privileges, &dynamic_sql_warnings);

    QueryAuthorizationReport {
        sql: sql.to_string(),
        principal: principal.clone(),
        overall_outcome,
        required_privileges,
        context_transitions,
        dynamic_sql_warnings,
        search_path_notes,
        advisory_notice: sim_text!(
            "services.security_simulator.query_inspector.advisory.static_sql_authorization_analysis_advisory_no",
            "Static SQL authorization analysis is advisory; no user SQL was executed."
        ),
    }
}

fn is_redis_family(db: DatabaseType) -> bool {
    matches!(
        db,
        DatabaseType::Redis
            | DatabaseType::Valkey
            | DatabaseType::KeyDb
            | DatabaseType::DragonflyDb
            | DatabaseType::AmazonElastiCache
            | DatabaseType::AmazonMemoryDb
    )
}

/// Redis scripts are one command per line in redis-cli syntax; each key / channel argument is a
/// separate requirement and needs no catalogue lookup (any key name is evaluable).
fn inspect_redis_commands(
    snapshot: &SecuritySnapshot,
    principal: &NativeId,
    session: &SessionContext,
    text: &str,
    evaluate: impl Fn(&SecuritySnapshot, &AccessRequest) -> Decision,
) -> QueryAuthorizationReport {
    let mut required_privileges = Vec::new();
    let mut dynamic_sql_warnings: Vec<SimText> = Vec::new();
    match sqlly_intel::query::safety::redis::parse_script(text) {
        Ok(commands) => {
            for cmd in commands {
                let args: Vec<String> = cmd
                    .args
                    .iter()
                    .map(|a| String::from_utf8_lossy(a).into_owned())
                    .collect();
                if args.first().is_some_and(|a| {
                    matches!(
                        a.to_ascii_uppercase().as_str(),
                        "EVAL" | "EVALSHA" | "EVAL_RO" | "EVALSHA_RO" | "FCALL" | "FCALL_RO"
                    )
                }) {
                    dynamic_sql_warnings.push(sim_text!(
                        "services.security_simulator.query_inspector.dynamic_sql.line_scripts_functions_can_call_further",
                        "Line {line}: scripts and functions can call further commands; only the declared keys are checked statically.",
                        line = cmd.line
                    ));
                }
                for (action, resource) in redis_command_operations(snapshot, &args) {
                    let line = cmd.line;
                    let (via, raw) = if let Some(k) = resource.strip_prefix("key:") {
                        (
                            sim_text!(
                                "services.security_simulator.query_inspector.resolved_via.redis_key_argument",
                                "Redis key argument (line {line})",
                                line = line
                            ),
                            k.to_string(),
                        )
                    } else if let Some(c) = resource.strip_prefix("channel:") {
                        (
                            sim_text!(
                                "services.security_simulator.query_inspector.resolved_via.redis_channel_argument",
                                "Redis channel argument (line {line})",
                                line = line
                            ),
                            c.to_string(),
                        )
                    } else {
                        (
                            sim_text!(
                                "services.security_simulator.query_inspector.resolved_via.redis_command_without_keys",
                                "Redis command without key arguments (line {line})",
                                line = line
                            ),
                            action.clone(),
                        )
                    };
                    let res_id = NativeId::new(resource);
                    let action = NativeAction::new(action);
                    let req = AccessRequest::new(principal.clone(), res_id.clone(), action.clone())
                        .with_session(session.clone());
                    let decision = evaluate(snapshot, &req);
                    required_privileges.push(RequiredPrivilege {
                        resource: Some(res_id),
                        raw_object_ref: raw,
                        action,
                        columns: Vec::new(),
                        is_implicit_read: false,
                        resolved_via: via,
                        decision: Some(decision),
                    });
                }
            }
        }
        Err(e) => dynamic_sql_warnings.push(sim_text!(
            "services.security_simulator.query_inspector.dynamic_sql.redis_command_text_could_not_parsed",
            "Redis command text could not be parsed: {error}",
            error = e
        )),
    }
    let overall_outcome = compute_overall_outcome(&required_privileges, &dynamic_sql_warnings);
    QueryAuthorizationReport {
        sql: text.to_string(),
        principal: principal.clone(),
        overall_outcome,
        required_privileges,
        context_transitions: Vec::new(),
        dynamic_sql_warnings,
        search_path_notes: Vec::new(),
        advisory_notice: sim_text!(
            "services.security_simulator.query_inspector.advisory.static_command_authorization_analysis_advisory_no",
            "Static command authorization analysis is advisory; no command was executed."
        ),
    }
}

fn compute_overall_outcome(reqs: &[RequiredPrivilege], dynamic_warnings: &[SimText]) -> Outcome {
    if reqs.is_empty() {
        return Outcome::Unknown;
    }
    let mut any_unknown = !dynamic_warnings.is_empty();
    let mut any_conditional = false;
    for r in reqs {
        match r.decision.as_ref().map(|d| d.authorization) {
            Some(Outcome::Denied) => return Outcome::Denied,
            Some(Outcome::Error) => return Outcome::Error,
            Some(Outcome::Conditional) => any_conditional = true,
            Some(Outcome::Unknown) | None => any_unknown = true,
            Some(Outcome::Allowed | Outcome::NotApplicable) => {}
        }
    }
    if any_unknown {
        Outcome::Unknown
    } else if any_conditional {
        Outcome::Conditional
    } else {
        Outcome::Allowed
    }
}

#[derive(Debug, Clone)]
struct ExtractedRef {
    object_name: String,
    action: NativeAction,
    columns: Vec<String>,
    is_implicit_read: bool,
}

fn contains_exec_variable(tokens: &[String]) -> bool {
    for win in tokens.windows(2) {
        if (win[0].eq_ignore_ascii_case("EXEC") || win[0].eq_ignore_ascii_case("EXECUTE"))
            && (win[1].starts_with('@') || win[1] == "(")
        {
            return true;
        }
    }
    false
}

/// How an engine folds unquoted identifiers before comparing them with catalog names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IdentFold {
    /// PostgreSQL family: unquoted folds to lower case, comparison is exact.
    Lower,
    /// Oracle / Db2 / Snowflake: unquoted folds to upper case, comparison is exact.
    Upper,
    /// ClickHouse: case-sensitive, no folding.
    Exact,
    /// SQL Server / MySQL / others: case-insensitive comparison.
    Insensitive,
}

fn ident_fold(db: DatabaseType) -> IdentFold {
    use DatabaseType::*;
    match db {
        Postgres
        | AmazonAuroraPostgres
        | AmazonRdsPostgres
        | AzurePostgresFlexible
        | CloudSqlPostgres
        | Neon
        | Supabase
        | WarehousePg
        | CockroachDb
        | YugabyteDb
        | Redshift => IdentFold::Lower,
        Oracle | Db2 | Snowflake => IdentFold::Upper,
        ClickHouse => IdentFold::Exact,
        _ => IdentFold::Insensitive,
    }
}

fn fold_part(part: &NamePart, fold: IdentFold) -> String {
    if part.quoted {
        return part.text.clone();
    }
    match fold {
        IdentFold::Lower => part.text.to_lowercase(),
        IdentFold::Upper => part.text.to_uppercase(),
        IdentFold::Exact | IdentFold::Insensitive => part.text.clone(),
    }
}

fn names_equal(a: &str, b: &str, fold: IdentFold) -> bool {
    match fold {
        IdentFold::Insensitive => a.eq_ignore_ascii_case(b) || a.to_lowercase() == b.to_lowercase(),
        _ => a == b,
    }
}

fn find_resource<'a>(
    snapshot: &'a SecuritySnapshot,
    qualified: &str,
    fold: IdentFold,
) -> Option<&'a super::core::Resource> {
    snapshot.resources.iter().find(|r| {
        names_equal(r.id.as_str(), qualified, fold) || names_equal(&r.display_name, qualified, fold)
    })
}

/// Schemas an unqualified name is looked up in, in the engine's order.
fn candidate_schemas(
    snapshot: &SecuritySnapshot,
    principal: &NativeId,
    session: &SessionContext,
    search_path: &[String],
) -> Vec<String> {
    use DatabaseType::*;
    let mut out: Vec<String> = Vec::new();
    let push = |out: &mut Vec<String>, s: String| {
        if !s.is_empty() && !out.iter().any(|c| c.eq_ignore_ascii_case(&s)) {
            out.push(s);
        }
    };
    if let Some(cs) = &session.current_schema {
        push(&mut out, cs.clone());
    }
    let principal_name = snapshot
        .principal(principal)
        .map(|p| p.display_name.clone())
        .unwrap_or_else(|| principal.to_string());
    for sp in search_path {
        let sp = sp.trim().trim_matches('"');
        if sp == "$user" {
            push(&mut out, principal_name.clone());
        } else {
            push(&mut out, sp.to_string());
        }
    }
    // The requesting principal's default schema (SQL Server default_schema_name), or that of the
    // database user mapped to the requesting login.
    let default_schema = snapshot
        .principal(principal)
        .and_then(|p| p.attributes.default_schema.clone())
        .or_else(|| {
            snapshot
                .principals
                .iter()
                .find(|p| p.attributes.mapped_login.as_ref() == Some(principal))
                .and_then(|p| p.attributes.default_schema.clone())
        });
    if let Some(ds) = default_schema {
        push(&mut out, ds);
    }
    match snapshot.database_type {
        SqlServer | AzureSqlDatabase => push(&mut out, "dbo".to_string()),
        Postgres
        | AmazonAuroraPostgres
        | AmazonRdsPostgres
        | AzurePostgresFlexible
        | CloudSqlPostgres
        | Neon
        | Supabase
        | WarehousePg
        | CockroachDb
        | YugabyteDb => {
            if search_path.is_empty() {
                // PostgreSQL's default search_path is "$user", public.
                push(&mut out, principal_name);
                push(&mut out, "public".to_string());
            }
        }
        MySql | MariaDb | AmazonAurora | AmazonRds | AzureMySqlFlexible | CloudSqlMySql | TiDb
        | PlanetScale | ClickHouse => {
            // Unqualified names resolve in the current database only.
            if let Some(db) = &snapshot.scope.database {
                push(&mut out, db.clone());
            }
            if snapshot.database_type == ClickHouse {
                push(&mut out, "default".to_string());
            }
        }
        Oracle => push(&mut out, principal_name.to_uppercase()),
        _ => {
            push(&mut out, "dbo".to_string());
            push(&mut out, "public".to_string());
        }
    }
    out
}

fn synonym_or(found: &super::core::Resource, via: SimText) -> (Option<NativeId>, SimText) {
    if found.kind == ResourceKind::Synonym
        && let Some(target) = &found.attributes.target_resource
    {
        return (
            Some(target.clone()),
            sim_text!(
                "services.security_simulator.query_inspector.resolved_via.resolved_synonym",
                "Resolved synonym '{synonym}' -> '{target}'",
                synonym = found.id,
                target = target
            ),
        );
    }
    (Some(found.id.clone()), via)
}

fn resolve_object_reference(
    snapshot: &SecuritySnapshot,
    raw_ref: &str,
    principal: &NativeId,
    session: &SessionContext,
    search_path: &[String],
) -> (Option<NativeId>, SimText) {
    let fold = ident_fold(snapshot.database_type);
    let parts: Vec<String> = split_qualified_parts(raw_ref)
        .iter()
        .map(|p| fold_part(p, fold))
        .collect();
    let joined = parts.join(".");

    if let Some(exact) = find_resource(snapshot, &joined, fold) {
        return synonym_or(
            exact,
            sim_text!(
                "services.security_simulator.query_inspector.resolved_via.direct_qualified_match",
                "Direct qualified match"
            ),
        );
    }

    // db.schema.name (or server.db.schema.name) in the snapshot's own database: match schema.name.
    if parts.len() > 2 {
        let db_part = &parts[parts.len() - 3];
        let same_db = snapshot
            .scope
            .database
            .as_deref()
            .is_none_or(|db| names_equal(db, db_part, fold));
        if same_db {
            let tail = parts[parts.len() - 2..].join(".");
            if let Some(found) = find_resource(snapshot, &tail, fold) {
                return synonym_or(
                    found,
                    sim_text!(
                        "services.security_simulator.query_inspector.resolved_via.resolved_database",
                        "Resolved '{name}' in database '{database}'",
                        name = tail,
                        database = db_part
                    ),
                );
            }
        }
    }

    if parts.len() == 1 {
        let name = &parts[0];
        for schema in candidate_schemas(snapshot, principal, session, search_path) {
            let candidate = format!("{schema}.{name}");
            let found = find_resource(snapshot, &candidate, fold).or_else(|| {
                snapshot.resources.iter().find(|r| {
                    r.scope
                        .schema
                        .as_deref()
                        .is_some_and(|s| names_equal(s, &schema, fold))
                        && names_equal(&r.display_name, name, fold)
                })
            });
            if let Some(found) = found {
                return synonym_or(
                    found,
                    sim_text!(
                        "services.security_simulator.query_inspector.resolved_via.resolved_via_schema_search_path",
                        "Resolved via schema/search_path '{schema}'",
                        schema = schema
                    ),
                );
            }
        }
    }

    (
        None,
        sim_text!(
            "services.security_simulator.query_inspector.resolved_via.unresolved_object_snapshot_scope",
            "Unresolved object '{name}' in snapshot scope",
            name = joined
        ),
    )
}

/// Unquotes a (possibly qualified) identifier, keeping dots that sit inside quotes.
fn unquote_qualified(raw: &str) -> String {
    super::adapters::split_qualified_name(raw).join(".")
}

fn lex_sql_words(sql: &str) -> Vec<String> {
    let bytes = sql.as_bytes();
    let mut i = 0;
    let mut out = Vec::new();
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b == b'-' && i + 1 < bytes.len() && bytes[i + 1] == b'-' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            continue;
        }
        if b == b'\'' {
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\'' {
                    i += 1;
                    if i < bytes.len() && bytes[i] == b'\'' {
                        i += 1;
                    } else {
                        break;
                    }
                } else {
                    i += 1;
                }
            }
            out.push("'literal'".to_string());
            continue;
        }
        if matches!(b, b'(' | b')' | b',' | b';' | b'=') {
            out.push((b as char).to_string());
            i += 1;
            continue;
        }
        let start = i;
        while i < bytes.len() {
            let ch = bytes[i];
            if ch == b'[' || ch == b'"' || ch == b'`' {
                // Quoted identifier; a doubled closing quote (`]]`, `""`, ``` `` ```) is an escape.
                let close = if ch == b'[' { b']' } else { ch };
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == close {
                        if bytes.get(i + 1) == Some(&close) {
                            i += 2;
                            continue;
                        }
                        i += 1;
                        break;
                    }
                    i += 1;
                }
            } else if ch.is_ascii_alphanumeric()
                || ch >= 0x80
                || matches!(ch, b'_' | b'.' | b'@' | b'$' | b':' | b'*' | b'#')
            {
                i += 1;
            } else {
                break;
            }
        }
        if i > start {
            out.push(sql[start..i].to_string());
        } else {
            i += 1;
        }
    }
    out
}

fn extract_object_operations(tokens: &[String]) -> Vec<ExtractedRef> {
    let mut out = Vec::new();
    let mut cte_names = BTreeSet::new();
    let mut i = 0;

    // Collect CTE names (`WITH [RECURSIVE] a [(cols)] AS [NOT] [MATERIALIZED] (...), b AS (...)`)
    // at every statement start so CTE references are not misidentified as base tables.
    for (start, tok) in tokens.iter().enumerate() {
        let at_statement_start = start == 0 || matches!(tokens[start - 1].as_str(), ";" | "(");
        if at_statement_start && tok.eq_ignore_ascii_case("WITH") {
            collect_cte_names(tokens, start + 1, &mut cte_names);
        }
    }

    let mut current_dml: Option<&str> = None;
    let mut has_where_or_returning = false;
    let mut primary_dml_target: Option<String> = None;

    while i < tokens.len() {
        let up = tokens[i].to_ascii_uppercase();
        match up.as_str() {
            ";" => {
                if let (Some(dml), Some(target)) = (current_dml.take(), primary_dml_target.take())
                    && has_where_or_returning
                    && matches!(dml, "UPDATE" | "DELETE")
                {
                    out.push(ExtractedRef {
                        object_name: target,
                        action: NativeAction::new("SELECT"),
                        columns: Vec::new(),
                        is_implicit_read: true,
                    });
                }
                has_where_or_returning = false;
            }
            "SELECT" => {
                current_dml.get_or_insert("SELECT");
            }
            "FROM" | "JOIN" => {
                // `FROM a [AS] x, b y JOIN c ...`: every comma-separated table after FROM counts.
                let mut j = i + 1;
                while let Some(next) = tokens.get(j) {
                    if next == "(" || is_sql_keyword(next) || is_punct(next) {
                        break;
                    }
                    if !cte_names.contains(&cte_key(next)) {
                        out.push(ExtractedRef {
                            object_name: next.clone(),
                            action: NativeAction::new("SELECT"),
                            columns: Vec::new(),
                            is_implicit_read: current_dml.is_some_and(|d| d != "SELECT"),
                        });
                    }
                    j += 1;
                    if tokens.get(j).is_some_and(|t| t.eq_ignore_ascii_case("AS")) {
                        j += 2;
                    } else if tokens
                        .get(j)
                        .is_some_and(|t| !is_sql_keyword(t) && !is_punct(t))
                    {
                        j += 1;
                    }
                    if up == "FROM" && tokens.get(j).map(String::as_str) == Some(",") {
                        j += 1;
                        continue;
                    }
                    break;
                }
                i = j.saturating_sub(1).max(i);
            }
            "INSERT" => {
                current_dml = Some("INSERT");
                if tokens
                    .get(i + 1)
                    .is_some_and(|t| t.eq_ignore_ascii_case("INTO"))
                    && let Some(tbl) = tokens.get(i + 2)
                {
                    let cols = parse_parenthesized_columns(tokens, i + 3);
                    out.push(ExtractedRef {
                        object_name: tbl.clone(),
                        action: NativeAction::new("INSERT"),
                        columns: cols,
                        is_implicit_read: false,
                    });
                    i += 2;
                }
            }
            // `SELECT ... FOR UPDATE` and MySQL `ON DUPLICATE KEY UPDATE` are not UPDATE statements.
            "UPDATE"
                if i > 0
                    && (tokens[i - 1].eq_ignore_ascii_case("FOR")
                        || tokens[i - 1].eq_ignore_ascii_case("KEY")) => {}
            "UPDATE" => {
                current_dml = Some("UPDATE");
                if let Some(tbl) = tokens.get(i + 1)
                    && !is_sql_keyword(tbl)
                {
                    primary_dml_target = Some(tbl.clone());
                    let cols = parse_set_columns(tokens, i + 2);
                    out.push(ExtractedRef {
                        object_name: tbl.clone(),
                        action: NativeAction::new("UPDATE"),
                        columns: cols,
                        is_implicit_read: false,
                    });
                    i += 1;
                }
            }
            "DELETE" => {
                current_dml = Some("DELETE");
                let target_idx = if tokens
                    .get(i + 1)
                    .is_some_and(|t| t.eq_ignore_ascii_case("FROM"))
                {
                    i + 2
                } else {
                    i + 1
                };
                if let Some(tbl) = tokens.get(target_idx)
                    && !is_sql_keyword(tbl)
                {
                    primary_dml_target = Some(tbl.clone());
                    out.push(ExtractedRef {
                        object_name: tbl.clone(),
                        action: NativeAction::new("DELETE"),
                        columns: Vec::new(),
                        is_implicit_read: false,
                    });
                    i = target_idx;
                }
            }
            "TRUNCATE" => {
                let target_idx = if tokens
                    .get(i + 1)
                    .is_some_and(|t| t.eq_ignore_ascii_case("TABLE"))
                {
                    i + 2
                } else {
                    i + 1
                };
                if let Some(tbl) = tokens.get(target_idx) {
                    out.push(ExtractedRef {
                        object_name: tbl.clone(),
                        action: NativeAction::new("TRUNCATE"),
                        columns: Vec::new(),
                        is_implicit_read: false,
                    });
                    i = target_idx;
                }
            }
            "EXEC" | "EXECUTE" | "CALL" => {
                if let Some(proc_name) = tokens.get(i + 1)
                    && !proc_name.starts_with('@')
                    && proc_name != "("
                    && !proc_name.eq_ignore_ascii_case("IMMEDIATE")
                {
                    out.push(ExtractedRef {
                        object_name: proc_name.clone(),
                        action: NativeAction::new("EXECUTE"),
                        columns: Vec::new(),
                        is_implicit_read: false,
                    });
                    i += 1;
                }
            }
            "NEXTVAL" => {
                if tokens.get(i + 1).map(String::as_str) == Some("(")
                    && let Some(seq) = tokens.get(i + 2)
                {
                    out.push(ExtractedRef {
                        object_name: seq.trim_matches('\'').to_string(),
                        action: NativeAction::new("USAGE"),
                        columns: Vec::new(),
                        is_implicit_read: false,
                    });
                }
            }
            "WHERE" | "RETURNING" | "OUTPUT" => {
                has_where_or_returning = true;
            }
            _ => {}
        }
        i += 1;
    }

    if let (Some(dml), Some(target)) = (current_dml, primary_dml_target)
        && has_where_or_returning
        && matches!(dml, "UPDATE" | "DELETE")
    {
        out.push(ExtractedRef {
            object_name: target,
            action: NativeAction::new("SELECT"),
            columns: Vec::new(),
            is_implicit_read: true,
        });
    }

    out
}

fn parse_parenthesized_columns(tokens: &[String], start: usize) -> Vec<String> {
    if tokens.get(start).map(String::as_str) != Some("(") {
        return Vec::new();
    }
    let mut cols = Vec::new();
    let mut i = start + 1;
    while i < tokens.len() && tokens[i] != ")" {
        if tokens[i] != "," {
            cols.push(unquote_qualified(&tokens[i]));
        }
        i += 1;
    }
    cols
}

fn parse_set_columns(tokens: &[String], start: usize) -> Vec<String> {
    let mut i = start;
    while i < tokens.len() && !tokens[i].eq_ignore_ascii_case("SET") {
        if tokens[i] == ";" {
            return Vec::new();
        }
        i += 1;
    }
    if i >= tokens.len() {
        return Vec::new();
    }
    i += 1;
    let mut cols = Vec::new();
    while i + 1 < tokens.len() {
        if matches!(
            tokens[i].to_ascii_uppercase().as_str(),
            "WHERE" | "FROM" | "RETURNING" | "OUTPUT" | ";"
        ) {
            break;
        }
        if tokens[i + 1] == "="
            && let Some(col) = super::adapters::split_qualified_name(&tokens[i]).pop()
        {
            cols.push(col);
        }
        i += 1;
    }
    cols
}

fn is_sql_keyword(tok: &str) -> bool {
    matches!(
        tok.to_ascii_uppercase().as_str(),
        "SELECT"
            | "FROM"
            | "WHERE"
            | "GROUP"
            | "ORDER"
            | "HAVING"
            | "LIMIT"
            | "OFFSET"
            | "FETCH"
            | "SET"
            | "VALUES"
            | "JOIN"
            | "INNER"
            | "LEFT"
            | "RIGHT"
            | "FULL"
            | "OUTER"
            | "CROSS"
            | "NATURAL"
            | "LATERAL"
            | "APPLY"
            | "ON"
            | "USING"
            | "AS"
            | "UNION"
            | "EXCEPT"
            | "INTERSECT"
            | "MINUS"
            | "WINDOW"
            | "RETURNING"
            | "OUTPUT"
            | "INTO"
            | "FOR"
            | "WITH"
            | "AND"
            | "OR"
            | "NOT"
            | "WHEN"
            | "THEN"
            | "ELSE"
            | "END"
    )
}

fn is_punct(tok: &str) -> bool {
    matches!(tok, "(" | ")" | "," | ";" | "=")
}

fn cte_key(tok: &str) -> String {
    super::adapters::split_qualified_name(tok)
        .join(".")
        .to_lowercase()
}

fn skip_parens(tokens: &[String], open: usize) -> usize {
    let mut depth = 0usize;
    let mut k = open;
    while k < tokens.len() {
        match tokens[k].as_str() {
            "(" => depth += 1,
            ")" => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return k + 1;
                }
            }
            _ => {}
        }
        k += 1;
    }
    k
}

fn collect_cte_names(tokens: &[String], mut k: usize, names: &mut BTreeSet<String>) {
    if tokens
        .get(k)
        .is_some_and(|t| t.eq_ignore_ascii_case("RECURSIVE"))
    {
        k += 1;
    }
    while let Some(name) = tokens.get(k) {
        if is_punct(name) || is_sql_keyword(name) {
            return;
        }
        k += 1;
        if tokens.get(k).map(String::as_str) == Some("(") {
            k = skip_parens(tokens, k);
        }
        if !tokens.get(k).is_some_and(|t| t.eq_ignore_ascii_case("AS")) {
            return;
        }
        names.insert(cte_key(name));
        k += 1;
        while tokens.get(k).is_some_and(|t| {
            t.eq_ignore_ascii_case("NOT") || t.eq_ignore_ascii_case("MATERIALIZED")
        }) {
            k += 1;
        }
        if tokens.get(k).map(String::as_str) == Some("(") {
            k = skip_parens(tokens, k);
        }
        if tokens.get(k).map(String::as_str) == Some(",") {
            k += 1;
            continue;
        }
        return;
    }
}

#[cfg(test)]
#[path = "query_inspector_tests.rs"]
mod tests;
