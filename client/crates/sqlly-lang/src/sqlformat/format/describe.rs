//! Plain-English explanations of [`FormatDecline`] for surfaces without a
//! translation catalog (the CLI, logs, tests). The desktop app and the web
//! formatter word the same facts in their own (translated) strings.

use super::FormatDecline;
use crate::sqllex::LexErrorKind;

/// 1-based line and column of byte `offset` in `text`, the column counted in
/// characters. An offset past the end (or inside a character) is clamped.
pub fn line_column(text: &str, offset: usize) -> (usize, usize) {
    let mut offset = offset.min(text.len());
    while !text.is_char_boundary(offset) {
        offset -= 1;
    }
    let before = &text[..offset];
    let line = before.matches('\n').count() + 1;
    let line_start = before.rfind('\n').map_or(0, |i| i + 1);
    (line, text[line_start..offset].chars().count() + 1)
}

/// `bytes` as a short size for people: `512 bytes`, `12.5 KB`, `20 MB`,
/// `1.2 GB` (binary units, one decimal).
pub fn human_size(bytes: usize) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let b = bytes as f64;
    let (value, unit) = if b >= GB {
        (b / GB, "GB")
    } else if b >= MB {
        (b / MB, "MB")
    } else if b >= KB {
        (b / KB, "KB")
    } else {
        return format!("{bytes} bytes");
    };
    let text = format!("{value:.1}");
    format!("{} {unit}", text.strip_suffix(".0").unwrap_or(&text))
}

/// What a lex error is, as the start of a sentence's object.
fn lex_problem(kind: LexErrorKind) -> &'static str {
    match kind {
        LexErrorKind::UnterminatedString => "a string literal that is never closed starts",
        LexErrorKind::UnterminatedQuotedIdent => "a quoted name that is never closed starts",
        LexErrorKind::UnterminatedBlockComment => "a /* comment that is never closed starts",
        LexErrorKind::IllegalCharacter => "there is a character this dialect does not allow",
    }
}

/// Why the formatter handed `input` back unchanged, in one or two plain
/// sentences, with the line and column where that applies.
pub fn describe_decline(input: &str, decline: &FormatDecline) -> String {
    match *decline {
        FormatDecline::LexError { kind, offset } => {
            let (line, column) = line_column(input, offset);
            format!(
                "Left as written: {} at line {line}, column {column}. Broken SQL is never reformatted.",
                lex_problem(kind)
            )
        }
        FormatDecline::Empty => "There is no SQL to format.".to_string(),
        FormatDecline::SafetyCheck => "Left as written: the formatter's safety check found its \
             result would not be the same SQL. That is a bug in the formatter; please report it \
             with the SQL that caused it."
            .to_string(),
        FormatDecline::TooDeep {
            depth,
            limit,
            offset,
        } => {
            let (line, column) = line_column(input, offset);
            format!(
                "Left as written: this SQL nests {depth} levels deep (parentheses, CASE and \
                 BEGIN/IF blocks) and goes past {limit} at line {line}, column {column}. The \
                 formatter stops at {limit} levels to stay fast and safe. Split the query, or \
                 format a smaller part of it."
            )
        }
        FormatDecline::TooLarge { bytes, limit } => format!(
            "Left as written: this SQL is {}, and the formatter takes at most {} at a time so \
             it stays fast. Format a part of it, for example one statement or a selection.",
            human_size(bytes),
            human_size(limit)
        ),
        FormatDecline::OutputTooLarge { bytes, limit } => format!(
            "Left as written: laid out, this SQL would come to {}, most of it indentation for \
             its deep nesting, and the formatter stops at {}. Format a part of it, or reduce \
             the nesting.",
            human_size(bytes),
            human_size(limit)
        ),
        FormatDecline::Internal => "Left as written: the formatter ran into an unexpected \
             problem. That is a bug in the formatter; please report it with the SQL that caused \
             it."
        .to_string(),
    }
}
