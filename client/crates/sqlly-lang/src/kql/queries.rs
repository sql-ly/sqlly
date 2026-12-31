//! Several queries in one script: where one ends and the next begins.
//!
//! Kusto tools treat a blank line as the end of a query. The service itself
//! does not mind blank lines, so SQLLY splits only where the text on both
//! sides says so: what comes before is complete and what follows starts a
//! statement. `let x = 1;`, a blank line and the query that uses `x` stay
//! one query, and so does a pipeline with a gap in it.
//!
//! The commands inside an `.execute database script` belong to it, however
//! many blank lines stand between them: apart from it they would run one by
//! one, without its stop at the first error.

use std::borrow::Cow;

use super::directives::normalize;
use super::lexer::{Token, TokenKind, is_line_break, line_len};
use super::pipeline::is_management_command;

pub use super::ingest_data::script_tokens;

/// The gap between two queries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueryBreak {
    /// Byte offset of the line break that ends the first blank line: a caret
    /// up to here is still at the end of the earlier query.
    pub end: usize,
    /// Byte offset of the later query's first token.
    pub start: usize,
}

/// Words that cannot end a query, because an operand has to follow.
const NEEDS_MORE: &[&str] = &[
    "and",
    "or",
    "not",
    "by",
    "on",
    "in",
    "in~",
    "has",
    "has_any",
    "has_all",
    "has_cs",
    "contains",
    "contains_cs",
    "startswith",
    "startswith_cs",
    "endswith",
    "endswith_cs",
    "hasprefix",
    "hassuffix",
    "between",
    "matches",
    "regex",
    "with",
    "to",
    "from",
    "of",
    "step",
    "let",
    "set",
    "declare",
    "as",
];

/// Words that cannot start a query, because they continue one.
const CONTINUES: &[&str] = &[
    "and",
    "or",
    "by",
    "on",
    "in",
    "in~",
    "has",
    "has_any",
    "has_all",
    "has_cs",
    "contains",
    "contains_cs",
    "startswith",
    "startswith_cs",
    "endswith",
    "endswith_cs",
    "hasprefix",
    "hassuffix",
    "between",
    "matches",
    "with",
    "to",
    "from",
    "of",
    "step",
    "asc",
    "desc",
    "nulls",
];

/// Clause words of a `SELECT`, which T-SQL text may set apart.
const SQL_CLAUSES: &[&str] = &[
    "from",
    "where",
    "group",
    "order",
    "having",
    "join",
    "inner",
    "left",
    "right",
    "full",
    "cross",
    "outer",
    "on",
    "union",
    "except",
    "intersect",
    "and",
    "or",
    "offset",
    "option",
    "when",
    "then",
    "else",
    "end",
    "as",
    "select",
];

fn is_one_of(words: &[&str], word: &str) -> bool {
    words.iter().any(|w| w.eq_ignore_ascii_case(word))
}

/// KQL is case-sensitive: `From` is a column, not the word `from`.
fn is_word_of(words: &[&str], word: &str) -> bool {
    words.contains(&word)
}

/// Whether the token at `start` opens a line that is only `--`, the mark of
/// a T-SQL query.
fn is_sql_mark(src: &str, start: usize) -> bool {
    let line = &src[start..start + line_len(&src[start..])];
    line.trim_end() == "--"
        && src[..start]
            .rsplit(is_line_break)
            .next()
            .is_none_or(|l| l.trim().is_empty())
}

/// Every gap between queries in `src`, whose tokens (trivia included) are
/// `all`. One pass over the tokens.
pub fn query_breaks(src: &str, all: &[Token]) -> Vec<QueryBreak> {
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut prev: Option<&Token> = None;
    let mut blank: Option<usize> = None;
    let mut sql = false;
    let mut script = false;
    for (i, t) in all.iter().enumerate() {
        if t.kind == TokenKind::Whitespace {
            if blank.is_none() && prev.is_some() {
                // The second line break of the run ends its first blank line.
                blank = t
                    .text(src)
                    .bytes()
                    .enumerate()
                    .filter(|(_, b)| *b == b'\n')
                    .nth(1)
                    .map(|(at, _)| t.start + at);
            }
            continue;
        }
        if t.kind == TokenKind::Comment {
            continue;
        }
        let mark = t.kind == TokenKind::Op
            && (blank.is_some() || prev.is_none())
            && is_sql_mark(src, t.start);
        if let (Some(end), Some(before)) = (blank, prev)
            && depth == 0
            && ends_query(src, before, sql)
            && (mark || starts_query(src, all, i, sql))
            && !(script && is_script_step(src, all, i))
        {
            out.push(QueryBreak {
                end,
                start: t.start,
            });
            sql = mark;
            script = is_command(src, all, i, "execute");
        } else if prev.is_none() {
            sql = mark;
            script = is_command(src, all, i, "execute");
        }
        match t.kind {
            TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => depth += 1,
            TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => {
                depth = (depth - 1).max(0);
            }
            _ => {}
        }
        prev = Some(t);
        blank = None;
    }
    out
}

