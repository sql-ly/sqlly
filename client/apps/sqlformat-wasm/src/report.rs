//! What the page shows next to the formatted SQL: whether anything changed
//! and why not when nothing did, what kind of change was made, and the
//! output's tokens for syntax highlighting. All of it comes from the same
//! lexer the formatter reads SQL with, so the colors, the line/column of a
//! problem and the "what changed" counts agree with the formatter exactly.

use serde::Serialize;
use serde_json::Value;
use sqlly_lang::sqlformat::{FormatDecline, FormatReport, script_tokens};
use sqlly_lang::sqllex::{IdentQuote, LexErrorKind, StringShape, Token, TokenKind};
use sqlly_lang::sqlmodel::Dialect;

/// Token classes for highlighting. The page maps each to a CSS class; plain
/// identifiers, punctuation and whitespace carry no span at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum Class {
    Keyword = 1,
    String = 2,
    Number = 3,
    Comment = 4,
    Function = 5,
    Param = 6,
    Operator = 7,
    QuotedName = 8,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ChangesPayload {
    words_recased: u32,
    names_requoted: u32,
    parentheses_added: u32,
    comments_reflowed: u32,
}

#[derive(Serialize)]
#[serde(tag = "code", rename_all = "camelCase")]
enum DeclineReason {
    LexError {
        kind: &'static str,
        line: usize,
        column: usize,
        offset: usize,
        #[serde(skip_serializing_if = "Option::is_none")]
        character: Option<char>,
    },
    Empty,
    SafetyCheck,
    TooDeep {
        depth: usize,
        limit: usize,
        line: usize,
        column: usize,
        offset: usize,
    },
    TooLarge {
        bytes: usize,
        limit: usize,
    },
    OutputTooLarge {
        bytes: usize,
        limit: usize,
    },
    Internal,
}

#[derive(Serialize)]
struct ReportPayload<'a> {
    output: &'a str,
    status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<DeclineReason>,
    dialect: &'static str,
    lines: [usize; 2],
    #[serde(skip_serializing_if = "Option::is_none")]
    changes: Option<ChangesPayload>,
    tokens: Vec<u32>,
}

/// The page's id for a lexer dialect (the formatter setting that selects it).
pub fn dialect_id(dialect: Dialect) -> &'static str {
    match dialect {
        Dialect::SqlServer => "tsql",
        Dialect::Postgres => "postgresql",
        Dialect::MySql => "mysql",
        Dialect::Oracle => "oracle",
        Dialect::Sqlite => "sqlite",
    }
}

fn lex_error_code(kind: LexErrorKind) -> &'static str {
    match kind {
        LexErrorKind::UnterminatedString => "unterminatedString",
        LexErrorKind::UnterminatedQuotedIdent => "unterminatedQuotedName",
        LexErrorKind::UnterminatedBlockComment => "unterminatedBlockComment",
        LexErrorKind::IllegalCharacter => "illegalCharacter",
    }
}

/// 1-based line and column of byte `offset` in `text`, the column counted
/// in characters, plus the offset in UTF-16 code units (what a browser's
/// `setSelectionRange` takes).
pub fn position(text: &str, offset: usize) -> (usize, usize, usize) {
    let offset = offset.min(text.len());
    let before = &text[..offset];
    let line = before.bytes().filter(|&b| b == b'\n').count() + 1;
    let line_start = before.rfind('\n').map_or(0, |i| i + 1);
    let col_slice = &text[line_start..offset];
    let column = if col_slice.is_ascii() {
        col_slice.len()
    } else {
        col_slice.chars().count()
    } + 1;
    let utf16 = if before.is_ascii() {
        before.len()
    } else {
        before.encode_utf16().count()
    };
    (line, column, utf16)
}

/// Highlight spans for `text` read as `dialect`: a flat
/// `[class, start, end, class, start, end, …]` list, offsets in UTF-16
/// code units so the page can slice its JS string directly.
pub fn highlight(text: &str, dialect: Dialect) -> Vec<u32> {
    let tokens = script_tokens(text, dialect);
    highlight_tokens(text, &tokens)
}

