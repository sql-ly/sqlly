//! Comments that switch rules off for a line, a stretch or a whole file.
//!
//! - `-- lint:ignore rule[, rule]` after code covers that line and the
//!   statement it stands in; before code it covers the next statement, and on
//!   a line of its own at least the next line. Inside a subquery or the query
//!   of a WITH name it covers that query only.
//! - `-- lint:off rule` … `-- lint:on rule` covers what is between.
//! - `-- lint:ignore-file rule` covers the file.
//!
//! The rule must be named: a comment that switches off everything would hide
//! the next mistake too. Text after a colon is a note for the reader.

use sqlly_lang::sqlformat::SqlDialect;
use sqlly_lang::sqllex::TokenKind;

use super::Lines;
use super::rule::Rule;
use super::script::{Comment, NONE, Script};

/// Findings that start in the bytes `start..end`.
struct Cover {
    rule: Rule,
    start: usize,
    end: usize,
}

/// A suppression that names no rule, or a word that is not one.
pub(super) struct Problem {
    pub start: usize,
    pub end: usize,
    pub word: String,
}

#[derive(Default)]
pub(super) struct Suppressions {
    covers: Vec<Cover>,
    pub problems: Vec<Problem>,
}

fn body<'a>(comment: &Comment<'a>) -> &'a str {
    comment
        .text
        .trim_start_matches(['-', '/', '*', '#', '{', ' ', '\t'])
        .trim_end_matches(['*', '/', '#', '}', ' ', '\t', '\r', '\n', '-'])
}

impl Suppressions {
    pub fn read(text: &str, script: &Script<'_>, lines: &Lines<'_>) -> Self {
        let mut out = Self::default();
        let mut open: Vec<(Rule, usize)> = Vec::new();
        let mut split: Option<Vec<(usize, usize)>> = None;
        let line_start = |line: usize| lines.starts.get(line).copied().unwrap_or(text.len() + 1);
        for comment in &script.comments {
            let Some(rest) = body(comment).strip_prefix("lint:") else {
                continue;
            };
            let (verb, rest) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
            if !matches!(verb, "ignore" | "off" | "on" | "ignore-file") {
                out.problem(comment, format!("lint:{verb}"));
                continue;
            }
            let names = rest.split(':').next().unwrap_or("");
            let mut rules = Vec::new();
            let mut named = false;
            for name in names
                .split([',', ' ', '\t'])
                .map(str::trim)
                .filter(|n| !n.is_empty())
            {
                named = true;
                match Rule::from_id(name) {
                    // The layout is compared for the file as a whole.
                    Some(Rule::Format) if verb != "ignore-file" => {
                        out.problem(comment, name.to_string());
                    }
                    Some(rule) => rules.push(rule),
                    None => out.problem(comment, name.to_string()),
                }
            }
            if !named {
                out.problem(comment, String::new());
            }
            let line = lines.line(comment.start);
            let last = lines.line(comment.end.saturating_sub(1));
            let mut ranges = Vec::new();
            if verb == "ignore" && !rules.is_empty() {
                let toks = &script.toks;
                let next = toks.partition_point(|t| t.start < comment.start);
                let trails = next > 0 && toks[next - 1].end > line_start(line);
                // `/* lint:ignore … */ SELECT` stands before code, not alone.
                let alone = !trails && toks.get(next).is_none_or(|t| lines.line(t.start) > last);
                let until = match (trails, alone) {
                    (true, _) => line,
                    (false, true) => last + 1,
                    (false, false) => last,
                };
                ranges.push((line_start(line), line_start(until + 1)));
                // Formatting moves the code of a statement to other lines.
                let split = split.get_or_insert_with(|| statements(script, lines));
                let code = if trails {
                    after_code(script, split, next - 1)
                } else {
                    before_code(script, split, next)
                };
                if let Some((first, end)) = code {
                    ranges.push((toks[first].start, toks[end - 1].end));
                }
            }
            for rule in rules {
                match verb {
                    "ignore" => out.covers.extend(ranges.iter().map(|&(start, end)| Cover {
                        rule,
                        start,
                        end,
                    })),
                    "ignore-file" => out.covers.push(Cover {
                        rule,
                        start: 0,
                        end: usize::MAX,
                    }),
                    "off" => open.push((rule, line_start(line))),
                    _ => {
                        if let Some(at) = open.iter().position(|(r, _)| *r == rule) {
                            out.covers.push(Cover {
                                rule,
                                start: open.remove(at).1,
                                end: line_start(line + 1),
                            });
                        }
                    }
                }
            }
        }
        out.covers
            .extend(open.into_iter().map(|(rule, start)| Cover {
                rule,
                start,
                end: usize::MAX,
            }));
        out
    }

    fn problem(&mut self, comment: &Comment<'_>, word: String) {
        self.problems.push(Problem {
            start: comment.start,
            end: comment.end,
            word,
        });
    }

    /// Whether a finding of `rule` that starts at byte `offset` is off.
    pub fn covers(&self, rule: Rule, offset: usize) -> bool {
        self.covers
            .iter()
            .any(|c| c.rule == rule && (c.start..c.end).contains(&offset))
    }

    /// The whole file is left out of `rule`.
    pub fn covers_file(&self, rule: Rule) -> bool {
        self.covers
            .iter()
            .any(|c| c.rule == rule && c.start == 0 && c.end == usize::MAX)
    }
}

const VERBS: &[&str] = &["SELECT", "INSERT", "UPDATE", "DELETE", "MERGE"];

