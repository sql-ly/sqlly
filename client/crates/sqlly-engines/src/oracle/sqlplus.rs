//! SQL*Plus script preprocessor and PL/SQL compilation unit detector for Oracle.
//!
//! Real-world Oracle deployment and DBA scripts routinely mix SQL and PL/SQL
//! with SQL*Plus commands (`DEFINE`, `UNDEFINE`, `&var` / `&&var` substitution,
//! `PROMPT`, `REM`/`REMARK`, `SET SERVEROUTPUT`, `SET DEFINE`, `SET TIMING`,
//! `SET AUTOCOMMIT`, `WHENEVER SQLERROR`, `DESC`/`DESCRIBE`, `SHOW ERRORS`).
//!
//! Preprocessing runs before execution so every SQL*Plus directive produces the
//! expected behavior without failing with `ORA-00900: invalid SQL statement`.

use super::script::{ScriptStatement, split_script};
use std::collections::HashMap;

/// Action for `WHENEVER SQLERROR`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WheneverError {
    /// Stop the batch on the first SQL error (default).
    #[default]
    Exit,
    /// Report the error as a message and keep running subsequent statements.
    Continue,
}

/// One executable step produced by [`preprocess_script`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScriptAction {
    /// Plain SQL or PL/SQL statement ready for ODPI-C.
    Sql(ScriptStatement),
    /// `PROMPT <text>` — emit a message line without hitting the server.
    Prompt(String),
    /// `SET SERVEROUTPUT ON | OFF`.
    SetServerOutput(bool),
    /// `SET AUTOCOMMIT ON | OFF`.
    SetAutocommit(bool),
    /// `SET TIMING ON | OFF`.
    SetTiming(bool),
    /// `WHENEVER SQLERROR EXIT | CONTINUE`.
    SetWheneverError(WheneverError),
    /// `DESC[RIBE] [owner.]object_name`.
    Describe {
        owner: Option<String>,
        object: String,
    },
    /// `SHOW ERR[ORS] [type [owner.]name]`.
    ShowErrors {
        object_type: Option<String>,
        owner: Option<String>,
        name: Option<String>,
    },
}

/// A PL/SQL or view unit targeted by `CREATE [OR REPLACE] ...` or `ALTER ... COMPILE`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompiledUnit {
    /// Oracle `ALL_ERRORS.TYPE` value (`PROCEDURE`, `FUNCTION`, `PACKAGE`,
    /// `PACKAGE BODY`, `TRIGGER`, `TYPE`, `TYPE BODY`, `VIEW`).
    pub object_type: String,
    pub owner: Option<String>,
    pub name: String,
}

/// Preprocess an Oracle script that may contain SQL*Plus directives, `&var`
/// substitution variables, SQL statements, and PL/SQL blocks.
pub fn preprocess_script(sql: &str) -> Vec<ScriptAction> {
    preprocess_script_with_base_dir(sql, None)
}

/// Preprocess an Oracle script with optional base directory for resolving
/// SQL*Plus `@file.sql`, `@@file.sql`, and `START file.sql` inclusions.
pub fn preprocess_script_with_base_dir(
    sql: &str,
    base_dir: Option<&std::path::Path>,
) -> Vec<ScriptAction> {
    let mut actions = Vec::new();
    let mut defines: HashMap<String, String> = HashMap::new();
    let mut define_char: Option<char> = Some('&');
    let mut visited: std::collections::HashSet<std::path::PathBuf> =
        std::collections::HashSet::new();
    preprocess_inner(
        sql,
        base_dir,
        0,
        &mut defines,
        &mut define_char,
        &mut visited,
        &mut actions,
    );
    actions
}

fn resolve_include_path(raw: &str, base_dir: &std::path::Path) -> std::path::PathBuf {
    let cleaned = raw.trim().trim_matches('"').trim_matches('\'');
    let p = std::path::Path::new(cleaned);
    let candidate = if p.is_absolute() {
        p.to_path_buf()
    } else {
        base_dir.join(p)
    };
    if candidate.exists() {
        candidate
    } else if candidate.extension().is_none() {
        candidate.with_extension("sql")
    } else {
        candidate
    }
}

