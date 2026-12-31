//! KQL productivity pack: the text side of four Kusto-tab time savers.
//!
//! - Grid → query: the one stage a result-cell action appends (literals
//!   written for the column's Kusto type) and where it goes.
//! - Error → fix: a failed run's Kusto error mapped onto the editor buffer.
//! - Time range chip: the statement under the caret, its recognized time
//!   filter, the datetime columns of its source table, and removing the
//!   filter.
//!
//! The language work (formatting, pipeline structure, literal escaping,
//! error parsing and fixes) lives in `sqlly_lang::kql` and
//! `sqlly_intel::kql`; this module only adapts it to buffers, result cells
//! and the schema the editor holds.

pub mod datatable;

use sqlly_core::CellValue;
use sqlly_intel::kql::{ErrorFix, KqlEdit, KqlSchema, KqlType, MappedKustoError};
use sqlly_lang::kql::format::{TimeRange, statement_time_range};
use sqlly_lang::kql::json_path::{Literal, quote_identifier, string_literal};
use sqlly_lang::kql::pipeline::{Statement, StatementKind, script_at};

// ---------------------------------------------------------------------------
// Grid → query
// ---------------------------------------------------------------------------

/// What a Kusto result-cell action appends to the query.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GridStage {
    FilterTo,
    Exclude,
    GroupBy,
    Distinct,
}

/// The cell as text, for types written from text (`None` for bytes).
fn cell_text(value: &CellValue) -> Option<String> {
    Some(match value {
        CellValue::Null => return None,
        CellValue::Bool(b) => b.to_string(),
        CellValue::I64(n) => n.to_string(),
        CellValue::F64(f) => f.to_string(),
        CellValue::String(s) => s.clone(),
        CellValue::Bytes(_) => return None,
    })
}

/// A whole `f64` that fits a Kusto `long`, as that integer. `None` for a
/// fraction, a non-finite value, or one out of range (1e300 would print as
/// a 301-digit number the service rejects).
fn whole_i64(f: f64) -> Option<i64> {
    // `i64::MAX as f64` rounds up to 2^63, which does not fit.
    let fits = f.is_finite() && f.fract() == 0.0 && f >= -(2f64.powi(63)) && f < 2f64.powi(63);
    fits.then_some(f as i64)
}

/// The longest literal a grid action writes into the query, in bytes. A
/// longer cell (a multi-megabyte payload or stack trace) would push the
/// query past the service's size limit; the action is refused instead.
pub const MAX_GRID_LITERAL_BYTES: usize = 64 * 1024;

/// Why a grid action wrote no stage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GridStageRefusal {
    /// The cell's value is longer than [`MAX_GRID_LITERAL_BYTES`].
    TooLong,
    /// The value has no literal of the column's type (bytes, text in a
    /// number column).
    NoLiteral,
    /// The rows make a longer `datatable` than a query should carry.
    DatatableTooLong,
    /// A column of the rows holds bytes, which KQL has no literal for.
    DatatableBytes,
}

fn plain(text: &str, allowed: impl Fn(char) -> bool) -> bool {
    !text.is_empty() && text.chars().all(allowed)
}

/// A KQL literal for a non-null cell of a column of Kusto type `kusto_type`
/// (`string`, `long`, `datetime`, …). `None` when the value cannot be
/// written as a literal of that type (bytes, a non-number in a number
/// column). `dynamic` cells are compared as text: see [`grid_stage`].
pub fn cell_literal(kusto_type: &str, value: &CellValue) -> Option<String> {
    if matches!(value, CellValue::Null | CellValue::Bytes(_)) {
        return None;
    }
    let text = cell_text(value)?;
    if text.len() > MAX_GRID_LITERAL_BYTES {
        return None;
    }
    let literal = match KqlType::parse(kusto_type) {
        KqlType::String | KqlType::Dynamic => string_literal(&text),
        KqlType::Long | KqlType::Int => match value {
            CellValue::I64(n) => Literal::Long(*n).to_kql(),
            CellValue::Bool(b) => i64::from(*b).to_string(),
            CellValue::F64(f) => whole_i64(*f)?.to_string(),
            _ => text.trim().parse::<i64>().ok()?.to_string(),
        },
        KqlType::Real => match value {
            CellValue::F64(f) => Literal::Real(*f).to_kql(),
            CellValue::I64(n) => Literal::Real(*n as f64).to_kql(),
            _ => Literal::Real(text.trim().parse::<f64>().ok()?).to_kql(),
        },
        KqlType::Decimal => {
            let t = text.trim();
            // Digits, a sign and a point only: `f64` also parses `inf`,
            // `NaN` and `1e5`, none of which `decimal()` takes.
            if !plain(t, |c| c.is_ascii_digit() || matches!(c, '.' | '-' | '+'))
                || !t.chars().any(|c| c.is_ascii_digit())
                || t.parse::<f64>().is_err()
            {
                return None;
            }
            format!("decimal({t})")
        }
        KqlType::Bool => match value {
            CellValue::Bool(b) => b.to_string(),
            CellValue::I64(n) => (*n != 0).to_string(),
            _ => match text.trim().to_ascii_lowercase().as_str() {
                "true" | "1" => "true".into(),
                "false" | "0" => "false".into(),
                _ => return None,
            },
        },
        KqlType::DateTime => Literal::DateTime(text.trim().to_string()).to_kql(),
        KqlType::TimeSpan => {
            let t = text.trim();
            if plain(t, |c| c.is_ascii_digit() || matches!(c, '.' | ':' | '-')) {
                format!("timespan({t})")
            } else {
                format!("totimespan({})", string_literal(t))
            }
        }
        KqlType::Guid => {
            let t = text.trim();
            if plain(t, |c| c.is_ascii_hexdigit() || c == '-') {
                format!("guid({t})")
            } else {
                format!("toguid({})", string_literal(t))
            }
        }
        KqlType::Unknown => match value {
            CellValue::I64(n) => n.to_string(),
            CellValue::F64(f) => Literal::Real(*f).to_kql(),
            CellValue::Bool(b) => b.to_string(),
            _ => string_literal(&text),
        },
    };
    Some(literal)
}

