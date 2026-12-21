//! GoogleSQL (BigQuery) lexical rules for the security lexer.
//!
//! What sets it apart from every other modelled engine:
//! - `"…"` is a string, never an identifier;
//! - `'''…'''` and `"""…"""` strings may span lines and hold single quotes;
//! - a doubled quote does **not** stand for one quote: `'a''b'` is two
//!   adjacent literals, so a reader that doubles would hide code;
//! - `r`, `b`, `rb` and `br` prefixes, in any case. A backslash keeps the
//!   next quote from closing the literal in raw strings too, so raw and
//!   cooked strings end at the same byte;
//! - `` `…` `` escapes with a backslash, not by doubling;
//! - `#` always starts a comment, and block comments do not nest.
//!
//! Source: the GoogleSQL "Lexical structure and syntax" reference.

use super::scan::{Construct, ConstructKind};

/// The construct that begins at `pos`, a token start in code.
///
/// `line_ends_at_cr`: whether a bare carriage return ends a `--` or `#`
/// comment. The reference only says "end of line", so the caller judges both
/// readings when the text holds one.
pub(super) fn construct_at(bytes: &[u8], pos: usize, line_ends_at_cr: bool) -> Option<Construct> {
    let b = *bytes.get(pos)?;
    let next = bytes.get(pos + 1).copied();
    match b {
        b'#' => Some(line_comment(bytes, pos, 1, line_ends_at_cr)),
        b'-' if next == Some(b'-') => Some(line_comment(bytes, pos, 2, line_ends_at_cr)),
        b'/' if next == Some(b'*') => {
            let end = bytes[pos + 2..]
                .windows(2)
                .position(|w| w == b"*/")
                .map(|at| pos + 2 + at + 2);
            Some(construct(
                ConstructKind::BlockComment,
                pos,
                end,
                2,
                bytes.len(),
            ))
        }
        b'\'' | b'"' => Some(string(bytes, pos, 0)),
        b'`' => Some(construct(
            ConstructKind::QuotedIdent { open: b'`' },
            pos,
            single_line_end(bytes, pos + 1, b'`'),
            1,
            bytes.len(),
        )),
        b'r' | b'R' | b'b' | b'B' => {
            let prefix_len = string_prefix_len(bytes, pos)?;
            Some(string(bytes, pos, prefix_len))
        }
        _ => None,
    }
}

/// Length of an `r`, `b`, `rb` or `br` prefix directly followed by a quote.
fn string_prefix_len(bytes: &[u8], pos: usize) -> Option<usize> {
    let quote = |at: usize| matches!(bytes.get(at), Some(b'\'' | b'"'));
    if quote(pos + 1) {
        return Some(1);
    }
    let first = bytes.get(pos)?.to_ascii_lowercase();
    let second = bytes.get(pos + 1)?.to_ascii_lowercase();
    (matches!((first, second), (b'r', b'b') | (b'b', b'r')) && quote(pos + 2)).then_some(2)
}

fn construct(
    kind: ConstructKind,
    start: usize,
    end: Option<usize>,
    opener_len: usize,
    len: usize,
) -> Construct {
    Construct {
        kind,
        start,
        end: end.unwrap_or(len),
        terminated: end.is_some(),
        opener_len,
    }
}

fn line_comment(bytes: &[u8], pos: usize, opener_len: usize, line_ends_at_cr: bool) -> Construct {
    let end = bytes[pos..]
        .iter()
        .position(|&c| c == b'\n' || (line_ends_at_cr && c == b'\r'))
        .map_or(bytes.len(), |at| pos + at);
    construct(
        ConstructKind::LineComment,
        pos,
        Some(end),
        opener_len,
        bytes.len(),
    )
}

/// The string whose prefix starts at `pos`; its quote is at
/// `pos + prefix_len`.
fn string(bytes: &[u8], pos: usize, prefix_len: usize) -> Construct {
    let open = pos + prefix_len;
    let quote = bytes[open];
    let kind = ConstructKind::Str { prefix_len };
    let triple = bytes.get(open + 1) == Some(&quote) && bytes.get(open + 2) == Some(&quote);
    if triple {
        return construct(
            kind,
            pos,
            triple_end(bytes, open + 3, quote),
            prefix_len + 3,
            bytes.len(),
        );
    }
    construct(
        kind,
        pos,
        single_line_end(bytes, open + 1, quote),
        prefix_len + 1,
        bytes.len(),
    )
}