fn preprocess_inner(
    sql: &str,
    base_dir: Option<&std::path::Path>,
    depth: usize,
    defines: &mut HashMap<String, String>,
    define_char: &mut Option<char>,
    visited: &mut std::collections::HashSet<std::path::PathBuf>,
    actions: &mut Vec<ScriptAction>,
) {
    let mut sql_buf = String::new();
    let mut in_plsql = false;
    // Whether the statement in `sql_buf` is known to be SQL or PL/SQL yet:
    // comments, and a CREATE split over lines, leave it open.
    let mut head_read = false;

    let flush_sql = |buf: &mut String, actions: &mut Vec<ScriptAction>| {
        if buf.trim().is_empty() {
            buf.clear();
            return;
        }
        for stmt in split_script(buf) {
            actions.push(ScriptAction::Sql(stmt));
        }
        buf.clear();
    };

    for raw_line in sql.lines() {
        let trimmed = raw_line.trim();

        // Inside a PL/SQL block, only `/` on its own line terminates the block;
        // do not hijack SQL*Plus-looking words inside PL/SQL strings/bodies.
        if in_plsql {
            let expanded = apply_substitution(raw_line, defines, *define_char);
            sql_buf.push_str(&expanded);
            sql_buf.push('\n');
            if trimmed == "/" {
                in_plsql = false;
                flush_sql(&mut sql_buf, actions);
            }
            continue;
        }

        // Handle `@script`, `@@script`, `START script`, and `EXIT`/`QUIT` at statement boundaries.
        if sql_buf.trim().is_empty() {
            let upper = trimmed.to_ascii_uppercase();
            if upper == "EXIT"
                || upper == "QUIT"
                || upper.starts_with("EXIT ")
                || upper.starts_with("QUIT ")
                || upper == "EXIT;"
                || upper == "QUIT;"
            {
                break;
            }
            let include_target = trimmed
                .strip_prefix("@@")
                .or_else(|| trimmed.strip_prefix('@'))
                .or_else(|| {
                    upper
                        .strip_prefix("START ")
                        .map(|_| &trimmed["START ".len()..])
                });
            if let Some(target) = include_target {
                let target = target.trim().trim_end_matches(';').trim();
                if let Some(dir) = base_dir {
                    if depth < 8 {
                        let path = resolve_include_path(target, dir);
                        let canonical = path.canonicalize().unwrap_or_else(|_| path.clone());
                        if visited.insert(canonical.clone()) {
                            if let Ok(contents) = std::fs::read_to_string(&path) {
                                preprocess_inner(
                                    &contents,
                                    path.parent(),
                                    depth + 1,
                                    defines,
                                    define_char,
                                    visited,
                                    actions,
                                );
                            } else {
                                actions.push(ScriptAction::Prompt(format!(
                                    "SQL*Plus include not found: {}",
                                    path.display()
                                )));
                            }
                            visited.remove(&canonical);
                        }
                    }
                } else {
                    actions.push(ScriptAction::Prompt(format!(
                        "SQL*Plus include skipped (no base directory): {target}"
                    )));
                }
                continue;
            }
        }

        // Only interpret line-level SQL*Plus directives when the SQL buffer is
        // empty (i.e. at statement boundaries), so multi-line SQL statements
        // containing `SET` (like `UPDATE t SET ...`) are never mistaken for
        // `SET SERVEROUTPUT`.
        if sql_buf.trim().is_empty()
            && let Some(directive) = parse_sqlplus_line(trimmed, defines, define_char)
        {
            match directive {
                ParsedDirective::Noop => {}
                ParsedDirective::Action(action) => actions.push(action),
            }
            continue;
        }

        let expanded = apply_substitution(raw_line, defines, *define_char);
        if sql_buf.trim().is_empty() {
            head_read = false;
        }
        sql_buf.push_str(&expanded);
        sql_buf.push('\n');
        if !head_read {
            match starts_plsql_block(&sql_buf) {
                Some(plsql) => {
                    head_read = true;
                    in_plsql = plsql;
                }
                // Nothing this long is still a header.
                None => head_read = sql_buf.len() > 64 * 1024,
            }
        }
        if !in_plsql && expanded.trim_end().ends_with(';') {
            flush_sql(&mut sql_buf, actions);
        }
    }

    flush_sql(&mut sql_buf, actions);
}

enum ParsedDirective {
    Noop,
    Action(ScriptAction),
}

