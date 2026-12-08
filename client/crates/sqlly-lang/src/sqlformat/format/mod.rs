//! SQL formatter engine.
//!
//! Consumes the full [`SqlFormattingPreferences`] surface (until now a pure
//! data model) and pretty-prints SQL on top of the `sqlly-sqllex`
//! full-fidelity token stream. Token-based and structure-aware rather than
//! AST-based: a lightweight paren tree plus clause segmentation is enough to
//! honor every layout option while remaining robust on SQL that no parser in
//! this workspace fully models (vendor DDL, hints, partial input).
//!
//! # Safety contract
//!
//! The formatter must never lose or corrupt SQL. Guarantees, in order:
//!
//! 1. Input that fails to lex cleanly (unterminated strings/comments/illegal
//!    chars) is returned unchanged — broken SQL is not reflowed.
//! 2. After formatting, the output is re-lexed and compared token-by-token
//!    against the input (modulo the transforms the active options permit:
//!    case changes, quote changes, parens inserted by
//!    `parenthesize_mixed_boolean_logic`, whitespace inside block comments
//!    when `format_inside_block_comments`). Any mismatch — a dropped comment,
//!    a mangled literal — makes [`format_sql`] return the input unchanged.
//! 3. Comments are never dropped; `-- formatter:off` / `-- formatter:on`
//!    regions (prefix configurable) pass through verbatim.
//! 4. Input it could not format quickly and safely — larger than
//!    [`MAX_INPUT_BYTES`], or nesting deeper than [`MAX_NESTING_DEPTH`] —
//!    is returned unchanged before the work starts (see [`limits`]), so a
//!    pathological script can neither hang the caller nor overflow its
//!    stack.
//!
//! Idempotency (`format(format(x)) == format(x)`) is asserted by tests across
//! a corpus × every preset.

mod casing;
mod describe;
mod emit;
#[cfg(test)]
mod guard_tests;
mod lex;
mod limits;
mod procedural;
#[cfg(test)]
mod procedural_tests;
#[cfg(test)]
mod robustness_tests;
#[cfg(test)]
mod script_tests;
mod segment;
#[cfg(test)]
mod tests;
mod tree;
mod verify;
mod writer;

use crate::sqlformat::prefs::{IndentStyle, SqlDialect, SqlFormattingPreferences};
use crate::sqllex::{
    CommentShape, IdentQuote, LexErrorKind, ParamStyle, StringShape, Token, TokenKind,
};
use crate::sqlmodel::{
    Dialect, is_builtin_function, is_builtin_function_in_any_dialect, is_builtin_type,
    is_builtin_type_in_any_dialect,
};
pub use describe::{describe_decline, human_size, line_column};
use emit::Formatter;
pub use lex::script_tokens;
pub use limits::{FormatLimits, MAX_INPUT_BYTES, MAX_NESTING_DEPTH, MAX_OUTPUT_BYTES};
use tree::collect_items;
use verify::tokens_equivalent;

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// The editor's own indentation settings, used when `use_editor_indentation`
/// is on. Callers without an editor at hand pass `None` and the formatter's
/// §18 settings apply.
#[derive(Debug, Clone, Copy)]
pub struct EditorIndent {
    pub style: IndentStyle,
    pub width: i32,
}

/// Format `input` under `prefs`. Infallible: on any safety-check failure,
/// limit, or (in release builds) unexpected panic the input comes back
/// unchanged. Debug builds let a panic through so tests see the safety
/// check's assertion.
pub fn format_sql(
    input: &str,
    prefs: &SqlFormattingPreferences,
    editor_indent: Option<EditorIndent>,
) -> String {
    if cfg!(debug_assertions) {
        format_sql_report(input, prefs, editor_indent).output
    } else {
        format_sql_report_catching(input, prefs, editor_indent).output
    }
}

