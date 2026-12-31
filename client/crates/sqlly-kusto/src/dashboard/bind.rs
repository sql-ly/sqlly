//! Filter values as KQL. A value never enters the text of a query: it is
//! checked against its type, written as a literal of that type, and bound to
//! the variable with a `let` statement in front of the query. A text such as
//! `x'; .drop table T` stays one string.
//!
//! Syntax: <https://learn.microsoft.com/kusto/query/let-statement> and
//! <https://learn.microsoft.com/kusto/query/scalar-data-types/dynamic>.

use std::collections::{BTreeMap, HashSet};

use chrono::{DateTime, Duration, Months, NaiveDate, NaiveDateTime, SecondsFormat, Utc};
use sqlly_lang::kql::lexer::{Token, TokenKind, lex};

use super::{
    BaseQuery, Choice, Dashboard, DataSource, ParamKind, Parameter, Selection, SourceRef,
    TimeRange, TimeUnit, ValueType,
};
use crate::RawTable;
use crate::text::{entity, string_literal};

/// What a filter is set to.
#[derive(Clone, Debug, PartialEq)]
pub enum ParamValue {
    Range(TimeRange),
    Text(String),
    Selection(Selection),
    /// A data source's id.
    Source(String),
}

/// The values a list offers.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct OptionList {
    pub values: Vec<Choice>,
    /// Every value arrived. "All" cannot be spelled out from a cut list.
    pub complete: bool,
}

#[derive(Clone, Debug, PartialEq, thiserror::Error)]
pub enum BindError {
    #[error("no value chosen for {label}")]
    NoValue { label: String },
    /// The list the value comes from has not loaded.
    #[error("the values of {label} have not loaded")]
    NotLoaded { label: String },
    #[error("the list of {label} is cut short, so All would miss values")]
    CutList { label: String },
    #[error("{value} is not a {value_type:?} for {label}")]
    BadValue {
        label: String,
        value: String,
        value_type: ValueType,
    },
    #[error("a management command cannot use {name}")]
    Command { name: String },
    #[error("the base query {name} uses itself")]
    Cycle { name: String },
    #[error("no such data source")]
    NoSource,
}

/// A query ready to send.
#[derive(Clone, Debug, PartialEq)]
pub struct BoundQuery {
    pub text: String,
    /// The same query with a moving time range written as `ago()` and
    /// `now()`: equal between two refreshes of the same filters, and fit to
    /// run later on a schedule.
    pub key: String,
}

pub struct Binding<'a> {
    pub dashboard: &'a Dashboard,
    /// By parameter id; a parameter missing here has its default value.
    pub values: &'a BTreeMap<String, ParamValue>,
    /// By parameter id, for lists read from a query.
    pub options: &'a BTreeMap<String, OptionList>,
    /// One moment for every tile of a refresh.
    pub now: DateTime<Utc>,
}

impl<'a> Binding<'a> {
    pub fn value(&self, parameter: &Parameter) -> ParamValue {
        self.values
            .get(&parameter.id)
            .cloned()
            .unwrap_or_else(|| parameter.default_value())
    }

    pub fn bind(&self, query: &str) -> Result<BoundQuery, BindError> {
        let tokens = lex(query);
        let mut lets = Lets::default();
        self.collect(&names(query, &tokens), &mut lets, &mut Vec::new())?;
        if lets.text.is_empty() {
            return Ok(BoundQuery {
                text: query.to_string(),
                key: query.to_string(),
            });
        }
        if is_command(&tokens) {
            return Err(BindError::Command { name: lets.first });
        }
        let (head, body) = query.split_at(after_set_statements(query, &tokens));
        let joined = |lets: &str| {
            let gap = if head.is_empty() || head.ends_with('\n') {
                ""
            } else {
                "\n"
            };
            format!("{head}{gap}{lets}{}", body.trim_start())
        };
        Ok(BoundQuery {
            text: joined(&lets.text),
            key: joined(&lets.key),
        })
    }