fn parse_sqlplus_line(
    trimmed: &str,
    defines: &mut HashMap<String, String>,
    define_char: &mut Option<char>,
) -> Option<ParsedDirective> {
    if trimmed.is_empty() {
        return None;
    }

    let mut parts = trimmed.splitn(2, char::is_whitespace);
    let head = parts.next().unwrap_or("");
    let rest = parts.next().unwrap_or("").trim();
    let head_upper = head.to_ascii_uppercase();

    match head_upper.as_str() {
        "REM" | "REMARK" => Some(ParsedDirective::Noop),
        "PROMPT" | "PRO" => {
            let expanded = apply_substitution(rest, defines, *define_char);
            Some(ParsedDirective::Action(ScriptAction::Prompt(expanded)))
        }
        "DEFINE" | "DEF" => {
            // DEFINE var = value  or  DEFINE var = 'value'
            if let Some((k, v)) = rest.split_once('=') {
                let key = k.trim().to_ascii_uppercase();
                let val = strip_outer_quotes(v.trim()).to_string();
                if !key.is_empty() {
                    defines.insert(key, val);
                }
            }
            Some(ParsedDirective::Noop)
        }
        "UNDEFINE" | "UNDEF" => {
            for name in rest.split_whitespace() {
                defines.remove(&name.to_ascii_uppercase());
            }
            Some(ParsedDirective::Noop)
        }
        "DESC" | "DESCRIBE" => {
            let target = rest.trim_end_matches(';').trim();
            if target.is_empty() {
                return None;
            }
            let (owner, object) = split_owner_object(target);
            Some(ParsedDirective::Action(ScriptAction::Describe {
                owner,
                object,
            }))
        }
        "SHOW" | "SHO" => {
            let rest_clean = rest.trim_end_matches(';').trim();
            let mut tokens = rest_clean.split_whitespace();
            let first = tokens.next().unwrap_or("").to_ascii_uppercase();
            if first == "ERR" || first == "ERROR" || first == "ERRORS" {
                let remaining: Vec<&str> = tokens.collect();
                let (object_type, owner, name) = parse_show_errors_args(&remaining);
                Some(ParsedDirective::Action(ScriptAction::ShowErrors {
                    object_type,
                    owner,
                    name,
                }))
            } else {
                None
            }
        }
        "WHENEVER" => {
            let upper = rest.to_ascii_uppercase();
            if let Some(stripped) = upper.strip_prefix("SQLERROR") {
                let after = stripped.trim();
                if after.starts_with("CONTINUE") {
                    return Some(ParsedDirective::Action(ScriptAction::SetWheneverError(
                        WheneverError::Continue,
                    )));
                }
                if after.starts_with("EXIT") {
                    return Some(ParsedDirective::Action(ScriptAction::SetWheneverError(
                        WheneverError::Exit,
                    )));
                }
            }
            Some(ParsedDirective::Noop)
        }
        "ACCEPT" | "ACC" => {
            // `ACCEPT var [CHAR|NUMBER|DATE] [DEFAULT val] [PROMPT '...']`
            let tokens: Vec<&str> = rest.split_whitespace().collect();
            if let Some(var) = tokens.first() {
                let mut val = String::new();
                for w in tokens.windows(2) {
                    if w[0].eq_ignore_ascii_case("DEFAULT") {
                        val = w[1].trim_matches('\'').trim_matches('"').to_string();
                        break;
                    }
                }
                if !val.is_empty() {
                    defines.insert(var.to_ascii_uppercase(), val);
                }
            }
            Some(ParsedDirective::Noop)
        }
        "SPOOL" | "SPO" => {
            let target = rest.trim();
            if target.eq_ignore_ascii_case("OFF") || target.is_empty() {
                Some(ParsedDirective::Noop)
            } else {
                Some(ParsedDirective::Action(ScriptAction::Prompt(format!(
                    "SPOOL {target}"
                ))))
            }
        }
        "COLUMN" | "COL" => Some(ParsedDirective::Noop),
        "SET" => parse_set_directive(rest, define_char),
        // Common harmless SQL*Plus formatting directives in deployment scripts
        "FEEDBACK" | "PAGESIZE" | "LINESIZE" | "TTITLE" | "BTITLE" | "PAUSE" | "CLEAR" => {
            Some(ParsedDirective::Noop)
        }
        _ => None,
    }
}

