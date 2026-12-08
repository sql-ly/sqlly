//! A small lexer for path-pattern text. It knows just enough to bound
//! identifiers, literals and comments the way each pattern syntax does; the
//! parsers combine its single-character punctuation into arrows.
//!
//! Every byte of input lands in exactly one token or one skipped run
//! (whitespace, comments), and spans are byte offsets into the original text,
//! so callers can map any token back to the editor buffer.

use super::super::dialect::PatternSyntax;
use super::ast::Span;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokKind {
    LParen,
    RParen,
    LBracket,
    RBracket,
    LBrace,
    RBrace,
    Comma,
    Colon,
    Pipe,
    Amp,
    Bang,
    Percent,
    Star,
    Plus,
    Question,
    Dot,
    Eq,
    Minus,
    Lt,
    Gt,
    Tilde,
    /// Bare or quoted identifier (`"x"`, `` `x` ``, `[x]` per syntax).
    Ident {
        quoted: bool,
    },
    Number,
    Str,
    /// `$x`, `@x`, `:x` (the last only where it cannot be a label colon,
    /// which the lexer leaves to the parser: it emits `Colon` + `Ident`).
    Param,
    /// Any other byte sequence (operators inside WHERE bodies, etc.).
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tok {
    pub kind: TokKind,
    pub span: Span,
}

/// Lexing problems the parser reports as errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LexIssue {
    UnterminatedString(Span),
    UnterminatedComment(Span),
}

pub struct Lexed {
    pub tokens: Vec<Tok>,
    pub issues: Vec<LexIssue>,
}

pub fn lex(text: &str, syntax: PatternSyntax) -> Lexed {
    let bytes = text.as_bytes();
    let mut tokens = Vec::new();
    let mut issues = Vec::new();
    let mut i = 0usize;
    let n = bytes.len();
    while i < n {
        let b = bytes[i];
        // Whitespace.
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        // Line comments: `--` in SQL syntaxes (Cypher uses `--` as an edge),
        // `//` in Cypher.
        let line_comment = match syntax {
            PatternSyntax::Cypher => b == b'/' && bytes.get(i + 1) == Some(&b'/'),
            _ => b == b'-' && bytes.get(i + 1) == Some(&b'-'),
        };
        if line_comment {
            while i < n && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            let start = i;
            i += 2;
            let mut closed = false;
            while i + 1 < n {
                if bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    i += 2;
                    closed = true;
                    break;
                }
                i += 1;
            }
            if !closed {
                i = n;
                issues.push(LexIssue::UnterminatedComment(Span::new(start, n)));
            }
            continue;
        }
        let start = i;
        let single = |kind: TokKind| (kind, 1usize);
        let (kind, len) = match b {
            b'(' => single(TokKind::LParen),
            b')' => single(TokKind::RParen),
            b'[' if syntax == PatternSyntax::SqlServerMatch => {
                let end = quoted_end(bytes, i, b']');
                if end.is_none() {
                    issues.push(LexIssue::UnterminatedString(Span::new(i, n)));
                }
                (TokKind::Ident { quoted: true }, end.unwrap_or(n) - i)
            }
            b'[' => single(TokKind::LBracket),
            b']' => single(TokKind::RBracket),
            b'{' => single(TokKind::LBrace),
            b'}' => single(TokKind::RBrace),
            b',' => single(TokKind::Comma),
            b':' => single(TokKind::Colon),
            b'|' => single(TokKind::Pipe),
            b'&' => single(TokKind::Amp),
            b'!' => single(TokKind::Bang),
            b'%' => single(TokKind::Percent),
            b'*' => single(TokKind::Star),
            b'+' => single(TokKind::Plus),
            b'?' => single(TokKind::Question),
            b'.' => single(TokKind::Dot),
            b'=' => single(TokKind::Eq),
            b'-' => single(TokKind::Minus),
            b'<' => single(TokKind::Lt),
            b'>' => single(TokKind::Gt),
            b'~' => single(TokKind::Tilde),
            b'\'' => {
                let end = quoted_end(bytes, i, b'\'');
                if end.is_none() {
                    issues.push(LexIssue::UnterminatedString(Span::new(i, n)));
                }
                (TokKind::Str, end.unwrap_or(n) - i)
            }
            b'"' => {
                let end = quoted_end(bytes, i, b'"');
                if end.is_none() {
                    issues.push(LexIssue::UnterminatedString(Span::new(i, n)));
                }
                // Cypher double quotes are strings; SQL ones are identifiers.
                let kind = if syntax == PatternSyntax::Cypher {
                    TokKind::Str
                } else {
                    TokKind::Ident { quoted: true }
                };
                (kind, end.unwrap_or(n) - i)
            }
            b'`' if syntax == PatternSyntax::Cypher => {
                let end = quoted_end(bytes, i, b'`');
                if end.is_none() {
                    issues.push(LexIssue::UnterminatedString(Span::new(i, n)));
                }
                (TokKind::Ident { quoted: true }, end.unwrap_or(n) - i)
            }
            b'$' | b'@' => {
                let mut j = i + 1;
                while j < n && is_ident_continue(bytes[j]) {
                    j += 1;
                }
                (TokKind::Param, j - i)
            }
            b'0'..=b'9' => {
                let mut j = i;
                while j < n && bytes[j].is_ascii_digit() {
                    j += 1;
                }
                // A decimal point only when followed by a digit, so `1..3`
                // stays Number Dot Dot Number.
                if j + 1 < n && bytes[j] == b'.' && bytes[j + 1].is_ascii_digit() {
                    j += 1;
                    while j < n && bytes[j].is_ascii_digit() {
                        j += 1;
                    }
                }
                (TokKind::Number, j - i)
            }
            _ if is_ident_start(b) => {
                let mut j = i;
                while j < n && is_ident_continue(bytes[j]) {
                    j += 1;
                }
                (TokKind::Ident { quoted: false }, j - i)
            }
            _ => {
                // One UTF-8 scalar (or one stray byte) as Other.
                let width = utf8_width(b).min(n - i).max(1);
                (TokKind::Other, width)
            }
        };
        i = start + len.max(1);
        tokens.push(Tok {
            kind,
            span: Span::new(start, i.min(n)),
        });
    }
    Lexed { tokens, issues }
}