    /// The parameters `query` depends on, through base queries too.
    pub fn used_by(&self, query: &str) -> Vec<&'a Parameter> {
        let mut found: Vec<&Parameter> = Vec::new();
        let mut seen: HashSet<&str> = HashSet::new();
        let mut texts = vec![query];
        while let Some(text) = texts.pop() {
            let used = names(text, &lex(text));
            for parameter in &self.dashboard.parameters {
                if parameter.variables().iter().any(|v| used.contains(*v))
                    && !found.iter().any(|p| p.id == parameter.id)
                {
                    found.push(parameter);
                }
            }
            for base in &self.dashboard.base_queries {
                if used.contains(base.variable.as_str()) && seen.insert(&base.id) {
                    texts.push(&base.query);
                }
            }
        }
        found
    }

    /// The data source a query runs on; `None` for the open connection.
    pub fn source(&self, source: &SourceRef) -> Result<Option<&'a DataSource>, BindError> {
        let id = match source {
            SourceRef::Connection => return Ok(None),
            SourceRef::Source { id } => id.clone(),
            SourceRef::Parameter { id } => {
                let parameter = self.dashboard.parameter(id).ok_or(BindError::NoSource)?;
                match self.value(parameter) {
                    ParamValue::Source(id) => id,
                    _ => return Err(BindError::NoSource),
                }
            }
        };
        self.dashboard
            .source(&id)
            .map(Some)
            .ok_or(BindError::NoSource)
    }

    fn collect(
        &self,
        used: &HashSet<String>,
        lets: &mut Lets,
        open: &mut Vec<String>,
    ) -> Result<(), BindError> {
        for parameter in &self.dashboard.parameters {
            for (position, variable) in parameter.variables().into_iter().enumerate() {
                if used.contains(variable) && lets.done.insert(variable.to_string()) {
                    let (value, key) = self.literal(parameter, position)?;
                    lets.push(variable, &value, &key);
                }
            }
        }
        for base in &self.dashboard.base_queries {
            if !used.contains(base.variable.as_str()) || lets.done.contains(&base.variable) {
                continue;
            }
            self.base(base, lets, open)?;
        }
        Ok(())
    }

    fn base(
        &self,
        base: &BaseQuery,
        lets: &mut Lets,
        open: &mut Vec<String>,
    ) -> Result<(), BindError> {
        if open.contains(&base.id) {
            return Err(BindError::Cycle {
                name: base.variable.clone(),
            });
        }
        open.push(base.id.clone());
        let tokens = lex(&base.query);
        if is_command(&tokens) {
            return Err(BindError::Command {
                name: base.variable.clone(),
            });
        }
        self.collect(&names(&base.query, &tokens), lets, open)?;
        open.pop();
        lets.done.insert(base.variable.clone());
        // A function body, so the base query may hold `let` statements of
        // its own. The line break keeps a closing comment off the brace.
        let end = tokens
            .iter()
            .rposition(|t| !t.kind.is_trivia() && t.kind != TokenKind::Semicolon)
            .map_or(0, |last| tokens[last].end);
        let body = format!("() {{\n{}\n}}", &base.query[..end]);
        lets.push(&base.variable, &body, &body);
        Ok(())
    }

    /// The literal for one variable of `parameter`, and its stable form.
    fn literal(
        &self,
        parameter: &Parameter,
        position: usize,
    ) -> Result<(String, String), BindError> {
        let label = || parameter.label.clone();
        let no_value = || BindError::NoValue { label: label() };
        let one = |value_type: ValueType, text: &str| {
            typed(value_type, text).ok_or_else(|| BindError::BadValue {
                label: label(),
                value: text.to_string(),
                value_type,
            })
        };
        let same = |text: String| (text.clone(), text);
        match (&parameter.kind, self.value(parameter)) {
            (ParamKind::TimeRange { .. }, ParamValue::Range(range)) => {
                let (start, end) = range.bounds(self.now).ok_or_else(no_value)?;
                let at = if position == 0 { start } else { end };
                let text = datetime_literal(at);
                let key = match range {
                    TimeRange::Last { .. } if position > 0 => "now()".to_string(),
                    TimeRange::Last { count, unit } => since(count, unit),
                    TimeRange::Fixed { .. } => text.clone(),
                };
                Ok((text, key))
            }
            (ParamKind::FreeText { value_type, .. }, ParamValue::Text(text)) => {
                if text.trim().is_empty() {
                    return Ok(same(null(*value_type)));
                }
                one(*value_type, &text).map(same)
            }
            (
                ParamKind::Select {
                    value_type,
                    multi,
                    all_is_null,
                    choices,
                    ..
                },
                ParamValue::Selection(selection),
            ) => {
                let listed = || -> Result<OptionList, BindError> {
                    match choices {
                        super::Choices::Fixed { values } => Ok(OptionList {
                            values: values.clone(),
                            complete: true,
                        }),
                        super::Choices::Query { .. } => self
                            .options
                            .get(&parameter.id)
                            .cloned()
                            .ok_or_else(|| BindError::NotLoaded { label: label() }),
                    }
                };
                let values = match selection {
                    Selection::None => return Err(no_value()),
                    Selection::Values(values) if values.is_empty() => return Err(no_value()),
                    Selection::Values(values) => values,
                    Selection::First => {
                        let list = listed()?;
                        vec![list.values.first().ok_or_else(no_value)?.value.clone()]
                    }
                    Selection::All if !*multi => return Ok(same(null(*value_type))),
                    Selection::All if *all_is_null => return Ok(same("dynamic(null)".into())),
                    Selection::All => {
                        let list = listed()?;
                        if !list.complete {
                            return Err(BindError::CutList { label: label() });
                        }
                        list.values.into_iter().map(|c| c.value).collect()
                    }
                };
                if !*multi {
                    return one(*value_type, &values[0]).map(same);
                }
                let items = values
                    .iter()
                    .map(|v| one(*value_type, v).map(|literal| in_array(*value_type, literal)))
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(same(format!("dynamic([{}])", items.join(", "))))
            }
            _ => Err(no_value()),
        }
    }
}

