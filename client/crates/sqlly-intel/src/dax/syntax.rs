//! Syntax highlighting for DAX, one line at a time.
//!
//! The only state carried across a line break is which literal or comment the
//! line starts inside: `*` for a block comment, or the character that closes
//! a string, quoted table or bracketed name.

use sqlly_lang::dax::lexer::{TokenKind, lex};

use super::functions::function;
use crate::kql::{KqlLineState, KqlToken, KqlTokenKind};

const STATEMENTS: &[&str] = &[
    "DEFINE",
    "EVALUATE",
    "MEASURE",
    "COLUMN",
    "TABLE",
    "FUNCTION",
    "VAR",
    "RETURN",
    "SELECT",
    "FROM",
    "WHERE",
    "WITH",
    "MEMBER",
    "SET",
    "DRILLTHROUGH",
];
const KEYWORDS: &[&str] = &[
    "ORDER", "BY", "START", "AT", "ASC", "DESC", "IN", "NOT", "AND", "OR", "ON", "AS", "NON",
    "EMPTY", "COLUMNS", "ROWS", "DAY", "MONTH", "QUARTER", "YEAR", "WEEK",
];

fn is_one_of(list: &[&str], word: &str) -> bool {
    list.iter().any(|k| k.eq_ignore_ascii_case(word))
}

/// Where the literal `state` is inside ends in `line`: the offset after its
/// closing mark, or `None` when it runs on.
fn closing(line: &str, state: u8) -> Option<usize> {
    if state == b'*' {
        return line.find("*/").map(|at| at + 2);
    }
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == state {
            if bytes.get(i + 1) == Some(&state) {
                i += 2;
                continue;
            }
            return Some(i + 1);
        }
        i += 1;
    }
    None
}

fn state_kind(state: u8) -> Option<KqlTokenKind> {
    match state {
        b'*' => Some(KqlTokenKind::Comment),
        b'"' => Some(KqlTokenKind::String),
        b'\'' => Some(KqlTokenKind::Type),
        _ => None,
    }
}

/// The state an unterminated token leaves behind.
fn open_state(text: &str) -> Option<u8> {
    match text.as_bytes().first()? {
        b'/' => Some(b'*'),
        b'[' => Some(b']'),
        quote => Some(*quote),
    }
}

/// Classify one line that starts in `entry`.
pub fn classify_line(line: &str, entry: KqlLineState) -> (Vec<KqlToken>, KqlLineState) {
    let mut out = Vec::new();
    let mut offset = 0;
    if let Some(state) = entry.fence {
        let end = closing(line, state);
        offset = end.unwrap_or(line.len());
        if let Some(kind) = state_kind(state)
            && offset > 0
        {
            out.push(KqlToken {
                start: 0,
                end: offset,
                kind,
            });
        }
        if end.is_none() {
            return (out, entry);
        }
    }
    let rest = &line[offset..];
    let tokens = lex(rest);
    let mut exit = KqlLineState::default();
    for (i, token) in tokens.iter().enumerate() {
        let text = token.text(rest);
        let kind = match token.kind {
            TokenKind::String => Some(KqlTokenKind::String),
            TokenKind::QuotedName => Some(KqlTokenKind::Type),
            TokenKind::Number => Some(KqlTokenKind::Number),
            TokenKind::LineComment | TokenKind::BlockComment => Some(KqlTokenKind::Comment),
            TokenKind::Parameter => Some(KqlTokenKind::Constant),
            TokenKind::Unterminated => {
                exit.fence = open_state(text);
                exit.fence.and_then(state_kind)
            }
            TokenKind::Ident => {
                let called = tokens[i + 1..]
                    .iter()
                    .find(|t| !t.kind.is_trivia())
                    .is_some_and(|t| t.kind == TokenKind::LParen);
                if called && function(text).is_some() {
                    Some(KqlTokenKind::Function)
                } else if is_one_of(STATEMENTS, text) {
                    Some(KqlTokenKind::Operator)
                } else if is_one_of(KEYWORDS, text) {
                    Some(KqlTokenKind::Keyword)
                } else if is_one_of(&["TRUE", "FALSE", "BLANK"], text) {
                    Some(KqlTokenKind::Constant)
                } else {
                    None
                }
            }
            _ => None,
        };
        if let Some(kind) = kind {
            out.push(KqlToken {
                start: offset + token.start,
                end: offset + token.end,
                kind,
            });
        }
    }
    (out, exit)
}

/// The state each line of `text` starts in, one entry per line. A quote only
/// carries over to the next line when it is closed further down, as in the
/// lexer, so one stray quote does not repaint the whole script.
pub fn line_states(text: &str) -> Vec<KqlLineState> {
    let mut starts = vec![0];
    starts.extend(text.match_indices('\n').map(|(at, _)| at + 1));
    let mut states = vec![KqlLineState::default(); starts.len()];
    for token in lex(text) {
        let state = match token.kind {
            TokenKind::BlockComment => b'*',
            TokenKind::String => b'"',
            TokenKind::QuotedName => b'\'',
            TokenKind::Bracketed => b']',
            TokenKind::Unterminated if token.text(text).starts_with("/*") => b'*',
            _ => continue,
        };
        let first = starts.partition_point(|&start| start <= token.start);
        let last = starts.partition_point(|&start| start < token.end);
        for line in &mut states[first..last.max(first)] {
            line.fence = Some(state);
        }
    }
    states
}