/// End offset (exclusive) of a quoted run starting at `start`, where a
/// doubled closing quote is an escaped quote. `None` when unterminated.
fn quoted_end(bytes: &[u8], start: usize, close: u8) -> Option<usize> {
    let mut i = start + 1;
    while i < bytes.len() {
        if bytes[i] == close {
            if bytes.get(i + 1) == Some(&close) && close != b']' {
                i += 2;
                continue;
            }
            return Some(i + 1);
        }
        i += 1;
    }
    None
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b == b'#' || b >= 0x80
}

fn is_ident_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$' || b == b'#' || b >= 0x80
}

fn utf8_width(b: u8) -> usize {
    match b {
        0xC0..=0xDF => 2,
        0xE0..=0xEF => 3,
        0xF0..=0xF7 => 4,
        _ => 1,
    }
}

/// The identifier text with quotes removed and doubled quotes collapsed.
pub fn ident_name(text: &str, quoted: bool) -> String {
    if !quoted || text.len() < 2 {
        return text.to_string();
    }
    let first = text.as_bytes()[0];
    let close = match first {
        b'[' => b']',
        other => other,
    };
    let inner_end = if text.as_bytes()[text.len() - 1] == close {
        text.len() - 1
    } else {
        text.len()
    };
    let inner = &text[1..inner_end];
    if close == b']' {
        inner.to_string()
    } else {
        let c = close as char;
        inner.replace(&format!("{c}{c}"), &c.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(text: &str, syntax: PatternSyntax) -> Vec<TokKind> {
        lex(text, syntax).tokens.iter().map(|t| t.kind).collect()
    }

    #[test]
    fn arrows_are_single_chars() {
        use TokKind::*;
        assert_eq!(
            kinds("-[e]->", PatternSyntax::SqlPgq),
            vec![
                Minus,
                LBracket,
                Ident { quoted: false },
                RBracket,
                Minus,
                Gt
            ]
        );
    }

    #[test]
    fn cypher_double_dash_is_not_a_comment() {
        use TokKind::*;
        assert_eq!(
            kinds("(a)--(b) // trailing", PatternSyntax::Cypher),
            vec![
                LParen,
                Ident { quoted: false },
                RParen,
                Minus,
                Minus,
                LParen,
                Ident { quoted: false },
                RParen
            ]
        );
        assert_eq!(kinds("-- comment", PatternSyntax::SqlPgq), vec![]);
    }

    #[test]
    fn quoting_per_syntax() {
        let l = lex(r#""a""b" `c` [d]"#, PatternSyntax::SqlServerMatch);
        assert_eq!(l.tokens[0].kind, TokKind::Ident { quoted: true });
        assert_eq!(
            l.tokens.last().unwrap().kind,
            TokKind::Ident { quoted: true }
        );
        assert_eq!(ident_name(r#""a""b""#, true), "a\"b");
        assert_eq!(ident_name("[d]", true), "d");
        assert_eq!(ident_name("`c`", true), "c");
    }

    #[test]
    fn unterminated_runs_are_reported_not_panicked() {
        for text in ["'abc", "\"abc", "/* abc", "`x", "[x"] {
            for syntax in [
                PatternSyntax::SqlPgq,
                PatternSyntax::Cypher,
                PatternSyntax::SqlServerMatch,
            ] {
                let l = lex(text, syntax);
                let total: usize = l.tokens.iter().map(|t| t.span.len()).sum();
                assert!(total <= text.len());
            }
        }
        assert!(!lex("'abc", PatternSyntax::SqlPgq).issues.is_empty());
    }

    #[test]
    fn range_numbers() {
        use TokKind::*;
        assert_eq!(
            kinds("*1..3", PatternSyntax::Cypher),
            vec![Star, Number, Dot, Dot, Number]
        );
        assert_eq!(kinds("1.5", PatternSyntax::Cypher), vec![Number]);
    }

    #[test]
    fn multibyte_input() {
        let l = lex("(é IS Ünïcode) → 😀", PatternSyntax::SqlPgq);
        for t in &l.tokens {
            assert!(t.span.end <= "(é IS Ünïcode) → 😀".len());
        }
    }
}