fn parse_set_directive(rest: &str, define_char: &mut Option<char>) -> Option<ParsedDirective> {
    let clean = rest.trim_end_matches(';').trim();
    let mut tokens = clean.split_whitespace();
    let opt = tokens.next()?.to_ascii_uppercase();
    let val = tokens.next().unwrap_or("").to_ascii_uppercase();

    // Never intercept SQL `SET TRANSACTION ...`, `SET CONSTRAINT(S) ...`, `SET ROLE ...`.
    if matches!(
        opt.as_str(),
        "TRANSACTION" | "CONSTRAINT" | "CONSTRAINTS" | "ROLE"
    ) {
        return None;
    }

    match opt.as_str() {
        "DEFINE" | "DEF" => {
            match val.as_str() {
                "OFF" => *define_char = None,
                "ON" | "" => *define_char = Some('&'),
                other => {
                    if let Some(ch) = other.chars().next() {
                        *define_char = Some(ch);
                    }
                }
            }
            Some(ParsedDirective::Noop)
        }
        "SERVEROUTPUT" | "SERVEROUT" => {
            let on = val != "OFF";
            Some(ParsedDirective::Action(ScriptAction::SetServerOutput(on)))
        }
        "AUTOCOMMIT" | "AUTO" => {
            let on = val == "ON" || val == "IMMEDIATE";
            Some(ParsedDirective::Action(ScriptAction::SetAutocommit(on)))
        }
        "TIMING" | "TIMI" => {
            let on = val != "OFF";
            Some(ParsedDirective::Action(ScriptAction::SetTiming(on)))
        }
        // Standard SQL*Plus display settings safely acknowledged as no-ops
        "ECHO" | "FEEDBACK" | "FEED" | "HEADING" | "HEAD" | "LINESIZE" | "LINES" | "PAGESIZE"
        | "PAGES" | "VERIFY" | "VER" | "TERMOUT" | "TERM" | "TRIMSPOOL" | "TRIMS" | "TRIMOUT"
        | "TRIM" | "SCAN" | "SQLBLANKLINES" | "LONG" | "LONGCHUNKSIZE" | "WRAP" | "COLSEP"
        | "NULL" | "NUMFORMAT" | "NUMWIDTH" | "TAB" | "TIME" | "APPINFO" | "ARRAYSIZE"
        | "AUTOTRACE" | "EXITCOMMIT" | "SQLPROMPT" => Some(ParsedDirective::Noop),
        _ => None,
    }
}

fn parse_show_errors_args(tokens: &[&str]) -> (Option<String>, Option<String>, Option<String>) {
    match tokens {
        [] => (None, None, None),
        [target] => {
            let (owner, name) = split_owner_object(target);
            (None, owner, Some(name))
        }
        [t1, t2, target]
            if (t1.eq_ignore_ascii_case("PACKAGE") || t1.eq_ignore_ascii_case("TYPE"))
                && t2.eq_ignore_ascii_case("BODY") =>
        {
            let (owner, name) = split_owner_object(target);
            (
                Some(format!("{} BODY", t1.to_ascii_uppercase())),
                owner,
                Some(name),
            )
        }
        [obj_type, target] => {
            let (owner, name) = split_owner_object(target);
            (Some(obj_type.to_ascii_uppercase()), owner, Some(name))
        }
        _ => (None, None, None),
    }
}

fn split_owner_object(raw: &str) -> (Option<String>, String) {
    if let Some((owner, obj)) = raw.split_once('.') {
        (Some(normalize_ident(owner)), normalize_ident(obj))
    } else {
        (None, normalize_ident(raw))
    }
}

fn normalize_ident(raw: &str) -> String {
    let t = raw.trim();
    if t.starts_with('"') && t.ends_with('"') && t.len() >= 2 {
        t[1..t.len() - 1].to_string()
    } else {
        t.to_ascii_uppercase()
    }
}

fn strip_outer_quotes(s: &str) -> &str {
    if (s.starts_with('\'') && s.ends_with('\'') || s.starts_with('"') && s.ends_with('"'))
        && s.len() >= 2
    {
        &s[1..s.len() - 1]
    } else {
        s
    }
}

