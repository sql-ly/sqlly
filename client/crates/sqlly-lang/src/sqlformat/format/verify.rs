//! Safety verification: token-by-token equivalence between input and output
//! under the transforms the active options permit. Any mismatch makes
//! `format_sql` return its input unchanged.

use super::casing::is_keyword_anywhere;
use crate::sqlformat::prefs::{IdentifierQuoting, SqlFormattingPreferences};
use crate::sqllex::{CommentShape, Token, TokenKind};

fn normalize_ws(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Token-content equivalence between input and output under the transforms
/// `prefs` permits.
pub(super) fn tokens_equivalent(
    orig: &[Token],
    new: &[Token],
    prefs: &SqlFormattingPreferences,
) -> bool {
    let a: Vec<&Token> = orig
        .iter()
        .filter(|t| !matches!(t.kind, TokenKind::Whitespace))
        .collect();
    let b: Vec<&Token> = new
        .iter()
        .filter(|t| !matches!(t.kind, TokenKind::Whitespace))
        .collect();

    let paren_inserts_allowed = prefs.parenthesize_mixed_boolean_logic;
    // Per input token: it sits next to a `.` (a qualifier or member of a
    // dotted name), which proves a word is a name.
    let dotted: Vec<bool> = (0..a.len())
        .map(|i| {
            let is_dot = |t: Option<&&Token>| t.is_some_and(|t| t.kind == TokenKind::Dot);
            let prev = a[..i]
                .iter()
                .rev()
                .find(|t| !matches!(t.kind, TokenKind::Comment(_)));
            let next = a[i + 1..]
                .iter()
                .find(|t| !matches!(t.kind, TokenKind::Comment(_)));
            is_dot(prev) || is_dot(next)
        })
        .collect();

    let mut i = 0usize;
    let mut j = 0usize;
    loop {
        match (a.get(i), b.get(j)) {
            (Some(ta), Some(tb)) => {
                if token_matches(ta, tb, prefs, dotted[i]) {
                    i += 1;
                    j += 1;
                    continue;
                }
                if paren_inserts_allowed && matches!(tb.kind, TokenKind::LParen | TokenKind::RParen)
                {
                    j += 1;
                    continue;
                }
                return false;
            }
            (None, Some(tb)) => {
                if paren_inserts_allowed && matches!(tb.kind, TokenKind::LParen | TokenKind::RParen)
                {
                    j += 1;
                    continue;
                }
                return false;
            }
            (Some(_), None) => return false,
            (None, None) => return true,
        }
    }
}

/// `a` and `b` hold the same lines, whatever their line breaks.
fn same_lines(a: &str, b: &str) -> bool {
    fn lines(s: &str) -> impl Iterator<Item = &str> {
        s.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l))
    }
    lines(a).eq(lines(b))
}

/// Whether quoting the bare word `a` is allowed to have happened: only a
/// word proven to be a name may gain quotes — one next to a `.`, or a word
/// no dialect uses as grammar. Quoting a keyword (`[merge] t USING …`,
/// `ROWS BETWEEN "unbounded" …`) turns grammar into a column reference, the
/// one corruption a case-insensitive text comparison cannot see. Mirrors
/// `Formatter::is_proven_name`.
fn quoting_proves_name(a: &Token, dotted: bool) -> bool {
    dotted || (a.kind != TokenKind::Keyword && !is_keyword_anywhere(a.text))
}

fn token_matches(a: &Token, b: &Token, prefs: &SqlFormattingPreferences, dotted: bool) -> bool {
    use TokenKind::*;
    match (a.kind, b.kind) {
        // Template tags and client-tool lines are kept byte for byte; only
        // their line breaks may lose a `\r`.
        (Comment(sa @ (CommentShape::Template | CommentShape::ClientLine)), Comment(sb))
        | (Comment(sb), Comment(sa @ (CommentShape::Template | CommentShape::ClientLine))) => {
            sa == sb && same_lines(a.text, b.text)
        }
        (Comment(_), Comment(_)) => {
            if prefs.format_inside_block_comments {
                normalize_ws(a.text) == normalize_ws(b.text)
            } else {
                // A multi-line comment moves with the code around it, so the
                // whitespace at either end of its lines may differ.
                a.text.trim_end().split('\n').map(str::trim).eq(b
                    .text
                    .trim_end()
                    .split('\n')
                    .map(str::trim))
            }
        }
        (Keyword, Keyword) => a.text.eq_ignore_ascii_case(b.text),
        // A keyword-spelled name behind a qualifier (`o.type`) may gain
        // quotes (`"o"."type"`) when the quoting option asks for them.
        // A quoted name never comes out as a bare keyword: unquoting
        // `[order]` would make it grammar.
        (Ident(_), Keyword) if a.ident_quoted() => false,
        (Keyword, Ident(_)) | (Ident(_), Keyword) => {
            let quoting_may_change = !matches!(
                prefs.identifier_quoting,
                IdentifierQuoting::PreserveExisting
            );
            if b.ident_quoted() && !(quoting_may_change && quoting_proves_name(a, dotted)) {
                false
            } else if quoting_may_change {
                a.ident_text().eq_ignore_ascii_case(&b.ident_text())
            } else {
                a.text.eq_ignore_ascii_case(b.text)
            }
        }
        (Ident(_), Ident(_)) => {
            let quoting_may_change = !matches!(
                prefs.identifier_quoting,
                IdentifierQuoting::PreserveExisting
            );
            if quoting_may_change {
                let added_quotes = !a.ident_quoted() && b.ident_quoted();
                (!added_quotes || quoting_proves_name(a, dotted))
                    && a.ident_text().eq_ignore_ascii_case(&b.ident_text())
            } else if a.ident_quoted() || b.ident_quoted() {
                a.text == b.text
            } else {
                a.text.eq_ignore_ascii_case(b.text)
            }
        }
        (Number(_), Number(_))
        | (StringLit(_), StringLit(_))
        | (Operator, Operator)
        | (Comma, Comma)
        | (Semicolon, Semicolon)
        | (LParen, LParen)
        | (RParen, RParen)
        | (Dot, Dot)
        | (ParamMarker(_), ParamMarker(_)) => a.text == b.text,
        _ => false,
    }
}
