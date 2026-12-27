//! Oracle script splitting (moved here from the Oracle driver so the driver
//! and the safety gates share one split — see `seclex::execution_units`).
//!
//! OCI executes one statement per call and rejects a trailing `;` on plain
//! SQL, while a PL/SQL unit (`BEGIN … END;`, `DECLARE … END;`, `CREATE
//! PROCEDURE/FUNCTION/PACKAGE/TRIGGER … END;`) is one statement that keeps
//! every `;` inside it and, by SQL*Plus convention, is closed by a `/` alone
//! on its own line. The shared `sqlly-lang` splitter knows about `/` but
//! splits anonymous blocks on their inner `;`, so this module walks the
//! strict token stream itself:
//!
//! - a statement whose head is `BEGIN`, `DECLARE`, or a routine-creating
//!   `CREATE` runs to the `/` separator; without one it ends at the `;` that
//!   closes its outermost `BEGIN`/`END` pair (a package spec or type body
//!   opens that pair at the header, `CASE` and `END CASE` balance, `END IF`
//!   and `END LOOP` are neutral; a local procedure's own `END` does not end
//!   the unit around it);
//! - `WITH FUNCTION …` (a SQL statement carrying PL/SQL) runs to the `/`;
//! - everything else ends at the next top-level `;` or `/`;
//! - SQL*Plus `EXEC`/`EXECUTE proc(...)` is sugar for `BEGIN proc(...); END;`.

use crate::sqllex::{CommentShape, LexErrorKind, StrictLexer, Token, TokenKind};
use crate::sqlmodel::{Dialect, Span};

/// One statement ready for OCI: plain SQL has no terminator; PL/SQL keeps
/// its closing `END;`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptStatement {
    pub text: String,
    pub plsql: bool,
}

/// Split an Oracle script into executable statements.
pub fn split_script(src: &str) -> Vec<ScriptStatement> {
    split_script_spans(src)
        .into_iter()
        .map(|(statement, _, _)| statement)
        .collect()
}

/// [`split_script`] with the byte range of the source each statement came
/// from (the statement text may be rewritten: terminators trimmed, `EXEC`
/// sugar expanded).
pub fn split_script_spans(src: &str) -> Vec<(ScriptStatement, usize, usize)> {
    let tokens = StrictLexer::tokenize(src, Dialect::Oracle);
    let mut out = Vec::new();
    for_each_unit(&tokens, |start, end, unit| {
        let byte_start = tokens[start].span.start;
        let byte_end = if end < tokens.len() {
            tokens[end].span.start
        } else {
            src.len()
        };
        let raw = &src[byte_start..byte_end];
        let text = raw.trim();
        if !text.is_empty() {
            let lead = raw.len() - raw.trim_start().len();
            out.push((
                render(text, unit, &tokens[start]),
                byte_start + lead,
                byte_start + lead + text.len(),
            ));
        }
    });
    out
}

/// Where Run SQL File cuts an Oracle script: the byte ranges
/// [`split_script`] cuts at, each reaching back over the comments and
/// SQL*Plus lines above its statement, plus whatever such lines are left
/// after the last one. `Err` when a string, comment or PL/SQL body is still
/// open at the end.
pub(crate) fn file_units(src: &str) -> Result<Vec<(usize, usize)>, String> {
    let tokens = tokenize_without_directives(src);
    for t in &tokens {
        if let TokenKind::Error(kind) = &t.kind {
            match kind {
                LexErrorKind::UnterminatedString => {
                    return Err("unterminated single-quoted string".into());
                }
                LexErrorKind::UnterminatedQuotedIdent => {
                    return Err("unterminated double-quoted string".into());
                }
                LexErrorKind::UnterminatedBlockComment => {
                    return Err("unterminated block comment".into());
                }
                _ => {}
            }
        }
    }
    let mut out = Vec::new();
    let mut from = 0;
    let mut open = false;
    for_each_unit(&tokens, |start, end, unit| {
        let to = tokens.get(end).map_or(src.len(), |t| t.span.start);
        // Terminators and separators between two statements belong to
        // neither.
        let lead = tokens[..start]
            .iter()
            .rposition(|t| !t.is_trivia())
            .map_or(0, |i| tokens[i].span.end);
        out.push((lead.max(from), to));
        from = to;
        open = matches!(unit, Unit::PlSql { .. })
            && end == tokens.len()
            && !plsql_is_complete(&tokens[start..end], unit);
    });
    if open {
        return Err("unfinished PL/SQL block: its body has no closing END".into());
    }
    let tail = tokens
        .iter()
        .rposition(|t| !t.is_trivia())
        .map_or(0, |i| tokens[i].span.end);
    out.push((tail.max(from), src.len()));
    Ok(out)
}