/// The stage text (without the leading `|`) for `action` on a cell of
/// `column`. Nulls filter with `isnull()` / `isnotnull()` (an empty string
/// column with `isempty()` / `isnotempty()`: Kusto strings are never null);
/// `dynamic` cells compare `tostring(col)` with the cell's text.
pub fn grid_stage(
    action: GridStage,
    column: &str,
    kusto_type: &str,
    value: &CellValue,
) -> Option<String> {
    let col = quote_identifier(column);
    let ty = KqlType::parse(kusto_type);
    match action {
        // The service groups by no dynamic column, and calls the count
        // `count_1` next to a column that is itself called `count_`.
        GridStage::GroupBy => {
            let count = if column == "count_" {
                "count_1"
            } else {
                "count_"
            };
            let key = match ty {
                KqlType::Dynamic => format!("{col} = tostring({col})"),
                _ => col.to_string(),
            };
            return Some(format!("summarize count() by {key} | sort by {count} desc"));
        }
        GridStage::Distinct if ty == KqlType::Dynamic => {
            return Some(format!("distinct {col} = tostring({col})"));
        }
        GridStage::Distinct => return Some(format!("distinct {col}")),
        GridStage::FilterTo | GridStage::Exclude => {}
    }
    let keep = action == GridStage::FilterTo;
    let empty_string = ty == KqlType::String
        && match value {
            CellValue::Null => true,
            CellValue::String(s) => s.is_empty(),
            _ => false,
        };
    if empty_string {
        let f = if keep { "isempty" } else { "isnotempty" };
        return Some(format!("where {f}({col})"));
    }
    if matches!(value, CellValue::Null) {
        let f = if keep { "isnull" } else { "isnotnull" };
        return Some(format!("where {f}({col})"));
    }
    // Nothing equals `real(nan)`, not even itself.
    if ty == KqlType::Real
        && cell_text(value).is_some_and(|t| t.trim().parse().is_ok_and(f64::is_nan))
    {
        return Some(if keep {
            format!("where isnan({col})")
        } else {
            format!("where not(isnan({col}))")
        });
    }
    let op = if keep { "==" } else { "!=" };
    if ty == KqlType::Dynamic {
        let text = cell_text(value).filter(|t| t.len() <= MAX_GRID_LITERAL_BYTES)?;
        return Some(format!(
            "where tostring({col}) {op} {}",
            string_literal(&text)
        ));
    }
    let literal = cell_literal(kusto_type, value)?;
    Some(format!("where {col} {op} {literal}"))
}

/// Why [`grid_stage`] returned `None` for a filtering action, for the status
/// bar: `None` when a stage can be built (or the action never needs a
/// literal).
pub fn grid_stage_refusal(
    action: GridStage,
    kusto_type: &str,
    value: &CellValue,
) -> Option<GridStageRefusal> {
    if matches!(action, GridStage::GroupBy | GridStage::Distinct) {
        return None;
    }
    if grid_stage(action, "c", kusto_type, value).is_some() {
        return None;
    }
    let too_long = cell_text(value).is_some_and(|t| t.len() > MAX_GRID_LITERAL_BYTES);
    Some(if too_long {
        GridStageRefusal::TooLong
    } else {
        GridStageRefusal::NoLiteral
    })
}

/// Filter to (or exclude) several selected values of one column at once:
/// `where State in ('A', 'B')`. A null among them (an empty string in a
/// string column) joins with `or isnull(col)` (`and isnotnull(col)` when
/// excluding), so the stage matches every selected cell. `None` unless the
/// action filters, every value has a literal, and the selection holds at
/// least two distinct values; the caller then falls back to the clicked
/// cell.
pub fn grid_stage_in(
    action: GridStage,
    column: &str,
    kusto_type: &str,
    values: &[CellValue],
) -> Option<String> {
    let keep = match action {
        GridStage::FilterTo => true,
        GridStage::Exclude => false,
        GridStage::GroupBy | GridStage::Distinct => return None,
    };
    let col = quote_identifier(column);
    let ty = KqlType::parse(kusto_type);
    let dynamic = ty == KqlType::Dynamic;
    let mut literals: Vec<String> = Vec::new();
    let mut total = 0usize;
    let mut has_null = false;
    for value in values {
        let null = matches!(value, CellValue::Null)
            || (ty == KqlType::String && matches!(value, CellValue::String(s) if s.is_empty()));
        if null {
            has_null = true;
            continue;
        }
        let literal = if dynamic {
            string_literal(&cell_text(value)?)
        } else {
            cell_literal(kusto_type, value)?
        };
        if !literals.contains(&literal) {
            total += literal.len();
            if total > MAX_GRID_LITERAL_BYTES {
                return None;
            }
            literals.push(literal);
        }
    }
    if literals.len() + usize::from(has_null) < 2 || literals.is_empty() {
        return None;
    }
    let target = if dynamic {
        format!("tostring({col})")
    } else {
        col.to_string()
    };
    let values = if literals.len() == 1 {
        let op = if keep { "==" } else { "!=" };
        format!("{target} {op} {}", literals[0])
    } else {
        let op = if keep { "in" } else { "!in" };
        format!("{target} {op} ({})", literals.join(", "))
    };
    if !has_null {
        return Some(format!("where {values}"));
    }
    let (null_test, joiner) = match (ty == KqlType::String, keep) {
        (true, true) => ("isempty", "or"),
        (true, false) => ("isnotempty", "and"),
        (false, true) => ("isnull", "or"),
        (false, false) => ("isnotnull", "and"),
    };
    Some(format!("where {values} {joiner} {null_test}({col})"))
}

/// A buffer after a stage was appended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppendedStage {
    pub text: String,
    /// Caret after the new stage.
    pub caret: usize,
    /// The statement's span in the new text.
    pub span: (usize, usize),
    /// The row-limiting operator (`take`, `top`, …) the stage went in front
    /// of, so it filters the table rather than the sampled rows.
    pub before_limit: Option<String>,
}

/// Operators that cut the rows down to a sample or a top-N. A filter added
/// after one of them only sees the sample.
fn limits_rows(operator: &str) -> bool {
    matches!(operator, "take" | "limit" | "top" | "sample")
}

/// How a query names a stored entity from another database or cluster:
/// `cluster('host').database('Db').Name`. `database` and `cluster` are given
/// only when they differ from where the query runs.
pub fn entity_reference(
    name: &str,
    kind: sqlly_intel::kql::KqlEntityKind,
    cluster: Option<&str>,
    database: Option<&str>,
) -> String {
    use sqlly_intel::kql::KqlEntityKind;
    let mut out = String::new();
    if let Some(database) = database {
        if let Some(cluster) = cluster {
            out.push_str(&format!(
                "cluster({}).",
                string_literal(cluster.trim_end_matches('/'))
            ));
        }
        out.push_str(&format!("database({}).", string_literal(database)));
    }
    match kind {
        KqlEntityKind::ExternalTable => {
            out.push_str(&format!("external_table({})", string_literal(name)));
        }
        KqlEntityKind::Function => out.push_str(&format!("{}()", quote_identifier(name))),
        KqlEntityKind::Table | KqlEntityKind::MaterializedView => {
            out.push_str(&quote_identifier(name));
        }
    }
    out
}