/// Replace `&var`, `&&var`, and `&var.` with values from `defines`.
/// Unknown variables are left verbatim so Oracle bind/text isn't corrupted.
pub fn apply_substitution(
    line: &str,
    defines: &HashMap<String, String>,
    define_char: Option<char>,
) -> String {
    let Some(sigil) = define_char else {
        return line.to_string();
    };
    if defines.is_empty() || !line.contains(sigil) {
        return line.to_string();
    }

    let chars: Vec<char> = line.chars().collect();
    let len = chars.len();
    let mut out = String::with_capacity(line.len());
    let mut i = 0;

    while i < len {
        if chars[i] == sigil {
            let start = i;
            i += 1;
            if i < len && chars[i] == sigil {
                i += 1; // &&var
            }
            let name_start = i;
            while i < len
                && (chars[i].is_ascii_alphanumeric() || chars[i] == '_' || chars[i] == '$')
            {
                i += 1;
            }
            if i > name_start {
                let name: String = chars[name_start..i].iter().collect();
                if let Some(val) = defines.get(&name.to_ascii_uppercase()) {
                    out.push_str(val);
                    // Optional SQL*Plus terminator dot `&var.suffix`
                    if i < len && chars[i] == '.' {
                        i += 1;
                    }
                    continue;
                }
            }
            // Unknown variable: emit original slice untouched
            for ch in &chars[start..i] {
                out.push(*ch);
            }
            continue;
        }
        out.push(chars[i]);
        i += 1;
    }

    out
}

/// Whether the statement at the start of `sql`, after any comments, is a
/// PL/SQL block or stored unit. `None` when its first words are not there yet.
fn starts_plsql_block(sql: &str) -> Option<bool> {
    let words: Vec<String> = leading_sql_words(sql, 6)
        .iter()
        .map(|w| w.to_ascii_uppercase())
        .collect();
    match words.first()?.as_str() {
        "BEGIN" | "DECLARE" => Some(true),
        "WITH" => words
            .get(1)
            .map(|w| matches!(w.as_str(), "FUNCTION" | "PROCEDURE")),
        "CREATE" => words[1..]
            .iter()
            .find(|w| {
                !matches!(
                    w.as_str(),
                    "OR" | "REPLACE" | "EDITIONABLE" | "NONEDITIONABLE"
                )
            })
            .map(|w| {
                matches!(
                    w.as_str(),
                    "PROCEDURE" | "FUNCTION" | "PACKAGE" | "TRIGGER" | "TYPE"
                )
            }),
        _ => Some(false),
    }
}

/// Detect whether `sql` creates or compiles a PL/SQL unit or view so the
/// driver can automatically query `ALL_ERRORS` / `USER_ERRORS` right after
/// execution and surface line/column compilation diagnostics.
pub fn detect_compiled_unit(sql: &str) -> Option<CompiledUnit> {
    let tokens = leading_sql_words(sql, 10);
    if tokens.is_empty() {
        return None;
    }
    let up = |idx: usize| tokens.get(idx).map(|s| s.to_ascii_uppercase());

    if up(0).as_deref() == Some("CREATE") {
        let mut i = 1;
        if up(i).as_deref() == Some("OR") && up(i + 1).as_deref() == Some("REPLACE") {
            i += 2;
        }
        if matches!(
            up(i).as_deref(),
            Some("EDITIONABLE" | "NONEDITIONABLE" | "FORCE" | "NOFORCE")
        ) {
            i += 1;
        }
        let kind = up(i)?;
        let (object_type, name_idx) = match kind.as_str() {
            "PROCEDURE" | "FUNCTION" | "TRIGGER" | "VIEW" => (kind, i + 1),
            "PACKAGE" | "TYPE" => {
                if up(i + 1).as_deref() == Some("BODY") {
                    (format!("{kind} BODY"), i + 2)
                } else {
                    (kind, i + 1)
                }
            }
            _ => return None,
        };
        let raw_name = tokens.get(name_idx)?;
        let (owner, name) = split_owner_object(raw_name);
        return Some(CompiledUnit {
            object_type,
            owner,
            name,
        });
    }

    if up(0).as_deref() == Some("ALTER") {
        let kind = up(1)?;
        if !matches!(
            kind.as_str(),
            "PROCEDURE" | "FUNCTION" | "TRIGGER" | "VIEW" | "PACKAGE" | "TYPE"
        ) {
            return None;
        }
        let raw_name = tokens.get(2)?;
        if up(3).as_deref() != Some("COMPILE") {
            return None;
        }
        let object_type =
            if (kind == "PACKAGE" || kind == "TYPE") && up(4).as_deref() == Some("BODY") {
                format!("{kind} BODY")
            } else {
                kind
            };
        let (owner, name) = split_owner_object(raw_name);
        return Some(CompiledUnit {
            object_type,
            owner,
            name,
        });
    }

    None
}

