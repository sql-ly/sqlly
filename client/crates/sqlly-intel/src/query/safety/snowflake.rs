//! Snowflake statements: which only read, which change the session, and which
//! change data, objects or running work.
//!
//! The SQL API has no read-only mode and no transaction that outlives one
//! request, so nothing on the server stands behind this screen. It therefore
//! refuses by default: a statement passes only when its first word is a known
//! reading verb and nothing in it is known to act. `SYSTEM$…` functions are
//! judged by an allowlist, because the family mixes lookups with functions
//! that cancel queries, send mail and change pipes. Every reading the
//! security lexer offers is judged, and one that acts is enough to refuse.
//!
//! What it cannot see: a user-defined function's body. Snowflake does not let
//! one change the database, but an external function or one with external
//! access can call another service, and nothing in the text says so.

use super::statements::{Destination, unit_views};
use crate::query::tokenizer::{Token, TokenKind};
use sqlly_core::{ConnectionProfile, DatabaseType, StudioError, StudioResult};
use sqlly_lang::seclex::View;

/// How a statement treats the account.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnowflakeAccess {
    /// Changes only the session: `SET`, `ALTER SESSION`, `BEGIN`, `COMMIT`.
    Session,
    /// Changes data, objects or running work, or cannot be recognised.
    Write,
}

/// One statement the screen flagged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnowflakeFinding {
    /// 1-based line of the flagged word.
    pub line: usize,
    /// The word as written, upper-cased (`DELETE`, `SYSTEM$CANCEL_QUERY`).
    pub name: String,
    pub access: SnowflakeAccess,
    /// Why it was flagged, as a clause that follows "because".
    pub reason: &'static str,
    /// Byte range of the flagged word in the caller's text.
    pub start: usize,
    pub end: usize,
}

const NOT_A_READ: &str = "it is not a statement SQLly recognises as a plain read";
const ACTS: &str = "it changes data, objects or running work";
const SESSION: &str = "it changes the session rather than reading";
const SYSTEM_FUNCTION: &str = "this system function is not on SQLly's list of lookups";
const SEQUENCE: &str = "reading a sequence's next value uses that value up";
const DYNAMIC_FUNCTION: &str = "the function it calls is only named when it runs";
const METHOD: &str = "calling a method on an object can change it";

/// `SYSTEM$…` functions that only look something up.
const READING_SYSTEM_FUNCTIONS: &[&str] = &[
    "SYSTEM$ALLOWLIST",
    "SYSTEM$ALLOWLIST_PRIVATELINK",
    "SYSTEM$CLIENT_VERSION_INFO",
    "SYSTEM$CLUSTERING_DEPTH",
    "SYSTEM$CLUSTERING_INFORMATION",
    "SYSTEM$CLUSTERING_RATIO",
    "SYSTEM$CURRENT_USER_TASK_NAME",
    "SYSTEM$DATABASE_REFRESH_PROGRESS",
    "SYSTEM$DATABASE_REFRESH_PROGRESS_BY_JOB",
    "SYSTEM$ESTIMATE_QUERY_ACCELERATION",
    "SYSTEM$ESTIMATE_SEARCH_OPTIMIZATION_COSTS",
    "SYSTEM$EXPLAIN_JSON_TO_TEXT",
    "SYSTEM$EXPLAIN_PLAN_JSON",
    "SYSTEM$GET_PREDECESSOR_RETURN_VALUE",
    "SYSTEM$GET_PRIVATELINK",
    "SYSTEM$GET_PRIVATELINK_AUTHORIZED_ENDPOINTS",
    "SYSTEM$GET_PRIVATELINK_CONFIG",
    "SYSTEM$GET_RESULTSET_STATUS",
    "SYSTEM$GET_SNOWFLAKE_PLATFORM_INFO",
    "SYSTEM$GET_TAG",
    "SYSTEM$GET_TAG_ALLOWED_VALUES",
    "SYSTEM$GET_TAG_ON_CURRENT_COLUMN",
    "SYSTEM$GET_TAG_ON_CURRENT_TABLE",
    "SYSTEM$LAST_CHANGE_COMMIT_TIME",
    "SYSTEM$PIPE_STATUS",
    "SYSTEM$STREAM_GET_TABLE_TIMESTAMP",
    "SYSTEM$STREAM_HAS_DATA",
    "SYSTEM$TYPEOF",
    "SYSTEM$WHITELIST",
    "SYSTEM$WHITELIST_PRIVATELINK",
];

