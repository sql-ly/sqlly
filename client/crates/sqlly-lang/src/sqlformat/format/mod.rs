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

use crate::sqlformat::prefs::{IndentStyle, KeywordCase, SqlDialect, SqlFormattingPreferences};
use crate::sqllex::{
    CommentShape, IdentQuote, LexErrorKind, NumberShape, ParamStyle, StringShape, Token, TokenKind,
};
use crate::sqlmodel::{
    DatabaseType, Dialect, is_builtin_function, is_builtin_function_for_server,
    is_builtin_function_in_any_dialect, is_builtin_type, is_builtin_type_for_server,
    is_builtin_type_in_any_dialect,
};
pub use describe::{describe_decline, human_size, line_column};
use emit::Formatter;
pub use lex::{script_tokens, script_tokens_for};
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
    let (dialect, is_clickhouse, tokens) = resolve_dialect(input, prefs.dialect);
    let unchanged = |declined| FormatReport {
        output: input.to_string(),
        dialect,
        declined: Some(declined),
    };
    if let Some((kind, offset)) = first_lex_error(&tokens) {
        return unchanged(FormatDecline::LexError { kind, offset });
    }

    let surrounding_upper = if needs_surrounding_style(prefs) {
        surrounding_style_is_upper(&tokens)
    } else {
        true
    };
    let mut opts = Options::resolve(
        prefs,
        editor_indent,
        dialect,
        is_clickhouse,
        surrounding_upper,
    );
    opts.crlf = crlf_dominant(input);

    let items = collect_items(input, &tokens, dialect);
    if items.is_empty() {
        return unchanged(FormatDecline::Empty);
    }

    let out = match Formatter::new(input, &opts).with_limits(limits).run(items) {
        Ok(out) => out,
        Err(declined) => return unchanged(declined),
    };

    // Safety net: the output must contain the same SQL.
    let out_tokens = script_tokens_for(&out, opts.dialect, prefs.dialect == SqlDialect::Databricks);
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
    is_clickhouse: bool,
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
        is_clickhouse: bool,
        surrounding_upper: bool,
    ) -> Self {
        let (indent_style, indent_width) = match (p.use_editor_indentation, editor_indent) {
            (true, Some(e)) => (e.style, e.width.clamp(1, 16)),
            _ => (p.indent_style, p.indent_width()),
        };
        Self {
            p,
            dialect,
            is_clickhouse,
            indent_style,
            indent_width,
            surrounding_upper,
            crlf: false,
        }
    }

    /// Settings whose engine has no catalog of its own (BigQuery,
    /// Snowflake, Redshift, Databricks), or whose dialect is only a guess,
    /// check every dialect's built-in names.
    fn checks_every_catalog(&self) -> bool {
        !self.is_clickhouse
            && matches!(
                self.p.dialect,
                SqlDialect::AutoDetect
                    | SqlDialect::Bigquery
                    | SqlDialect::Snowflake
                    | SqlDialect::Redshift
                    | SqlDialect::Databricks
            )
    }

    /// Whether a call target spelled `name` is a built-in (system)
    /// function. Only those take the function casing; a user's function
    /// keeps the spelling it was written with.
    fn is_system_function(&self, name: &str) -> bool {
        if self.is_clickhouse {
            is_builtin_function_for_server(DatabaseType::ClickHouse, name)
        } else if casing::word_in_sorted(casing::GRAMMAR_CALL_WORDS, name) {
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
        if self.is_clickhouse {
            is_builtin_type_for_server(DatabaseType::ClickHouse, name)
        } else {
            casing::word_in_sorted(casing::TYPE_WORDS, name)
                || if self.checks_every_catalog() {
                    is_builtin_type_in_any_dialect(name)
                } else {
                    is_builtin_type(self.dialect, name)
                }
        }
    }

    fn indent_unit(&self) -> &'static str {
        match self.indent_style {
            IndentStyle::Tabs => "\t",
            IndentStyle::Spaces => &writer::SPACES_64[..(self.indent_width as usize).min(64)],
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
    if dialect != SqlDialect::AutoDetect {
        return fixed_dialect(dialect);
    }
    resolve_dialect(input, dialect).0
}

/// Sniff the user-facing [`SqlDialect`] for `input` using the same rules as
/// [`SqlDialect::AutoDetect`].
pub fn detect_sql_dialect(input: &str) -> SqlDialect {
    let (dialect, is_ch, _) = resolve_dialect(input, SqlDialect::AutoDetect);
    if is_ch {
        SqlDialect::ClickHouse
    } else {
        match dialect {
            Dialect::SqlServer => SqlDialect::Tsql,
            Dialect::Postgres => SqlDialect::Postgresql,
            Dialect::MySql => SqlDialect::Mysql,
            Dialect::Oracle => SqlDialect::Oracle,
            Dialect::Sqlite => SqlDialect::Sqlite,
        }
    }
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
fn resolve_dialect(input: &str, dialect: SqlDialect) -> (Dialect, bool, Vec<Token<'_>>) {
    if dialect != SqlDialect::AutoDetect {
        let d = fixed_dialect(dialect);
        return (
            d,
            dialect == SqlDialect::ClickHouse,
            script_tokens_for(input, d, dialect == SqlDialect::Databricks),
        );
    }
    let (sniffed, is_ch, probe) = detect_dialect(input);
    let tokens = probe.unwrap_or_else(|| script_tokens(input, sniffed));
    match first_lex_error(&tokens) {
        None
        | Some((
            LexErrorKind::UnterminatedQuotedIdent | LexErrorKind::UnterminatedBlockComment,
            _,
        )) => (sniffed, is_ch, tokens),
        Some(_) => FALLBACK_DIALECTS
            .into_iter()
            .filter(|&d| d != sniffed)
            .map(|d| (d, script_tokens(input, d)))
            .find(|(_, t)| first_lex_error(t).is_none())
            .map(|(d, t)| (d, d == Dialect::MySql && has_clickhouse_markers(&t), t))
            .unwrap_or((sniffed, is_ch, tokens)),
    }
}

/// Lexer dialect for every setting except `AutoDetect` (which needs the input).
fn fixed_dialect(dialect: SqlDialect) -> Dialect {
    match dialect {
        SqlDialect::AutoDetect
        | SqlDialect::Postgresql
        | SqlDialect::Snowflake
        | SqlDialect::Redshift => Dialect::Postgres,
        SqlDialect::Mysql
        | SqlDialect::Bigquery
        | SqlDialect::ClickHouse
        | SqlDialect::Databricks => Dialect::MySql,
        SqlDialect::Sqlite => Dialect::Sqlite,
        SqlDialect::Tsql => Dialect::SqlServer,
        SqlDialect::Oracle => Dialect::Oracle,
    }
}

/// Best-effort dialect sniffing for `SqlDialect::AutoDetect`. When the probe
/// lexer's dialect matches the detected dialect, the token vec is returned for
/// reuse by the main format pass.
fn detect_dialect<'a>(input: &'a str) -> (Dialect, bool, Option<Vec<Token<'a>>>) {
    let probe = script_tokens(input, Dialect::SqlServer);
    if has_clickhouse_markers(&probe) {
        return (Dialect::MySql, true, None);
    }
    if first_lex_error(&probe).is_some() {
        let mysql_probe = script_tokens(input, Dialect::MySql);
        if first_lex_error(&mysql_probe).is_none() && has_clickhouse_markers(&mysql_probe) {
            return (Dialect::MySql, true, Some(mysql_probe));
        }
    }
    // A Snowflake stage path is read with the PostgreSQL rules Snowflake
    // uses; read as T-SQL, `@stage/dir/file.csv` divides a variable.
    if has_stage_path(&probe) {
        return (Dialect::Postgres, false, None);
    }
    let mut prev_word: Option<&str> = None;
    let mut prev: Option<&Token<'_>> = None;
    let mut saw_go_word = false;
    for t in &probe {
        let before = prev.replace(t);
        match t.kind {
            // `arr[1]`, `a[1:2]`, `int[]`, `m['k']` written against a name: a
            // subscript or array type, not a T-SQL `[name]`.
            TokenKind::Ident(IdentQuote::Bracket) if is_subscript(before, t) => {}
            TokenKind::Ident(IdentQuote::Bracket) => {
                return (Dialect::SqlServer, false, Some(probe));
            }
            // A `[name` never closed: T-SQL's to refuse. Read as PostgreSQL
            // it would be an operator, and the name's spacing reflowed.
            TokenKind::Error(LexErrorKind::UnterminatedQuotedIdent)
                if t.text.starts_with('[') && !is_subscript(before, t) =>
            {
                return (Dialect::SqlServer, false, Some(probe));
            }
            // A bare `@` / `@@` is no T-SQL variable (Snowflake's `@~` user
            // stage, PostgreSQL's `@>` / `@@` operators).
            TokenKind::ParamMarker(ParamStyle::AtName)
                if !t.text.trim_start_matches('@').is_empty() =>
            {
                return (Dialect::SqlServer, false, Some(probe));
            }
            // `$100.50` / `$.5`: a T-SQL money literal. (`$5` alone reads
            // as a PostgreSQL parameter just as well.)
            TokenKind::Number(_) if t.text.starts_with('$') && t.text.contains('.') => {
                return (Dialect::SqlServer, false, Some(probe));
            }
            // sqlcmd `:setvar` / `:r` lines and `$(var)` references.
            TokenKind::Comment(CommentShape::ClientLine) => {
                return (Dialect::SqlServer, false, Some(probe));
            }
            TokenKind::StringLit(StringShape::Verbatim) if !t.text.starts_with('{') => {
                return (Dialect::SqlServer, false, Some(probe));
            }
            // A `#temp` / `##global` table where a table name goes. Read as
            // PostgreSQL the `#` is an operator and `CREATE TABLE #t` comes
            // back as `# t`, which no longer runs.
            TokenKind::Ident(IdentQuote::None)
                if t.text.starts_with('#')
                    && prev_word.is_some_and(|w| casing::word_in_sorted(TEMP_TABLE_LEADERS, w)) =>
            {
                return (Dialect::SqlServer, false, Some(probe));
            }
            TokenKind::Whitespace | TokenKind::Comment(_) => continue,
            // `dbo.Orders`: SQL Server's default schema.
            TokenKind::Dot if prev_word.is_some_and(|w| w.eq_ignore_ascii_case("dbo")) => {
                return (Dialect::SqlServer, false, Some(probe));
            }
            // `NVARCHAR(MAX)`, `SET NOCOUNT ON`, `UNIQUEIDENTIFIER`: words
            // only T-SQL spells. Read as PostgreSQL, `ALTER TABLE … add` and
            // a trigger's `after` are plain names and keep the typed case.
            _ if t.is_word() && casing::word_in_sorted(TSQL_ONLY_WORDS, t.text) => {
                return (Dialect::SqlServer, false, Some(probe));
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
                            && (w.eq_ignore_ascii_case("create")
                                || w.eq_ignore_ascii_case("alter")
                                || w.eq_ignore_ascii_case("drop"))
                    }
                }) =>
            {
                return (Dialect::SqlServer, false, Some(probe));
            }
            _ => {}
        }
        if !saw_go_word && tree::is_word(t, "go") {
            saw_go_word = true;
        }
        prev_word = t.is_word().then_some(t.text);
    }
    // `GO` on its own line is the T-SQL batch separator.
    if saw_go_word && has_go_batch_separator(&probe) {
        return (Dialect::SqlServer, false, Some(probe));
    }
    // Oracle `q'[it's]'` / `q'{a}'` alternative-quoting strings.
    if has_oracle_q_quote(&probe) {
        return (Dialect::Oracle, false, None);
    }
    // Only lex as MySQL if the raw input can contain backticks, `?` params,
    // or a line starting with `DELIMITER`.
    let maybe_mysql = input.contains('`')
        || (input.contains('?')
            && !input.contains("::")
            && !input.contains("?|")
            && !input.contains("?&"))
        || has_delimiter_line(input.as_bytes());
    if !maybe_mysql {
        return (Dialect::Postgres, false, None);
    }
    let probe = script_tokens(input, Dialect::MySql);
    if has_clickhouse_markers(&probe) {
        return (Dialect::MySql, true, Some(probe));
    }
    if probe
        .iter()
        .any(|t| matches!(t.kind, TokenKind::Ident(IdentQuote::Backtick)))
    {
        return (Dialect::MySql, false, Some(probe));
    }
    // A `DELIMITER //` client line: a MySQL routine script.
    let mut line_start = true;
    for t in &probe {
        match t.kind {
            TokenKind::Whitespace => line_start |= t.text.contains('\n'),
            _ if line_start && t.is_word() && t.text.eq_ignore_ascii_case("delimiter") => {
                return (Dialect::MySql, false, Some(probe));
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
        return (Dialect::MySql, false, Some(probe));
    }
    (Dialect::Postgres, false, None)
}

/// Fast single-pass check on raw input bytes for a line starting with
/// `delimiter` (ASCII case-insensitive) after optional horizontal whitespace.
fn has_delimiter_line(bytes: &[u8]) -> bool {
    let mut i = 0usize;
    loop {
        while i < bytes.len() && matches!(bytes[i], b' ' | b'\t' | b'\r' | b'\x0b' | b'\x0c') {
            i += 1;
        }
        if bytes.len().saturating_sub(i) >= 9
            && bytes[i..i + 9].eq_ignore_ascii_case(b"delimiter")
            && bytes
                .get(i + 9)
                .is_none_or(|&b| !b.is_ascii_alphanumeric() && b != b'_')
        {
            return true;
        }
        match bytes[i..].iter().position(|&b| b == b'\n') {
            Some(nl) => i += nl + 1,
            None => return false,
        }
    }
}

/// Single-pass zero-allocation check for a T-SQL `GO` batch-separator line
/// directly over `tokens`, matching `segment::go_separator_end`'s exact rules.
fn has_go_batch_separator(tokens: &[Token<'_>]) -> bool {
    let mut depth = 0usize;
    let mut prev_code: Option<&Token<'_>> = None;
    let mut first_sig = true;
    let mut newlines_before = 0u32;
    let mut i = 0usize;

    while i < tokens.len() {
        let t = &tokens[i];
        if t.kind == TokenKind::Whitespace {
            newlines_before += t.text.bytes().filter(|&b| b == b'\n').count() as u32;
            i += 1;
            continue;
        }
        if t.kind == TokenKind::Semicolon {
            depth = 0;
            prev_code = None;
            first_sig = false;
            newlines_before = 0;
            i += 1;
            continue;
        }
        if depth == 0 && (first_sig || newlines_before > 0) && tree::is_word(t, "go") {
            let mut k = i + 1;
            let mut saw_nl = false;
            let mut saw_count = false;
            let mut saw_comment = false;
            let mut alone = true;
            while k < tokens.len() {
                let n = &tokens[k];
                if n.kind == TokenKind::Whitespace {
                    if n.text.contains('\n') {
                        saw_nl = true;
                    }
                    k += 1;
                    continue;
                }
                if saw_nl {
                    break;
                }
                if !saw_count
                    && !saw_comment
                    && matches!(n.kind, TokenKind::Number(NumberShape::Integer))
                {
                    saw_count = true;
                    k += 1;
                    continue;
                }
                if matches!(n.kind, TokenKind::Comment(_)) {
                    saw_comment = true;
                    k += 1;
                    continue;
                }
                alone = false;
                break;
            }
            if alone {
                let prev_blocks = prev_code.is_some_and(|p| {
                    matches!(
                        p.kind,
                        TokenKind::Comma | TokenKind::Operator | TokenKind::Dot | TokenKind::LParen
                    ) || tree::word_text(p)
                        .is_some_and(|w| casing::word_in_sorted(segment::OPERAND_EXPECTED_AFTER, w))
                });
                if !prev_blocks {
                    let next_code = tokens[k..]
                        .iter()
                        .find(|n| !matches!(n.kind, TokenKind::Whitespace | TokenKind::Comment(_)));
                    let next_blocks = next_code.is_some_and(|n| match n.kind {
                        TokenKind::Comma | TokenKind::Dot | TokenKind::RParen => true,
                        TokenKind::Operator => !n.text.starts_with(':'),
                        _ => tree::word_text(n).is_some_and(|w| {
                            casing::word_in_sorted(segment::CONTINUATION_WORDS, w)
                        }),
                    });
                    if !next_blocks {
                        return true;
                    }
                }
            }
        }
        match t.kind {
            TokenKind::LParen => depth += 1,
            TokenKind::RParen => depth = depth.saturating_sub(1),
            _ => {}
        }
        if !matches!(t.kind, TokenKind::Comment(_)) {
            prev_code = Some(t);
        }
        first_sig = false;
        newlines_before = 0;
        i += 1;
    }
    false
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
    if p.is_word() && p.text.eq_ignore_ascii_case("array") {
        return true;
    }
    // `m['k']`, `arr[1]`, `a[1:2]`, `int[]` written directly against an
    // identifier or `)`. `FROM[Tbl]` (a keyword touching `[Tbl]`) stays T-SQL.
    if p.kind == TokenKind::RParen || matches!(p.kind, TokenKind::Ident(_)) {
        return true;
    }
    p.is_word()
        && t.text
            .get(1..t.text.len().saturating_sub(1))
            .unwrap_or("")
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b':' | b',' | b' ' | b'-'))
}