/// Extract up to `max` leading SQL tokens, skipping `--` and `/* ... */`
/// comments and preserving `owner.name` (and quoted `"Name"`) as one token.
fn leading_sql_words(sql: &str, max: usize) -> Vec<String> {
    let mut out = Vec::with_capacity(max);
    let bytes = sql.as_bytes();
    let len = bytes.len();
    let mut i = 0;

    while i < len && out.len() < max {
        // Skip whitespace
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= len {
            break;
        }
        // Skip `--` line comments
        if i + 1 < len && bytes[i] == b'-' && bytes[i + 1] == b'-' {
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Skip `/* ... */` block comments
        if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < len && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(len);
            continue;
        }
        // Read word (including dotted `owner.name` and double-quoted identifiers)
        let start = i;
        let mut in_dq = false;
        while i < len {
            let b = bytes[i];
            if b == b'"' {
                in_dq = !in_dq;
                i += 1;
            } else if in_dq
                || b.is_ascii_alphanumeric()
                || b == b'_'
                || b == b'$'
                || b == b'#'
                || b == b'.'
            {
                i += 1;
            } else {
                break;
            }
        }
        if i > start {
            out.push(sql[start..i].to_string());
        } else {
            break;
        }
    }
    out
}

/// Build the `DESCRIBE` SQL query for an Oracle table/view.
pub fn describe_query_sql(owner: Option<&str>, object: &str) -> String {
    let escaped_obj = object.replace('\'', "''");
    if let Some(owner) = owner {
        let escaped_owner = owner.replace('\'', "''");
        format!(
            "SELECT column_name AS \"Name\", \
                    CASE WHEN nullable = 'N' THEN 'NOT NULL' ELSE '' END AS \"Null?\", \
                    data_type || CASE \
                      WHEN data_type IN ('VARCHAR2','NVARCHAR2','CHAR','NCHAR','RAW') THEN '(' || char_length || ')' \
                      WHEN data_type = 'NUMBER' AND data_precision IS NOT NULL THEN '(' || data_precision || CASE WHEN NVL(data_scale, 0) > 0 THEN ',' || data_scale ELSE '' END || ')' \
                      ELSE '' END AS \"Type\", \
                    data_default AS \"Default\" \
             FROM all_tab_columns \
             WHERE owner = '{escaped_owner}' AND table_name = '{escaped_obj}' \
             ORDER BY column_id"
        )
    } else {
        format!(
            "SELECT column_name AS \"Name\", \
                    CASE WHEN nullable = 'N' THEN 'NOT NULL' ELSE '' END AS \"Null?\", \
                    data_type || CASE \
                      WHEN data_type IN ('VARCHAR2','NVARCHAR2','CHAR','NCHAR','RAW') THEN '(' || char_length || ')' \
                      WHEN data_type = 'NUMBER' AND data_precision IS NOT NULL THEN '(' || data_precision || CASE WHEN NVL(data_scale, 0) > 0 THEN ',' || data_scale ELSE '' END || ')' \
                      ELSE '' END AS \"Type\", \
                    data_default AS \"Default\" \
             FROM user_tab_columns \
             WHERE table_name = '{escaped_obj}' \
             ORDER BY column_id"
        )
    }
}

