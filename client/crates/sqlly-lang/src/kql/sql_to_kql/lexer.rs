//! T-SQL tokenizer, and the pre-parse scan that rejects statement kinds
//! and constructs outside the subset.

use super::types::{Span, UnsupportedKind};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Tk {
    Word,
    /// `[name]` or `"name"`; text is the unquoted name.
    QIdent,
    Number,
    /// Text is the unescaped content.
    Str,
    Var,
    Op,
    LParen,
    RParen,
    Comma,
    Dot,
    Semi,
    Unknown,
}

#[derive(Debug, Clone)]
pub(super) struct Tok {
    pub(super) kind: Tk,
    pub(super) span: Span,
    pub(super) text: String,
}

const TWO_CHAR_OPS: &[&str] = &["<>", "!=", "<=", ">=", "!<", "!>", "::", "||"];

/// Read a quoted run starting at `open` (byte index of the opening quote),
/// with the closing char doubled as escape. Returns (content, end, closed).
pub(super) fn quoted(sql: &str, open: usize, close: char) -> (String, usize, bool) {
    let mut text = String::new();
    let mut it = sql[open + 1..].char_indices().peekable();
    while let Some((off, c)) = it.next() {
        if c == close {
            if it.peek().is_some_and(|&(_, n)| n == close) {
                it.next();
                text.push(c);
                continue;
            }
            return (text, open + 1 + off + c.len_utf8(), true);
        }
        text.push(c);
    }
    (text, sql.len(), false)
}

pub(super) fn tokenize(sql: &str) -> Vec<Tok> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < sql.len() {
        let rest = &sql[i..];
        let Some(c) = rest.chars().next() else { break };
        if c.is_whitespace() {
            i += c.len_utf8();
            continue;
        }
        if rest.starts_with("--") {
            i += rest.find('\n').unwrap_or(rest.len());
            continue;
        }
        if let Some(body) = rest.strip_prefix("/*") {
            i += body.find("*/").map_or(rest.len(), |p| p + 4);
            continue;
        }
        let start = i;
        let (kind, end, text) =
            if c == '\'' || ((c == 'N' || c == 'n') && rest[1..].starts_with('\'')) {
                let open = if c == '\'' { i } else { i + 1 };
                let (text, end, closed) = quoted(sql, open, '\'');
                (if closed { Tk::Str } else { Tk::Unknown }, end, text)
            } else if c == '[' || c == '"' {
                let close = if c == '[' { ']' } else { '"' };
                let (text, end, closed) = quoted(sql, i, close);
                (if closed { Tk::QIdent } else { Tk::Unknown }, end, text)
            } else if c.is_ascii_digit()
                || (c == '.' && rest[1..].starts_with(|d: char| d.is_ascii_digit()))
            {
                let b = sql.as_bytes();
                let mut j = i;
                if rest.starts_with("0x") || rest.starts_with("0X") {
                    j += 2;
                    while j < b.len() && b[j].is_ascii_hexdigit() {
                        j += 1;
                    }
                } else {
                    while j < b.len() && b[j].is_ascii_digit() {
                        j += 1;
                    }
                    if j < b.len() && b[j] == b'.' {
                        j += 1;
                        while j < b.len() && b[j].is_ascii_digit() {
                            j += 1;
                        }
                    }
                    if j < b.len() && (b[j] == b'e' || b[j] == b'E') {
                        let mut k = j + 1;
                        if k < b.len() && (b[k] == b'+' || b[k] == b'-') {
                            k += 1;
                        }
                        if k < b.len() && b[k].is_ascii_digit() {
                            j = k;
                            while j < b.len() && b[j].is_ascii_digit() {
                                j += 1;
                            }
                        }
                    }
                }
                (Tk::Number, j, sql[i..j].to_string())
            } else if c.is_alphabetic() || c == '_' || c == '#' || c == '@' {
                let mut j = i + c.len_utf8();
                for ch in sql[j..].chars() {
                    if ch.is_alphanumeric() || matches!(ch, '_' | '$' | '#' | '@') {
                        j += ch.len_utf8();
                    } else {
                        break;
                    }
                }
                let kind = if c == '@' { Tk::Var } else { Tk::Word };
                (kind, j, sql[i..j].to_string())
            } else {
                let single = |k: Tk| (k, i + 1, c.to_string());
                match c {
                    '(' => single(Tk::LParen),
                    ')' => single(Tk::RParen),
                    ',' => single(Tk::Comma),
                    '.' => single(Tk::Dot),
                    ';' => single(Tk::Semi),
                    _ => {
                        if let Some(op) = TWO_CHAR_OPS.iter().find(|op| rest.starts_with(**op)) {
                            (Tk::Op, i + 2, (*op).to_string())
                        } else if "=<>+-*/%&|^~!".contains(c) {
                            single(Tk::Op)
                        } else {
                            (Tk::Unknown, i + c.len_utf8(), c.to_string())
                        }
                    }
                }
            };
        out.push(Tok {
            kind,
            span: Span::new(start, end),
            text,
        });
        i = end;
    }
    out
}