/// Why [`format_sql`] handed its input back untouched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FormatDecline {
    /// The input does not lex cleanly (an unterminated string, quoted name
    /// or block comment, or a character the dialect does not allow), so it
    /// was not reflowed. `offset` is the byte offset where the bad token
    /// starts.
    LexError { kind: LexErrorKind, offset: usize },
    /// Empty or whitespace-only input: nothing to lay out.
    Empty,
    /// The formatted text did not re-lex to the same SQL (safety contract
    /// guarantee 2), so the input was kept.
    SafetyCheck,
    /// The SQL nests deeper than `limit` levels (parentheses, `CASE` and
    /// procedural blocks counted together; see [`MAX_NESTING_DEPTH`]).
    /// `depth` is how deep the offending statement goes and `offset` the
    /// byte offset of the token that went past the limit.
    TooDeep {
        depth: usize,
        limit: usize,
        offset: usize,
    },
    /// The input is `bytes` long, more than the `limit` the formatter takes
    /// (see [`MAX_INPUT_BYTES`]).
    TooLarge { bytes: usize, limit: usize },
    /// Laid out, the SQL would be `bytes` long, more than the `limit` the
    /// formatter produces (see [`MAX_OUTPUT_BYTES`]). Only deep nesting
    /// across a large script does this: every level indents its lines once
    /// more.
    OutputTooLarge { bytes: usize, limit: usize },
    /// The formatter failed unexpectedly (a panic caught by
    /// [`format_sql_report_catching`]). Always a formatter bug.
    Internal,
}

impl FormatDecline {
    /// Whether the decline comes from one of the formatter's
    /// [`FormatLimits`] (the SQL is fine, just too deep or too large) rather
    /// than from the SQL itself or a formatter bug.
    pub fn is_limit(&self) -> bool {
        matches!(
            self,
            Self::TooDeep { .. } | Self::TooLarge { .. } | Self::OutputTooLarge { .. }
        )
    }

    /// Whether the decline is a formatter bug the user could report.
    pub fn is_bug(&self) -> bool {
        matches!(self, Self::SafetyCheck | Self::Internal)
    }
}

/// [`format_sql`]'s result plus how it got there, for surfaces that explain
/// the outcome (the web formatter's status line).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormatReport {
    /// The formatted SQL, or the input unchanged when `declined` is set.
    pub output: String,
    /// The lexer dialect the input was read with (`AutoDetect` resolved).
    pub dialect: Dialect,
    /// Set when the formatter returned the input unchanged on purpose.
    /// `None` with `output == input` means the SQL was already formatted.
    pub declined: Option<FormatDecline>,
}

/// [`format_sql`], reporting why the input came back unchanged when it did.
pub fn format_sql_report(
    input: &str,
    prefs: &SqlFormattingPreferences,
    editor_indent: Option<EditorIndent>,
) -> FormatReport {
    format_sql_report_with_limits(input, prefs, editor_indent, FormatLimits::DEFAULT)
}

/// [`format_sql_report`] under explicit [`FormatLimits`] instead of the
/// defaults every formatting surface uses.
pub fn format_sql_report_with_limits(
    input: &str,
    prefs: &SqlFormattingPreferences,
    editor_indent: Option<EditorIndent>,
    limits: FormatLimits,
) -> FormatReport {
    // Before anything else, even dialect sniffing: every later step costs
    // time in proportion to the input.
    if input.len() > limits.max_bytes {
        return FormatReport {
            output: input.to_string(),
            dialect: fixed_dialect(prefs.dialect),
            declined: Some(FormatDecline::TooLarge {
                bytes: input.len(),
                limit: limits.max_bytes,
            }),
        };
    }
    let (dialect, tokens) = resolve_dialect(input, prefs.dialect);
    let unchanged = |declined| FormatReport {
        output: input.to_string(),
        dialect,
        declined: Some(declined),
    };
    if let Some((kind, offset)) = first_lex_error(&tokens) {
        return unchanged(FormatDecline::LexError { kind, offset });
    }

    let surrounding_upper = surrounding_style_is_upper(&tokens);
    let mut opts = Options::resolve(prefs, editor_indent, dialect, surrounding_upper);
    opts.crlf = crlf_dominant(input);

    let items = collect_items(input, &tokens, dialect);
    if items.is_empty() {
        return unchanged(FormatDecline::Empty);
    }

    let out = match Formatter::new(input, &opts).with_limits(limits).run(&items) {
        Ok(out) => out,
        Err(declined) => return unchanged(declined),
    };

    // Safety net: the output must contain the same SQL.
    let out_tokens = script_tokens(&out, opts.dialect);
    if tokens_equivalent(&tokens, &out_tokens, prefs) {
        FormatReport {
            output: out,
            dialect,
            declined: None,
        }
    } else {
        debug_assert!(
            false,
            "sql_formatter safety check failed; returning input unchanged.\ninput: {input:?}\noutput: {out:?}"
        );
        unchanged(FormatDecline::SafetyCheck)
    }
}