/// Appends `| stage` to the tabular statement containing `anchor` (else the
/// nearest one before it), on its own line when the statement spans lines.
/// Only the query around `anchor` counts, as Run takes it. `None` when that
/// has no tabular statement, or is T-SQL, which takes no stage.
pub fn append_stage(text: &str, anchor: usize, stage: &str) -> Option<AppendedStage> {
    let st = statement_at(text, anchor)?;
    // Go in front of a trailing run of `take` / `top` / … stages.
    let first_limit = st
        .stages
        .iter()
        .rev()
        .take_while(|s| s.index > 0 && limits_rows(&s.operator))
        .last();
    if let Some(limit) = first_limit {
        let multiline = text[st.start..limit.start].contains('\n');
        let insert = if multiline {
            let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
            format!("{stage}{eol}| ")
        } else {
            format!("{stage} | ")
        };
        let mut out = String::with_capacity(text.len() + insert.len());
        out.push_str(&text[..limit.start]);
        out.push_str(&insert);
        out.push_str(&text[limit.start..]);
        return Some(AppendedStage {
            text: out,
            caret: limit.start + stage.len(),
            span: (st.start, st.end + insert.len()),
            before_limit: Some(limit.operator.clone()),
        });
    }
    let multiline = st.text(text).contains('\n');
    let insert = if multiline {
        let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
        format!("{eol}| {stage}")
    } else {
        format!(" | {stage}")
    };
    let mut out = String::with_capacity(text.len() + insert.len());
    out.push_str(&text[..st.end]);
    out.push_str(&insert);
    out.push_str(&text[st.end..]);
    let caret = st.end + insert.len();
    Some(AppendedStage {
        text: out,
        caret,
        span: (st.start, caret),
        before_limit: None,
    })
}

// ---------------------------------------------------------------------------
// Error → fix
// ---------------------------------------------------------------------------

/// A Kusto run error mapped onto the editor buffer: the range and every
/// fix's edits are buffer offsets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BufferKustoError {
    pub start: usize,
    pub end: usize,
    pub message: String,
    pub fixes: Vec<ErrorFix>,
}

/// The status bar's headline for a failed Kusto run: a plain sentence when
/// the cluster could not resolve a name (the raw envelope leads with
/// `General_BadRequest: Request is invalid…` and the useful part was lost to
/// truncation), `None` to show the message as it came.
pub fn run_error_headline(message: &str) -> Option<String> {
    let raw = message
        .strip_prefix("Query execution error: ")
        .unwrap_or(message);
    match sqlly_intel::kql::parse_kusto_error(raw).kind {
        sqlly_intel::kql::KustoErrorKind::UnresolvedName { name, .. } => Some(
            crate::localization::format("kql_pack.error_fix.status_unresolved", &[("name", &name)])
                .to_string(),
        ),
        _ => None,
    }
}

/// The Messages tab's lead sentence for a failed Kusto run, shown above the
/// server's raw text (which stays below, unchanged): what went wrong in
/// plain words instead of the `General_BadRequest: Request is invalid…`
/// envelope. `None` when the message is not a recognizable Kusto error.
pub fn messages_error_headline(message: &str) -> Option<String> {
    use sqlly_intel::kql::KustoErrorKind;
    let raw = message
        .strip_prefix("Query execution error: ")
        .unwrap_or(message);
    let parsed = sqlly_intel::kql::parse_kusto_error(raw);
    match (&parsed.kind, &parsed.operator) {
        (KustoErrorKind::UnresolvedName { name, .. }, Some(operator)) => Some(
            crate::localization::format(
                "kql_pack.error_fix.messages_unresolved_in",
                &[("name", name.as_str()), ("operator", operator.as_str())],
            )
            .to_string(),
        ),
        (KustoErrorKind::UnresolvedName { name, .. }, None) => Some(
            crate::localization::format(
                "kql_pack.error_fix.messages_unresolved",
                &[("name", name.as_str())],
            )
            .to_string(),
        ),
        _ if parsed.code.is_some() && !parsed.message.trim().is_empty() => Some(
            crate::localization::format(
                "kql_pack.error_fix.messages_rejected",
                &[("message", parsed.message.trim().trim_end_matches('.'))],
            )
            .to_string(),
        ),
        _ => None,
    }
}

/// Maps a failed Kusto run onto the buffer. `run_text` is the text the run
/// took from the buffer at `region_start`; the driver sends it trimmed, so
/// positions the cluster reports count from its first non-blank character.
/// `None` when the error cannot be placed on the query.
pub fn map_run_error(
    run_text: &str,
    region_start: usize,
    message: &str,
    schema: &KqlSchema,
) -> Option<BufferKustoError> {
    // The parameter values ahead of the query are SQLLY's, not the buffer's.
    let (_, run_text) = sqlly_lang::kql::request::detach_parameters(run_text);
    let sent = run_text.trim();
    let lead = run_text.len() - run_text.trim_start().len();
    let base = region_start + lead;
    let MappedKustoError {
        error,
        range,
        fixes,
    } = sqlly_intel::kql::map_kusto_error(sent, message, schema);
    let (start, end) = range?;
    let shift = |edits: Vec<KqlEdit>| {
        edits
            .into_iter()
            .map(|e| KqlEdit {
                start: e.start + base,
                end: e.end + base,
                text: e.text,
            })
            .collect()
    };
    let fixes = fixes
        .into_iter()
        .map(|f| ErrorFix {
            kind: f.kind,
            edits: shift(f.edits),
            changes_semantics: f.changes_semantics,
        })
        .collect();
    let mut message = error.message.lines().next().unwrap_or_default().to_string();
    if let Some(code) = &error.code
        && !message.contains(code.as_str())
    {
        message = format!("{code} {message}");
    }
    Some(BufferKustoError {
        start: start + base,
        end: end + base,
        message,
        fixes,
    })
}

/// `text` with `edits` applied (any order) and the caret after the last
/// one; `None` when an edit is out of range.
pub fn apply_edits(text: &str, edits: &[KqlEdit]) -> Option<(String, usize)> {
    let mut sorted: Vec<&KqlEdit> = edits.iter().collect();
    sorted.sort_by_key(|e| std::cmp::Reverse(e.start));
    let mut out = text.to_string();
    let mut caret = None;
    for edit in sorted {
        if edit.start > edit.end
            || edit.end > out.len()
            || !out.is_char_boundary(edit.start)
            || !out.is_char_boundary(edit.end)
        {
            return None;
        }
        out.replace_range(edit.start..edit.end, &edit.text);
        caret.get_or_insert(edit.start + edit.text.len());
    }
    Some((out, caret.unwrap_or(0)))
}