/// Whether a PL/SQL unit that runs to the end of the script has its closing
/// `END`. A call specification (`LANGUAGE JAVA …`, `CALL p`) has no body.
fn plsql_is_complete(tokens: &[Token<'_>], unit: &Unit) -> bool {
    let Unit::PlSql { initial_depth } = unit else {
        return true;
    };
    let mut blocks = Blocks::new(*initial_depth);
    let mut i = 0;
    while i < tokens.len() {
        i = blocks.advance(tokens, i);
    }
    blocks.closed()
        || (!blocks.opened
            && (tokens.iter().any(|t| {
                ["language", "external", "call"]
                    .iter()
                    .any(|w| word_eq(t, w))
            }) || has_implementation_elsewhere(tokens)))
}

/// `… AS MLE MODULE m …`, `… PIPELINED USING t` and the like: the words count
/// only in that place, since a body may have a `USING` of its own.
fn has_implementation_elsewhere(tokens: &[Token<'_>]) -> bool {
    let words: Vec<_> = tokens.iter().filter(|t| !t.is_trivia()).collect();
    let one_of = |t: &Token<'_>, of: &[&str]| of.iter().any(|w| word_eq(t, w));
    words
        .windows(2)
        .any(|w| one_of(w[0], &["pipelined", "polymorphic", "aggregate"]) && word_eq(w[1], "using"))
        || words.windows(3).any(|w| {
            one_of(w[0], &["as", "is"])
                && word_eq(w[1], "mle")
                && one_of(w[2], &["module", "language"])
        })
}

/// Visit each executable unit as `(first token, end token (exclusive), unit)`.
fn for_each_unit(tokens: &[Token<'_>], mut visit: impl FnMut(usize, usize, &Unit)) {
    let mut i = 0;
    while i < tokens.len() {
        // Skip trivia, stray terminators and separators between statements.
        let t = &tokens[i];
        if t.is_trivia() || t.kind == TokenKind::Semicolon || is_slash_separator(tokens, i) {
            i += 1;
            continue;
        }
        let start = i;
        let unit = classify(tokens, start);
        let (end, next) = match unit {
            Unit::Sql => end_of_sql(tokens, start),
            Unit::PlSql { initial_depth } => end_of_plsql(tokens, start, initial_depth),
            Unit::SqlWithPlSql => end_at_slash(tokens, start),
        };
        visit(start, end, &unit);
        i = next;
    }
}

/// One statement or PL/SQL unit of a script, for analysis in the editor.
#[derive(Debug, Clone)]
pub struct ScriptUnit<'a> {
    /// Its tokens, whitespace and comments left out, terminator left out for
    /// plain SQL.
    pub tokens: Vec<Token<'a>>,
    pub plsql: bool,
    /// Whether a `;` or `/` ends it. The statement being typed has none yet.
    pub terminated: bool,
}

/// Split a script for analysis. Unlike [`split_script`], lines that belong to
/// SQL*Plus (`PROMPT don't stop`, `REM …`, `SET DEFINE OFF`) are left out:
/// they are not SQL, and an apostrophe in one would otherwise open a string.
pub fn script_units(src: &str) -> Vec<ScriptUnit<'_>> {
    let tokens = tokenize_without_directives(src);
    let mut out = Vec::new();
    for_each_unit(&tokens, |start, end, unit| {
        let plsql = !matches!(unit, Unit::Sql);
        out.push(ScriptUnit {
            tokens: tokens[start..end]
                .iter()
                .filter(|t| !t.is_trivia())
                .copied()
                .collect(),
            plsql,
            terminated: end < tokens.len()
                || (plsql && tokens[end - 1].kind == TokenKind::Semicolon),
        });
    });
    out
}

/// Tokenize, reading each SQL*Plus line as one comment.
fn tokenize_without_directives(src: &str) -> Vec<Token<'_>> {
    // Only a line that starts where a statement could is a directive.
    let mut at_boundary = true;
    let mut in_plsql = false;
    let mut seen = 0;
    StrictLexer::tokenize_with(src, Dialect::Oracle, |pos, out| {
        for t in &out[seen.min(out.len())..] {
            if t.is_trivia() {
                continue;
            }
            let slash_line = t.text == "/" && starts_line(src, t.span.start) && {
                let after = src[t.span.end..].trim_start_matches([' ', '\t', '\r']);
                after.is_empty() || after.starts_with('\n')
            };
            if at_boundary && !slash_line {
                in_plsql = starts_plsql(&src[t.span.start..]);
            }
            if slash_line {
                in_plsql = false;
            }
            at_boundary = !in_plsql && (slash_line || t.kind == TokenKind::Semicolon);
        }
        seen = out.len();
        if !at_boundary || !starts_line(src, pos) {
            return None;
        }
        let line = src[pos..].lines().next().unwrap_or("").trim_end();
        if !is_directive(line) {
            return None;
        }
        let end = pos + line.len();
        out.push(Token {
            kind: TokenKind::Comment(CommentShape::Line),
            span: Span::new(pos, end),
            text: &src[pos..end],
        });
        Some(end)
    })
}

