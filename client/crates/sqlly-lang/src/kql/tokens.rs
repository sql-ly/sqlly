//! Token helpers shared by the pipeline splitter, the debugger planner, the
//! Join and Lost Row detectives, the what-if fork and the formatter: one
//! bracket-depth rule, one matching-bracket search, one comma splitter, one
//! name reader and one string unquoter.

use super::lexer::{Token, TokenKind, lex};

/// +1 for an opening bracket, -1 for a closing one, 0 otherwise.
pub(crate) fn bracket_delta(kind: TokenKind) -> i32 {
    match kind {
        TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => 1,
        TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => -1,
        _ => 0,
    }
}

/// Bracket depth while walking tokens. A stray closing bracket never takes
/// the depth below zero, so one typo does not hide the rest of the text from
/// a depth-0 search.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Depth(i32);

impl Depth {
    /// Accounts for `kind` and returns whether it is itself a bracket.
    pub(crate) fn step(&mut self, kind: TokenKind) -> bool {
        let delta = bracket_delta(kind);
        self.0 = (self.0 + delta).max(0);
        delta != 0
    }

    pub(crate) fn is_top(self) -> bool {
        self.0 == 0
    }
}

/// Index of the bracket that closes the one at `open`, or `None` when
/// `toks[open]` is not an opening bracket or is never closed.
pub(crate) fn matching_close(toks: &[Token], open: usize) -> Option<usize> {
    if bracket_delta(toks.get(open)?.kind) != 1 {
        return None;
    }
    let mut depth = 0i32;
    for (i, t) in toks.iter().enumerate().skip(open) {
        depth += bracket_delta(t.kind);
        if depth == 0 {
            return Some(i);
        }
    }
    None
}

/// The non-trivia tokens of `src[start..end]`, with offsets into `src`.
/// Empty when the range is not a valid slice of `src`.
pub(crate) fn significant_in(src: &str, start: usize, end: usize) -> Vec<Token> {
    let Some(text) = src.get(start..end) else {
        return Vec::new();
    };
    lex(text)
        .into_iter()
        .filter(|t| !t.kind.is_trivia())
        .map(|t| Token {
            kind: t.kind,
            start: t.start + start,
            end: t.end + start,
        })
        .collect()
}

/// The non-trivia tokens of an already lexed, contiguous token list that lie
/// inside `[start, end)`.
pub(crate) fn significant_between(tokens: &[Token], start: usize, end: usize) -> Vec<&Token> {
    // Tokens are sorted and contiguous, so the range is two binary searches.
    let lo = tokens.partition_point(|t| t.start < start);
    let hi = tokens.partition_point(|t| t.end <= end).max(lo);
    tokens[lo..hi]
        .iter()
        .filter(|t| !t.kind.is_trivia())
        .collect()
}

/// A plain or bracketed (`['x']`) name at `i`, with the index after it.
pub(crate) fn name_at(src: &str, toks: &[Token], i: usize) -> Option<(String, usize)> {
    let t = toks.get(i)?;
    match t.kind {
        TokenKind::Ident => Some((t.text(src).to_string(), i + 1)),
        TokenKind::LBracket
            if toks.get(i + 1).is_some_and(|n| n.kind == TokenKind::String)
                && toks
                    .get(i + 2)
                    .is_some_and(|n| n.kind == TokenKind::RBracket) =>
        {
            Some((unquote_string(toks[i + 1].text(src))?, i + 3))
        }
        _ => None,
    }
}

/// The value of a KQL string literal token (`'…'`, `"…"`, `@'…'`, `h"…"`),
/// decoding the escapes [`super::json_path::string_literal`] writes.
pub(crate) fn unquote_string(literal: &str) -> Option<String> {
    let s = literal
        .strip_prefix(['h', 'H'])
        .filter(|r| r.starts_with(['"', '\'', '@']))
        .unwrap_or(literal);
    let (verbatim, s) = match s.strip_prefix('@') {
        Some(rest) => (true, rest),
        None => (false, s),
    };
    let quote = s.chars().next().filter(|c| *c == '"' || *c == '\'')?;
    let body = s[1..].strip_suffix(quote)?;
    if verbatim {
        let doubled: String = [quote, quote].iter().collect();
        return Some(body.replace(&doubled, &quote.to_string()));
    }
    let mut out = String::with_capacity(body.len());
    let mut chars = body.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next()? {
            'n' => out.push('\n'),
            't' => out.push('\t'),
            'r' => out.push('\r'),
            'u' => {
                let hex: String = chars.by_ref().take(4).collect();
                if hex.len() != 4 {
                    return None;
                }
                out.push(char::from_u32(u32::from_str_radix(&hex, 16).ok()?)?);
            }
            other => out.push(other),
        }
    }
    Some(out)
}

/// Splits `toks[first..end]` at depth-0 commas into `(first, end)` ranges.
pub(crate) fn split_commas(toks: &[Token], first: usize, end: usize) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut depth = Depth::default();
    let mut begin = first;
    for (i, t) in toks.iter().enumerate().take(end).skip(first) {
        if depth.step(t.kind) {
            continue;
        }
        if t.kind == TokenKind::Comma && depth.is_top() {
            out.push((begin, i));
            begin = i + 1;
        }
    }
    if begin < end {
        out.push((begin, end));
    }
    out
}

/// Index of the first depth-0 token in `[first, end)` matching `pred`.
/// Brackets themselves are never offered to `pred`; use [`matching_close`]
/// to pair them.
pub(crate) fn find_depth0(
    toks: &[Token],
    first: usize,
    end: usize,
    mut pred: impl FnMut(&Token) -> bool,
) -> Option<usize> {
    let mut depth = Depth::default();
    for (i, t) in toks.iter().enumerate().take(end).skip(first) {
        if depth.step(t.kind) {
            continue;
        }
        if depth.is_top() && pred(t) {
            return Some(i);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sig(src: &str) -> Vec<Token> {
        significant_in(src, 0, src.len())
    }

    #[test]
    fn matching_close_pairs_nested_brackets() {
        let src = "(a) in (1, [2])";
        let toks = sig(src);
        assert_eq!(matching_close(&toks, 0), Some(2));
        assert_eq!(matching_close(&toks, 4), Some(toks.len() - 1));
        assert_eq!(matching_close(&toks, 1), None, "not a bracket");
        assert_eq!(matching_close(&sig("(a"), 0), None);
    }

    #[test]
    fn a_stray_closer_does_not_hide_later_tokens() {
        let src = "a ) and b, c";
        let toks = sig(src);
        let and = find_depth0(&toks, 0, toks.len(), |t| t.text(src) == "and");
        assert_eq!(and, Some(2));
        assert_eq!(split_commas(&toks, 0, toks.len()).len(), 2);
    }

    #[test]
    fn unquote_decodes_what_the_escaper_writes() {
        for value in [
            "a'b\\c",
            "line\nbreak\ttab\r",
            "sep\u{2028}\u{2029}\u{85}\0",
            "é🎉",
        ] {
            let literal = super::super::json_path::string_literal(value);
            assert_eq!(
                unquote_string(&literal).as_deref(),
                Some(value),
                "{literal}"
            );
        }
        assert_eq!(unquote_string("'\\u00e9'").as_deref(), Some("é"));
        assert_eq!(unquote_string("'\\u12'"), None);
        assert_eq!(unquote_string("@'a''b'").as_deref(), Some("a'b"));
    }

    #[test]
    fn significant_in_tolerates_a_bad_range() {
        assert!(significant_in("é", 1, 2).is_empty());
        assert!(significant_in("abc", 2, 9).is_empty());
    }
}