// ---------------------------------------------------------------------------
// Time range chip
// ---------------------------------------------------------------------------

/// The tabular statement under `offset`, in the query Run would take there.
pub fn statement_at(text: &str, offset: usize) -> Option<Statement> {
    let offset = offset.min(text.len());
    let script = script_at(text, offset);
    let (_, st) = script.tabular_at(offset)?;
    (st.kind == StatementKind::Tabular && !st.stages.is_empty()).then(|| st.clone())
}

/// What the chip shows for the statement under the caret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChipState {
    /// Where the statement starts, which is what `detect_time_range` and
    /// `apply_time_range` find it by.
    pub statement: usize,
    /// The recognized filter: its column and range.
    pub filter: Option<(String, TimeRange)>,
    /// The source table's name when stage 0 is a plain table reference.
    pub table: Option<String>,
}

#[cfg(test)]
pub fn chip_state(text: &str, caret: usize) -> Option<ChipState> {
    chip_state_with(text, caret).map(|(state, _)| state)
}

/// [`chip_state`] plus the statement it read, so a caller that also needs
/// the stages does not parse the script again.
pub fn chip_state_with(text: &str, caret: usize) -> Option<(ChipState, Statement)> {
    let st = statement_at(text, caret)?;
    let source = st.stages[0].text(text).trim();
    let table = source_table(source);
    let state = ChipState {
        statement: st.start,
        filter: statement_time_range(text, &st),
        table,
    };
    Some((state, st))
}

/// The table name of a source stage that is a bare name (`StormEvents`,
/// `['my table']`), else `None`.
fn source_table(source: &str) -> Option<String> {
    if let Some(inner) = source
        .strip_prefix("['")
        .and_then(|s| s.strip_suffix("']"))
        .or_else(|| {
            source
                .strip_prefix("[\"")
                .and_then(|s| s.strip_suffix("\"]"))
        })
    {
        return Some(inner.to_string());
    }
    let ok = !source.is_empty()
        && source
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_');
    ok.then(|| source.to_string())
}

/// A time filter the chip does not recognize, in the stage right after the
/// source: its column and that stage's byte range. Only a stage that is ONE
/// comparison on the time column qualifies (`where StartTime >
/// datetime(2007-06-01)`), because a preset replaces the whole stage: with a
/// second predicate (`… and Level == 'Error'`) the preset adds its own stage
/// instead and the user's filter stays. With a schema the column must be one
/// of the table's datetime columns; without one the comparison's right-hand
/// side must be a time function (`datetime(`, `ago(`, `now(`).
pub fn other_time_filter(
    text: &str,
    statement: &Statement,
    datetime_columns: &[String],
) -> Option<(String, std::ops::Range<usize>)> {
    use sqlly_lang::kql::lexer::{TokenKind, lex};
    let stage = statement.stages.get(1)?;
    if !matches!(stage.operator.as_str(), "where" | "filter") {
        return None;
    }
    let body = stage.text(text);
    let tokens: Vec<_> = lex(body)
        .into_iter()
        .filter(|t| !t.kind.is_trivia())
        .collect();
    // `|`, the operator, then `column <comparison> …`.
    let at = tokens.iter().position(|t| {
        t.kind == TokenKind::Ident && t.text(body).eq_ignore_ascii_case(&stage.operator)
    })?;
    let rest = &tokens[at + 1..];
    let column = rest.first().filter(|t| t.kind == TokenKind::Ident)?;
    let comparison = rest.get(1)?;
    let between = comparison.kind == TokenKind::Ident
        && comparison.text(body).eq_ignore_ascii_case("between");
    let compares = between
        || (comparison.kind == TokenKind::Op
            && matches!(comparison.text(body), ">" | ">=" | "<" | "<=" | "=="));
    if !compares {
        return None;
    }
    // One predicate only: no `and` / `or` outside brackets.
    let mut depth = 0usize;
    for token in &rest[2..] {
        match token.kind {
            TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => depth += 1,
            TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => {
                depth = depth.saturating_sub(1)
            }
            TokenKind::Ident if depth == 0 => {
                let word = token.text(body);
                if word.eq_ignore_ascii_case("and") || word.eq_ignore_ascii_case("or") {
                    return None;
                }
            }
            TokenKind::Unknown => return None,
            _ => {}
        }
    }
    let name = column.text(body);
    let is_time = if datetime_columns.is_empty() {
        // `between (datetime(a) .. datetime(b))`: step into the bracket.
        let rhs = &rest[2 + usize::from(
            between && rest.get(2).is_some_and(|t| t.kind == TokenKind::LParen),
        )..];
        let call = rhs.first().is_some_and(|t| {
            t.kind == TokenKind::Ident
                && ["datetime", "ago", "now"]
                    .iter()
                    .any(|f| t.text(body).eq_ignore_ascii_case(f))
        });
        call && rhs.get(1).is_some_and(|t| t.kind == TokenKind::LParen)
    } else {
        datetime_columns.iter().any(|c| c == name)
    };
    is_time.then(|| (name.to_string(), stage.start..stage.end))
}

/// The datetime columns of `table` in the schema, in schema order.
pub fn datetime_columns(schema: &KqlSchema, table: Option<&str>) -> Vec<String> {
    table
        .and_then(|t| schema.table(t))
        .map(|t| {
            t.columns
                .iter()
                .filter(|c| c.ty == KqlType::DateTime)
                .map(|c| c.name.clone())
                .collect()
        })
        .unwrap_or_default()
}

/// The column a new filter goes on: the one the existing filter uses, else
/// the user's pick when the table has it (or the schema is unknown), else
/// the table's conventional time column (`TimeGenerated`, `Timestamp`, …,
/// else its first datetime column), else `Timestamp`.
pub fn default_time_column(schema: &KqlSchema, state: &ChipState, picked: Option<&str>) -> String {
    if let Some((column, _)) = &state.filter {
        return column.clone();
    }
    let table = state.table.as_deref().and_then(|t| schema.table(t));
    if let Some(picked) = picked
        && table.is_none_or(|t| t.column(picked).is_some())
    {
        return picked.to_string();
    }
    table
        .and_then(|t| t.time_column())
        .map(|c| c.name.clone())
        .unwrap_or_else(|| "Timestamp".to_string())
}

