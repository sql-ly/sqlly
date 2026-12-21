//! GoogleSQL text for BigQuery: which statements are pure reads.
//!
//! BigQuery has no read-only session and no transaction that could undo DDL,
//! so this screen decides on its own whether text may run on a read-only
//! connection (the driver adds a dry run, which reports the server's own
//! statement type). It is an allowlist. A statement passes only when, under
//! every lexical reading:
//!
//! - it starts with `SELECT`, `WITH` or `FROM`, or with a parenthesis around
//!   one of them;
//! - every pipe operator (`|>`) is a known query operator, because GoogleSQL
//!   also has pipe operators that write;
//! - no unquoted data-change or DDL verb appears in it;
//! - no namespaced remote-service function appears (`AI.*`, `OBJ.*`, non-pure
//!   `ML.*`, or `EXTERNAL_QUERY`). Qualified dataset UDFs (`ds.fn(…)`) are
//!   allowed past this text screen so BigQuery's driver can inspect their
//!   routine metadata in `verify_read` / `require_local_routine` and permit
//!   local SQL/JavaScript UDFs while rejecting remote or Spark routines.
//!
//! Scripts (`DECLARE`, `IF`, `BEGIN`, `CALL`, `EXECUTE IMMEDIATE`, …) are
//! refused because of how they start.

use sqlly_core::{ConnectionProfile, DatabaseType, StudioError, StudioResult};
use sqlly_lang::seclex::View;

use super::classify::{BlockedSpan, SafetyClassification};
use super::statements::{Destination, statement_words, unit_views};
use crate::query::tokenizer::{Token, TokenKind};

/// The first thing in a text that is not a pure read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BigQueryViolation {
    /// What was found, upper-cased (`DELETE`, `AI.GENERATE_TEXT`); empty when
    /// the text cannot be read unambiguously.
    pub name: String,
    pub reason: &'static str,
    pub start: usize,
    pub end: usize,
}

const LEADS: &[&str] = &["SELECT", "WITH", "FROM"];

/// Verbs refused wherever they appear unquoted, unless they name a field
/// (`t.update`). A column with such a name can be written in backticks.
const CHANGE_VERBS: &[&str] = &[
    "INSERT", "UPDATE", "DELETE", "MERGE", "TRUNCATE", "CREATE", "ALTER", "DROP", "UNDROP",
    "GRANT", "REVOKE", "EXECUTE", "INTO",
];

/// Statements that leave the set of objects alone. Everything else, scripts
/// included, may change it.
const KEEPS_OBJECTS: &[&str] = &[
    "SELECT", "WITH", "FROM", "INSERT", "UPDATE", "DELETE", "MERGE", "TRUNCATE", "GRANT", "REVOKE",
    "SET", "ASSERT", "EXPORT", "COMMIT", "ROLLBACK", "END", "RETURN", "RAISE",
];

/// Pipe operators that only shape the result.
const PIPE_OPERATORS: &[&str] = &[
    "SELECT",
    "EXTEND",
    "SET",
    "DROP",
    "RENAME",
    "AS",
    "WHERE",
    "AGGREGATE",
    "DISTINCT",
    "JOIN",
    "INNER",
    "LEFT",
    "RIGHT",
    "FULL",
    "CROSS",
    "CALL",
    "ORDER",
    "LIMIT",
    "UNION",
    "INTERSECT",
    "EXCEPT",
    "TABLESAMPLE",
    "WITH",
    "PIVOT",
    "UNPIVOT",
    "MATCH_RECOGNIZE",
];

/// Function namespaces whose members compute from their arguments only.
const PURE_NAMESPACES: &[&str] = &["NET", "HLL_COUNT", "KLL_QUANTILES", "KEYS", "AEAD"];

/// `ML.*` functions that describe a model already in the dataset. The others
/// may call a remote model, which is paid for and sends data out.
const PURE_ML: &[&str] = &[
    "WEIGHTS",
    "ADVANCED_WEIGHTS",
    "FEATURE_INFO",
    "TRAINING_INFO",
    "TRIAL_INFO",
    "CENTROIDS",
    "PRINCIPAL_COMPONENTS",
    "PRINCIPAL_COMPONENT_INFO",
    "ARIMA_COEFFICIENTS",
    "DISTANCE",
];