/// Whether the token at `i` opens the command `.verb`.
pub(super) fn is_command(src: &str, all: &[Token], i: usize, verb: &str) -> bool {
    all[i].kind == TokenKind::Dot
        && all
            .get(i + 1)
            .is_some_and(|n| n.kind == TokenKind::Ident && n.text(src).eq_ignore_ascii_case(verb))
}

/// Whether the token at `i` opens a command that can be a step of the
/// `.execute` before it. Reads and another `.execute` cannot.
fn is_script_step(src: &str, all: &[Token], i: usize) -> bool {
    all[i].kind == TokenKind::Dot
        && !is_command(src, all, i, "show")
        && !is_command(src, all, i, "execute")
}

fn ends_query(src: &str, t: &Token, sql: bool) -> bool {
    match t.kind {
        TokenKind::Number
        | TokenKind::String
        | TokenKind::RParen
        | TokenKind::RBracket
        | TokenKind::RBrace => true,
        TokenKind::Ident if sql => !is_one_of(NEEDS_MORE, t.text(src)),
        TokenKind::Ident => !is_word_of(NEEDS_MORE, t.text(src)),
        TokenKind::Op => t.text(src) == "*",
        _ => false,
    }
}

pub(super) fn starts_query(src: &str, all: &[Token], i: usize, sql: bool) -> bool {
    let t = &all[i];
    let next = all.get(i + 1);
    match t.kind {
        TokenKind::Ident => {
            let word = t.text(src);
            if sql {
                !is_one_of(SQL_CLAUSES, word)
            } else {
                !is_word_of(CONTINUES, word)
            }
        }
        // `.show tables`
        TokenKind::Dot => next.is_some_and(|n| n.kind == TokenKind::Ident),
        // `['my table']`
        TokenKind::LBracket => next.is_some_and(|n| n.kind == TokenKind::String),
        _ => false,
    }
}

/// Byte range of each query in `src`, from its first token (a T-SQL query's
/// `--` line included) to its last. Comments between queries belong to none.
pub fn queries(src: &str) -> Vec<(usize, usize)> {
    ranges(src, &script_tokens(src))
}

fn ranges(src: &str, all: &[Token]) -> Vec<(usize, usize)> {
    let breaks = query_breaks(src, all);
    let mut out = Vec::with_capacity(breaks.len() + 1);
    let mut current: Option<(usize, usize)> = None;
    let mut next = breaks.iter().peekable();
    for t in all.iter().filter(|t| !t.kind.is_trivia()) {
        if next.next_if(|b| b.start == t.start).is_some() {
            out.extend(current.take());
        }
        match &mut current {
            Some((_, end)) => *end = t.end,
            None => current = Some((t.start, t.end)),
        }
    }
    out.extend(current);
    out
}

/// [`queries`] of a document: `-- sqlly` lines are read as comments, and the
/// comments right above a query belong to it.
pub fn query_ranges(src: &str) -> Vec<(usize, usize)> {
    let src = &*normalize(src);
    let all = script_tokens(src);
    ranges(src, &all)
        .into_iter()
        .map(|(start, end)| (with_comments_above(src, &all, start), end))
        .collect()
}

/// `start`, or the start of the first line of the comments right above it.
fn with_comments_above(src: &str, all: &[Token], start: usize) -> usize {
    let mut first = start;
    for t in all[..all.partition_point(|t| t.start < start)].iter().rev() {
        match t.kind {
            TokenKind::Comment => first = t.start,
            TokenKind::Whitespace if t.text(src).matches('\n').count() < 2 => {}
            _ => break,
        }
    }
    let line = src[..first].rfind('\n').map_or(0, |at| at + 1);
    if src[line..first].trim().is_empty() {
        line
    } else {
        first
    }
}

/// The query around `offset`, as [`query_ranges`] bounds it: the one holding
/// it, else the one before it, else the first. This is the query Run
/// Statement runs, so whatever works on "the query under the caret" asks here.
pub fn query_range_at(src: &str, offset: usize) -> Option<(usize, usize)> {
    let all = query_ranges(src);
    let after = all.partition_point(|&(start, _)| start <= offset);
    all.get(after.saturating_sub(1)).copied()
}