#[derive(Default)]
struct Lets {
    text: String,
    key: String,
    done: HashSet<String>,
    first: String,
}

impl Lets {
    fn push(&mut self, name: &str, value: &str, key: &str) {
        if self.first.is_empty() {
            self.first = name.to_string();
        }
        let quoted = if is_plain(name) {
            name.to_string()
        } else {
            entity(name)
        };
        self.text.push_str(&format!("let {quoted} = {value};\n"));
        self.key.push_str(&format!("let {quoted} = {key};\n"));
    }
}

impl TimeRange {
    /// `None` when the range is empty or outside the calendar.
    pub fn bounds(self, now: DateTime<Utc>) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
        let (start, end) = match self {
            Self::Last { count, unit } => {
                let back = |minutes: i64| {
                    Duration::try_minutes(minutes.checked_mul(i64::from(count))?)
                        .and_then(|d| now.checked_sub_signed(d))
                };
                let start = match unit {
                    TimeUnit::Minutes => back(1),
                    TimeUnit::Hours => back(60),
                    TimeUnit::Days => back(24 * 60),
                    TimeUnit::Weeks => back(7 * 24 * 60),
                    TimeUnit::Months => now.checked_sub_months(Months::new(count)),
                };
                (start?, now)
            }
            Self::Fixed { start_ms, end_ms } => (
                DateTime::from_timestamp_millis(start_ms)?,
                DateTime::from_timestamp_millis(end_ms)?,
            ),
        };
        (start < end).then_some((start, end))
    }
}

/// The start of a moving range, worked out by the service when it runs.
fn since(count: u32, unit: TimeUnit) -> String {
    let count = u64::from(count);
    match unit {
        TimeUnit::Minutes => format!("ago({count}m)"),
        TimeUnit::Hours => format!("ago({count}h)"),
        TimeUnit::Days => format!("ago({count}d)"),
        TimeUnit::Weeks => format!("ago({}d)", count * 7),
        TimeUnit::Months => format!("datetime_add('month', -{count}, now())"),
    }
}

