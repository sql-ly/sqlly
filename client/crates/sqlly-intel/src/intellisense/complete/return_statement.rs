//! Completion after `RETURN ▏` in a routine body.
//!
//! A `RETURN` hands back a value, and the value is almost always a variable
//! or a parameter the routine already has: `RETURN @Total`, `RETURN v_count`.
//! The general path read the position as the start of a query and offered
//! its clause keywords, which never follow `RETURN`. This module offers the
//! variables and parameters in scope first — the `@` names a T-SQL body has
//! used so far, the named parameters and `DECLARE`d locals of a PL/pgSQL,
//! MySQL or PL/SQL routine — then the few words `RETURN` takes on the
//! engine (`RETURN QUERY`, `RETURN NEXT`, `RETURN NULL`).
//!
//! An inline table function's `RETURNS TABLE AS RETURN (SELECT …)` is not a
//! value `RETURN`; it is left to the general path.

use sqlly_lang::sqlmodel::Dialect;

use super::context::statement_tokens;
use super::query_local::query_parameters;
use super::scan::{ScanTokenKind, scan_tokens};
use super::text::current_prefix;
use crate::intellisense::score::{finalize_completion_items, push_match, reset_push_cap_state};
use crate::intellisense::types::{CompletionItem, CompletionKind, CompletionSource};

const VARIABLE_SCORE: i32 = 1_000;
const KEYWORD_SCORE: i32 = 500;

/// The completions when `cursor` sits after a `RETURN` that starts a
/// statement on `dialect`, best first, or `None` anywhere else.
pub fn return_items(dialect: Dialect, sql: &str, cursor: usize) -> Option<Vec<CompletionItem>> {
    return_items_in_statement(dialect, sql, cursor, sql, cursor)
}

/// Like [`return_items`], checking only `stmt_sql` for the `RETURN` head so
/// non-RETURN keystrokes avoid full-document statement splitting, while still
/// scanning `full_sql` for declared variables/locals when a `RETURN` is found.
pub(crate) fn return_items_in_statement(
    dialect: Dialect,
    full_sql: &str,
    full_cursor: usize,
    stmt_sql: &str,
    rel_cursor: usize,
) -> Option<Vec<CompletionItem>> {
    let rel_cursor = rel_cursor.min(stmt_sql.len());
    let prefix = current_prefix(stmt_sql, rel_cursor);
    let prefix_start = rel_cursor - prefix.len();
    let (scanned, _) = statement_tokens(stmt_sql, rel_cursor);
    let base = scanned.first()?.paren_depth;
    let before: Vec<_> = scanned
        .iter()
        .take_while(|t| t.end_byte <= prefix_start)
        .collect();
    let last = before.last()?;
    if last.kind != ScanTokenKind::Word
        || last.paren_depth != base
        || !last.text.as_str().eq_ignore_ascii_case("RETURN")
    {
        return None;
    }
    // `RETURNS TABLE AS RETURN (SELECT …)`: the body of an inline table
    // function, not a value.
    if before.len() >= 2 {
        let previous = &before[before.len() - 2];
        if previous.kind == ScanTokenKind::Word && previous.text.as_str().eq_ignore_ascii_case("AS")
        {
            return None;
        }
    }
    // Inside an unsplit `CREATE … ` the `RETURN` must be in the body: PL/SQL's
    // head has its own `RETURN type` slot (`f(p NUMBER) RETURN ▏`).
    let head = before[0];
    if head.kind == ScanTokenKind::Word
        && ["CREATE", "ALTER"]
            .iter()
            .any(|w| head.text.as_str().eq_ignore_ascii_case(w))
        && !before[..before.len() - 1].iter().any(|t| {
            t.kind == ScanTokenKind::Semicolon
                || (t.kind == ScanTokenKind::Word
                    && ["BEGIN", "THEN", "ELSE", "LOOP", "DO"]
                        .iter()
                        .any(|w| t.text.as_str().eq_ignore_ascii_case(w)))
        })
    {
        return None;
    }

    reset_push_cap_state();
    let mut items = Vec::new();
    let full_prefix_start = full_cursor.min(full_sql.len()).saturating_sub(prefix.len());
    let mut names = query_parameters(full_sql, full_prefix_start);
    if dialect != Dialect::SqlServer {
        for name in routine_locals(&full_sql[..full_prefix_start]) {
            if !names.iter().any(|n| n.eq_ignore_ascii_case(&name)) {
                names.push(name);
            }
        }
    }
    for (rank, name) in names.iter().enumerate() {
        push_match(
            &mut items,
            name,
            name,
            CompletionKind::Parameter,
            CompletionSource::Inferred,
            VARIABLE_SCORE - rank as i32,
            prefix,
        );
    }
    let keywords: &[&str] = match dialect {
        Dialect::Postgres => &["QUERY", "NEXT", "NULL"],
        _ => &["NULL"],
    };
    for (rank, keyword) in keywords.iter().enumerate() {
        push_match(
            &mut items,
            keyword,
            keyword,
            CompletionKind::Keyword,
            CompletionSource::Keyword,
            KEYWORD_SCORE - rank as i32,
            prefix,
        );
    }
    finalize_completion_items(&mut items);
    Some(items)
}