const CLICKHOUSE_ONLY_WORDS: &[&str] = &[
    "aggregatingmergetree",
    "arrayall",
    "arrayexists",
    "arrayfilter",
    "arrayfirst",
    "arrayjoin",
    "arraymap",
    "collapsingmergetree",
    "countif",
    "datetime64",
    "fixedstring",
    "jsonextract",
    "jsonextractstring",
    "lowcardinality",
    "mergetree",
    "prewhere",
    "replacingmergetree",
    "replicatedmergetree",
    "sharedmergetree",
    "simpleaggregatefunction",
    "sumif",
    "summingmergetree",
    "tostartofday",
    "tostartofhour",
    "tostartofinterval",
    "tostartofminute",
    "tostartofmonth",
    "uint128",
    "uint16",
    "uint256",
    "uint32",
    "uint64",
    "uint8",
    "uniqexact",
];

/// True when `tokens` carry an unambiguous ClickHouse clause, engine, type or
/// function (`PREWHERE`, `ARRAY JOIN`, `SETTINGS k = v`, `FINAL`, `MergeTree`,
/// `UInt64`, `LowCardinality`, `toStartOf*`, …).
fn has_clickhouse_markers(tokens: &[Token<'_>]) -> bool {
    let sig: Vec<&Token<'_>> = tokens.iter().filter(|t| !t.is_trivia()).collect();
    let mut seen_from_or_join = false;
    let mut depth = 0usize;
    for (idx, &t) in sig.iter().enumerate() {
        match t.kind {
            TokenKind::Semicolon => {
                seen_from_or_join = false;
                depth = 0;
                continue;
            }
            TokenKind::LParen => {
                depth += 1;
                continue;
            }
            TokenKind::RParen => {
                depth = depth.saturating_sub(1);
                continue;
            }
            _ => {}
        }
        let prev = idx.checked_sub(1).map(|j| sig[j]);
        let next = sig.get(idx + 1).copied();
        let next2 = sig.get(idx + 2).copied();
        let after_dot = prev.is_some_and(|p| p.kind == TokenKind::Dot);
        if depth == 0 && (tree::is_word(t, "from") || tree::is_word(t, "join")) {
            seen_from_or_join = true;
        }
        if matches!(
            t.kind,
            TokenKind::Ident(IdentQuote::None) | TokenKind::Keyword
        ) && !after_dot
        {
            let w = t.text;
            if casing::word_in_sorted(CLICKHOUSE_ONLY_WORDS, w) {
                return true;
            }
            if w.len() >= 9 && w[..9].eq_ignore_ascii_case("tostartof") {
                return true;
            }
            if w.len() >= 9 && w.as_bytes()[w.len() - 9..].eq_ignore_ascii_case(b"mergetree") {
                return true;
            }
            if matches!(
                w,
                "Int8" | "Int16" | "Int32" | "Int64" | "Float32" | "Float64"
            ) {
                return true;
            }
            if w.eq_ignore_ascii_case("nullable")
                && next.is_some_and(|n| n.kind == TokenKind::LParen)
            {
                return true;
            }
            // `ARRAY JOIN` / `LEFT ARRAY JOIN`
            if w.eq_ignore_ascii_case("array") && next.is_some_and(|n| tree::is_word(n, "join")) {
                return true;
            }
            // `FROM events FINAL`
            if w.eq_ignore_ascii_case("final")
                && seen_from_or_join
                && prev.is_some_and(|p| matches!(p.kind, TokenKind::Ident(_) | TokenKind::RParen))
                && next.is_none_or(|n| {
                    matches!(
                        n.kind,
                        TokenKind::Semicolon | TokenKind::RParen | TokenKind::Comma
                    ) || [
                        "where", "prewhere", "sample", "array", "join", "left", "right", "inner",
                        "full", "cross", "global", "any", "all", "asof", "on", "using", "group",
                        "order", "having", "limit", "offset", "settings", "format", "union",
                    ]
                    .iter()
                    .any(|kw| tree::is_word(n, kw))
                })
            {
                return true;
            }
            // `SETTINGS max_threads = 4`
            if w.eq_ignore_ascii_case("settings")
                && prev.is_some_and(|p| {
                    !matches!(
                        p.kind,
                        TokenKind::Comma | TokenKind::Dot | TokenKind::LParen
                    ) && !["select", "from", "join", "into", "update", "table", "view"]
                        .iter()
                        .any(|kw| tree::is_word(p, kw))
                })
                && next.is_some_and(|n| matches!(n.kind, TokenKind::Ident(IdentQuote::None)))
                && next2.is_some_and(|n| n.kind == TokenKind::Operator && n.text == "=")
            {
                return true;
            }
        }
    }
    false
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

/// Type and option names no other engine has. Sorted lowercase.
const TSQL_ONLY_WORDS: &[&str] = &[
    "datetime2",
    "datetimeoffset",
    "nocount",
    "nvarchar",
    "smalldatetime",
    "uniqueidentifier",
    "xact_abort",
];

/// Words a T-SQL `#temp` table name directly follows. Sorted lowercase.
const TEMP_TABLE_LEADERS: &[&str] = &[
    "apply", "delete", "exists", "from", "insert", "into", "join", "table", "update",
];

/// Whether any active casing option uses [`KeywordCase::MatchSurroundingStyle`].
fn needs_surrounding_style(prefs: &SqlFormattingPreferences) -> bool {
    if prefs.keyword_case == KeywordCase::MatchSurroundingStyle {
        return true;
    }
    let g = &prefs.keyword_group_casing;
    g.enabled
        && [
            g.data_types,
            g.functions,
            g.keywords,
            g.clauses,
            g.operators,
            g.joins,
            g.set_operations,
            g.dml,
            g.ddl,
            g.transaction,
        ]
        .contains(&KeywordCase::MatchSurroundingStyle)
}

/// Whether most of `input`'s line breaks are `\r\n`. Single pass over bytes.
///
/// Line endings: the formatter writes every line break it lays out in the
/// input's dominant style — `\r\n` when more than half of the input's line
/// breaks are `\r\n`, `\n` otherwise — so a Windows script stays a Windows
/// script. What is data keeps its own bytes: a line break inside a string
/// literal (or a quoted name) is part of the value and is never rewritten,
/// and a `formatter:off` region comes out byte for byte. Comment lines take
/// the dominant ending.
fn crlf_dominant(input: &str) -> bool {
    let mut breaks = 0usize;
    let mut crlf = 0usize;
    let mut prev = 0u8;
    for &b in input.as_bytes() {
        if b == b'\n' {
            breaks += 1;
            if prev == b'\r' {
                crlf += 1;
            }
        }
        prev = b;
    }
    crlf * 2 > breaks
}

fn surrounding_style_is_upper(tokens: &[Token<'_>]) -> bool {
    let mut upper = 0usize;
    let mut lower = 0usize;
    for t in tokens {
        if matches!(t.kind, TokenKind::Keyword) {
            if t.text.bytes().any(|b| b.is_ascii_lowercase()) {
                lower += 1;
            } else if t.text.bytes().any(|b| b.is_ascii_uppercase()) {
                upper += 1;
            }
        }
    }
    upper >= lower
}

#[cfg(test)]
mod sniff_tests {
    use super::*;

    #[test]
    fn sniff_sorted_tables_are_strictly_sorted_and_lowercase() {
        for table in [TSQL_ONLY_WORDS, TEMP_TABLE_LEADERS, CLICKHOUSE_ONLY_WORDS] {
            assert!(
                table.windows(2).all(|w| w[0] < w[1]),
                "table not strictly sorted: {:?}",
                table.windows(2).find(|w| w[0] >= w[1])
            );
            assert!(
                table.iter().all(|w| *w == w.to_ascii_lowercase()),
                "table contains non-lowercase entry"
            );
        }
    }

    #[test]
    fn has_delimiter_line_matches_case_insensitively() {
        assert!(has_delimiter_line(b"DELIMITER //\nCREATE PROCEDURE p()"));
        assert!(has_delimiter_line(b"SELECT 1;\n  delimiter $$\n"));
        assert!(!has_delimiter_line(b"SELECT delimiter FROM t"));
        assert!(!has_delimiter_line(b"SELECT 1\n  delimiters //"));
    }
}