/// Milliseconds, or all seven digits Kusto keeps when the value has them: a
/// value picked from a list must equal the one in the table.
fn datetime_literal(at: DateTime<Utc>) -> String {
    let ticks = at.timestamp_subsec_nanos() / 100;
    if ticks.is_multiple_of(10_000) {
        format!(
            "datetime({})",
            at.to_rfc3339_opts(SecondsFormat::Millis, true)
        )
    } else {
        format!("datetime({}.{ticks:07}Z)", at.format("%Y-%m-%dT%H:%M:%S"))
    }
}

/// A date, or a date and time, UTC unless it carries an offset.
pub fn parse_datetime(text: &str) -> Option<DateTime<Utc>> {
    let text = text.trim();
    if let Ok(at) = DateTime::parse_from_rfc3339(text) {
        return Some(at.with_timezone(&Utc));
    }
    for pattern in [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%dT%H:%M",
        "%Y-%m-%d %H:%M",
    ] {
        if let Ok(at) = NaiveDateTime::parse_from_str(text, pattern) {
            return Some(at.and_utc());
        }
    }
    NaiveDate::parse_from_str(text, "%Y-%m-%d")
        .ok()?
        .and_hms_opt(0, 0, 0)
        .map(|at| at.and_utc())
}

/// `text` as a literal of `value_type`, `None` when it is not one.
pub fn typed(value_type: ValueType, text: &str) -> Option<String> {
    let trimmed = text.trim();
    Some(match value_type {
        ValueType::String => string_literal(text),
        ValueType::Int => format!("int({})", trimmed.parse::<i32>().ok()?),
        ValueType::Long => format!("long({})", trimmed.parse::<i64>().ok()?),
        ValueType::Real => {
            let number = trimmed.parse::<f64>().ok().filter(|n| n.is_finite())?;
            format!("real({number:?})")
        }
        ValueType::Decimal => {
            let digits = trimmed.strip_prefix('-').unwrap_or(trimmed);
            let (whole, fraction) = digits.split_once('.').unwrap_or((digits, "0"));
            let all_digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
            if !all_digits(whole) || !all_digits(fraction) {
                return None;
            }
            // The service fails on a number with more digits than this.
            let significant = digits.replace('.', "");
            if significant.trim_start_matches('0').len() > 34 {
                return None;
            }
            format!("decimal({trimmed})")
        }
        ValueType::Bool => match trimmed.to_ascii_lowercase().as_str() {
            "true" | "1" => "true".to_string(),
            "false" | "0" => "false".to_string(),
            _ => return None,
        },
        ValueType::Datetime => datetime_literal(parse_datetime(trimmed)?),
    })
}

/// A scalar with no value, which `isempty()` finds true.
fn null(value_type: ValueType) -> String {
    match value_type {
        ValueType::String => "''".to_string(),
        other => format!("{}(null)", other.keyword()),
    }
}

/// A checked literal as an element of `dynamic([…])`: numbers are written
/// bare there, the rest as they are.
fn in_array(value_type: ValueType, literal: String) -> String {
    match value_type {
        ValueType::Int | ValueType::Long | ValueType::Real | ValueType::Decimal => literal
            .split_once('(')
            .and_then(|(_, rest)| rest.strip_suffix(')'))
            .map(str::to_string)
            .unwrap_or(literal),
        ValueType::String => {
            // Inside `dynamic` a string follows JSON's rules.
            serde_json::to_string(&unquote(&literal)).unwrap_or(literal)
        }
        ValueType::Bool | ValueType::Datetime => literal,
    }
}

/// The text a [`string_literal`] stands for.
fn unquote(literal: &str) -> String {
    let inner = literal
        .strip_prefix('\'')
        .and_then(|l| l.strip_suffix('\''))
        .unwrap_or(literal);
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some('t') => out.push('\t'),
            Some('u') => {
                let code: String = chars.by_ref().take(4).collect();
                out.extend(u32::from_str_radix(&code, 16).ok().and_then(char::from_u32));
            }
            Some(other) => out.push(other),
            None => {}
        }
    }
    out
}