/// Words that open a statement: one after a declaration's `;` means the
/// declarations are over.
const STATEMENT_WORDS: &[&str] = &[
    "BEGIN",
    "SET",
    "SELECT",
    "INSERT",
    "UPDATE",
    "DELETE",
    "MERGE",
    "IF",
    "WHILE",
    "LOOP",
    "FOR",
    "RETURN",
    "OPEN",
    "FETCH",
    "CLOSE",
    "CASE",
    "END",
    "CALL",
    "EXECUTE",
    "EXEC",
    "PERFORM",
    "RAISE",
    "WITH",
    "LEAVE",
    "ITERATE",
    "REPEAT",
    "SIGNAL",
    "COMMIT",
    "ROLLBACK",
    "EXCEPTION",
    "NULL",
    "DECLARE",
    "CREATE",
    "ALTER",
    "DROP",
    "TRUNCATE",
    "GO",
    "ELSE",
    "ELSIF",
    "ELSEIF",
    "GRANT",
    "REVOKE",
];

/// Declarations that name no variable: a cursor, a condition, a handler.
const NOT_A_VARIABLE: &[&str] = &["CURSOR", "CONTINUE", "EXIT", "UNDO", "CONDITION", "HANDLER"];

const PARAMETER_MODES: &[&str] = &["IN", "OUT", "INOUT", "VARIADIC", "NOCOPY"];

/// The named parameters of the routine `text` creates and the locals its
/// declaration sections name, in order of appearance. Routines whose
/// variables carry `@` are read by the caller.
fn routine_locals(text: &str) -> Vec<String> {
    let tokens = scan_tokens(text);
    let mut names: Vec<String> = Vec::new();
    let mut push = |name: &str| {
        if name.is_empty() || name.starts_with('@') || name.starts_with('#') {
            return;
        }
        if !names.iter().any(|n| n.eq_ignore_ascii_case(name)) {
            names.push(name.to_string());
        }
    };
    let word_at = |i: usize| -> &str {
        match tokens.get(i) {
            Some(t) if t.kind == ScanTokenKind::Word => t.text.as_str(),
            _ => "",
        }
    };
    let is = |i: usize, w: &str| word_at(i).eq_ignore_ascii_case(w);
    let is_one_of = |i: usize, words: &[&str]| words.iter().any(|w| is(i, w));

    // Parameters: `FUNCTION name (a int, b text)` / `PROCEDURE name (IN a INT)`.
    if let Some(kind) = (0..tokens.len()).find(|&i| is(i, "FUNCTION") || is(i, "PROCEDURE")) {
        let depth = tokens[kind].paren_depth;
        if let Some(open) = (kind + 1..tokens.len())
            .find(|&i| tokens[i].kind == ScanTokenKind::LeftParen && tokens[i].paren_depth == depth)
        {
            let mut segment: Vec<&str> = Vec::new();
            let mut i = open + 1;
            while i < tokens.len() {
                let t = &tokens[i];
                if t.paren_depth <= depth {
                    break;
                }
                if t.paren_depth == depth + 1 && t.kind == ScanTokenKind::Comma {
                    parameter_name(&segment).map(&mut push);
                    segment.clear();
                } else if t.paren_depth == depth + 1 && t.kind == ScanTokenKind::Word {
                    segment.push(t.text.as_str());
                }
                i += 1;
            }
            parameter_name(&segment).map(&mut push);
        }
    }

    // Declarations: `DECLARE a int; b text; BEGIN` (PL/pgSQL), `DECLARE a
    // INT;` statements (MySQL), and the section between PL/SQL's `IS` / `AS`
    // and its `BEGIN`.
    let is_oracle_section = |i: usize| {
        i > 0
            && (is(i, "IS") || is(i, "AS"))
            && tokens[i].paren_depth == 0
            && word_at(0).eq_ignore_ascii_case("CREATE")
            && !word_at(i + 1).is_empty()
            && !is_one_of(i + 1, STATEMENT_WORDS)
            && !is_one_of(i + 1, &["$$", "LANGUAGE"])
            && (0..i).any(|k| is(k, "PROCEDURE") || is(k, "FUNCTION") || is(k, "PACKAGE"))
            && !word_at(i - 1).starts_with('@')
            && !is_one_of(i - 1, &["EXECUTE", "EXEC", "RETURN", "RETURNS"])
            && tokens[i - 1].kind != ScanTokenKind::Comma
    };
    let mut i = 0;
    while i < tokens.len() {
        if is(i, "DECLARE") || is_oracle_section(i) {
            let mut at_name = true;
            let mut j = i + 1;
            while j < tokens.len() {
                let t = &tokens[j];
                if t.kind == ScanTokenKind::Word && at_name {
                    let word = t.text.as_str();
                    if is_one_of(j, STATEMENT_WORDS) {
                        break;
                    }
                    if !is_one_of(j, NOT_A_VARIABLE) && !is_one_of(j + 1, &["CURSOR"]) {
                        push(word);
                    }
                    at_name = false;
                } else if t.kind == ScanTokenKind::Semicolon
                    && t.paren_depth == tokens[i].paren_depth
                {
                    // The next declaration, unless a statement starts here.
                    at_name = true;
                    if is(j + 1, "DECLARE") || is_one_of(j + 1, STATEMENT_WORDS) {
                        break;
                    }
                }
                j += 1;
            }
            i = j;
        }
        i += 1;
    }
    names
}