fn highlight_tokens(text: &str, tokens: &[Token<'_>]) -> Vec<u32> {
    let mut out = Vec::with_capacity(tokens.len());
    // Byte offsets climb monotonically, so the UTF-16 conversion is one pass.
    let mut byte = 0usize;
    let mut unit = 0u32;
    let mut to_utf16 = |target: usize| -> u32 {
        if target > byte {
            let slice = &text[byte..target];
            unit += if slice.is_ascii() {
                slice.len() as u32
            } else {
                slice.encode_utf16().count() as u32
            };
            byte = target;
        }
        unit
    };
    for (i, t) in tokens.iter().enumerate() {
        let Some(class) = class_of(tokens, i) else {
            continue;
        };
        let start = to_utf16(t.span.start);
        let end = to_utf16(t.span.end);
        out.extend([class as u32, start, end]);
    }
    out
}

fn class_of(tokens: &[Token<'_>], i: usize) -> Option<Class> {
    let t = &tokens[i];
    // A word written directly against `(` is a call (`COUNT(`, `coalesce(`);
    // the formatter puts a space before the parenthesis of `IN (`,
    // `VALUES (` and friends, so they keep the keyword color.
    let called = matches!(tokens.get(i + 1), Some(n) if n.kind == TokenKind::LParen);
    let after_dot = i > 0 && tokens[i - 1].kind == TokenKind::Dot;
    Some(match t.kind {
        TokenKind::Keyword if called => Class::Function,
        TokenKind::Ident(IdentQuote::None) if called => Class::Function,
        // `o.type`: a keyword spelled behind a qualifier is a name.
        TokenKind::Keyword if after_dot => return None,
        TokenKind::Keyword => Class::Keyword,
        TokenKind::Ident(IdentQuote::None) => return None,
        TokenKind::Ident(_) => Class::QuotedName,
        // A value spliced in before the server sees the SQL: dbt `{{ … }}`,
        // sqlcmd `$(var)`, a Snowflake `@stage`, psql `:'var'`.
        TokenKind::StringLit(StringShape::Verbatim) => Class::Param,
        TokenKind::StringLit(_) => Class::String,
        TokenKind::Number(_) => Class::Number,
        TokenKind::Comment(_) => Class::Comment,
        TokenKind::ParamMarker(_) => Class::Param,
        TokenKind::Operator => Class::Operator,
        _ => return None,
    })
}

/// Counts of what changed between `input` and `output` beyond whitespace,
/// pairing their tokens the way the formatter's safety check does. `None`
/// when the streams do not pair up (they always should for formatter output).
pub fn changes(input: &str, output: &str, dialect: Dialect) -> Option<Value> {
    let in_tokens = script_tokens(input, dialect);
    let out_tokens = script_tokens(output, dialect);
    changes_from_tokens(&in_tokens, &out_tokens)
        .map(|payload| serde_json::to_value(payload).expect("changes serialize"))
}

fn changes_from_tokens(
    in_tokens: &[Token<'_>],
    out_tokens: &[Token<'_>],
) -> Option<ChangesPayload> {
    let mut ai = in_tokens.iter().filter(|t| t.kind != TokenKind::Whitespace);
    let mut bi = out_tokens
        .iter()
        .filter(|t| t.kind != TokenKind::Whitespace);
    let (mut recased, mut names_quoted, mut parens, mut comments) = (0u32, 0u32, 0u32, 0u32);
    let mut cur_a = ai.next();
    let mut cur_b = bi.next();
    while cur_a.is_some() || cur_b.is_some() {
        let (Some(x), Some(y)) = (cur_a, cur_b) else {
            // Only parentheses the formatter added may be left over.
            match cur_b {
                Some(y) if matches!(y.kind, TokenKind::LParen | TokenKind::RParen) => {
                    parens += 1;
                    cur_b = bi.next();
                    continue;
                }
                _ => return None,
            }
        };
        let words = |t: &Token<'_>| matches!(t.kind, TokenKind::Keyword | TokenKind::Ident(_));
        if x.text == y.text {
            // Identical text; nothing to count.
        } else if x.kind == TokenKind::Keyword && y.kind == TokenKind::Keyword {
            if !x.text.eq_ignore_ascii_case(y.text) {
                return None;
            }
            recased += 1;
        } else if words(x) && words(y) {
            let same_quoting = x.ident_quoted() == y.ident_quoted()
                && (!x.ident_quoted() || x.text.as_bytes()[0] == y.text.as_bytes()[0]);
            if !x.ident_text().eq_ignore_ascii_case(&y.ident_text()) {
                return None;
            }
            if !same_quoting {
                names_quoted += 1;
            } else {
                recased += 1;
            }
        } else if matches!(x.kind, TokenKind::Comment(_)) && matches!(y.kind, TokenKind::Comment(_))
        {
            if x.text.trim_end() != y.text.trim_end() {
                comments += 1;
            }
        } else if matches!(y.kind, TokenKind::LParen | TokenKind::RParen) {
            parens += 1;
            cur_b = bi.next();
            continue;
        } else {
            return None;
        }
        cur_a = ai.next();
        cur_b = bi.next();
    }
    Some(ChangesPayload {
        words_recased: recased,
        names_requoted: names_quoted,
        parentheses_added: parens,
        comments_reflowed: comments,
    })
}

fn line_count(text: &str) -> usize {
    if text.is_empty() {
        0
    } else {
        text.lines().count().max(1)
    }
}

fn decline_reason(input: &str, declined: FormatDecline) -> DeclineReason {
    match declined {
        FormatDecline::LexError { kind, offset } => {
            let (line, column, utf16) = position(input, offset);
            let character = (kind == LexErrorKind::IllegalCharacter)
                .then(|| input[offset.min(input.len())..].chars().next())
                .flatten();
            DeclineReason::LexError {
                kind: lex_error_code(kind),
                line,
                column,
                offset: utf16,
                character,
            }
        }
        FormatDecline::Empty => DeclineReason::Empty,
        FormatDecline::SafetyCheck => DeclineReason::SafetyCheck,
        FormatDecline::TooDeep {
            depth,
            limit,
            offset,
        } => {
            let (line, column, utf16) = position(input, offset);
            DeclineReason::TooDeep {
                depth,
                limit,
                line,
                column,
                offset: utf16,
            }
        }
        FormatDecline::TooLarge { bytes, limit } => DeclineReason::TooLarge { bytes, limit },
        FormatDecline::OutputTooLarge { bytes, limit } => {
            DeclineReason::OutputTooLarge { bytes, limit }
        }
        FormatDecline::Internal => DeclineReason::Internal,
    }
}

fn build_format_report<'a>(input: &str, report: &'a FormatReport) -> ReportPayload<'a> {
    let status = match (report.declined, report.output == input) {
        (Some(_), _) => "declined",
        (None, true) => "unchanged",
        (None, false) => "formatted",
    };
    // Input over the size limit is shown as plain text: its highlight list
    // alone would be tens of megabytes of JSON.
    let (tokens, changes) = match report.declined {
        Some(FormatDecline::TooLarge { .. }) => (Vec::new(), None),
        _ => {
            let out_tokens = script_tokens(&report.output, report.dialect);
            let hl = highlight_tokens(&report.output, &out_tokens);
            let ch = if status == "formatted" {
                let in_tokens = script_tokens(input, report.dialect);
                changes_from_tokens(&in_tokens, &out_tokens)
            } else {
                None
            };
            (hl, ch)
        }
    };
    ReportPayload {
        output: &report.output,
        status,
        reason: report.declined.map(|d| decline_reason(input, d)),
        dialect: dialect_id(report.dialect),
        lines: [line_count(input), line_count(&report.output)],
        changes,
        tokens,
    }
}

fn build_minify_report<'a>(input: &str, output: &'a str, dialect: Dialect) -> ReportPayload<'a> {
    let in_tokens = script_tokens(input, dialect);
    let lex_error = in_tokens.iter().find_map(|t| match t.kind {
        TokenKind::Error(kind) => Some(FormatDecline::LexError {
            kind,
            offset: t.span.start,
        }),
        _ => None,
    });
    let declined = lex_error.or_else(|| input.trim().is_empty().then_some(FormatDecline::Empty));
    let same = output == input;
    let status = match (declined, same) {
        (Some(_), _) => "declined",
        (None, true) => "unchanged",
        (None, false) => "formatted",
    };
    let tokens = if same {
        highlight_tokens(output, &in_tokens)
    } else {
        highlight(output, dialect)
    };
    ReportPayload {
        output,
        status,
        reason: declined.map(|d| decline_reason(input, d)),
        dialect: dialect_id(dialect),
        lines: [line_count(input), line_count(output)],
        changes: None,
        tokens,
    }
}

/// The page's view of a format run as a JSON string, serialized directly from
/// typed structs without constructing a `serde_json::Value` DOM.
pub fn format_report_json_string(input: &str, report: &FormatReport) -> String {
    serde_json::to_string(&build_format_report(input, report)).expect("format report serializes")
}

/// The page's view of a minify run as a JSON string, serialized directly from
/// typed structs without constructing a `serde_json::Value` DOM.
pub fn minify_report_json_string(input: &str, output: &str, dialect: Dialect) -> String {
    serde_json::to_string(&build_minify_report(input, output, dialect))
        .expect("minify report serializes")
}

/// The page's view of a format run:
/// `{ output, status: "formatted"|"unchanged"|"declined", reason?, dialect,
///    lines: [before, after], changes?, tokens }`.
pub fn format_report_json(input: &str, report: &FormatReport) -> Value {
    serde_json::to_value(build_format_report(input, report)).expect("format report serializes")
}

/// The page's view of a minify run, same shape as [`format_report_json`]
/// minus `changes` (minifying drops ordinary comments by design).
pub fn minify_report_json(input: &str, output: &str, dialect: Dialect) -> Value {
    serde_json::to_value(build_minify_report(input, output, dialect))
        .expect("minify report serializes")
}