/// The requests a run of `text` is sent as: each query on its own when there
/// are several, else the whole text. Text with a management command in it is
/// never split, so what was reviewed and confirmed is exactly what is sent.
/// Each query keeps the comments above it and the line breaks before it, so the line numbers
/// in the service's errors still count from the top of `text`.
pub fn requests(text: &str) -> Vec<Cow<'_, str>> {
    let ranges = queries(text);
    if ranges.len() < 2
        || is_management_command(text)
        || ranges
            .iter()
            .any(|&(start, end)| is_management_command(&text[start..end]))
    {
        return vec![Cow::Borrowed(text)];
    }
    // From the blank line above it, so the comments there go along: SQLLY's
    // own (`// sqlly timespan: P1D`) are read from the request.
    let breaks = query_breaks(text, &script_tokens(text));
    std::iter::once(0)
        .chain(breaks.iter().map(|b| b.end))
        .zip(ranges)
        .map(|(start, (_, end))| {
            let lines = text[..start].bytes().filter(|b| *b == b'\n').count();
            if lines == 0 {
                Cow::Borrowed(&text[start..end])
            } else {
                Cow::Owned(format!("{}{}", "\n".repeat(lines), &text[start..end]))
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn split(src: &str) -> Vec<&str> {
        queries(src).into_iter().map(|(s, e)| &src[s..e]).collect()
    }

    #[test]
    fn a_blank_line_splits_only_complete_queries() {
        assert_eq!(
            split("T\n| take 1\n\n// second\nU | count\r\n \r\nprint 1"),
            ["T\n| take 1", "U | count", "print 1"]
        );
        for one in [
            "let x = 1;\n\nT | take x",
            "T\n\n| take 1",
            "T | where a == 1\n\nand b == 2",
            "T | summarize n = count(),\n\nm = max(a)",
            "T | join (U\n\nV) on k",
            "print ```a\n\nb```",
            "T | sort by\n\na",
            "T // note\n| take 1",
        ] {
            assert_eq!(split(one), [one], "{one:?}");
        }
        assert!(split(" \n\n// nothing\n").is_empty());
    }

    #[test]
    fn a_column_named_like_a_keyword_ends_a_query() {
        for column in ["From", "To", "Of", "As", "Step", "By"] {
            let first = format!("EmailEvents | project Subject, {column}");
            assert_eq!(
                split(&format!("{first}\n\nU | count")),
                [&*first, "U | count"]
            );
        }
        assert_eq!(
            split("T | count\n\nTo | count"),
            ["T | count", "To | count"]
        );
        // T-SQL words are not case-sensitive.
        assert_eq!(split("--\nSELECT a FROM\n\nT"), ["--\nSELECT a FROM\n\nT"]);
    }

    #[test]
    fn the_commands_of_an_execute_script_stay_with_it() {
        let script = ".execute database script with (ThrowOnErrors = true)\n<|\n\n\
                      .create table A (a: long)\n\n// next\n.create table B (b: long)\n\n\
                      .create-or-alter function F() { A\n\n| count }";
        assert_eq!(split(script), [script]);
        assert_eq!(
            split(&format!(
                "T | count\n\n{script}\n\n.show tables\n\nA | count"
            )),
            ["T | count", script, ".show tables", "A | count"]
        );
        // Commands on their own still are.
        assert_eq!(
            split(".drop table A\n\n.drop table B"),
            [".drop table A", ".drop table B"]
        );
    }

    #[test]
    fn tsql_keeps_its_clauses_and_its_mark() {
        let src = "T | take 1\n\n--\nselect a\n\nfrom T\n\nU | count";
        assert_eq!(
            split(src),
            ["T | take 1", "--\nselect a\n\nfrom T", "U | count"]
        );
    }

    #[test]
    fn the_query_at_a_caret_reaches_to_the_next_one() {
        let src = "T | take 1\n\nU | count";
        assert_eq!(query_range_at(src, 0), Some((0, 10)));
        assert_eq!(query_range_at(src, 11), Some((0, 10)));
        assert_eq!(query_range_at(src, 12), Some((12, src.len())));
        assert_eq!(query_range_at(src, src.len()), Some((12, src.len())));
        assert_eq!(query_range_at("", 0), None);
        // The comments right above a query are part of it.
        let src = "T // t\n\n// far\n\n  // near\n-- sqlly grid: lock\nU | count";
        let near = src.find("  // near").unwrap();
        assert_eq!(query_ranges(src), [(0, 1), (near, src.len())]);
        assert_eq!(query_range_at(src, near + 4), Some((near, src.len())));
    }

    #[test]
    fn a_script_holding_a_command_is_never_split() {
        assert_eq!(requests("T\n\nU"), ["T", "\n\nU"]);
        assert_eq!(
            requests("// sqlly timespan: P1D\nT // t\n\n// sqlly endpoint: search\nU"),
            [
                "// sqlly timespan: P1D\nT",
                // Still on line 4, as in the editor.
                "\n\n\n// sqlly endpoint: search\nU"
            ]
        );
        for whole in [
            "T | take 1\n\n.drop table T",
            ".show tables\n\nT | take 1",
            "T | take 1",
            "let x = 1;\n\nT",
        ] {
            assert_eq!(requests(whole), [whole], "{whole:?}");
        }
    }
}