/// Words that start or carry an action inside a query. Flagged only as bare
/// words: `"DELETE"`, `t.delete`, `x AS delete` and `INSERT(…)`, the string
/// function, are names.
const ACTING_WORDS: &[&str] = &[
    "ALTER",
    "CALL",
    "COPY",
    "CREATE",
    "DELETE",
    "DROP",
    "EXECUTE",
    "GRANT",
    "INSERT",
    "INTO",
    "MERGE",
    "PROCEDURE",
    "REVOKE",
    "TRUNCATE",
    "UNDROP",
    "UPDATE",
];

const SESSION_VERBS: &[&str] = &["BEGIN", "COMMIT", "ROLLBACK", "SET", "START", "UNSET"];

/// Verbs after which a statement only describes what it names.
const DESCRIBING_VERBS: &[&str] = &["DESC", "DESCRIBE", "LIST", "LS", "SHOW", "USE"];

fn is_word(token: &Token<'_>) -> bool {
    matches!(token.kind, TokenKind::Identifier | TokenKind::Keyword)
}

fn is_quoted(token: &Token<'_>) -> bool {
    token.text.starts_with('[')
}

/// A word without the shadow's identifier brackets, upper-cased. A quoted
/// function name still calls the function.
fn name_of(token: &Token<'_>) -> String {
    token
        .text
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_uppercase()
}

/// The parts of one statement around the `->>` flow operator.
fn flow_parts<'t, 's>(shadow: &str, tokens: &'t [Token<'s>]) -> Vec<&'t [Token<'s>]> {
    let mut parts = Vec::new();
    let mut from = 0;
    let mut i = 0;
    while i < tokens.len() {
        if shadow[tokens[i].start..].starts_with("->>") {
            parts.push(&tokens[from..i]);
            // The tokenizer yields the operator as three symbols.
            i += 3;
            from = i.min(tokens.len());
            continue;
        }
        i += 1;
    }
    parts.push(&tokens[from..]);
    parts
}

/// Whether a statement of `view` is a `->>` chain: several statements, of
/// which Snowflake runs each in turn.
pub(super) fn has_chain(view: &View) -> bool {
    view.tokens()
        .iter()
        .any(|t| t.kind == TokenKind::Symbol && view.shadow[t.start..].starts_with("->>"))
}

struct Flagged {
    access: SnowflakeAccess,
    name: String,
    reason: &'static str,
    start: usize,
    end: usize,
}

fn flag(token: &Token<'_>, access: SnowflakeAccess, reason: &'static str) -> Option<Flagged> {
    Some(Flagged {
        access,
        name: name_of(token),
        reason,
        start: token.start,
        end: token.end,
    })
}

