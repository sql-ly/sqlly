//! Safety verification: token-by-token equivalence between input and output
//! under the transforms the active options permit. Any mismatch makes
//! `format_sql` return its input unchanged.

use super::casing::is_keyword_anywhere;
use crate::sqlformat::prefs::{IdentifierQuoting, SqlFormattingPreferences};
use crate::sqllex::{CommentShape, Token, TokenKind};

/// Token-content equivalence between input and output under the transforms
/// `prefs` permits. Streams directly over both token slices with zero heap
/// allocations.
pub(super) fn tokens_equivalent(
    orig: &[Token],
    new: &[Token],
    prefs: &SqlFormattingPreferences,
) -> bool {
    let mut ai = orig
        .iter()
        .filter(|t| !matches!(t.kind, TokenKind::Whitespace));
    let mut bi = new
        .iter()
        .filter(|t| !matches!(t.kind, TokenKind::Whitespace));

    let paren_inserts_allowed = prefs.parenthesize_mixed_boolean_logic;
    let mut prev_non_comment_was_dot = false;
    let mut cur_a = ai.next();
    let mut cur_b = bi.next();

    loop {
        match (cur_a, cur_b) {
            (Some(ta), Some(tb)) => {
                let is_dotted = || {
                    prev_non_comment_was_dot
                        || ai
                            .clone()
                            .find(|t| !matches!(t.kind, TokenKind::Comment(_)))
                            .is_some_and(|t| t.kind == TokenKind::Dot)
                };
                if token_matches(ta, tb, prefs, is_dotted) {
                    if !matches!(ta.kind, TokenKind::Comment(_)) {
                        prev_non_comment_was_dot = ta.kind == TokenKind::Dot;
                    }
                    cur_a = ai.next();
                    cur_b = bi.next();
                    continue;
                }
                if paren_inserts_allowed && matches!(tb.kind, TokenKind::LParen | TokenKind::RParen)
                {
                    cur_b = bi.next();
                    continue;
                }
                return false;
            }
            (None, Some(tb)) => {
                if paren_inserts_allowed && matches!(tb.kind, TokenKind::LParen | TokenKind::RParen)
                {
                    cur_b = bi.next();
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
fn quoting_proves_name(a: &Token, is_dotted: impl FnOnce() -> bool) -> bool {
    is_dotted() || (a.kind != TokenKind::Keyword && !is_keyword_anywhere(a.text))
}

fn token_matches(
    a: &Token,
    b: &Token,
    prefs: &SqlFormattingPreferences,
    is_dotted: impl FnOnce() -> bool,
) -> bool {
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
                a.text.split_whitespace().eq(b.text.split_whitespace())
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
            if b.ident_quoted() && !(quoting_may_change && quoting_proves_name(a, is_dotted)) {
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
                (!added_quotes || quoting_proves_name(a, is_dotted))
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