pub(super) fn kw(t: &Tok, word: &str) -> bool {
    t.kind == Tk::Word && t.text.eq_ignore_ascii_case(word)
}

/// Most constructs `prescan` reports for one input.
const MAX_FINDINGS: usize = 64;

/// Reject statement kinds and constructs outside the subset before parsing,
/// reporting each one (up to [`MAX_FINDINGS`]) with its range.
pub(super) fn prescan(toks: &[Tok], len: usize) -> Vec<(UnsupportedKind, Span)> {
    use UnsupportedKind::*;
    let mut found = Vec::new();
    let Some(first) = toks.first() else {
        return vec![(Syntax, Span::new(0, len))];
    };
    let lead = |w: &[&str]| w.iter().any(|x| kw(first, x));
    if lead(&["WITH"]) {
        found.push((CommonTableExpression, first.span));
    } else if lead(&["INSERT", "UPDATE", "DELETE", "MERGE", "BULK"]) {
        found.push((DataModification, first.span));
    } else if lead(&[
        "CREATE", "ALTER", "DROP", "TRUNCATE", "GRANT", "REVOKE", "DENY",
    ]) {
        found.push((SchemaDefinition, first.span));
    } else if lead(&["EXEC", "EXECUTE", "CALL", "BEGIN", "IF", "WHILE", "USE"]) {
        found.push((Procedure, first.span));
    } else if lead(&["DECLARE", "SET"]) {
        found.push((Variable, first.span));
    } else if !kw(first, "SELECT") && first.kind != Tk::LParen {
        found.push((Syntax, first.span));
    }
    // Matching `)` for every `(`, found once so a subquery's range never
    // needs a rescan (thousands of SELECTs stay linear).
    let mut close_of = vec![usize::MAX; toks.len()];
    let mut open: Vec<usize> = Vec::new();
    for (i, t) in toks.iter().enumerate() {
        match t.kind {
            Tk::LParen => open.push(i),
            Tk::RParen => {
                if let Some(o) = open.pop() {
                    close_of[o] = i;
                }
            }
            _ => {}
        }
    }
    let last_end = toks[toks.len() - 1].span.end;
    let mut paren_starts: Vec<usize> = Vec::new();
    for (i, t) in toks.iter().enumerate() {
        // A pasted script can hold thousands of offending statements; the
        // first few say everything, and each one costs the list a row.
        if found.len() >= MAX_FINDINGS {
            break;
        }
        match t.kind {
            Tk::LParen => paren_starts.push(i),
            Tk::RParen => {
                paren_starts.pop();
            }
            Tk::Var => found.push((Variable, t.span)),
            Tk::Semi if toks[i + 1..].iter().any(|n| n.kind != Tk::Semi) => {
                found.push((
                    MultipleStatements,
                    toks[i + 1].span.to(toks[toks.len() - 1].span),
                ));
                break;
            }
            Tk::Word => {
                let w = t.text.to_ascii_uppercase();
                match w.as_str() {
                    "SELECT" if i > 0 => {
                        // Span from the enclosing `(` to its matching `)`
                        // when there is one.
                        let enclosing = paren_starts.last().copied();
                        let start = enclosing.map_or(t.span.start, |o| toks[o].span.start);
                        let end = enclosing
                            .and_then(|o| toks.get(close_of[o]))
                            .map_or(last_end, |c| c.span.end);
                        found.push((Subquery, Span::new(start, end)));
                    }
                    "EXISTS" => found.push((Subquery, t.span)),
                    "OVER" => found.push((WindowFunction, t.span)),
                    "UNION" | "INTERSECT" | "EXCEPT" => found.push((SetOperation, t.span)),
                    "INTO" => found.push((DataModification, t.span)),
                    "OPTION" => found.push((QueryHint, t.span)),
                    "FOR" => found.push((ForClause, t.span)),
                    "PIVOT" | "UNPIVOT" => found.push((Pivot, t.span)),
                    _ => {}
                }
            }
            _ => {}
        }
    }
    found
}