/// [`format_sql_report`] for interactive surfaces: a panic inside the
/// formatter (always a bug) becomes [`FormatDecline::Internal`] with the
/// input unchanged instead of taking the caller down with it.
///
/// Only catches where panics unwind: on `wasm32-unknown-unknown` a panic
/// aborts the module whatever the caller does, so there the guards in
/// [`FormatLimits`] are the protection.
pub fn format_sql_report_catching(
    input: &str,
    prefs: &SqlFormattingPreferences,
    editor_indent: Option<EditorIndent>,
) -> FormatReport {
    catch_format_panic(input, prefs, || {
        format_sql_report(input, prefs, editor_indent)
    })
}

/// Run `format`, turning a panic into an [`FormatDecline::Internal`] report
/// for `input`. Shared by callers that wrap more than the SQL formatter
/// (graph-aware formatting).
pub fn catch_format_panic(
    input: &str,
    prefs: &SqlFormattingPreferences,
    format: impl FnOnce() -> FormatReport,
) -> FormatReport {
    // The formatter holds no state across calls, so nothing it touched can
    // be seen half-updated after an unwind.
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(format)).unwrap_or_else(|_| {
        FormatReport {
            output: input.to_string(),
            dialect: lex_dialect_for_limits(input, prefs.dialect),
            declined: Some(FormatDecline::Internal),
        }
    })
}

/// The size and nesting checks of [`format_sql_report_with_limits`] alone,
/// for callers that do their own work on the SQL before handing it to the
/// formatter (graph-aware formatting) and must not start on input the
/// formatter would refuse. Nesting here counts parentheses and `CASE` over
/// the whole input; block indents are checked statement by statement while
/// formatting. `None` when the input is within the limits.
pub fn check_format_limits(
    input: &str,
    dialect: Dialect,
    limits: FormatLimits,
) -> Option<FormatDecline> {
    if input.len() > limits.max_bytes {
        return Some(FormatDecline::TooLarge {
            bytes: input.len(),
            limit: limits.max_bytes,
        });
    }
    // The same tokens the formatter lays out (see `script_tokens`).
    let tokens = script_tokens(input, dialect);
    let nesting = limits::measure_nesting(&tokens, 0, limits.max_depth);
    nesting.over_at.map(|offset| FormatDecline::TooDeep {
        depth: nesting.depth,
        limit: limits.max_depth,
        offset,
    })
}

/// The dialect a report for `input` names when the formatter could not run:
/// sniffed like a real run unless the input is too large to sniff cheaply.
fn lex_dialect_for_limits(input: &str, dialect: SqlDialect) -> Dialect {
    if input.len() > MAX_INPUT_BYTES {
        fixed_dialect(dialect)
    } else {
        lex_dialect_for(input, dialect)
    }
}

// ---------------------------------------------------------------------------
// Options
// ---------------------------------------------------------------------------

struct Options<'p> {
    p: &'p SqlFormattingPreferences,
    dialect: Dialect,
    indent_style: IndentStyle,
    indent_width: i32,
    /// Resolution of `KeywordCase::MatchSurroundingStyle`: true when the
    /// input's existing keywords are mostly uppercase.
    surrounding_upper: bool,
    /// Write `\r\n` line breaks: most of the input's line breaks are
    /// `\r\n` (see [`crlf_dominant`]).
    crlf: bool,
}