/// `text` without the recognized time filter of the statement at `offset`;
/// `None` when it has none (an unrecognized filter is never removed).
pub fn remove_time_range(text: &str, offset: usize) -> Option<String> {
    let st = statement_at(text, offset)?;
    statement_time_range(text, &st)?;
    let source = st.stages.first()?;
    let filter = st.stages.get(1)?;
    let mut out = String::with_capacity(text.len());
    out.push_str(&text[..source.end]);
    out.push_str(&text[filter.end..]);
    Some(out)
}

/// A custom-range bound typed by the user, as ISO-8601 UTC
/// (`2026-12-01T08:00:00Z`). Accepts a date alone (midnight), a date and
/// time with or without seconds, with `Z`, `+00:00` or no zone (read as
/// UTC). Any other offset is refused: the chip writes UTC.
#[cfg(test)]
pub fn parse_utc_bound(input: &str) -> Option<String> {
    parse_utc_instant(input).map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true))
}

/// [`parse_utc_bound`] as the instant itself, for ordering two bounds.
fn parse_utc_instant(input: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    use chrono::{NaiveDate, NaiveDateTime, TimeZone, Utc};
    let t = input.trim();
    if t.is_empty() {
        return None;
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(t) {
        if dt.offset().local_minus_utc() != 0 {
            return None;
        }
        return Some(dt.with_timezone(&Utc));
    }
    // One trailing `Z` at most (`…00ZZZ` is a typo, not UTC).
    let zoneless = t.strip_suffix('Z').unwrap_or(t);
    let naive = [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%dT%H:%M",
        "%Y-%m-%d %H:%M",
    ]
    .iter()
    .find_map(|f| NaiveDateTime::parse_from_str(zoneless, f).ok())
    .or_else(|| {
        NaiveDate::parse_from_str(t, "%Y-%m-%d")
            .ok()
            .and_then(|d| d.and_hms_opt(0, 0, 0))
    })?;
    Some(Utc.from_utc_datetime(&naive))
}

/// The bounds the Custom dialog opens with when the query has no custom
/// range yet: the last 24 hours up to `now`, in UTC, to the minute, so
/// Apply works at once and the two fields never look alike.
pub fn default_custom_bounds(now: chrono::DateTime<chrono::Utc>) -> (String, String) {
    let fmt = |t: chrono::DateTime<chrono::Utc>| t.format("%Y-%m-%dT%H:%MZ").to_string();
    (fmt(now - chrono::Duration::hours(24)), fmt(now))
}

/// The custom range from two typed bounds, or which bound is wrong.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CustomRangeError {
    From,
    To,
    Order,
}

/// The stage the custom range dialog will write on `column`, shown under its
/// fields while both bounds are valid: `| where StartTime between (…)`.
pub fn custom_range_preview(column: &str, from: &str, to: &str) -> Option<String> {
    let range = custom_range(from, to).ok()?;
    Some(format!("| {}", range.filter(column)))
}