/// Whether only blanks sit between `pos` and the start of its line.
fn starts_line(src: &str, pos: usize) -> bool {
    let before = src[..pos].trim_end_matches([' ', '\t']);
    before.is_empty() || before.ends_with('\n')
}

/// Whether the statement at the start of `rest` is a PL/SQL unit. Only its
/// first few words are read.
fn starts_plsql(rest: &str) -> bool {
    let mut words = 0;
    let head = StrictLexer::tokenize_while(rest, Dialect::Oracle, |t| {
        words += usize::from(!t.is_trivia());
        words < 8
    });
    !head.is_empty() && !matches!(classify(&head, 0), Unit::Sql)
}

/// Whether a line is a SQL*Plus command rather than SQL.
fn is_directive(line: &str) -> bool {
    if line.starts_with('@') {
        return true;
    }
    let mut words = line
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .filter(|w| !w.is_empty());
    let head = words.next().unwrap_or("").to_ascii_uppercase();
    match head.as_str() {
        "SET" => {
            let option = words.next().unwrap_or("").to_ascii_uppercase();
            !matches!(
                option.as_str(),
                "" | "TRANSACTION" | "CONSTRAINT" | "CONSTRAINTS" | "ROLE"
            )
        }
        "PROMPT" | "PRO" | "REM" | "REMARK" | "DEFINE" | "DEF" | "UNDEFINE" | "UNDEF" | "DESC"
        | "DESCRIBE" | "SHOW" | "SHO" | "WHENEVER" | "ACCEPT" | "ACC" | "SPOOL" | "SPO"
        | "COLUMN" | "COL" | "TTITLE" | "BTITLE" | "PAUSE" | "CLEAR" | "FEEDBACK" | "PAGESIZE"
        | "LINESIZE" | "VARIABLE" | "VAR" | "PRINT" | "HOST" | "CONNECT" | "CONN" | "BREAK"
        | "COMPUTE" | "TIMING" | "START" | "EXIT" | "QUIT" => true,
        _ => false,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Unit {
    Sql,
    PlSql {
        initial_depth: usize,
    },
    /// `WITH FUNCTION … SELECT …`: SQL that embeds PL/SQL and needs `/`.
    SqlWithPlSql,
}

fn render(text: &str, unit: &Unit, head: &Token<'_>) -> ScriptStatement {
    match unit {
        Unit::Sql => {
            if head.text.eq_ignore_ascii_case("exec") || head.text.eq_ignore_ascii_case("execute") {
                // SQL*Plus sugar: `EXEC dbms_output.put_line('x')`.
                let body = text[head.text.len()..]
                    .trim()
                    .trim_end_matches(';')
                    .trim_end();
                if !body.is_empty() {
                    return ScriptStatement {
                        text: format!("BEGIN {body}; END;"),
                        plsql: true,
                    };
                }
            }
            ScriptStatement {
                text: text.trim_end_matches(';').trim_end().to_string(),
                plsql: false,
            }
        }
        Unit::PlSql { .. } => {
            // Exactly one closing `;` after the final END, whatever the user
            // (or a caller appending its own terminator) wrote.
            let body = text.trim_end_matches(|c: char| c == ';' || c.is_whitespace());
            ScriptStatement {
                text: format!("{body};"),
                plsql: true,
            }
        }
        Unit::SqlWithPlSql => ScriptStatement {
            text: text.trim_end_matches(';').trim_end().to_string(),
            plsql: true,
        },
    }
}

/// Significant (non-trivia) token index at or after `i`.
fn next_significant(tokens: &[Token<'_>], mut i: usize) -> Option<usize> {
    while i < tokens.len() {
        if !tokens[i].is_trivia() {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn word_eq(t: &Token<'_>, word: &str) -> bool {
    t.is_word() && t.text.eq_ignore_ascii_case(word)
}

/// The routine kinds whose `CREATE` opens a PL/SQL unit, with the block
/// depth the header itself contributes: a package (spec or body) and a type
/// body end with an `END` that has no `BEGIN` of its own.
fn create_unit(tokens: &[Token<'_>], after_create: usize) -> Option<Unit> {
    let mut i = after_create;
    // CREATE [OR REPLACE] [[NON]EDITIONABLE] <kind>
    loop {
        let idx = next_significant(tokens, i)?;
        let t = &tokens[idx];
        if word_eq(t, "or")
            || word_eq(t, "replace")
            || word_eq(t, "editionable")
            || word_eq(t, "noneditionable")
        {
            i = idx + 1;
            continue;
        }
        let next_is_body = next_significant(tokens, idx + 1)
            .map(|n| word_eq(&tokens[n], "body"))
            .unwrap_or(false);
        if t.text.eq_ignore_ascii_case("procedure")
            || t.text.eq_ignore_ascii_case("function")
            || t.text.eq_ignore_ascii_case("trigger")
        {
            return Some(Unit::PlSql { initial_depth: 0 });
        }
        if t.text.eq_ignore_ascii_case("package")
            || (t.text.eq_ignore_ascii_case("type") && next_is_body)
        {
            return Some(Unit::PlSql { initial_depth: 1 });
        }
        return None;
    }
}

fn classify(tokens: &[Token<'_>], head: usize) -> Unit {
    let t = &tokens[head];
    if word_eq(t, "begin") || word_eq(t, "declare") {
        return Unit::PlSql { initial_depth: 0 };
    }
    if word_eq(t, "create") {
        return create_unit(tokens, head + 1).unwrap_or(Unit::Sql);
    }
    if word_eq(t, "with")
        && let Some(n) = next_significant(tokens, head + 1)
        && (word_eq(&tokens[n], "function") || word_eq(&tokens[n], "procedure"))
    {
        return Unit::SqlWithPlSql;
    }
    Unit::Sql
}

/// `/` alone on its line (nothing but whitespace/comments around it on that
/// line) is the SQL*Plus block terminator.
fn is_slash_separator(tokens: &[Token<'_>], i: usize) -> bool {
    let t = &tokens[i];
    if t.kind != TokenKind::Operator || t.text != "/" {
        return false;
    }
    let before_ok = tokens[..i]
        .iter()
        .rev()
        .take_while(|p| p.is_trivia())
        .any(|p| p.kind == TokenKind::Whitespace && p.text.contains('\n'))
        || tokens[..i].iter().all(|p| p.is_trivia());
    let after_ok = tokens[i + 1..]
        .iter()
        .take_while(|n| n.is_trivia())
        .any(|n| n.kind == TokenKind::Whitespace && n.text.contains('\n'))
        || tokens[i + 1..].iter().all(|n| n.is_trivia());
    before_ok && after_ok
}

/// Plain SQL: up to the next top-level `;` or `/` separator. Returns the
/// exclusive end token index and the index to resume scanning from.
fn end_of_sql(tokens: &[Token<'_>], start: usize) -> (usize, usize) {
    let mut depth = 0i32;
    let mut i = start;
    while i < tokens.len() {
        let t = &tokens[i];
        match t.kind {
            TokenKind::LParen => depth += 1,
            TokenKind::RParen => depth -= 1,
            TokenKind::Semicolon if depth <= 0 => return (i, i + 1),
            _ if is_slash_separator(tokens, i) => return (i, i + 1),
            _ => {}
        }
        i += 1;
    }
    (tokens.len(), tokens.len())
}

/// The open blocks of a PL/SQL unit.
struct Blocks {
    /// Innermost last; `true` for a `CASE`, whose `END` closes no block.
    open: Vec<bool>,
    /// The unit's own block has begun.
    opened: bool,
    /// Local procedures and functions whose header (`PROCEDURE q IS`) has
    /// been read and whose own block has not closed yet: their `END;` does
    /// not end the unit around them.
    local_bodies: usize,
    /// The first subprogram word is the unit's own header.
    header_read: bool,
}

impl Blocks {
    fn new(initial_depth: usize) -> Self {
        Self {
            open: vec![false; initial_depth],
            opened: initial_depth > 0,
            local_bodies: 0,
            header_read: false,
        }
    }

    fn closed(&self) -> bool {
        self.opened && self.open.is_empty() && self.local_bodies == 0
    }

    fn close_one(&mut self) {
        let block = self.open.pop() == Some(false);
        if block && self.open.is_empty() && self.local_bodies > 0 {
            self.local_bodies -= 1;
            // The enclosing block is still to come.
            self.opened = false;
        }
    }

    /// Read the token at `i`; returns the index to read next.
    fn advance(&mut self, tokens: &[Token<'_>], i: usize) -> usize {
        let t = &tokens[i];
        if !t.is_word() {
            return i + 1;
        }
        let is = |w: &str| t.text.eq_ignore_ascii_case(w);
        if is("begin") {
            self.open.push(false);
            self.opened = true;
        } else if is("case") {
            self.open.push(true);
        } else if is("declare") || is("trigger") {
            self.header_read = true;
        } else if self.open.is_empty() && (is("procedure") || is("function")) {
            if self.header_read && has_local_body(tokens, i + 1) {
                self.local_bodies += 1;
            }
            self.header_read = true;
        } else if is("compound") {
            // Compound triggers close each timing section with `END
            // <timing>` and the whole trigger with a final END.
            if next_significant(tokens, i + 1).is_some_and(|n| word_eq(&tokens[n], "trigger")) {
                self.open.push(false);
                self.opened = true;
            }
        } else if is("end") {
            // `END IF` / `END LOOP` close constructs that never opened a
            // block; `END CASE` closes the CASE counted above. The trailing
            // word is consumed with the END so it is not re-read as an
            // opener.
            if let Some(n) = next_significant(tokens, i + 1) {
                if word_eq(&tokens[n], "if") || word_eq(&tokens[n], "loop") {
                    return n + 1;
                }
                if word_eq(&tokens[n], "case") {
                    self.close_one();
                    return n + 1;
                }
            }
            self.close_one();
        }
        i + 1
    }
}

/// Whether the subprogram header after `from` is followed by a body: `IS` or
/// `AS` before the `;` that would make it a forward declaration.
fn has_local_body(tokens: &[Token<'_>], from: usize) -> bool {
    tokens[from..]
        .iter()
        .take_while(|t| t.kind != TokenKind::Semicolon)
        .any(|t| word_eq(t, "is") || word_eq(t, "as"))
}

/// A PL/SQL unit: to the `/` separator, or to the `;` that closes its
/// outermost block when no separator follows.
fn end_of_plsql(tokens: &[Token<'_>], start: usize, initial_depth: usize) -> (usize, usize) {
    let mut blocks = Blocks::new(initial_depth);
    let mut i = start;
    while i < tokens.len() {
        let t = &tokens[i];
        if is_slash_separator(tokens, i) {
            return (i, i + 1);
        }
        if t.kind == TokenKind::Semicolon && blocks.closed() {
            // Include this `;` (it closes the unit), then skip a `/` that
            // may follow so it is not re-read as a stray separator.
            let mut next = i + 1;
            if let Some(n) = next_significant(tokens, next)
                && is_slash_separator(tokens, n)
            {
                next = n + 1;
            }
            return (i + 1, next);
        }
        i = blocks.advance(tokens, i);
    }
    (tokens.len(), tokens.len())
}

fn end_at_slash(tokens: &[Token<'_>], start: usize) -> (usize, usize) {
    let mut i = start;
    while i < tokens.len() {
        if is_slash_separator(tokens, i) {
            return (i, i + 1);
        }
        i += 1;
    }
    (tokens.len(), tokens.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(src: &str) -> Vec<(String, bool)> {
        split_script(src)
            .into_iter()
            .map(|s| (s.text, s.plsql))
            .collect()
    }

    #[test]
    fn plain_statements_split_on_semicolon_and_lose_the_terminator() {
        assert_eq!(
            texts("SELECT 1 FROM DUAL;\nSELECT 2 FROM DUAL"),
            vec![
                ("SELECT 1 FROM DUAL".to_string(), false),
                ("SELECT 2 FROM DUAL".to_string(), false)
            ]
        );
    }

    #[test]
    fn semicolons_inside_strings_comments_and_parens_do_not_split() {
        let src = "SELECT ';' FROM DUAL; -- a; comment\n/* b; */ SELECT (1) FROM DUAL;";
        assert_eq!(
            texts(src),
            vec![
                ("SELECT ';' FROM DUAL".to_string(), false),
                ("SELECT (1) FROM DUAL".to_string(), false)
            ]
        );
    }

    #[test]
    fn anonymous_block_is_one_statement_closed_by_slash() {
        let src = "BEGIN\n  DBMS_OUTPUT.PUT_LINE('a');\n  NULL;\nEND;\n/\nSELECT 1 FROM DUAL;";
        let parts = texts(src);
        assert_eq!(parts.len(), 2, "{parts:?}");
        assert_eq!(
            parts[0].0,
            "BEGIN\n  DBMS_OUTPUT.PUT_LINE('a');\n  NULL;\nEND;"
        );
        assert!(parts[0].1);
        assert_eq!(parts[1], ("SELECT 1 FROM DUAL".to_string(), false));
    }

    #[test]
    fn block_without_slash_ends_at_its_outer_end() {
        let src = "DECLARE\n  n NUMBER;\nBEGIN\n  IF n IS NULL THEN\n    n := CASE WHEN 1 = 1 THEN 2 ELSE 3 END;\n  END IF;\n  FOR i IN 1..2 LOOP NULL; END LOOP;\nEND;\nSELECT 1 FROM DUAL";
        let parts = texts(src);
        assert_eq!(parts.len(), 2, "{parts:?}");
        assert!(parts[0].0.starts_with("DECLARE"));
        assert!(parts[0].0.ends_with("END LOOP;\nEND;"));
        assert!(parts[0].1);
        assert_eq!(parts[1].0, "SELECT 1 FROM DUAL");
    }

    #[test]
    fn nested_blocks_and_case_statements_balance() {
        let src = "BEGIN\n  BEGIN NULL; END;\n  CASE 1 WHEN 1 THEN NULL; END CASE;\nEND;\n\nSELECT 2 FROM DUAL;";
        let parts = texts(src);
        assert_eq!(parts.len(), 2, "{parts:?}");
        assert!(parts[0].0.ends_with("END CASE;\nEND;"));
        assert_eq!(parts[1].0, "SELECT 2 FROM DUAL");
    }

    #[test]
    fn routines_keep_their_bodies() {
        let src = "CREATE OR REPLACE PROCEDURE p AS\nBEGIN\n  INSERT INTO t VALUES (1);\n  DELETE FROM t;\nEND p;\n/\nCREATE OR REPLACE FUNCTION f RETURN NUMBER IS BEGIN RETURN 1; END;\n/\nCREATE OR REPLACE TRIGGER trg BEFORE INSERT ON t FOR EACH ROW BEGIN :new.id := 1; END;\n/\nSELECT f FROM DUAL;";
        let parts = texts(src);
        assert_eq!(parts.len(), 4, "{parts:?}");
        assert!(parts[0].0.contains("DELETE FROM t;"));
        assert!(parts[0].0.ends_with("END p;"));
        assert!(parts[0].1 && parts[1].1 && parts[2].1);
        assert_eq!(parts[3].0, "SELECT f FROM DUAL");
    }

    // https://github.com/dbgate/dbgate/issues/1447
    #[test]
    fn create_function_without_a_slash_is_sent_whole() {
        let src = "CREATE OR REPLACE FUNCTION test_func RETURN VARCHAR2 IS BEGIN RETURN 'OK'; END;";
        let parts = texts(src);
        assert_eq!(parts, vec![(src.to_string(), true)]);
    }

    #[test]
    fn package_spec_and_body_open_their_block_at_the_header() {
        let src = "CREATE OR REPLACE PACKAGE pkg AS\n  PROCEDURE a;\n  FUNCTION b RETURN NUMBER;\nEND pkg;\n/\nCREATE OR REPLACE PACKAGE BODY pkg AS\n  PROCEDURE a IS BEGIN NULL; END a;\n  FUNCTION b RETURN NUMBER IS BEGIN RETURN 1; END b;\nEND pkg;\n/\nCREATE TYPE BODY ty AS MEMBER FUNCTION f RETURN NUMBER IS BEGIN RETURN 1; END; END;\n/";
        let parts = texts(src);
        assert_eq!(parts.len(), 3, "{parts:?}");
        assert!(parts[0].0.ends_with("END pkg;"));
        assert!(parts[1].0.contains("END b;"));
        assert!(parts[1].0.ends_with("END pkg;"));
        assert!(parts[2].0.ends_with("END; END;"));
        // Without separators the header-opened depth still lets the spec end
        // at its own END.
        let src = "CREATE PACKAGE p AS PROCEDURE a; END p;\nSELECT 1 FROM DUAL;";
        let parts = texts(src);
        assert_eq!(parts.len(), 2, "{parts:?}");
        assert_eq!(parts[1].0, "SELECT 1 FROM DUAL");
    }

    #[test]
    fn create_table_and_type_specs_are_plain_sql() {
        let src = "CREATE TABLE t (id NUMBER);\nCREATE TYPE ty AS OBJECT (a NUMBER, MEMBER FUNCTION f RETURN NUMBER);\nCREATE INDEX i ON t (id);";
        let parts = texts(src);
        assert_eq!(parts.len(), 3, "{parts:?}");
        assert!(parts.iter().all(|p| !p.1));
        assert_eq!(parts[0].0, "CREATE TABLE t (id NUMBER)");
    }

    #[test]
    fn with_function_runs_to_the_slash() {
        let src = "WITH FUNCTION f RETURN NUMBER IS BEGIN RETURN 1; END;\nSELECT f() FROM DUAL\n/\nSELECT 2 FROM DUAL";
        let parts = texts(src);
        assert_eq!(parts.len(), 2, "{parts:?}");
        assert!(parts[0].0.starts_with("WITH FUNCTION"));
        assert!(parts[0].0.ends_with("SELECT f() FROM DUAL"));
        assert!(parts[0].1);
        assert_eq!(parts[1].0, "SELECT 2 FROM DUAL");
    }

    #[test]
    fn slash_inside_an_expression_is_division() {
        let src = "SELECT 10 / 2 FROM DUAL;\nSELECT 4\n/ 2 FROM DUAL";
        let parts = texts(src);
        assert_eq!(parts.len(), 2, "{parts:?}");
        assert_eq!(parts[1].0, "SELECT 4\n/ 2 FROM DUAL");
    }

    #[test]
    fn stray_separators_and_doubled_terminators_are_ignored() {
        let src = ";\n/\nBEGIN NULL; END;;\n/\n/\nSELECT 1 FROM DUAL;;";
        let parts = texts(src);
        assert_eq!(parts.len(), 2, "{parts:?}");
        assert_eq!(parts[0].0, "BEGIN NULL; END;");
        assert_eq!(parts[1].0, "SELECT 1 FROM DUAL");
    }

    #[test]
    fn exec_is_sugar_for_an_anonymous_block() {
        let parts = texts("EXEC DBMS_OUTPUT.PUT_LINE('hi');\nexecute p(1)");
        assert_eq!(
            parts,
            vec![
                ("BEGIN DBMS_OUTPUT.PUT_LINE('hi'); END;".to_string(), true),
                ("BEGIN p(1); END;".to_string(), true)
            ]
        );
    }

    #[test]
    fn compound_trigger_sections_do_not_end_the_unit_early() {
        let src = "CREATE TRIGGER ct FOR INSERT ON t COMPOUND TRIGGER\n BEFORE STATEMENT IS BEGIN NULL; END BEFORE STATEMENT;\n AFTER EACH ROW IS BEGIN NULL; END AFTER EACH ROW;\nEND ct;\nSELECT 1 FROM DUAL";
        let parts = texts(src);
        assert_eq!(parts.len(), 2, "{parts:?}");
        assert!(parts[0].0.ends_with("END ct;"));
    }

    #[test]
    fn empty_and_comment_only_scripts_yield_nothing() {
        assert!(split_script("").is_empty());
        assert!(split_script("  \n\t").is_empty());
        assert!(split_script("-- nothing\n/* here */").is_empty());
        assert!(split_script(";;\n/\n").is_empty());
    }

    fn units(src: &str) -> Vec<(String, bool, bool)> {
        script_units(src)
            .into_iter()
            .map(|u| {
                let words: Vec<&str> = u.tokens.iter().map(|t| t.text).collect();
                (words.join(" "), u.plsql, u.terminated)
            })
            .collect()
    }

    #[test]
    fn script_units_skip_sqlplus_lines_and_comments() {
        let src = "PROMPT don't stop\r\nREM---- it's fine\nSET DEFINE OFF\n-- a; b\nSELECT 1 FROM dual;\nprompt can't\nSET ROLE x;\nBEGIN\n  p;\n  print;\n  x := 1;\nEND;\n/\nPROMPT it's done\nDELETE FROM t";
        assert_eq!(
            units(src),
            vec![
                ("SELECT 1 FROM dual".to_string(), false, true),
                ("SET ROLE x".to_string(), false, true),
                ("BEGIN p ; print ; x := 1 ; END ;".to_string(), true, true),
                ("DELETE FROM t".to_string(), false, false),
            ]
        );
    }

    #[test]
    fn script_units_keep_q_quotes_and_package_bodies_whole() {
        let src = "CREATE OR REPLACE EDITIONABLE PACKAGE BODY k AS\n  PROCEDURE a IS BEGIN x := q'[it's; :no]'; END;\nEND;\nSELECT 2 FROM dual";
        let got = units(src);
        assert_eq!(got.len(), 2, "{got:?}");
        assert!(got[0].0.contains("q'[it's; :no]'") && got[0].1);
        assert_eq!(got[1].0, "SELECT 2 FROM dual");
    }

    #[test]
    fn functions_without_a_block_are_complete_at_the_end_of_a_file() {
        for body in [
            "CREATE FUNCTION f(x NUMBER) RETURN NUMBER AS MLE MODULE m SIGNATURE 'f(number)';",
            "CREATE OR REPLACE FUNCTION f RETURN t_tab PIPELINED USING t_impl;",
            "CREATE FUNCTION f(x NUMBER) RETURN NUMBER AGGREGATE USING t_impl;",
            "CREATE FUNCTION f(t TABLE) RETURN TABLE PIPELINED ROW POLYMORPHIC USING p;",
        ] {
            let src = format!("SELECT 1 FROM dual;\n{body}\n");
            let units = file_units(&src).expect(body);
            assert!(
                src[units[1].0..units[1].1].contains("FUNCTION f"),
                "{units:?}"
            );
        }
        assert!(file_units("CREATE FUNCTION f RETURN NUMBER IS\nBEGIN\n  RETURN 1;").is_err());
        assert!(file_units("CREATE FUNCTION f RETURN NUMBER IS\n  x NUMBER;").is_err());
        for body in [
            "CREATE PROCEDURE p IS\n  PROCEDURE q IS BEGIN EXECUTE IMMEDIATE s USING 1; END;",
            "CREATE PROCEDURE p IS\n  CURSOR c IS SELECT * FROM a JOIN b USING (id);",
            "CREATE PROCEDURE p IS\n  mle NUMBER;\n  aggregate NUMBER;",
        ] {
            assert!(file_units(body).is_err(), "{body}");
        }
    }
}