/// The name in one parameter segment (`IN a INT`, `b text DEFAULT 'x'`); a
/// segment of one word is an unnamed parameter's type.
fn parameter_name<'a>(segment: &[&'a str]) -> Option<&'a str> {
    let words: Vec<&str> = segment
        .iter()
        .copied()
        .filter(|w| !PARAMETER_MODES.iter().any(|m| w.eq_ignore_ascii_case(m)))
        .collect();
    match words.as_slice() {
        [name, _, ..] => Some(name),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels(dialect: Dialect, case: &str) -> Option<Vec<String>> {
        let cursor = case.find('|').expect("|");
        let sql = case.replacen('|', "", 1);
        return_items(dialect, &sql, cursor)
            .map(|items| items.into_iter().map(|i| i.label).collect())
    }

    #[test]
    fn tsql_return_offers_the_variables_in_scope_first() {
        let got = labels(
            Dialect::SqlServer,
            "CREATE PROCEDURE dbo.P @a int AS BEGIN DECLARE @x INT; RETURN |",
        )
        .unwrap();
        assert_eq!(got, ["@a", "@x", "NULL"]);
    }

    #[test]
    fn tsql_return_filters_on_the_typed_prefix() {
        let got = labels(
            Dialect::SqlServer,
            "CREATE FUNCTION dbo.F(@a int) RETURNS int AS BEGIN DECLARE @r int; RETURN @r|",
        )
        .unwrap();
        assert_eq!(got, ["@r"]);
    }

    #[test]
    fn inline_table_function_body_is_not_a_value_return() {
        assert_eq!(
            labels(
                Dialect::SqlServer,
                "CREATE FUNCTION dbo.F(@a int) RETURNS TABLE AS RETURN |",
            ),
            None
        );
    }

    #[test]
    fn elsewhere_is_none() {
        assert_eq!(labels(Dialect::SqlServer, "SELECT 1 FROM t WHERE |"), None);
        assert_eq!(
            labels(Dialect::SqlServer, "CREATE FUNCTION f() RETURNS |"),
            None
        );
    }

    #[test]
    fn plpgsql_return_offers_parameters_and_declared_locals() {
        let got = labels(
            Dialect::Postgres,
            "CREATE OR REPLACE FUNCTION f(a int, OUT b text, c numeric DEFAULT 1) RETURNS int LANGUAGE plpgsql AS $$ DECLARE r int; cur CURSOR FOR SELECT 1; n text := 'x'; BEGIN r := a; RETURN |",
        )
        .unwrap();
        assert_eq!(got, ["a", "b", "c", "r", "n", "QUERY", "NEXT", "NULL"]);
    }

    #[test]
    fn mysql_return_offers_parameters_and_declared_locals() {
        let got = labels(
            Dialect::MySql,
            "CREATE FUNCTION f(a INT, b VARCHAR(10)) RETURNS INT DETERMINISTIC BEGIN DECLARE r INT; DECLARE CONTINUE HANDLER FOR NOT FOUND SET r = 0; SET r = a; RETURN |",
        )
        .unwrap();
        assert_eq!(got, ["a", "b", "r", "NULL"]);
    }

    #[test]
    fn plsql_return_offers_the_declaration_section() {
        let got = labels(
            Dialect::Oracle,
            "CREATE OR REPLACE FUNCTION f(p_id IN NUMBER) RETURN NUMBER IS v_total NUMBER; v_name VARCHAR2(10); BEGIN RETURN |",
        )
        .unwrap();
        assert_eq!(got, ["p_id", "v_total", "v_name", "NULL"]);
    }
}