const REFUSED_FUNCTIONS: &[&str] = &["EXTERNAL_QUERY"];

const NOT_A_QUERY: &str = "only SELECT queries may run";
const CHANGES_DATA: &str = "it can change data or objects";
const UNKNOWN_PIPE: &str = "it is not a pipe operator SQLLY knows to be a read";
const REMOTE: &str = "it calls another service or database";
const UNREADABLE: &str = "the text cannot be read unambiguously";

/// The first construct in `sql` that is not a pure read, or `None` when every
/// statement only reads.
pub fn first_non_read(sql: &str) -> Option<BigQueryViolation> {
    for unit in unit_views(sql, Destination::Engine(DatabaseType::BigQuery)) {
        let (start, end) = unit.map_span(0, unit.unit.text.len());
        if unit.views.ambiguity().is_some()
            || unit.views.views.iter().any(|v| v.unterminated.is_some())
        {
            return Some(BigQueryViolation {
                name: String::new(),
                reason: UNREADABLE,
                start,
                end,
            });
        }
        for view in &unit.views.views {
            if let Some(mut found) = violation_in(view) {
                (found.start, found.end) = unit.map_span(found.start, found.end);
                return Some(found);
            }
        }
    }
    None
}

fn word(token: &Token<'_>) -> Option<String> {
    matches!(token.kind, TokenKind::Identifier | TokenKind::Keyword)
        .then(|| token.text.to_ascii_uppercase())
}

fn is_symbol(token: Option<&Token<'_>>, text: &str) -> bool {
    token.is_some_and(|t| t.kind == TokenKind::Symbol && t.text == text)
}

fn violation_in(view: &View) -> Option<BigQueryViolation> {
    let tokens: Vec<Token<'_>> = view
        .tokens()
        .into_iter()
        .filter(|t| !matches!(t.kind, TokenKind::Whitespace | TokenKind::Comment))
        .collect();
    let violation = |token: &Token<'_>, name: String, reason| {
        Some(BigQueryViolation {
            name,
            reason,
            start: token.start,
            end: token.end,
        })
    };
    let mut at_start = true;
    for (i, token) in tokens.iter().enumerate() {
        if is_symbol(Some(token), ";") {
            at_start = true;
            continue;
        }
        if at_start {
            if is_symbol(Some(token), "(") {
                continue;
            }
            at_start = false;
            let lead = word(token).unwrap_or_else(|| token.text.to_string());
            if !LEADS.contains(&lead.as_str()) {
                return violation(token, lead, NOT_A_QUERY);
            }
            continue;
        }
        let Some(name) = word(token) else { continue };
        let after_dot = is_symbol(tokens.get(i - 1), ".");
        let after_pipe =
            i > 1 && is_symbol(tokens.get(i - 1), ">") && is_symbol(tokens.get(i - 2), "|");
        if after_pipe {
            if !PIPE_OPERATORS.contains(&name.as_str()) {
                return violation(token, name, UNKNOWN_PIPE);
            }
            if name == "CALL"
                && let Some((path, target_last)) = path_starting_at(&tokens, i + 1)
                && let Some(reason) = function_reason(&path)
            {
                return violation(&tokens[target_last], path.join("."), reason);
            }
            continue;
        }
        if !after_dot && CHANGE_VERBS.contains(&name.as_str()) {
            return violation(token, name, CHANGES_DATA);
        }
        if is_symbol(tokens.get(i + 1), "(") {
            let path = path_ending_at(&tokens, i);
            if let Some(reason) = function_reason(&path) {
                return violation(token, path.join("."), reason);
            }
        }
    }
    None
}