/// Judge one statement, or one part of a `->>` chain. `tokens` holds no
/// whitespace or comments.
fn judge(tokens: &[Token<'_>]) -> Option<Flagged> {
    let lead = tokens.iter().position(|t| t.text != "(")?;
    let first = &tokens[lead];
    if !is_word(first) || is_quoted(first) {
        return flag(first, SnowflakeAccess::Write, NOT_A_READ);
    }
    let verb = name_of(first);
    let rest = &tokens[lead + 1..];
    if DESCRIBING_VERBS.contains(&verb.as_str()) {
        return acting_function(tokens);
    }
    match verb.as_str() {
        "SELECT" | "WITH" | "VALUES" => acting_function(tokens).or_else(|| acting_word(tokens)),
        "TABLE" => {
            if rest.is_empty() {
                return flag(first, SnowflakeAccess::Write, NOT_A_READ);
            }
            acting_function(tokens).or_else(|| acting_word(tokens))
        }
        "EXPLAIN" => {
            let body = match rest {
                [using, _format, body @ ..] if using.text.eq_ignore_ascii_case("USING") => body,
                body => body,
            };
            if body.is_empty() {
                return flag(first, SnowflakeAccess::Write, NOT_A_READ);
            }
            judge(body)
        }
        "ALTER" if rest.first().is_some_and(|t| name_of(t) == "SESSION") => {
            flag(first, SnowflakeAccess::Session, SESSION)
        }
        // `BEGIN` here may also open a scripting block. Its statements are
        // judged one by one after it, so a write inside is still found.
        _ if SESSION_VERBS.contains(&verb.as_str()) => acting_function(tokens).or_else(|| {
            let writes = (verb == "BEGIN" || verb == "START")
                .then(|| block_write(rest))
                .flatten();
            writes.or_else(|| flag(first, SnowflakeAccess::Session, SESSION))
        }),
        _ => flag(first, SnowflakeAccess::Write, ACTS),
    }
}

/// The statement directly after a block's `BEGIN` shares its tokens.
fn block_write(rest: &[Token<'_>]) -> Option<Flagged> {
    let first = rest.first()?;
    let plain = matches!(name_of(first).as_str(), "TRANSACTION" | "WORK" | "NAME");
    if plain { None } else { judge(rest) }
}

fn acting_word(tokens: &[Token<'_>]) -> Option<Flagged> {
    for (i, token) in tokens.iter().enumerate() {
        if !is_word(token) || is_quoted(token) {
            continue;
        }
        let name = name_of(token);
        if !ACTING_WORDS.contains(&name.as_str()) {
            continue;
        }
        let previous = i.checked_sub(1).map(|p| &tokens[p]);
        // `.delete`, `src:delete` and `$delete` are a column, a path step and
        // a variable, but only when nothing separates them.
        let member = previous
            .is_some_and(|p| p.end == token.start && matches!(p.text, "." | ":" | "$" | "&"));
        let alias =
            name != "PROCEDURE" && previous.is_some_and(|p| p.text.eq_ignore_ascii_case("AS"));
        let called = tokens.get(i + 1).is_some_and(|n| n.text == "(") && name == "INSERT";
        if !(member || alias || called) {
            return flag(token, SnowflakeAccess::Write, ACTS);
        }
    }
    None
}

fn acting_function(tokens: &[Token<'_>]) -> Option<Flagged> {
    for (i, token) in tokens.iter().enumerate() {
        if !is_word(token) {
            if token.text == "!"
                && tokens.get(i + 1).is_some_and(is_word)
                && tokens.get(i + 2).is_some_and(|t| t.text == "(")
            {
                return flag(&tokens[i + 1], SnowflakeAccess::Write, METHOD);
            }
            continue;
        }
        let name = name_of(token);
        if name.starts_with("SYSTEM$") && !READING_SYSTEM_FUNCTIONS.contains(&name.as_str()) {
            return flag(token, SnowflakeAccess::Write, SYSTEM_FUNCTION);
        }
        if matches!(name.as_str(), "NEXTVAL" | "GETNEXTVAL") {
            return flag(token, SnowflakeAccess::Write, SEQUENCE);
        }
        if name == "IDENTIFIER" && calls_its_result(&tokens[i + 1..]) {
            return flag(token, SnowflakeAccess::Write, DYNAMIC_FUNCTION);
        }
    }
    None
}

/// `IDENTIFIER('f')(…)`: the argument list closes and another one opens.
fn calls_its_result(after: &[Token<'_>]) -> bool {
    let mut depth = 0usize;
    for (i, token) in after.iter().enumerate() {
        match token.text {
            "(" => depth += 1,
            ")" => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return after.get(i + 1).is_some_and(|n| n.text == "(");
                }
            }
            _ if depth == 0 => return false,
            _ => {}
        }
    }
    false
}

/// Every statement of `sql` that is not a plain read, in order, under any
/// reading Snowflake could apply. `USE` counts as a read: it changes where
/// the next statement looks, not what is there.
pub fn non_read_statements(sql: &str) -> Vec<SnowflakeFinding> {
    let mut out: Vec<SnowflakeFinding> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for unit in unit_views(sql, Destination::Engine(DatabaseType::Snowflake)) {
        for view in &unit.views.views {
            let tokens: Vec<Token<'_>> = view
                .tokens()
                .into_iter()
                .filter(|t| !matches!(t.kind, TokenKind::Whitespace | TokenKind::Comment))
                .collect();
            for statement in tokens.split(|t| t.text == ";") {
                for part in flow_parts(&view.shadow, statement) {
                    let Some(found) = judge(part) else {
                        continue;
                    };
                    let (start, end) = unit.map_span(found.start, found.end);
                    if !seen.insert((start, found.name.clone())) {
                        continue;
                    }
                    out.push(SnowflakeFinding {
                        line: 1,
                        name: found.name,
                        access: found.access,
                        reason: found.reason,
                        start,
                        end,
                    });
                }
            }
        }
    }
    out.sort_by_key(|f| f.start);
    let (mut line, mut counted) = (1, 0);
    for found in &mut out {
        let start = found.start.min(sql.len());
        line += sql.as_bytes()[counted..start]
            .iter()
            .filter(|b| **b == b'\n')
            .count();
        counted = start;
        found.line = line;
    }
    out
}

/// The first statement that is not a plain read, or `None` when the text
/// only reads.
pub fn first_non_read(sql: &str) -> Option<SnowflakeFinding> {
    non_read_statements(sql).into_iter().next()
}

/// Whether any statement can change data, objects or running work.
pub fn has_write(sql: &str) -> bool {
    non_read_statements(sql)
        .iter()
        .any(|f| f.access == SnowflakeAccess::Write)
}

/// Whether running `sql` can change the set of objects, so the explorer and
/// the completion catalog are stale afterwards.
pub fn changes_schema(sql: &str) -> bool {
    non_read_statements(sql).iter().any(|f| {
        matches!(f.name.as_str(), "CREATE" | "ALTER" | "DROP" | "UNDROP")
            && f.access == SnowflakeAccess::Write
    })
}

/// Why no reading of `sql` can be trusted, if so.
pub(super) fn ambiguity(sql: &str) -> Option<String> {
    unit_views(sql, Destination::Engine(DatabaseType::Snowflake))
        .iter()
        .find_map(|unit| unit.views.ambiguity())
}

/// The connection policy for a Snowflake profile, checked before anything is
/// sent. The SELECT-only lock and the read-only setting both allow plain
/// reads only. The rollback wrap is refused for everything but a plain read:
/// a transaction cannot span SQL API requests, so the undo it promises would
/// not happen.
pub fn apply_snowflake_policy(profile: &ConnectionProfile, sql: &str) -> StudioResult<()> {
    if sql.trim().is_empty() {
        return Err(StudioError::InvalidInput("Empty query".to_string()));
    }
    let reads_only = profile.block_all_but_select || profile.enforce_read_only;
    if !reads_only && !profile.auto_wrap_rollback {
        return Ok(());
    }
    let prefix = if reads_only {
        if profile.enforce_read_only && !profile.block_all_but_select {
            super::read_only::READ_ONLY_REFUSAL_PREFIX
        } else {
            "connection policy allows read-only statements only"
        }
    } else {
        "connection policy wraps execution in a rolled-back transaction, which Snowflake's SQL \
         API cannot keep open, so the change could not be undone. Disable the rollback wrap for \
         this connection to run it"
    };
    if let Some(reason) = ambiguity(sql) {
        return Err(StudioError::PermissionDenied(format!(
            "{prefix}; the statement cannot be checked: {reason}"
        )));
    }
    if let Some(found) = first_non_read(sql) {
        return Err(StudioError::PermissionDenied(format!(
            "{prefix}; line {}: {} is not allowed because {}",
            found.line, found.name, found.reason
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_core::{SecretProvider, SecretRef};

    fn profile() -> ConnectionProfile {
        let mut p = ConnectionProfile::sql_login(
            "sf",
            "org-acct.snowflakecomputing.com",
            "",
            SecretRef {
                provider: SecretProvider::InMemory,
                key: String::new(),
            },
        );
        p.database_type = DatabaseType::Snowflake;
        p
    }

    fn flagged(sql: &str) -> String {
        first_non_read(sql)
            .unwrap_or_else(|| panic!("passed as a read: {sql}"))
            .name
    }

    #[test]
    fn plain_reads_pass() {
        for sql in [
            "SELECT 1",
            "(SELECT 1) UNION ALL (SELECT 2)",
            "WITH a AS (SELECT 1 x) SELECT * FROM a",
            "SHOW TABLES IN DATABASE \"D\"",
            "SHOW TABLES ->> SELECT * FROM $1",
            "DESC TABLE t",
            "LIST @stage/dir",
            "USE SCHEMA d.s",
            "EXPLAIN USING JSON SELECT * FROM t",
            "SELECT INSERT('abc', 1, 1, 'z'), t.delete, src:update::string, x AS merge FROM t",
            "SELECT \"DELETE\", $update FROM t",
            "SELECT 'DROP TABLE t', $$ CALL p() $$ -- DELETE",
            "SELECT SYSTEM$TYPEOF(1)",
            "SELECT SYSTEM$GET_SNOWFLAKE_PLATFORM_INFO()",
            "SELECT SYSTEM$CLUSTERING_INFORMATION('t')",
            "SELECT SYSTEM$CLUSTERING_DEPTH('t')",
            "SELECT SYSTEM$CLUSTERING_RATIO('t')",
            "SELECT SYSTEM$CLIENT_VERSION_INFO()",
            "TABLE my_table",
            "TABLE db.sch.my_table",
            "(TABLE t1) UNION ALL (TABLE t2)",
            "SELECT a != b(1) FROM t",
            "SELECT * FROM IDENTIFIER('t')",
            "SHOW SQLLY CATALOG tables 'S'",
        ] {
            assert_eq!(first_non_read(sql), None, "{sql}");
        }
    }

    #[test]
    fn statements_that_act_are_flagged() {
        for (sql, name) in [
            ("INSERT INTO t VALUES (1)", "INSERT"),
            ("insert overwrite into t select 1", "INSERT"),
            ("UPDATE t SET a = 1", "UPDATE"),
            ("DELETE FROM t", "DELETE"),
            (
                "MERGE INTO t USING s ON 1=1 WHEN MATCHED THEN DELETE",
                "MERGE",
            ),
            ("TRUNCATE TABLE t", "TRUNCATE"),
            ("COPY INTO t FROM @s", "COPY"),
            ("COPY INTO @s FROM t", "COPY"),
            ("PUT file:///x @s", "PUT"),
            ("GET @s file:///x", "GET"),
            ("REMOVE @s", "REMOVE"),
            ("RM @s", "RM"),
            ("CREATE TABLE t (a INT)", "CREATE"),
            ("ALTER WAREHOUSE w RESUME", "ALTER"),
            ("DROP TABLE t", "DROP"),
            ("UNDROP TABLE t", "UNDROP"),
            ("GRANT ROLE r TO USER u", "GRANT"),
            ("CALL p()", "CALL"),
            ("EXECUTE IMMEDIATE $$ DROP TABLE t $$", "EXECUTE"),
            ("EXECUTE TASK k", "EXECUTE"),
            ("COMMENT ON TABLE t IS 'x'", "COMMENT"),
            ("frobnicate everything", "FROBNICATE"),
        ] {
            let found = first_non_read(sql).unwrap_or_else(|| panic!("{sql}"));
            assert_eq!(found.name, name, "{sql}");
            assert_eq!(found.access, SnowflakeAccess::Write, "{sql}");
        }
    }

    #[test]
    fn functions_that_act_are_flagged_inside_a_select() {
        for (sql, name) in [
            ("SELECT SYSTEM$CANCEL_QUERY('x')", "SYSTEM$CANCEL_QUERY"),
            (
                "select system$send_email('a','b','c','d')",
                "SYSTEM$SEND_EMAIL",
            ),
            ("SELECT \"SYSTEM$CANCEL_QUERY\"('x')", "SYSTEM$CANCEL_QUERY"),
            (
                "SELECT SYSTEM$NOT_INVENTED_YET()",
                "SYSTEM$NOT_INVENTED_YET",
            ),
            ("SELECT s.NEXTVAL", "NEXTVAL"),
            ("SELECT s.\"NEXTVAL\"", "NEXTVAL"),
            ("SELECT * FROM TABLE(GETNEXTVAL(s))", "GETNEXTVAL"),
            ("SELECT IDENTIFIER('system$wait')(5)", "IDENTIFIER"),
            ("SELECT IDENTIFIER($f) (5)", "IDENTIFIER"),
            ("SELECT m!REFRESH()", "REFRESH"),
        ] {
            assert_eq!(flagged(sql), name, "{sql}");
        }
    }

    #[test]
    fn a_write_cannot_hide_behind_a_read() {
        for sql in [
            "SELECT 1; DROP TABLE t",
            "SHOW TABLES ->> DELETE FROM t",
            "SELECT 1 ->> CALL p()",
            "EXPLAIN DELETE FROM t",
            "EXPLAIN",
            "TABLE",
            "TABLE t; DROP TABLE t",
            "TABLE t ->> DELETE FROM t",
            "WITH p AS PROCEDURE () RETURNS INT AS 'x' CALL p()",
            "WITH p AS PROCEDURE () RETURNS INT AS $$ x $$ CALL p()",
            "SELECT a INTO :b FROM t",
            "/* SELECT */ DELETE FROM t",
            "-- x\nDELETE FROM t",
            "SELECT 1 // x\n; DELETE FROM t",
            "SELECT 1 // x ; DELETE FROM t",
            "SELECT 1 -- x\r; DELETE FROM t",
            "SELECT 1 /* /* */ ; DELETE FROM t -- */",
            r"SELECT 'a\\'; DELETE FROM t; --'",
            "SELECT $a$; DELETE FROM t; SELECT $a$",
            "SELECT `'`; DELETE FROM t; --`",
            "SELECT \"a\"\"\"; DELETE FROM t",
            "USE ROLE r; DELETE FROM t",
            "DECLARE x INT; BEGIN DELETE FROM t; END",
            "BEGIN DELETE FROM t; END",
            "BEGIN SELECT 1; DELETE FROM t; END",
            "\"SELECT\" 1",
            "{{ x }}",
        ] {
            assert!(has_write(sql), "{sql}");
        }
    }

    #[test]
    fn session_statements_are_neither_read_nor_write() {
        for sql in [
            "SET a = 1",
            "UNSET a",
            "ALTER SESSION SET TIMEZONE = 'UTC'",
            "BEGIN",
            "BEGIN TRANSACTION",
            "COMMIT",
            "ROLLBACK",
        ] {
            assert!(first_non_read(sql).is_some(), "{sql}");
            assert!(!has_write(sql), "{sql}");
        }
        assert!(has_write("SET a = (SELECT s.NEXTVAL)"));
    }

    #[test]
    fn findings_point_at_the_callers_text() {
        let sql = "SELECT 1;\n\n  DROP TABLE t";
        let found = first_non_read(sql).unwrap();
        assert_eq!(found.line, 3);
        assert_eq!(&sql[found.start..found.end], "DROP");
    }

    #[test]
    fn schema_changes_are_detected() {
        assert!(changes_schema("SELECT 1; CREATE VIEW v AS SELECT 1"));
        assert!(changes_schema("DROP TABLE t"));
        assert!(!changes_schema("ALTER SESSION SET TIMEZONE = 'UTC'"));
        assert!(!changes_schema("INSERT INTO t VALUES (1)"));
    }

    #[test]
    fn policies_refuse_before_sending() {
        let mut read_only = profile();
        read_only.enforce_read_only = true;
        let mut select_only = profile();
        select_only.block_all_but_select = true;
        let mut rollback = profile();
        rollback.auto_wrap_rollback = true;
        for p in [&read_only, &select_only, &rollback] {
            assert!(apply_snowflake_policy(p, "SELECT 1").is_ok());
            assert!(apply_snowflake_policy(p, "SHOW TABLES").is_ok());
            assert!(apply_snowflake_policy(p, "USE ROLE r").is_ok());
            for sql in ["DELETE FROM t", "SET a = 1", "SELECT 'open"] {
                let error = apply_snowflake_policy(p, sql).unwrap_err();
                assert!(matches!(error, StudioError::PermissionDenied(_)), "{sql}");
            }
        }
        assert!(apply_snowflake_policy(&profile(), "DROP TABLE t").is_ok());
        assert!(apply_snowflake_policy(&profile(), " ").is_err());
    }
}