pub fn custom_range(from: &str, to: &str) -> Result<TimeRange, CustomRangeError> {
    let from = parse_utc_instant(from).ok_or(CustomRangeError::From)?;
    let to = parse_utc_instant(to).ok_or(CustomRangeError::To)?;
    // The instants, not their text: `…00Z` and `…00.5Z` do not order
    // lexically (`.` sorts before `Z`).
    if from >= to {
        return Err(CustomRangeError::Order);
    }
    let text =
        |t: chrono::DateTime<chrono::Utc>| t.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true);
    Ok(TimeRange::Custom {
        from: text(from),
        to: text(to),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_intel::kql::{KqlColumn, KqlTable};
    use sqlly_lang::kql::format::apply_time_range;

    fn s(v: &str) -> CellValue {
        CellValue::String(v.to_string())
    }

    #[test]
    fn a_reference_quotes_names_and_says_where_the_entity_lives() {
        use sqlly_intel::kql::KqlEntityKind;
        assert_eq!(
            entity_reference("T'] | x", KqlEntityKind::Table, None, None),
            "['T\\'] | x']"
        );
        assert_eq!(
            entity_reference(
                "F",
                KqlEntityKind::Function,
                Some("https://help.kusto.windows.net/"),
                Some("Samples"),
            ),
            "cluster('https://help.kusto.windows.net').database('Samples').F()"
        );
        assert_eq!(
            entity_reference("Ext", KqlEntityKind::ExternalTable, None, Some("Db")),
            "database('Db').external_table('Ext')"
        );
    }

    #[test]
    fn the_custom_range_preview_shows_the_stage_it_will_write() {
        assert_eq!(
            custom_range_preview("StartTime", "2007-01-01", "2007-02-01").as_deref(),
            Some(
                "| where StartTime between (datetime(2007-01-01T00:00:00Z) .. datetime(2007-02-01T00:00:00Z))"
            )
        );
        assert_eq!(
            custom_range_preview("StartTime", "nope", "2007-02-01"),
            None
        );
        assert_eq!(
            custom_range_preview("StartTime", "2007-02-01", "2007-01-01"),
            None
        );
    }

    #[test]
    fn the_custom_range_dialog_opens_on_the_last_24_hours() {
        use chrono::TimeZone;
        let now = chrono::Utc
            .with_ymd_and_hms(2026, 12, 9, 14, 5, 30)
            .unwrap();
        let (from, to) = default_custom_bounds(now);
        assert_eq!(from, "2026-12-08T14:05Z");
        assert_eq!(to, "2026-12-09T14:05Z");
        assert!(custom_range(&from, &to).is_ok());
    }
    #[test]
    fn a_run_error_headline_names_the_unresolved_name() {
        let raw = "Query execution error: General_BadRequest: Request is invalid and cannot be processed: Semantic error: SEM0100: 'where' operator: Failed to resolve scalar expression named 'Sate'";
        let headline = run_error_headline(raw).expect("headline");
        assert!(headline.contains("'Sate'"), "{headline}");
        assert!(!headline.contains("General_BadRequest"));
        assert_eq!(run_error_headline("Query execution error: timeout"), None);
        // The Messages tab leads with a plain sentence naming the name and,
        // when the server says, the operator; the raw text stays below it.
        let lead = messages_error_headline(raw).expect("messages headline");
        assert!(lead.contains("'Sate'"), "{lead}");
        assert!(!lead.contains("General_BadRequest"), "{lead}");
        assert_eq!(
            messages_error_headline("Query execution error: timeout"),
            None
        );
    }
    #[test]
    fn literals_follow_the_kusto_type() {
        assert_eq!(cell_literal("string", &s("it's")).unwrap(), r"'it\'s'");
        assert_eq!(cell_literal("long", &CellValue::I64(42)).unwrap(), "42");
        assert_eq!(cell_literal("int", &s("7")).unwrap(), "7");
        assert_eq!(cell_literal("long", &s("x")), None);
        assert_eq!(cell_literal("real", &CellValue::F64(1.5)).unwrap(), "1.5");
        assert_eq!(cell_literal("real", &CellValue::I64(2)).unwrap(), "2.0");
        assert_eq!(
            cell_literal("decimal", &s("3.25")).unwrap(),
            "decimal(3.25)"
        );
        assert_eq!(
            cell_literal("bool", &CellValue::Bool(true)).unwrap(),
            "true"
        );
        assert_eq!(cell_literal("bool", &s("False")).unwrap(), "false");
        assert_eq!(
            cell_literal("datetime", &s("2026-12-07T10:00:00Z")).unwrap(),
            "datetime(2026-12-07T10:00:00Z)"
        );
        assert_eq!(
            cell_literal("timespan", &s("01:30:00")).unwrap(),
            "timespan(01:30:00)"
        );
        assert_eq!(
            cell_literal("guid", &s("0a1b2c3d-0000-4000-8000-000000000001")).unwrap(),
            "guid(0a1b2c3d-0000-4000-8000-000000000001)"
        );
        assert_eq!(cell_literal("guid", &s("x'y")).unwrap(), r"toguid('x\'y')");
        assert_eq!(cell_literal("string", &CellValue::Null), None);
        assert_eq!(cell_literal("string", &CellValue::Bytes(vec![1])), None);
    }

    #[test]
    fn stages_for_each_action() {
        let v = s("Error");
        assert_eq!(
            grid_stage(GridStage::FilterTo, "Level", "string", &v).unwrap(),
            "where Level == 'Error'"
        );
        assert_eq!(
            grid_stage(GridStage::Exclude, "Level", "string", &v).unwrap(),
            "where Level != 'Error'"
        );
        assert_eq!(
            grid_stage(GridStage::GroupBy, "my col", "string", &v).unwrap(),
            "summarize count() by ['my col'] | sort by count_ desc"
        );
        for (action, column, kind, stage) in [
            (
                GridStage::GroupBy,
                "Props",
                "dynamic",
                "summarize count() by Props = tostring(Props) | sort by count_ desc",
            ),
            (
                GridStage::GroupBy,
                "count_",
                "long",
                "summarize count() by count_ | sort by count_1 desc",
            ),
            (
                GridStage::Distinct,
                "Props",
                "dynamic",
                "distinct Props = tostring(Props)",
            ),
        ] {
            assert_eq!(grid_stage(action, column, kind, &v).unwrap(), stage);
        }
        // How the driver hands over a cell that is not a number.
        let nan = s("NaN");
        assert_eq!(
            grid_stage(GridStage::FilterTo, "r", "real", &nan).unwrap(),
            "where isnan(r)"
        );
        assert_eq!(
            grid_stage(GridStage::Exclude, "r", "real", &nan).unwrap(),
            "where not(isnan(r))"
        );
        assert_eq!(
            grid_stage(GridStage::Distinct, "where", "string", &v).unwrap(),
            "distinct ['where']"
        );
        assert_eq!(
            grid_stage(GridStage::FilterTo, "Total", "long", &CellValue::Null).unwrap(),
            "where isnull(Total)"
        );
        assert_eq!(
            grid_stage(GridStage::Exclude, "Total", "long", &CellValue::Null).unwrap(),
            "where isnotnull(Total)"
        );
        assert_eq!(
            grid_stage(GridStage::FilterTo, "Name", "string", &s("")).unwrap(),
            "where isempty(Name)"
        );
        assert_eq!(
            grid_stage(GridStage::FilterTo, "Props", "dynamic", &s(r#"{"a":1}"#)).unwrap(),
            r#"where tostring(Props) == '{"a":1}'"#
        );
        assert_eq!(
            grid_stage(GridStage::Exclude, "Props", "dynamic", &CellValue::Null).unwrap(),
            "where isnotnull(Props)"
        );
        assert_eq!(
            grid_stage(
                GridStage::FilterTo,
                "Blob",
                "string",
                &CellValue::Bytes(vec![1])
            ),
            None
        );
    }

    #[test]
    fn several_selected_values_filter_with_in() {
        let v = |t: &str| CellValue::String(t.into());
        assert_eq!(
            grid_stage_in(
                GridStage::FilterTo,
                "State",
                "string",
                &[v("TEXAS"), v("IOWA"), v("TEXAS")]
            )
            .as_deref(),
            Some("where State in ('TEXAS', 'IOWA')")
        );
        assert_eq!(
            grid_stage_in(GridStage::Exclude, "State", "string", &[v("A"), v("B")]).as_deref(),
            Some("where State !in ('A', 'B')")
        );
        // One distinct value or a non-filter action: the caller uses the
        // clicked cell instead.
        assert_eq!(
            grid_stage_in(GridStage::FilterTo, "State", "string", &[v("A"), v("A")]),
            None
        );
        assert_eq!(
            grid_stage_in(GridStage::GroupBy, "State", "string", &[v("A"), v("B")]),
            None
        );
    }

    #[test]
    fn a_stage_goes_in_front_of_trailing_take_and_top() {
        let one = "T | take 10";
        let got = append_stage(one, 0, "where A == 1").unwrap();
        assert_eq!(got.text, "T | where A == 1 | take 10");
        assert_eq!(&got.text[..got.caret], "T | where A == 1");
        assert_eq!(got.span, (0, got.text.len()));
        assert_eq!(got.before_limit.as_deref(), Some("take"));

        let multi = "T\n| where B > 1\n| top 5 by C\n| take 3";
        let got = append_stage(multi, 0, "distinct A").unwrap();
        assert_eq!(
            got.text,
            "T\n| where B > 1\n| distinct A\n| top 5 by C\n| take 3"
        );
        assert_eq!(got.before_limit.as_deref(), Some("top"));

        // A bare source named like an operator is not a limit.
        let got = append_stage("take", 0, "distinct A").unwrap();
        assert_eq!(got.before_limit, None);
    }

    #[test]
    fn appends_to_the_statement_under_the_anchor() {
        let one = "T | where X > 1";
        let got = append_stage(one, 0, "where A == 1").unwrap();
        assert_eq!(got.text, "T | where X > 1 | where A == 1");
        assert_eq!(got.caret, got.text.len());
        assert_eq!(got.span, (0, got.text.len()));
        assert_eq!(got.before_limit, None);

        let two = "let x = 1;\nT\n| where B > x;\nU | count";
        let anchor = two.find("T\n").unwrap();
        let got = append_stage(two, anchor, "distinct B").unwrap();
        assert_eq!(
            got.text,
            "let x = 1;\nT\n| where B > x\n| distinct B;\nU | count"
        );
        let got = append_stage(two, two.len(), "distinct C").unwrap();
        assert_eq!(
            got.text,
            "let x = 1;\nT\n| where B > x;\nU | count | distinct C"
        );

        let crlf = "T\r\n| take 5";
        let got = append_stage(crlf, 0, "distinct A").unwrap();
        assert_eq!(got.text, "T\r\n| distinct A\r\n| take 5");
        assert_eq!(append_stage("let x = 1", 0, "distinct A"), None);
    }

    #[test]
    fn trailing_comment_stays_after_the_new_stage() {
        let text = "T | where X > 1 // recent";
        let got = append_stage(text, 0, "distinct A").unwrap();
        assert!(
            got.text.starts_with("T | where X > 1 | distinct A"),
            "{}",
            got.text
        );
    }

    fn storm() -> KqlSchema {
        KqlSchema::new(
            "db",
            vec![KqlTable::new(
                "StormEvents",
                vec![
                    KqlColumn::new("StartTime", KqlType::DateTime),
                    KqlColumn::new("State", KqlType::String),
                    KqlColumn::new("Ingested", KqlType::DateTime),
                ],
            )],
        )
    }

    #[test]
    fn run_errors_map_to_buffer_offsets_past_the_prepended_text() {
        let buffer = "// header\n\n  StormEvents | where Stat == 'TX'";
        let region = buffer.find("\n\n").unwrap();
        let run_text = &buffer[region..];
        let err =
            "Semantic error: 'where' operator: Failed to resolve scalar expression named 'Stat'";
        let mapped = map_run_error(run_text, region, err, &storm()).expect("mapped");
        assert_eq!(&buffer[mapped.start..mapped.end], "Stat");
        let fix = mapped
            .fixes
            .iter()
            .find(|f| f.edits.iter().any(|e| e.text == "State"))
            .expect("closest-name fix");
        let (fixed, _) = apply_edits(buffer, &fix.edits).unwrap();
        assert_eq!(fixed, "// header\n\n  StormEvents | where State == 'TX'");
    }

    #[test]
    fn unplaceable_errors_are_not_mapped() {
        assert_eq!(
            map_run_error("T | take 1", 0, "the cluster answered HTTP 500", &storm()),
            None
        );
    }

    #[test]
    fn chip_reads_the_statement_at_the_caret() {
        let text = "StormEvents\n| where StartTime > ago(1d)\n| take 5;\nOther | take 1";
        let st = chip_state(text, 0).unwrap();
        assert_eq!(st.table.as_deref(), Some("StormEvents"));
        assert_eq!(
            st.filter,
            Some(("StartTime".to_string(), TimeRange::Last24Hours))
        );
        let other = chip_state(text, text.len()).unwrap();
        assert_eq!(other.statement, text.find("Other").unwrap());
        assert_eq!(other.filter, None);
        assert_eq!(
            datetime_columns(&storm(), st.table.as_deref()),
            vec!["StartTime", "Ingested"]
        );
    }

    #[test]
    fn a_blank_line_ends_the_query_that_is_edited() {
        let text = "A | where ts > ago(1h)\n\nB\n| take 5\n\n--\nselect a from C";
        let b = text.find("B").unwrap();
        assert_eq!(
            append_stage(text, 0, "distinct x").unwrap().text,
            text.replace("ago(1h)", "ago(1h) | distinct x")
        );
        assert_eq!(
            append_stage(text, b, "distinct x").unwrap().text,
            text.replace("B\n|", "B\n| distinct x\n|")
        );
        // A KQL stage has no place in T-SQL.
        assert_eq!(append_stage(text, text.len(), "distinct x"), None);
        assert_eq!(chip_state(text, text.len()), None);
        let chip = chip_state(text, b).unwrap();
        assert_eq!(chip.table.as_deref(), Some("B"));
        assert_eq!(chip.filter, None);
        assert_eq!(
            remove_time_range(text, 0).unwrap(),
            text.replace(" | where ts > ago(1h)", "")
        );
    }

    #[test]
    fn default_column_prefers_filter_then_pick_then_schema() {
        let schema = storm();
        let mut st = chip_state("StormEvents | take 5", 0).unwrap();
        assert_eq!(default_time_column(&schema, &st, None), "StartTime");
        assert_eq!(
            default_time_column(&schema, &st, Some("Ingested")),
            "Ingested"
        );
        assert_eq!(default_time_column(&schema, &st, Some("Nope")), "StartTime");
        st.filter = Some(("Ingested".into(), TimeRange::LastHour));
        assert_eq!(
            default_time_column(&schema, &st, Some("StartTime")),
            "Ingested"
        );
        let unknown = chip_state("Logs | take 5", 0).unwrap();
        assert_eq!(default_time_column(&schema, &unknown, None), "Timestamp");
        assert_eq!(
            default_time_column(&schema, &unknown, Some("TimeGenerated")),
            "TimeGenerated"
        );
    }

    #[test]
    fn remove_drops_only_a_recognized_filter() {
        let text = "T\n| where Timestamp > ago(1h)\n| take 5";
        assert_eq!(remove_time_range(text, 0).unwrap(), "T\n| take 5");
        let applied = apply_time_range("T | take 5", 0, "Timestamp", TimeRange::Last7Days);
        assert_eq!(remove_time_range(&applied, 0).unwrap(), "T | take 5");
        assert_eq!(remove_time_range("T | where A > 1 | take 5", 0), None);
    }

    #[test]
    fn custom_bounds_are_iso_utc() {
        assert_eq!(
            parse_utc_bound("2026-12-01").unwrap(),
            "2026-12-01T00:00:00Z"
        );
        assert_eq!(
            parse_utc_bound("2026-12-01T08:30").unwrap(),
            "2026-12-01T08:30:00Z"
        );
        assert_eq!(
            parse_utc_bound("2026-12-01T08:30:15+00:00").unwrap(),
            "2026-12-01T08:30:15Z"
        );
        assert_eq!(parse_utc_bound("2026-12-01T08:30:15+02:00"), None);
        assert_eq!(parse_utc_bound("yesterday"), None);
        assert_eq!(
            custom_range("2026-12-01", "2026-12-02").unwrap(),
            TimeRange::Custom {
                from: "2026-12-01T00:00:00Z".into(),
                to: "2026-12-02T00:00:00Z".into()
            }
        );
        assert_eq!(custom_range("x", "2026-12-02"), Err(CustomRangeError::From));
        assert_eq!(custom_range("2026-12-01", ""), Err(CustomRangeError::To));
        assert_eq!(
            custom_range("2026-12-02", "2026-12-01"),
            Err(CustomRangeError::Order)
        );
    }

    /// Bounds are ordered as instants: a fraction of a second after a whole
    /// second sorts before it as text (`.` < `Z`).
    #[test]
    fn custom_bounds_order_by_instant_not_by_text() {
        assert!(custom_range("2024-01-01T00:00:00", "2024-01-01T00:00:00.5").is_ok());
        assert_eq!(
            custom_range("2024-01-01T00:00:00.5", "2024-01-01T00:00:00"),
            Err(CustomRangeError::Order)
        );
        // One `Z` is UTC; a run of them is a typo.
        assert!(parse_utc_bound("2024-01-01T00:00Z").is_some());
        assert_eq!(parse_utc_bound("2024-01-01T00:00ZZZ"), None);
    }

    /// Only a stage that is the time comparison alone is "the time filter"
    /// a preset replaces; anything ANDed with it would be deleted with it.
    #[test]
    fn only_a_lone_time_comparison_is_another_time_filter() {
        let other = |text: &str, columns: &[&str]| {
            let st = statement_at(text, 0).unwrap();
            let columns: Vec<String> = columns.iter().map(|c| c.to_string()).collect();
            other_time_filter(text, &st, &columns)
                .map(|(column, range)| (column, text[range].to_string()))
        };
        let lone = "T | where Timestamp > datetime(2024-01-01) | take 10";
        let (column, stage) = other(lone, &[]).expect("a lone time comparison");
        assert_eq!(column, "Timestamp");
        assert!(
            stage.contains("where Timestamp > datetime(2024-01-01)") && !stage.contains("take"),
            "{stage}"
        );
        assert_eq!(
            other(
                "T | where Timestamp between (datetime(2024-01-01) .. now()) | take 1",
                &[]
            )
            .map(|(c, _)| c)
            .as_deref(),
            Some("Timestamp")
        );
        // A second predicate: not replaceable.
        assert_eq!(
            other(
                "T | where Timestamp > datetime(2024-01-01) and Level == 'Error' | take 10",
                &["Timestamp"]
            ),
            None
        );
        assert_eq!(
            other("T | where Timestamp > ago(1d) or Level == 'Error'", &[]),
            None
        );
        // Without a schema the time function must be the comparison's
        // right-hand side: `Level` is not a time column because `ago(`
        // appears later in the stage.
        assert_eq!(
            other("T | where Level > 3 and Timestamp > ago(1h)", &[]),
            None
        );
        assert_eq!(other("T | where Level > 3", &[]), None);
        // `and` inside a call is not a second predicate.
        assert_eq!(
            other(
                "T | where Timestamp > iff(a and b, ago(1h), ago(2h))",
                &["Timestamp"]
            )
            .map(|(c, _)| c)
            .as_deref(),
            Some("Timestamp")
        );
        // With a schema the column must be one of its datetime columns.
        assert_eq!(other("T | where Level > 3", &["Timestamp"]), None);
    }

    /// Literals the service would reject are not written.
    #[test]
    fn out_of_range_and_non_finite_numbers_have_no_literal() {
        assert_eq!(cell_literal("long", &CellValue::F64(1e300)), None);
        assert_eq!(cell_literal("long", &CellValue::F64(f64::NAN)), None);
        assert_eq!(cell_literal("long", &CellValue::F64(2.5)), None);
        assert_eq!(cell_literal("long", &CellValue::F64(42.0)).unwrap(), "42");
        assert_eq!(
            cell_literal("long", &CellValue::F64(-9.0e18)).unwrap(),
            "-9000000000000000000"
        );
        for bad in ["inf", "NaN", "1e5", "-", "."] {
            assert_eq!(cell_literal("decimal", &s(bad)), None, "{bad}");
        }
        assert_eq!(
            cell_literal("decimal", &s("-3.25")).unwrap(),
            "decimal(-3.25)"
        );
    }

    /// A cell too long for a query has no literal, and the refusal says so.
    #[test]
    fn an_oversized_value_is_refused_not_spliced() {
        let huge = s(&"x".repeat(MAX_GRID_LITERAL_BYTES + 1));
        assert_eq!(cell_literal("string", &huge), None);
        assert_eq!(grid_stage(GridStage::FilterTo, "c", "string", &huge), None);
        assert_eq!(grid_stage(GridStage::FilterTo, "c", "dynamic", &huge), None);
        assert_eq!(
            grid_stage_refusal(GridStage::FilterTo, "string", &huge),
            Some(GridStageRefusal::TooLong)
        );
        assert_eq!(
            grid_stage_refusal(GridStage::Exclude, "long", &s("abc")),
            Some(GridStageRefusal::NoLiteral)
        );
        assert_eq!(
            grid_stage_refusal(GridStage::FilterTo, "string", &s("ok")),
            None
        );
        // Grouping needs only the column.
        assert_eq!(
            grid_stage_refusal(GridStage::GroupBy, "string", &huge),
            None
        );
    }

    /// A null among the selected cells is part of the filter, not a reason
    /// to fall back to the clicked cell alone.
    #[test]
    fn selected_nulls_join_the_in_filter() {
        let v = |t: &str| CellValue::String(t.to_string());
        assert_eq!(
            grid_stage_in(
                GridStage::FilterTo,
                "Code",
                "long",
                &[CellValue::I64(1), CellValue::Null, CellValue::I64(2)]
            )
            .as_deref(),
            Some("where Code in (1, 2) or isnull(Code)")
        );
        assert_eq!(
            grid_stage_in(
                GridStage::Exclude,
                "Code",
                "long",
                &[CellValue::I64(1), CellValue::Null]
            )
            .as_deref(),
            Some("where Code != 1 and isnotnull(Code)")
        );
        // A string column has no nulls: empty and null both read as empty.
        assert_eq!(
            grid_stage_in(
                GridStage::FilterTo,
                "State",
                "string",
                &[v("A"), v(""), CellValue::Null]
            )
            .as_deref(),
            Some("where State == 'A' or isempty(State)")
        );
        // All null: the single-cell stage already says it.
        assert_eq!(
            grid_stage_in(
                GridStage::FilterTo,
                "Code",
                "long",
                &[CellValue::Null, CellValue::Null]
            ),
            None
        );
    }
}