/// End of a construct that may not span lines. A line break before the
/// closing quote leaves it unterminated, so the text after it is judged as
/// code rather than trusted as literal content.
fn single_line_end(bytes: &[u8], body: usize, quote: u8) -> Option<usize> {
    let mut i = body;
    while let Some(&c) = bytes.get(i) {
        match c {
            b'\n' | b'\r' => return None,
            b'\\' => {
                if matches!(bytes.get(i + 1), None | Some(b'\n' | b'\r')) {
                    return None;
                }
                i += 2;
            }
            _ if c == quote => return Some(i + 1),
            _ => i += 1,
        }
    }
    None
}

fn triple_end(bytes: &[u8], body: usize, quote: u8) -> Option<usize> {
    let mut i = body;
    while let Some(&c) = bytes.get(i) {
        if c == b'\\' {
            i += 2;
        } else if c == quote && bytes.get(i + 1) == Some(&quote) && bytes.get(i + 2) == Some(&quote)
        {
            return Some(i + 3);
        } else {
            i += 1;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::seclex::{LexEngine, LexTarget, split_top_level, views};

    fn whole(text: &str) -> Construct {
        let found = construct_at(text.as_bytes(), 0, true).expect(text);
        assert!(found.terminated, "{text}");
        found
    }

    #[test]
    fn every_string_form_ends_where_bigquery_ends_it() {
        for text in [
            "''",
            "\"\"",
            "'it\\'s'",
            "\"a ' b\"",
            "r'\\''",
            "R\"a\\\"b\"",
            "b'x'",
            "rb'x'",
            "bR\"x\"",
            "'''a 'quoted' ; word\nnext line'''",
            "\"\"\"a \"\" b\"\"\"",
            "br'''\\''' still '''",
        ] {
            assert_eq!(whole(text).end, text.len(), "{text}");
        }
    }

    #[test]
    fn a_doubled_quote_closes_and_reopens() {
        assert_eq!(whole("'a''b'").end, 3);
        assert_eq!(whole("`a``b`").end, 3);
    }

    #[test]
    fn unterminated_forms_are_reported() {
        for text in [
            "'a", "'a\nb'", "'''a''", "`a\nb`", "/* a", "'a\\", "'a\\\nb'",
        ] {
            let found = construct_at(text.as_bytes(), 0, true).expect(text);
            assert!(!found.terminated, "{text}");
            assert_eq!(found.end, text.len(), "{text}");
        }
    }

    #[test]
    fn block_comments_do_not_nest() {
        assert_eq!(whole("/* /* */ DROP").end, 8);
    }

    #[test]
    fn a_word_that_only_starts_like_a_prefix_is_code() {
        for text in ["rank", "b", "r.x", "rbx'a'", "bb'a'"] {
            assert!(construct_at(text.as_bytes(), 0, true).is_none(), "{text}");
        }
    }

    fn shadow(sql: &str) -> String {
        views(sql, LexTarget::Engine(LexEngine::BigQuery))
            .primary()
            .shadow
            .clone()
    }

    #[test]
    fn code_hidden_from_other_readings_stays_visible() {
        for sql in [
            "SELECT 'a\\'' ; DROP TABLE d.t -- '",
            "SELECT `'` ; DROP TABLE d.t ; SELECT `'`",
            "SELECT '''x''' ; DROP TABLE d.t",
            "SELECT 1 # note\n; DROP TABLE d.t",
            "SELECT r'\\' ' ; DROP TABLE d.t",
            "SELECT /* /* */ 1; DROP TABLE d.t /* */",
        ] {
            assert!(shadow(sql).contains("DROP"), "{sql}");
        }
        for sql in [
            "SELECT '''; DROP TABLE d.t'''",
            "SELECT 1 # ; DROP TABLE d.t",
            "SELECT \"; DROP TABLE d.t\"",
            "SELECT r'\\'; DROP TABLE d.t'",
        ] {
            assert!(!shadow(sql).contains("DROP"), "{sql}");
        }
    }

    #[test]
    fn a_bare_carriage_return_is_judged_both_ways() {
        let views = views(
            "SELECT 1 -- x\rDROP TABLE d.t",
            LexTarget::Engine(LexEngine::BigQuery),
        );
        assert!(views.views.iter().any(|v| v.shadow.contains("DROP")));
        assert!(views.views.iter().any(|v| !v.shadow.contains("DROP")));
    }

    #[test]
    fn semicolons_split_only_in_code() {
        let sql = "SELECT '''a;b'''; SELECT `c;d` # e;f\n; SELECT 1";
        assert_eq!(split_top_level(sql, LexEngine::BigQuery).len(), 3);
    }
}
