//! DBML lexer: tokens with line/col, whitespace flags, comment skipping.
//!
//! Bounded by design: unterminated strings and comment blocks produce a
//! diagnostic token rather than consuming the rest of the file unboundedly,
//! and every token carries its 1-based starting source position for diagnostics.

use std::borrow::Cow;

#[derive(Clone, Debug)]
pub(crate) struct Token<'a> {
    pub tok: Tok<'a>,
    pub line: u32,
    pub column: u32,
    /// Any whitespace or comment directly preceded this token.
    pub spaced: bool,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) enum Tok<'a> {
    /// Identifier or keyword; `quoted` = was `"…"` (case is then significant
    /// for name comparison).
    Word(Cow<'a, str>, bool),
    /// Backtick-delimited expression or identifier (`` `…` ``) with `` `` ``
    /// unescaping. Used in DBML for SQL default/index expressions as well as
    /// MySQL-style quoted identifiers.
    Backtick(Cow<'a, str>),
    /// `'…'` or multiline `'''…'''` string literal.
    StringLit(Cow<'a, str>),
    /// Numeric literal (integer or decimal), kept as text.
    Number(Cow<'a, str>),
    LParen,
    RParen,
    LBracket,
    RBracket,
    LBrace,
    RBrace,
    Comma,
    Colon,
    Dot,
    Lt,
    Gt,
    Dash,
    /// A line break — the DBML grammar uses line ends to bound field types.
    Newline,
    /// Lexical failure with a message.
    Error(String),
}

/// Lexes a DBML document directly over UTF-8 byte offsets without allocating a
/// `Vec<char>`. Unescaped words, strings, backticks and numbers borrow straight
/// from `input`. Always terminates: any failure becomes an `Error` token with
/// its starting position, never a loop or panic.
pub(crate) fn lex(input: &str) -> Vec<Token<'_>> {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut tokens = Vec::with_capacity(len / 6);
    let mut i = 0usize;
    let mut line = 1u64;
    let mut col = 1u64;
    let mut spaced = false;

    macro_rules! push_at {
        ($tok:expr, $l:expr, $c:expr) => {{
            tokens.push(Token {
                tok: $tok,
                line: $l as u32,
                column: $c as u32,
                spaced,
            });
            spaced = false;
        }};
    }
    macro_rules! push {
        ($tok:expr) => {
            push_at!($tok, line, col);
        };
    }
    macro_rules! push_error_at {
        ($message:expr, $l:expr, $c:expr) => {
            tokens.push(Token {
                tok: Tok::Error($message.to_string()),
                line: $l as u32,
                column: $c as u32,
                spaced,
            });
        };
    }

    while i < len {
        let b = bytes[i];
        let start_line = line;
        let start_col = col;
        match b {
            b'\n' => {
                push!(Tok::Newline);
                i += 1;
                line += 1;
                col = 1;
            }
            b' ' | b'\t' | b'\r' => {
                spaced = true;
                i += 1;
                col += 1;
            }
            b'/' if bytes.get(i + 1) == Some(&b'/') => {
                i += 2;
                col += 2;
                while i < len && bytes[i] != b'\n' {
                    step_char(input, bytes, &mut i, &mut line, &mut col);
                }
                spaced = true;
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                i += 2;
                col += 2;
                let mut closed = false;
                while i < len {
                    if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                        i += 2;
                        col += 2;
                        closed = true;
                        break;
                    }
                    step_char(input, bytes, &mut i, &mut line, &mut col);
                }
                if !closed {
                    push_error_at!("unterminated block comment", start_line, start_col);
                    return tokens;
                }
                spaced = true;
            }
            b'\'' if bytes.get(i + 1) == Some(&b'\'') && bytes.get(i + 2) == Some(&b'\'') => {
                // DBML multiline triple-quoted string: '''...'''.
                i += 3;
                col += 3;
                let content_start = i;
                let mut owned: Option<String> = None;
                let mut closed = false;
                while i < len {
                    if bytes[i] == b'\\' && matches!(bytes.get(i + 1), Some(&b'\'') | Some(&b'\\'))
                    {
                        let buf = owned.get_or_insert_with(|| input[content_start..i].to_owned());
                        i += 1;
                        col += 1;
                        buf.push(bytes[i] as char);
                        i += 1;
                        col += 1;
                    } else if bytes[i] == b'\''
                        && bytes.get(i + 1) == Some(&b'\'')
                        && bytes.get(i + 2) == Some(&b'\'')
                    {
                        let content_end = i;
                        i += 3;
                        col += 3;
                        closed = true;
                        let value = match owned {
                            Some(s) => Cow::Owned(s),
                            None => Cow::Borrowed(&input[content_start..content_end]),
                        };
                        push_at!(Tok::StringLit(value), start_line, start_col);
                        break;
                    } else {
                        let ch_start = i;
                        step_char(input, bytes, &mut i, &mut line, &mut col);
                        if let Some(buf) = owned.as_mut() {
                            buf.push_str(&input[ch_start..i]);
                        }
                    }
                }
                if !closed {
                    push_error_at!(
                        "unterminated multiline string literal",
                        start_line,
                        start_col
                    );
                    return tokens;
                }
            }
            b'\'' => {
                i += 1;
                col += 1;
                match lex_doubled_delimited(input, bytes, &mut i, &mut line, &mut col, b'\'') {
                    Some(text) => push_at!(Tok::StringLit(text), start_line, start_col),
                    None => {
                        push_error_at!("unterminated string literal", start_line, start_col);
                        return tokens;
                    }
                }
            }
            b'"' => {
                i += 1;
                col += 1;
                match lex_doubled_delimited(input, bytes, &mut i, &mut line, &mut col, b'"') {
                    Some(text) => push_at!(Tok::Word(text, true), start_line, start_col),
                    None => {
                        push_error_at!("unterminated quoted identifier", start_line, start_col);
                        return tokens;
                    }
                }
            }
            b'`' => {
                i += 1;
                col += 1;
                match lex_doubled_delimited(input, bytes, &mut i, &mut line, &mut col, b'`') {
                    Some(text) => push_at!(Tok::Backtick(text), start_line, start_col),
                    None => {
                        push_error_at!("unterminated backtick expression", start_line, start_col);
                        return tokens;
                    }
                }
            }
            b'#' => {
                // DBML color literal: #RRGGBB / #RRGGBBAA.
                let start = i;
                i += 1;
                col += 1;
                while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'#') {
                    i += 1;
                    col += 1;
                }
                push_at!(
                    Tok::Word(Cow::Borrowed(&input[start..i]), false),
                    start_line,
                    start_col
                );
            }
            b'(' => {
                push!(Tok::LParen);
                i += 1;
                col += 1;
            }
            b')' => {
                push!(Tok::RParen);
                i += 1;
                col += 1;
            }
            b'[' => {
                push!(Tok::LBracket);
                i += 1;
                col += 1;
            }
            b']' => {
                push!(Tok::RBracket);
                i += 1;
                col += 1;
            }
            b'{' => {
                push!(Tok::LBrace);
                i += 1;
                col += 1;
            }
            b'}' => {
                push!(Tok::RBrace);
                i += 1;
                col += 1;
            }
            b',' => {
                push!(Tok::Comma);
                i += 1;
                col += 1;
            }
            b':' => {
                push!(Tok::Colon);
                i += 1;
                col += 1;
            }
            b'.' => {
                push!(Tok::Dot);
                i += 1;
                col += 1;
            }
            b'<' => {
                if bytes.get(i + 1) == Some(&b'>') {
                    push!(Tok::Lt);
                    i += 1;
                    col += 1;
                    push!(Tok::Gt);
                    i += 1;
                    col += 1;
                } else {
                    push!(Tok::Lt);
                    i += 1;
                    col += 1;
                }
            }
            b'>' => {
                push!(Tok::Gt);
                i += 1;
                col += 1;
            }
            b'-' => {
                push!(Tok::Dash);
                i += 1;
                col += 1;
            }
            b'0'..=b'9' => {
                let start = i;
                while i < len && (bytes[i].is_ascii_digit() || bytes[i] == b'.') {
                    i += 1;
                    col += 1;
                }
                push_at!(
                    Tok::Number(Cow::Borrowed(&input[start..i])),
                    start_line,
                    start_col
                );
            }
            b'a'..=b'z' | b'A'..=b'Z' | b'_' => {
                let start = i;
                i += 1;
                col += 1;
                while i < len {
                    let next_b = bytes[i];
                    if next_b.is_ascii_alphanumeric() || next_b == b'_' {
                        i += 1;
                        col += 1;
                    } else if next_b >= 0x80 {
                        let ch = input[i..].chars().next().expect("valid UTF-8");
                        if ch.is_alphanumeric() {
                            i += ch.len_utf8();
                            col += 1;
                        } else {
                            break;
                        }
                    } else {
                        break;
                    }
                }
                push_at!(
                    Tok::Word(Cow::Borrowed(&input[start..i]), false),
                    start_line,
                    start_col
                );
            }
            _ => {
                let ch = input[i..].chars().next().expect("valid UTF-8");
                if ch.is_alphanumeric() {
                    let start = i;
                    i += ch.len_utf8();
                    col += 1;
                    while i < len {
                        let next_b = bytes[i];
                        if next_b.is_ascii_alphanumeric() || next_b == b'_' {
                            i += 1;
                            col += 1;
                        } else if next_b >= 0x80 {
                            let next_ch = input[i..].chars().next().expect("valid UTF-8");
                            if next_ch.is_alphanumeric() {
                                i += next_ch.len_utf8();
                                col += 1;
                            } else {
                                break;
                            }
                        } else {
                            break;
                        }
                    }
                    push_at!(
                        Tok::Word(Cow::Borrowed(&input[start..i]), false),
                        start_line,
                        start_col
                    );
                } else {
                    push_at!(
                        Tok::Error(format!("unexpected character `{ch}`")),
                        start_line,
                        start_col
                    );
                    // Skip the character and the rest of the line: the parser
                    // treats the Error token as a line-level failure.
                    while i < len && bytes[i] != b'\n' {
                        step_char(input, bytes, &mut i, &mut line, &mut col);
                    }
                }
            }
        }
    }
    tokens
}