/// The dotted name starting at token `first`, unquoted and upper-cased, plus
/// the index of its last token. A backtick identifier may hold several parts
/// (`` `AI.GENERATE` ``).
fn path_starting_at(tokens: &[Token<'_>], first: usize) -> Option<(Vec<String>, usize)> {
    let token = tokens.get(first)?;
    if !matches!(token.kind, TokenKind::Identifier | TokenKind::Keyword) {
        return None;
    }
    let mut last = first;
    while last + 2 < tokens.len()
        && is_symbol(tokens.get(last + 1), ".")
        && matches!(
            tokens[last + 2].kind,
            TokenKind::Identifier | TokenKind::Keyword
        )
    {
        last += 2;
    }
    let parts = tokens[first..=last]
        .iter()
        .step_by(2)
        .flat_map(|t| {
            t.text
                .trim_matches(|c| matches!(c, '[' | ']' | '`'))
                .split('.')
                .map(|part| part.trim().to_ascii_uppercase())
                .collect::<Vec<_>>()
        })
        .collect();
    Some((parts, last))
}

/// The dotted name ending at token `last`, unquoted and upper-cased. A
/// backtick identifier may hold several parts (`` `ds.fn` ``).
fn path_ending_at(tokens: &[Token<'_>], last: usize) -> Vec<String> {
    let mut first = last;
    while first >= 2
        && is_symbol(tokens.get(first - 1), ".")
        && matches!(
            tokens[first - 2].kind,
            TokenKind::Identifier | TokenKind::Keyword
        )
    {
        first -= 2;
    }
    tokens[first..=last]
        .iter()
        .step_by(2)
        .flat_map(|t| {
            t.text
                .trim_matches(|c| matches!(c, '[' | ']'))
                .split('.')
                .map(|part| part.trim().to_ascii_uppercase())
                .collect::<Vec<_>>()
        })
        .collect()
}

fn function_reason(path: &[String]) -> Option<&'static str> {
    let parts: Vec<&str> = path.iter().map(String::as_str).collect();
    let parts = match parts.as_slice() {
        ["SAFE", rest @ ..] if !rest.is_empty() => rest,
        all => all,
    };
    match parts {
        [] => None,
        [name] => REFUSED_FUNCTIONS.contains(name).then_some(REMOTE),
        ["ML", name] => (!PURE_ML.contains(name)).then_some(REMOTE),
        ["AI" | "OBJ", ..] => Some(REMOTE),
        ["VECTOR_INDEX", "STATISTICS"] => None,
        [namespace, _] if PURE_NAMESPACES.contains(namespace) => None,
        // Qualified dataset/project UDFs (`ds.fn(…)`, `p.ds.fn(…)`) are
        // verified server-side by BigQuery's `verify_read` /
        // `require_local_routine` so local SQL/JS UDFs can run while remote
        // functions are rejected.
        _ => None,
    }
}

fn line_of(text: &str, offset: usize) -> usize {
    let end = offset.min(text.len());
    text.as_bytes()[..end]
        .iter()
        .filter(|b| **b == b'\n')
        .count()
        + 1
}

/// SELECT-only classification, in the shape the shared gate returns.
pub fn classify_bigquery(sql: &str) -> SafetyClassification {
    if unit_views(sql, Destination::Engine(DatabaseType::BigQuery)).is_empty() {
        return SafetyClassification {
            select_only: false,
            reason: Some("empty query".to_string()),
            blocked_span: None,
        };
    }
    match first_non_read(sql) {
        None => SafetyClassification {
            select_only: true,
            reason: None,
            blocked_span: None,
        },
        Some(found) => SafetyClassification {
            select_only: false,
            reason: Some(describe(sql, &found)),
            blocked_span: Some(BlockedSpan {
                start: found.start,
                end: found.end,
            }),
        },
    }
}

fn describe(sql: &str, found: &BigQueryViolation) -> String {
    let line = line_of(sql, found.start);
    if found.name.is_empty() {
        format!("line {line}: {}", found.reason)
    } else {
        format!("line {line}: {}: {}", found.name, found.reason)
    }
}

/// Whether `sql` may create, alter or drop an object, so the explorer should
/// reload. A script counts: what it runs is not known from its text.
pub fn changes_schema(sql: &str) -> bool {
    unit_views(sql, Destination::Engine(DatabaseType::BigQuery))
        .iter()
        .flat_map(|unit| statement_words(unit.views.primary()))
        .any(|statement| {
            statement
                .words
                .first()
                .is_some_and(|lead| !KEEPS_OBJECTS.contains(&lead.as_str()))
        })
}

/// The connection policy for a BigQuery profile, checked before anything is
/// sent. Read-only and SELECT-only connections run pure reads only. The
/// rollback wrap is refused for anything else: most statements commit on
/// their own and no transaction can undo them.
pub fn apply_bigquery_policy(profile: &ConnectionProfile, sql: &str) -> StudioResult<()> {
    if sql.trim().is_empty() {
        return Err(StudioError::InvalidInput("Empty query".to_string()));
    }
    let Some(found) = first_non_read(sql) else {
        return Ok(());
    };
    if profile.block_all_but_select || profile.enforce_read_only {
        let prefix = if profile.enforce_read_only && !profile.block_all_but_select {
            super::read_only::READ_ONLY_REFUSAL_PREFIX
        } else {
            "connection policy allows SELECT statements only"
        };
        return Err(StudioError::PermissionDenied(format!(
            "{prefix}; {}",
            describe(sql, &found)
        )));
    }
    if profile.auto_wrap_rollback {
        return Err(StudioError::PermissionDenied(
            "connection policy wraps execution in a rolled-back transaction, but BigQuery \
             cannot do that for these statements \u{2014} changes could not be undone. Disable \
             the rollback wrap for this connection to run them."
                .to_string(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_core::{SecretProvider, SecretRef};

    #[test]
    fn ordinary_queries_read() {
        for sql in [
            "SELECT 1",
            "select * from `p.d.events_*` where _TABLE_SUFFIX > '20240101'",
            "WITH a AS (SELECT 1 AS x) SELECT * FROM a",
            "(SELECT 1) UNION ALL (SELECT 2)",
            "FROM d.t |> WHERE x > 1 |> AGGREGATE SUM(y) AS s GROUP BY z |> ORDER BY s DESC",
            "FROM d.t |> DROP a |> SET b = 1 |> LEFT JOIN d.u USING (id)",
            "SELECT * EXCEPT (a) REPLACE (b + 1 AS b) FROM d.t",
            "SELECT t.update, `delete`, SAFE.PARSE_DATE('%F', x), NET.HOST(u) FROM d.t",
            "SELECT '; DROP TABLE d.t', \"DELETE\", '''x;\nMERGE''' # DROP\n",
            "SELECT 1; SELECT 2;",
            "SELECT a.b IN (1, 2), c.d IN UNNEST([1]) FROM d.t AS a JOIN d.u AS c ON a.x = c.x",
            "SELECT * FROM ML.TRAINING_INFO(MODEL d.m)",
            "SELECT d.local_udf(x) FROM d.t",
            "SELECT `p.d.local_udf`(x) FROM d.t",
            "SELECT `p`.d.`local_udf` (x) FROM d.t",
            "FROM d.t |> CALL ML.TRAINING_INFO(MODEL d.m)",
            "FROM d.t |> CALL d.local_tvf(1)",
            "/* sqlly:bigquery-catalog */ SELECT '{\"kind\":\"projects\"}'",
        ] {
            assert_eq!(first_non_read(sql), None, "{sql}");
            assert!(classify_bigquery(sql).select_only, "{sql}");
        }
    }

    #[test]
    fn everything_else_is_refused() {
        for sql in [
            "DELETE FROM d.t WHERE true",
            "SELECT 1; DROP TABLE d.t",
            "CREATE TEMP TABLE x AS SELECT 1",
            "CREATE TEMP FUNCTION f() AS (1); SELECT f()",
            "EXPORT DATA OPTIONS(uri='gs://b/*') AS SELECT * FROM d.t",
            "LOAD DATA INTO d.t FROM FILES (format='CSV', uris=['gs://b/x'])",
            "CALL d.p()",
            "CALL BQ.ABORT_SESSION()",
            "EXECUTE IMMEDIATE 'DROP TABLE d.t'",
            "DECLARE x INT64; SELECT 1",
            "BEGIN SELECT 1; END",
            "IF true THEN SELECT 1; END IF",
            "lbl: BEGIN DELETE FROM d.t WHERE true; END lbl",
            "SET @@location = 'EU'; SELECT 1",
            "ASSERT (SELECT COUNT(*) FROM d.t) > 0",
            "GRANT `roles/bigquery.admin` ON SCHEMA d TO 'user:x@y.z'",
            "UNDROP SCHEMA d",
            "FROM d.t |> INSERT INTO d.u",
            "FROM d.t |> EXPORT DATA OPTIONS(uri='gs://b/*')",
            "FROM d.t |> FORK (|> INSERT INTO d.u)",
            "SELECT * FROM EXTERNAL_QUERY('c', 'DELETE FROM t')",
            "SELECT * FROM `EXTERNAL_QUERY`('c', 'x')",
            "SELECT AI.GENERATE('hi')",
            "SELECT SAFE.AI.GENERATE('hi')",
            "SELECT * FROM ML.GENERATE_TEXT(MODEL d.m, TABLE d.t)",
            "SELECT * FROM ML . PREDICT (MODEL d.m, TABLE d.t)",
            "SELECT OBJ.GET_ACCESS_URL(r, 'rw') FROM d.t",
            "FROM d.t |> CALL EXTERNAL_QUERY('c', 'DELETE FROM t')",
            "FROM d.t |> CALL EXTERNAL_QUERY",
            "FROM d.t |> CALL AI.GENERATE_TEXT(MODEL d.m)",
            "FROM d.t |> CALL AI.GENERATE_TEXT",
            "FROM d.t |> CALL SAFE.AI.GENERATE(MODEL d.m)",
            "FROM d.t |> CALL `AI.GENERATE`",
            "FROM d.t |> CALL OBJ.FETCH_METADATA(r)",
            "FROM d.t |> CALL OBJ.GET_ACCESS_URL",
            "FROM d.t |> CALL ML.PREDICT(MODEL d.m)",
            "FROM d.t |> CALL ML.PREDICT",
            "FROM d.t |> CALL ML.GENERATE_TEXT(MODEL d.m)",
        ] {
            assert!(first_non_read(sql).is_some(), "{sql}");
            assert!(!classify_bigquery(sql).select_only, "{sql}");
        }
        assert!(!classify_bigquery("  ").select_only);
    }

    #[test]
    fn literals_and_comments_cannot_hide_a_write() {
        for sql in [
            "SELECT 'a\\'' ; DELETE FROM d.t WHERE true -- '",
            "SELECT '''x''' ; DELETE FROM d.t WHERE true",
            "SELECT `'` ; DELETE FROM d.t WHERE true ; SELECT `'`",
            "SELECT \"\\\"\" ; DELETE FROM d.t WHERE true; SELECT \"\"",
            "SELECT r'\\' ' ; DELETE FROM d.t WHERE true",
            "SELECT 1 # '\n; DELETE FROM d.t WHERE true # '",
            "SELECT 1 /* /* */ ; DELETE FROM d.t WHERE true /* */",
            "SELECT 1 -- x\r; DELETE FROM d.t WHERE true",
            "SELECT 'unterminated ; DELETE FROM d.t WHERE true",
            "SELECT 'a\n'; DELETE FROM d.t WHERE true; SELECT '\nb'",
            "SELECT 1 \0; DELETE FROM d.t WHERE true",
            "/*!50000 DELETE FROM d.t WHERE true */ SELECT 1; DELETE FROM d.t WHERE true",
        ] {
            assert!(first_non_read(sql).is_some(), "{sql}");
        }
    }

    fn profile() -> ConnectionProfile {
        let mut profile = ConnectionProfile::sql_login(
            "bq",
            "bigquery.googleapis.com",
            "",
            SecretRef {
                provider: SecretProvider::InMemory,
                key: String::new(),
            },
        );
        profile.database_type = DatabaseType::BigQuery;
        profile.auto_wrap_rollback = false;
        profile.block_all_but_select = false;
        profile
    }

    #[test]
    fn the_policy_refuses_writes_and_never_wraps() {
        let write = "DELETE FROM d.t WHERE true";
        let mut p = profile();
        assert!(apply_bigquery_policy(&p, write).is_ok());
        p.auto_wrap_rollback = true;
        assert!(apply_bigquery_policy(&p, write).is_err());
        assert!(apply_bigquery_policy(&p, "SELECT 1").is_ok());
        p.auto_wrap_rollback = false;
        p.enforce_read_only = true;
        assert!(apply_bigquery_policy(&p, write).is_err());
        assert!(apply_bigquery_policy(&p, "SELECT 1").is_ok());
        assert!(apply_bigquery_policy(&p, " ").is_err());
    }

    #[test]
    fn only_object_changes_reload_the_explorer() {
        assert!(changes_schema("CREATE TABLE d.t (a INT64)"));
        assert!(changes_schema("INSERT INTO d.t VALUES (1); DROP TABLE d.u"));
        assert!(changes_schema("BEGIN SELECT 1; END"));
        assert!(!changes_schema("INSERT INTO d.t VALUES (1)"));
        assert!(!changes_schema("SELECT 1"));
    }
}
