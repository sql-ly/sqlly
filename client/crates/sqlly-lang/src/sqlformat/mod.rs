//! # sqlly-sqlformat
//!
//! The token-based, dialect-aware SQL formatter and its preference types.
//! Extracted from the GPUI app so external-editor surfaces (the LSP's
//! `textDocument/formatting`) format identically to the in-app editor. The
//! formatter is infallible by contract: a re-lex safety net returns the input
//! unchanged whenever the output would not tokenize to the same SQL.

#![forbid(unsafe_code)]

mod format;
mod minify;
mod prefs;

pub use format::{
    EditorIndent, FormatDecline, FormatLimits, FormatReport, MAX_INPUT_BYTES, MAX_NESTING_DEPTH,
    MAX_OUTPUT_BYTES, catch_format_panic, check_format_limits, describe_decline,
    detect_sql_dialect, format_sql, format_sql_report, format_sql_report_catching,
    format_sql_report_with_limits, human_size, lex_dialect_for, line_column, script_tokens,
    script_tokens_for,
};
pub use minify::minify;
pub use prefs::*;