impl<'p> Options<'p> {
    fn resolve(
        p: &'p SqlFormattingPreferences,
        editor_indent: Option<EditorIndent>,
        dialect: Dialect,
        surrounding_upper: bool,
    ) -> Self {
        let (indent_style, indent_width) = match (p.use_editor_indentation, editor_indent) {
            (true, Some(e)) => (e.style, e.width.clamp(1, 16)),
            _ => (p.indent_style, p.indent_width()),
        };
        Self {
            p,
            dialect,
            indent_style,
            indent_width,
            surrounding_upper,
            crlf: false,
        }
    }

    /// Settings whose engine has no catalog of its own (BigQuery,
    /// Snowflake, Redshift), or whose dialect is only a guess, check every
    /// dialect's built-in names.
    fn checks_every_catalog(&self) -> bool {
        matches!(
            self.p.dialect,
            SqlDialect::AutoDetect
                | SqlDialect::Bigquery
                | SqlDialect::Snowflake
                | SqlDialect::Redshift
        )
    }

    /// Whether a call target spelled `name` is a built-in (system)
    /// function. Only those take the function casing; a user's function
    /// keeps the spelling it was written with.
    fn is_system_function(&self, name: &str) -> bool {
        if casing::word_in(casing::GRAMMAR_CALL_WORDS, name) {
            true
        } else if self.checks_every_catalog() {
            is_builtin_function_in_any_dialect(name)
        } else {
            is_builtin_function(self.dialect, name)
        }
    }

    /// Whether `name` in a type position is a built-in data type. A
    /// user-defined type (`OrderIdList`, `dbo.Money2`) keeps its spelling.
    fn is_system_type(&self, name: &str) -> bool {
        casing::word_in(casing::TYPE_WORDS, name)
            || if self.checks_every_catalog() {
                is_builtin_type_in_any_dialect(name)
            } else {
                is_builtin_type(self.dialect, name)
            }
    }

    fn indent_unit(&self) -> String {
        match self.indent_style {
            IndentStyle::Tabs => "\t".to_string(),
            IndentStyle::Spaces => " ".repeat(self.indent_width as usize),
        }
    }

    /// Visual width of one indent unit (tabs count as `indent_width`).
    fn indent_unit_width(&self) -> usize {
        self.indent_width as usize
    }

    fn max_line(&self) -> usize {
        let m = self.p.max_line_length();
        if m == 0 { usize::MAX } else { m as usize }
    }
}

/// The lexer dialect the formatter uses for `input` under the user-facing
/// `dialect` setting (`AutoDetect` sniffs the input). Lets callers that
/// minify rather than format (the web formatter) lex exactly as the formatter
/// would.
pub fn lex_dialect_for(input: &str, dialect: SqlDialect) -> Dialect {
    resolve_dialect(input, dialect).0
}