/// Lexes a `'...'`, `"..."`, or `` `...` `` token with doubled-delimiter
/// escaping. Borrows directly from `input` when no escaped delimiter appears.
#[inline]
fn lex_doubled_delimited<'a>(
    input: &'a str,
    bytes: &[u8],
    i: &mut usize,
    line: &mut u64,
    col: &mut u64,
    delim: u8,
) -> Option<Cow<'a, str>> {
    let len = bytes.len();
    let content_start = *i;
    let mut owned: Option<String> = None;
    while *i < len {
        if bytes[*i] == delim {
            let delim_pos = *i;
            *i += 1;
            *col += 1;
            if *i < len && bytes[*i] == delim {
                let buf = owned.get_or_insert_with(|| input[content_start..delim_pos].to_owned());
                buf.push(delim as char);
                *i += 1;
                *col += 1;
            } else {
                return Some(match owned {
                    Some(s) => Cow::Owned(s),
                    None => Cow::Borrowed(&input[content_start..delim_pos]),
                });
            }
        } else {
            let ch_start = *i;
            step_char(input, bytes, i, line, col);
            if let Some(buf) = owned.as_mut() {
                buf.push_str(&input[ch_start..*i]);
            }
        }
    }
    None
}

#[inline]
fn step_char(input: &str, bytes: &[u8], i: &mut usize, line: &mut u64, col: &mut u64) {
    let b = bytes[*i];
    if b == b'\n' {
        *i += 1;
        *line += 1;
        *col = 1;
    } else if b < 0x80 {
        *i += 1;
        *col += 1;
    } else {
        let ch = input[*i..].chars().next().expect("valid UTF-8");
        *i += ch.len_utf8();
        *col += 1;
    }
}