fn is_plain(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes
        .next()
        .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// The names live KQL mentions, bare or as `['name']`, without the ones the
/// text defines itself with `let`. Strings and comments do not count.
fn names(text: &str, tokens: &[Token]) -> HashSet<String> {
    let live: Vec<&Token> = tokens.iter().filter(|t| !t.kind.is_trivia()).collect();
    let mut used = HashSet::new();
    let mut local = HashSet::new();
    for (i, token) in live.iter().enumerate() {
        let before = i.checked_sub(1).map(|p| live[p]);
        let name = match token.kind {
            TokenKind::Ident => token.text(text).to_string(),
            TokenKind::String if before.is_some_and(|t| t.kind == TokenKind::LBracket) => token
                .text(text)
                .trim_matches(|c| c == '\'' || c == '"')
                .to_string(),
            _ => continue,
        };
        let let_at = if token.kind == TokenKind::Ident {
            i.checked_sub(1)
        } else {
            i.checked_sub(2)
        };
        if let_at.is_some_and(|p| live[p].kind == TokenKind::Ident && live[p].text(text) == "let") {
            local.insert(name);
        } else {
            used.insert(name);
        }
    }
    used.retain(|name| !local.contains(name));
    used
}

/// Whether live KQL in `text` mentions `variable`.
pub fn uses_variable(text: &str, variable: &str) -> bool {
    names(text, &lex(text)).contains(variable)
}

fn is_command(tokens: &[Token]) -> bool {
    tokens
        .iter()
        .find(|t| !t.kind.is_trivia())
        .is_some_and(|t| t.kind == TokenKind::Dot)
}

/// Where the query starts after any leading `set …;` statements.
fn after_set_statements(text: &str, tokens: &[Token]) -> usize {
    let mut end = 0;
    let mut i = 0;
    loop {
        while tokens.get(i).is_some_and(|t| t.kind.is_trivia()) {
            i += 1;
        }
        let is_set = tokens
            .get(i)
            .is_some_and(|t| t.kind == TokenKind::Ident && t.text(text) == "set");
        if !is_set {
            return end;
        }
        let Some(close) = tokens[i..]
            .iter()
            .position(|t| t.kind == TokenKind::Semicolon)
        else {
            return end;
        };
        i += close + 1;
        end = tokens[i - 1].end;
    }
}

/// The list a value query returned. Rows without a value are left out, and
/// a value that repeats is offered once.
pub fn choices_from(
    table: &RawTable,
    value_column: Option<&str>,
    label_column: Option<&str>,
) -> Result<OptionList, String> {
    let find = |name: &str| table.column(&[name]).ok_or_else(|| name.to_string());
    let value_at = match value_column.filter(|c| !c.is_empty()) {
        Some(name) => find(name)?,
        None => 0,
    };
    let label_at = match label_column.filter(|c| !c.is_empty()) {
        Some(name) => Some(find(name)?),
        None => None,
    };
    let mut seen = HashSet::new();
    let mut values = Vec::new();
    for row in &table.rows {
        let Some(value) = row.get(value_at).and_then(cell_text) else {
            continue;
        };
        if seen.insert(value.clone()) {
            let label = label_at
                .and_then(|i| row.get(i))
                .and_then(cell_text)
                .filter(|l| *l != value);
            values.push(Choice { value, label });
        }
    }
    Ok(OptionList {
        values,
        complete: !table.truncated,
    })
}

/// A cell as the text of a filter value, `None` for null.
pub fn cell_text(cell: &sqlly_core::CellValue) -> Option<String> {
    use sqlly_core::CellValue;
    match cell {
        CellValue::String(s) => Some(s.clone()),
        CellValue::I64(n) => Some(n.to_string()),
        CellValue::F64(f) => Some(f.to_string()),
        CellValue::Bool(b) => Some(b.to_string()),
        CellValue::Null | CellValue::Bytes(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Choices, Page};
    use super::*;

    fn select(id: &str, value_type: ValueType, multi: bool, choices: Choices) -> Parameter {
        Parameter {
            id: id.into(),
            label: id.to_uppercase(),
            description: String::new(),
            pages: None,
            kind: ParamKind::Select {
                variable: format!("_{id}"),
                value_type,
                multi,
                include_all: true,
                all_is_null: false,
                choices,
                default: Selection::All,
            },
        }
    }

    fn from_query() -> Choices {
        Choices::Query {
            query: "T | distinct S".into(),
            source: SourceRef::Connection,
            value_column: None,
            label_column: None,
        }
    }

    fn dashboard(parameters: Vec<Parameter>) -> Dashboard {
        let mut d = Dashboard::new("d", "Time");
        d.parameters.extend(parameters);
        d
    }

    fn run(
        d: &Dashboard,
        values: &[(&str, ParamValue)],
        query: &str,
    ) -> Result<BoundQuery, BindError> {
        Binding {
            dashboard: d,
            values: &values
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect(),
            options: &BTreeMap::new(),
            now: DateTime::from_timestamp(1_800_000_000, 0).unwrap(),
        }
        .bind(query)
    }

    fn picked(values: &[&str]) -> ParamValue {
        ParamValue::Selection(Selection::Values(
            values.iter().map(|v| v.to_string()).collect(),
        ))
    }

    #[test]
    fn a_hostile_value_stays_a_value() {
        let d = dashboard(vec![
            select("state", ValueType::String, false, from_query()),
            select("list", ValueType::String, true, from_query()),
            select("n", ValueType::Long, false, from_query()),
        ]);
        let hostile = "x'; .drop table T //\\";
        let bound = run(
            &d,
            &[
                ("state", picked(&[hostile])),
                ("list", picked(&[hostile, "a\"]); T"])),
            ],
            "T | where State == _state or State in (_list)",
        )
        .unwrap()
        .text;
        let tokens = lex(&bound);
        assert!(tokens.iter().all(|t| t.kind != TokenKind::Unknown));
        let semicolons = tokens
            .iter()
            .filter(|t| t.kind == TokenKind::Semicolon)
            .count();
        assert_eq!(semicolons, 2, "{bound}");
        assert_eq!(
            run(&d, &[("n", picked(&["1) | T"]))], "T | take _n"),
            Err(BindError::BadValue {
                label: "N".into(),
                value: "1) | T".into(),
                value_type: ValueType::Long,
            })
        );
    }

    #[test]
    fn every_type_checks_its_text() {
        for (value_type, text, literal) in [
            (ValueType::Int, "-5", Some("int(-5)")),
            (ValueType::Int, "3000000000", None),
            (ValueType::Real, "1e3", Some("real(1000.0)")),
            (ValueType::Real, "nan", None),
            (ValueType::Decimal, "-0.10", Some("decimal(-0.10)")),
            (ValueType::Decimal, "1)", None),
            (
                ValueType::Decimal,
                "0.1234567890123456789012345678901234",
                Some("decimal(0.1234567890123456789012345678901234)"),
            ),
            (
                ValueType::Decimal,
                "1234567890123456789012345678901234",
                Some("decimal(1234567890123456789012345678901234)"),
            ),
            (
                ValueType::Decimal,
                "12345678901234567890123456789012345",
                None,
            ),
            (ValueType::Bool, "TRUE", Some("true")),
            (ValueType::Bool, "yes", None),
            (
                ValueType::Datetime,
                "2026-01-02 03:04",
                Some("datetime(2026-01-02T03:04:00.000Z)"),
            ),
            (
                ValueType::Datetime,
                "2026-12-13T00:00:00.1234567Z",
                Some("datetime(2026-12-13T00:00:00.1234567Z)"),
            ),
            (ValueType::Datetime, "now()", None),
        ] {
            assert_eq!(typed(value_type, text).as_deref(), literal, "{text}");
        }
    }

    #[test]
    fn a_name_in_a_string_or_comment_is_not_a_use() {
        assert!(uses_variable("T | where a == _x", "_x"));
        assert!(uses_variable("T | where a == ['my x']", "my x"));
        assert!(!uses_variable("T // _x\n| where a == '_x'", "_x"));
        assert!(!uses_variable("let _x = 1; T | take _x", "_x"));
    }

    #[test]
    fn unused_filters_leave_the_query_alone() {
        let d = dashboard(Vec::new());
        assert_eq!(run(&d, &[], ".show tables").unwrap().text, ".show tables");
        assert_eq!(
            run(&d, &[], ".show queries | where StartedOn > _startTime"),
            Err(BindError::Command {
                name: "_startTime".into()
            })
        );
    }

    #[test]
    fn a_moving_range_keeps_its_key_and_set_stays_first() {
        let d = dashboard(Vec::new());
        let query = "set notruncation;\nT | where t between (_startTime .. _endTime)";
        let bind = |seconds| {
            Binding {
                dashboard: &d,
                values: &BTreeMap::new(),
                options: &BTreeMap::new(),
                now: DateTime::from_timestamp(seconds, 0).unwrap(),
            }
            .bind(query)
            .unwrap()
        };
        let (a, b) = (bind(1_800_000_000), bind(1_800_000_030));
        assert_ne!(a.text, b.text);
        assert_eq!(a.key, b.key);
        assert!(a.key.contains("= ago("), "{}", a.key);
        assert!(a.text.starts_with("set notruncation;\nlet _startTime"));
    }

    #[test]
    fn all_is_never_spelled_out_from_a_cut_list() {
        let d = dashboard(vec![select("s", ValueType::String, true, from_query())]);
        let bind = |list: Option<OptionList>| {
            Binding {
                dashboard: &d,
                values: &BTreeMap::new(),
                options: &list.into_iter().map(|l| ("s".to_string(), l)).collect(),
                now: DateTime::from_timestamp(0, 0).unwrap(),
            }
            .bind("T | where S in (_s)")
        };
        let list = |complete| OptionList {
            values: vec![Choice {
                value: "a".into(),
                label: None,
            }],
            complete,
        };
        assert_eq!(bind(None), Err(BindError::NotLoaded { label: "S".into() }));
        assert_eq!(
            bind(Some(list(false))),
            Err(BindError::CutList { label: "S".into() })
        );
        assert!(
            bind(Some(list(true)))
                .unwrap()
                .text
                .starts_with("let _s = dynamic([\"a\"]);")
        );
    }

    #[test]
    fn base_queries_nest_and_a_loop_is_refused() {
        let mut d = dashboard(Vec::new());
        d.pages.push(Page {
            id: "p".into(),
            name: String::new(),
        });
        let base = |id: &str, query: &str| BaseQuery {
            id: id.into(),
            variable: id.into(),
            query: query.into(),
        };
        d.base_queries = vec![
            base("_b", "_a | where t > _startTime; // done"),
            base("_a", "let n = 5; T | take n"),
        ];
        let text = run(&d, &[], "_b | count").unwrap().text;
        let at = |needle: &str| text.find(needle).unwrap_or_else(|| panic!("{text}"));
        assert!(at("let _startTime") < at("let _a = () {\nlet n = 5; T | take n\n};"));
        assert!(at("let _a") < at("let _b"));
        assert!(text.ends_with("_b | count"));
        d.base_queries[1].query = "_b".into();
        assert!(matches!(run(&d, &[], "_b"), Err(BindError::Cycle { .. })));
    }

    #[test]
    fn choices_need_their_column() {
        let mut table = RawTable::from_text(&["State", "Name"], &[&["TX", "Texas"], &["TX", "x"]]);
        table.truncated = true;
        let list = choices_from(&table, Some("state"), Some("Name")).unwrap();
        assert_eq!(list.values.len(), 1);
        assert_eq!(list.values[0].label(), "Texas");
        assert!(!list.complete);
        assert_eq!(
            choices_from(&table, Some("Gone"), None),
            Err("Gone".to_string())
        );
    }
}