/// The first lexical error in `tokens`: its kind and byte offset.
fn first_lex_error(tokens: &[Token<'_>]) -> Option<(LexErrorKind, usize)> {
    tokens.iter().find_map(|t| match t.kind {
        TokenKind::Error(kind) => Some((kind, t.span.start)),
        _ => None,
    })
}

/// Where `AutoDetect` looks next when the sniffed dialect cannot read the
/// script, most permissive last.
const FALLBACK_DIALECTS: [Dialect; 5] = [
    Dialect::Postgres,
    Dialect::MySql,
    Dialect::SqlServer,
    Dialect::Oracle,
    Dialect::Sqlite,
];

/// The lexer dialect for `input` under the `dialect` setting, and the
/// script read with it. A fixed setting is used as is. `AutoDetect` sniffs
/// (see [`detect_dialect`]); when the sniffed dialect cannot read the
/// script (a backslash-escaped MySQL string sniffed as PostgreSQL, a
/// PostgreSQL `#>>` sniffed as T-SQL) it takes the first other dialect that
/// can, and keeps the sniffed one, with its error, when none can. An
/// unterminated quoted name or block comment is broken in every dialect, so
/// it is not retried: another dialect reading `[name` as an operator would
/// reflow text the author meant as one name.
fn resolve_dialect(input: &str, dialect: SqlDialect) -> (Dialect, Vec<Token<'_>>) {
    if dialect != SqlDialect::AutoDetect {
        let d = fixed_dialect(dialect);
        return (d, script_tokens(input, d));
    }
    let (sniffed, probe) = detect_dialect(input);
    let tokens = probe.unwrap_or_else(|| script_tokens(input, sniffed));
    match first_lex_error(&tokens) {
        None
        | Some((
            LexErrorKind::UnterminatedQuotedIdent | LexErrorKind::UnterminatedBlockComment,
            _,
        )) => (sniffed, tokens),
        Some(_) => FALLBACK_DIALECTS
            .into_iter()
            .filter(|&d| d != sniffed)
            .map(|d| (d, script_tokens(input, d)))
            .find(|(_, t)| first_lex_error(t).is_none())
            .unwrap_or((sniffed, tokens)),
    }
}

/// Lexer dialect for every setting except `AutoDetect` (which needs the input).
fn fixed_dialect(dialect: SqlDialect) -> Dialect {
    match dialect {
        SqlDialect::AutoDetect
        | SqlDialect::Postgresql
        | SqlDialect::Snowflake
        | SqlDialect::Redshift => Dialect::Postgres,
        SqlDialect::Mysql | SqlDialect::Bigquery => Dialect::MySql,
        SqlDialect::Sqlite => Dialect::Sqlite,
        SqlDialect::Tsql => Dialect::SqlServer,
        SqlDialect::Oracle => Dialect::Oracle,
    }
}

/// Best-effort dialect sniffing for `SqlDialect::AutoDetect`. When the probe
/// lexer's dialect matches the detected dialect, the token vec is returned for
/// reuse by the main format pass.
fn detect_dialect<'a>(input: &'a str) -> (Dialect, Option<Vec<Token<'a>>>) {
    let probe = script_tokens(input, Dialect::SqlServer);
    // A Snowflake stage path is read with the PostgreSQL rules Snowflake
    // uses; read as T-SQL, `@stage/dir/file.csv` divides a variable.
    if has_stage_path(&probe) {
        return (Dialect::Postgres, None);
    }
    let mut prev_word: Option<&str> = None;
    let mut prev: Option<&Token<'_>> = None;
    for t in &probe {
        let before = prev.replace(t);
        match t.kind {
            // `arr[1]`, `a[1:2]`, `int[]` written against a name: a
            // PostgreSQL subscript or array type, not a T-SQL `[name]`.
            TokenKind::Ident(IdentQuote::Bracket) if is_subscript(before, t) => {}
            TokenKind::Ident(IdentQuote::Bracket) => return (Dialect::SqlServer, Some(probe)),
            // A `[name` never closed: T-SQL's to refuse. Read as PostgreSQL
            // it would be an operator, and the name's spacing reflowed.
            TokenKind::Error(LexErrorKind::UnterminatedQuotedIdent)
                if t.text.starts_with('[') && !is_subscript(before, t) =>
            {
                return (Dialect::SqlServer, Some(probe));
            }
            // A bare `@` / `@@` is no T-SQL variable (Snowflake's `@~` user
            // stage, PostgreSQL's `@>` / `@@` operators).
            TokenKind::ParamMarker(ParamStyle::AtName)
                if !t.text.trim_start_matches('@').is_empty() =>
            {
                return (Dialect::SqlServer, Some(probe));
            }
            // `$100.50` / `$.5`: a T-SQL money literal. (`$5` alone reads
            // as a PostgreSQL parameter just as well.)
            TokenKind::Number(_) if t.text.starts_with('$') && t.text.contains('.') => {
                return (Dialect::SqlServer, Some(probe));
            }
            // sqlcmd `:setvar` / `:r` lines and `$(var)` references.
            TokenKind::Comment(CommentShape::ClientLine) => {
                return (Dialect::SqlServer, Some(probe));
            }
            TokenKind::StringLit(StringShape::Verbatim) if !t.text.starts_with('{') => {
                return (Dialect::SqlServer, Some(probe));
            }
            // A `#temp` / `##global` table where a table name goes. Read as
            // PostgreSQL the `#` is an operator and `CREATE TABLE #t` comes
            // back as `# t`, which no longer runs.
            TokenKind::Ident(IdentQuote::None)
                if t.text.starts_with('#')
                    && prev_word.is_some_and(|w| casing::word_in(TEMP_TABLE_LEADERS, w)) =>
            {
                return (Dialect::SqlServer, Some(probe));
            }
            TokenKind::Whitespace | TokenKind::Comment(_) => continue,
            // `dbo.Orders`: SQL Server's default schema.
            TokenKind::Dot if prev_word.is_some_and(|w| w.eq_ignore_ascii_case("dbo")) => {
                return (Dialect::SqlServer, Some(probe));
            }
            // `NVARCHAR(MAX)`, `SET NOCOUNT ON`, `UNIQUEIDENTIFIER`: words
            // only T-SQL spells. Read as PostgreSQL, `ALTER TABLE … add` and
            // a trigger's `after` are plain names and keep the typed case.
            _ if t.is_word() && casing::word_in(TSQL_ONLY_WORDS, t.text) => {
                return (Dialect::SqlServer, Some(probe));
            }
            // `AS BEGIN` / `ELSE BEGIN`: a T-SQL block (PostgreSQL bodies sit
            // in a dollar-quoted string, MySQL ones follow `)` or `DO`), and
            // `CREATE PROC`.
            _ if t.is_word()
                && prev_word.is_some_and(|w| {
                    if t.text.eq_ignore_ascii_case("begin") {
                        w.eq_ignore_ascii_case("as") || w.eq_ignore_ascii_case("else")
                    } else {
                        t.text.eq_ignore_ascii_case("proc")
                            && casing::word_in(&["create", "alter", "drop"], w)
                    }
                }) =>
            {
                return (Dialect::SqlServer, Some(probe));
            }
            _ => {}
        }
        prev_word = t.is_word().then_some(t.text);
    }
    // `GO` on its own line is the T-SQL batch separator.
    if segment::has_batch_separator(&collect_items(input, &probe, Dialect::SqlServer)) {
        return (Dialect::SqlServer, Some(probe));
    }
    // Oracle `q'[it's]'` / `q'{a}'` alternative-quoting strings.
    if has_oracle_q_quote(&probe) {
        return (Dialect::Oracle, None);
    }
    let probe = script_tokens(input, Dialect::MySql);
    if probe
        .iter()
        .any(|t| matches!(t.kind, TokenKind::Ident(IdentQuote::Backtick)))
    {
        return (Dialect::MySql, Some(probe));
    }
    // A `DELIMITER //` client line: a MySQL routine script.
    let mut line_start = true;
    for t in &probe {
        match t.kind {
            TokenKind::Whitespace => line_start |= t.text.contains('\n'),
            _ if line_start && t.is_word() && t.text.eq_ignore_ascii_case("delimiter") => {
                return (Dialect::MySql, Some(probe));
            }
            _ => line_start = false,
        }
    }
    // A `?` placeholder (`WHERE id=?`) would glue into a PostgreSQL operator
    // (`=?`), so it reads as MySQL unless the text also shows PostgreSQL
    // (`::` casts, the `?|` / `?&` jsonb operators).
    if probe
        .iter()
        .any(|t| matches!(t.kind, TokenKind::ParamMarker(ParamStyle::Question)))
        && !input.contains("::")
        && !input.contains("?|")
        && !input.contains("?&")
    {
        return (Dialect::MySql, Some(probe));
    }
    (Dialect::Postgres, None)
}