/// Other words that start a statement where a line starts.
const STARTS: &[&str] = &[
    "CREATE", "ALTER", "DROP", "TRUNCATE", "DECLARE", "EXEC", "EXECUTE", "IF", "WHILE", "PRINT",
    "RETURN", "BEGIN", "COMMIT", "ROLLBACK", "GRANT", "REVOKE",
];

/// After these a verb goes on with the statement before it.
const GOES_ON: &[&str] = &[
    "UNION",
    "EXCEPT",
    "INTERSECT",
    "MINUS",
    "ALL",
    "DISTINCT",
    "AS",
    "THEN",
    "FOR",
    "DO",
    "OR",
    "OF",
    "AFTER",
    "BEFORE",
    "EXPLAIN",
];

/// The statements as token ranges. T-SQL needs no semicolons, so a word that
/// starts a statement at the start of a line ends the one before it. When in
/// doubt a statement ends early: a comment that covers too little shows.
fn statements(s: &Script<'_>, lines: &Lines<'_>) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let (mut first, mut i) = (0, 0);
    // The query of `INSERT INTO t` or `WITH q AS (…)` is still to come.
    let mut takes_query = false;
    while i < s.len() {
        if s.kind(i) == Some(TokenKind::Semicolon) {
            out.push((first, i + 1));
            i += 1;
            first = i;
            takes_query = false;
            continue;
        }
        let call = s.kind(i + 1) == Some(TokenKind::LParen);
        let verb = s.is_any(i, VERBS) && (!call || s.is(i, "SELECT"));
        let with = s.is(i, "WITH")
            && named_body(s, i + 1 + usize::from(s.is(i + 1, "RECURSIVE"))).is_some();
        let go = s.sql == SqlDialect::Tsql && s.is(i, "GO");
        if verb || with || go || (!call && s.is_any(i, STARTS)) {
            let fresh = i == 0 || lines.line(s.toks[i - 1].end) < lines.line(s.toks[i].start);
            let goes_on = s.after_any(i, GOES_ON)
                || (i > 0 && s.kind(i - 1) == Some(TokenKind::Comma))
                || (takes_query && (verb || with));
            if fresh && !goes_on && first < i {
                out.push((first, i));
                first = i;
            }
            if fresh && go {
                first = i + 1;
            }
            takes_query = with || (verb && s.is(i, "INSERT"));
        } else if s.is(i, "VALUES") {
            takes_query = false;
        }
        i = s.next(i);
    }
    if first < s.len() {
        out.push((first, s.len()));
    }
    out
}

/// The `(` of `name [(columns)] AS [[NOT] MATERIALIZED] ( … )` at `name`.
fn named_body(s: &Script<'_>, name: usize) -> Option<usize> {
    if s.kind(name) == Some(TokenKind::LParen) {
        return None;
    }
    let mut i = name + 1;
    if s.kind(i) == Some(TokenKind::LParen) {
        i = s.next(i);
    }
    if !s.is(i, "AS") {
        return None;
    }
    i += 1;
    if s.is(i, "NOT") {
        i += 1;
    }
    if s.is(i, "MATERIALIZED") {
        i += 1;
    }
    (s.kind(i) == Some(TokenKind::LParen) && s.toks[i].partner != NONE).then_some(i)
}

/// The query in the parentheses that open at `open`.
fn query_in(s: &Script<'_>, open: usize) -> Option<(usize, usize)> {
    let close = s.toks.get(open)?.partner;
    (close != NONE && s.opens_query(open)).then(|| (open, close + 1))
}

fn statement_of(split: &[(usize, usize)], tok: usize) -> Option<(usize, usize)> {
    let at = split.partition_point(|&(_, end)| end <= tok);
    split.get(at).copied().filter(|&(first, _)| first <= tok)
}

/// What a comment after the token `before` covers: the query in parentheses
/// it stands in, or else the statement.
fn after_code(s: &Script<'_>, split: &[(usize, usize)], before: usize) -> Option<(usize, usize)> {
    // `q AS ( … ), -- note` is about `q`, not about the queries after it.
    if before > 0
        && s.kind(before) == Some(TokenKind::Comma)
        && s.kind(before - 1) == Some(TokenKind::RParen)
        && let Some(query) = query_in(s, s.toks[before - 1].partner)
    {
        return Some(query);
    }
    let (first, end) = statement_of(split, before)?;
    let mut i = before;
    loop {
        match s.kind(i) {
            Some(TokenKind::RParen) if s.toks[i].partner != NONE => i = s.toks[i].partner,
            // Closed parentheses are stepped over, so this one is open here.
            Some(TokenKind::LParen) => {
                if let Some(query) = query_in(s, i) {
                    return Some(query);
                }
            }
            _ => {}
        }
        if i <= first {
            return Some((first, end));
        }
        i -= 1;
    }
}

/// What a comment before the token `next` covers: the statement or the query
/// in parentheses that starts there. In the middle of one, nothing more than
/// its line.
fn before_code(s: &Script<'_>, split: &[(usize, usize)], next: usize) -> Option<(usize, usize)> {
    if let Some(statement) = statement_of(split, next).filter(|&(first, _)| first == next) {
        return Some(statement);
    }
    query_in(s, next)
        .or_else(|| query_in(s, next.checked_sub(1)?))
        .or_else(|| {
            let (_, end) = query_in(s, named_body(s, next)?)?;
            Some((next, end))
        })
}