/// Build the `ALL_ERRORS` / `USER_ERRORS` lookup SQL for `SHOW ERRORS` or
/// automatic post-compile error reporting.
pub fn compilation_errors_sql(
    object_type: Option<&str>,
    owner: Option<&str>,
    name: Option<&str>,
) -> String {
    let mut clauses = Vec::new();
    let table = if let Some(owner) = owner {
        clauses.push(format!("owner = '{}'", owner.replace('\'', "''")));
        "all_errors"
    } else {
        "user_errors"
    };
    if let Some(obj_type) = object_type {
        clauses.push(format!("type = '{}'", obj_type.replace('\'', "''")));
    }
    if let Some(name) = name {
        clauses.push(format!("name = '{}'", name.replace('\'', "''")));
    }
    let where_clause = if clauses.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", clauses.join(" AND "))
    };
    format!(
        "SELECT type, name, line, position, attribute, text \
         FROM {table}{where_clause} \
         ORDER BY name, type, sequence"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preprocesses_define_prompt_set_and_describe() {
        let script = r#"
REM Deploy script
SET DEFINE ON
SET SERVEROUTPUT ON
SET TIMING ON
DEFINE schema_name = 'HR'
DEFINE tbl = EMPLOYEES
PROMPT Querying &schema_name..&tbl
SELECT * FROM &schema_name..&tbl;
DESC HR.EMPLOYEES
SHOW ERRORS PACKAGE BODY HR.EMP_PKG
"#;
        let actions = preprocess_script(script);
        assert_eq!(actions.len(), 6);
        assert_eq!(actions[0], ScriptAction::SetServerOutput(true));
        assert_eq!(actions[1], ScriptAction::SetTiming(true));
        assert_eq!(
            actions[2],
            ScriptAction::Prompt("Querying HR.EMPLOYEES".into())
        );
        match &actions[3] {
            ScriptAction::Sql(stmt) => assert_eq!(stmt.text, "SELECT * FROM HR.EMPLOYEES"),
            other => panic!("expected Sql, got {other:?}"),
        }
        assert_eq!(
            actions[4],
            ScriptAction::Describe {
                owner: Some("HR".into()),
                object: "EMPLOYEES".into(),
            }
        );
        assert_eq!(
            actions[5],
            ScriptAction::ShowErrors {
                object_type: Some("PACKAGE BODY".into()),
                owner: Some("HR".into()),
                name: Some("EMP_PKG".into()),
            }
        );
    }

    #[test]
    fn set_define_off_preserves_ampersands() {
        let script = "SET DEFINE OFF\nSELECT 'R&D' FROM DUAL;";
        let actions = preprocess_script(script);
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            ScriptAction::Sql(stmt) => assert_eq!(stmt.text, "SELECT 'R&D' FROM DUAL"),
            other => panic!("expected Sql, got {other:?}"),
        }
    }

    #[test]
    fn sql_set_transaction_is_not_swallowed_by_sqlplus_set() {
        let script = "SET TRANSACTION READ ONLY;\nSELECT 1 FROM DUAL;";
        let actions = preprocess_script(script);
        assert_eq!(actions.len(), 2);
        match &actions[0] {
            ScriptAction::Sql(stmt) => assert_eq!(stmt.text, "SET TRANSACTION READ ONLY"),
            other => panic!("expected Sql, got {other:?}"),
        }
    }

    #[test]
    fn stored_units_stay_whole_after_a_comment_or_editionable() {
        let body = "TRIGGER t BEFORE INSERT ON x FOR EACH ROW\nBEGIN\n  :NEW.a := 1;\n  :NEW.b := 2;\nEND;";
        for head in [
            "CREATE OR REPLACE ",
            "-- audit; trigger\nCREATE OR REPLACE EDITIONABLE ",
            "/* note */\ncreate  or  replace\n",
        ] {
            let sql = format!("{head}{body}\n/\nSELECT 1 FROM dual;\n");
            let statements: Vec<String> = preprocess_script(&sql)
                .into_iter()
                .map(|action| match action {
                    ScriptAction::Sql(s) => s.text,
                    other => panic!("{other:?}"),
                })
                .collect();
            assert_eq!(statements.len(), 2, "{statements:?}");
            assert!(
                statements[0].ends_with(":NEW.b := 2;\nEND;"),
                "{statements:?}"
            );
        }
    }

    #[test]
    fn detects_compiled_plsql_units() {
        let u1 = detect_compiled_unit(
            "-- comment\nCREATE OR REPLACE PACKAGE BODY hr.emp_pkg AS BEGIN NULL; END;",
        )
        .unwrap();
        assert_eq!(u1.object_type, "PACKAGE BODY");
        assert_eq!(u1.owner.as_deref(), Some("HR"));
        assert_eq!(u1.name, "EMP_PKG");

        let u2 = detect_compiled_unit("ALTER PROCEDURE my_proc COMPILE DEBUG").unwrap();
        assert_eq!(u2.object_type, "PROCEDURE");
        assert_eq!(u2.owner, None);
        assert_eq!(u2.name, "MY_PROC");

        assert!(detect_compiled_unit("SELECT * FROM dual").is_none());
    }
}