/// Whether bracket name `t`, read as T-SQL, is really a PostgreSQL
/// subscript, array type or array: written against the name or `)` before
/// it and holding only numbers (`arr[1]`, `a[1:2]`, `int[]`), or written
/// against `ARRAY`. PIVOT's `IN ([1], [2])` columns stand apart from what
/// precedes them.
fn is_subscript(before: Option<&Token<'_>>, t: &Token<'_>) -> bool {
    let Some(p) = before.filter(|p| p.span.end == t.span.start) else {
        return false;
    };
    // `ARRAY[1, 2]`, `ARRAY['a']`.
    (p.is_word() && p.text.eq_ignore_ascii_case("array"))
        || ((p.is_word() || p.kind == TokenKind::RParen)
            && t.text
                .get(1..t.text.len().saturating_sub(1))
                .unwrap_or("")
                .bytes()
                .all(|b| b.is_ascii_digit() || matches!(b, b':' | b',' | b' ' | b'-')))
}

/// A Snowflake stage reference in a script read as T-SQL: `@stage/dir`
/// (a variable with a `/` and a name written against it, the name not a
/// call), `@~` or `@%table`.
fn has_stage_path(tokens: &[Token<'_>]) -> bool {
    let touching = |a: &Token<'_>, b: &Token<'_>| a.span.end == b.span.start;
    (0..tokens.len().saturating_sub(2)).any(|i| {
        let (at, op, next) = (&tokens[i], &tokens[i + 1], &tokens[i + 2]);
        if at.kind != TokenKind::ParamMarker(ParamStyle::AtName)
            || op.kind != TokenKind::Operator
            || !touching(at, op)
        {
            return false;
        }
        if at.text == "@" {
            return op.text.starts_with(['~', '%']);
        }
        // `@total/count(*)` is T-SQL arithmetic.
        op.text == "/"
            && touching(op, next)
            && next.is_word()
            && tokens
                .get(i + 3)
                .is_none_or(|t| t.kind != TokenKind::LParen)
    })
}

/// A word `q` / `nq` written straight against a string whose first
/// character is a q-quote delimiter (`q'[…]'`, `q'{…}'`, `Nq'<…>'`).
fn has_oracle_q_quote(tokens: &[Token<'_>]) -> bool {
    tokens.windows(2).any(|w| {
        w[0].is_word()
            && (w[0].text.eq_ignore_ascii_case("q") || w[0].text.eq_ignore_ascii_case("nq"))
            && w[0].span.end == w[1].span.start
            && matches!(w[1].kind, TokenKind::StringLit(_) | TokenKind::Error(_))
            && w[1].text.starts_with('\'')
            && w[1]
                .text
                .as_bytes()
                .get(1)
                .is_some_and(|b| b"[{<(!#|/^~".contains(b))
    })
}

/// Type and option names no other engine has.
const TSQL_ONLY_WORDS: &[&str] = &[
    "nvarchar",
    "datetime2",
    "datetimeoffset",
    "smalldatetime",
    "uniqueidentifier",
    "nocount",
    "xact_abort",
];

/// Words a T-SQL `#temp` table name directly follows.
const TEMP_TABLE_LEADERS: &[&str] = &[
    "table", "into", "from", "join", "update", "exists", "apply", "insert", "delete",
];

/// Whether most of `input`'s line breaks are `\r\n`.
///
/// Line endings: the formatter writes every line break it lays out in the
/// input's dominant style — `\r\n` when more than half of the input's line
/// breaks are `\r\n`, `\n` otherwise — so a Windows script stays a Windows
/// script. What is data keeps its own bytes: a line break inside a string
/// literal (or a quoted name) is part of the value and is never rewritten,
/// and a `formatter:off` region comes out byte for byte. Comment lines take
/// the dominant ending.
fn crlf_dominant(input: &str) -> bool {
    let breaks = input.matches('\n').count();
    let crlf = input.matches("\r\n").count();
    crlf * 2 > breaks
}

fn surrounding_style_is_upper(tokens: &[Token<'_>]) -> bool {
    let mut upper = 0usize;
    let mut lower = 0usize;
    for t in tokens {
        if matches!(t.kind, TokenKind::Keyword) {
            if t.text.chars().any(|c| c.is_ascii_lowercase()) {
                lower += 1;
            } else if t.text.chars().any(|c| c.is_ascii_uppercase()) {
                upper += 1;
            }
        }
    }
    upper >= lower
}
