//! Staged import: a file goes to a staging database on disk, every value is
//! checked there, and only rows that pass are sent to the target table.
//!
//! - [`delimited`], [`json`], [`source`]: read a file as raw cells, one row at
//!   a time. A row that cannot be split keeps its text and a [`Reason`].
//! - [`profile`]: what each column holds, counted over every row, the type
//!   that follows from it, and the questions only a person can answer.
//! - [`values`]: one cell to one typed value, or the reason it is not one.
//! - [`stage`]: the staging database. It outlives a crash.
//! - [`target`]: the target table's columns, DDL and INSERT text.
//! - [`load`]: chunked load with a written record of each chunk.
//! - [`template`]: the reusable part of a setup.
//!
//! Every row read is in exactly one state, so [`Totals::adds_up`] always
//! holds.

pub mod delimited;
pub mod encoding;
pub mod json;
pub mod load;
pub mod profile;
pub mod source;
pub mod stage;
pub mod target;
pub mod template;
pub mod values;

use std::fmt::Display;

use serde::{Deserialize, Serialize};
use sqlly_core::DisplayMessage;

use crate::audit_trail::{AuditAction, AuditEntry};

pub use profile::{ColumnProfile, Question, QuestionKind};
pub use source::{FileKind, Format, Inspection, inspect, stage_file};
pub use stage::{RowFilter, Stage, StageSummary, StagedRow};
pub use values::{DateOrder, NumberStyle, Value, ValueType};

/// `english` with each `{name}` replaced once, so a value that itself holds
/// `{name}` is left alone.
fn place(english: &str, arguments: &[(&str, String)]) -> String {
    let mut out = String::with_capacity(english.len());
    let mut rest = english;
    while let Some(open) = rest.find('{') {
        let (before, after) = rest.split_at(open);
        out.push_str(before);
        let found = after.find('}').and_then(|close| {
            let name = &after[1..close];
            arguments
                .iter()
                .find(|(known, _)| *known == name)
                .map(|(_, value)| (value, close))
        });
        match found {
            Some((value, close)) => {
                out.push_str(value);
                rest = &after[close + 1..];
            }
            None => {
                out.push('{');
                rest = &after[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// A keyed message whose English text is `english` with the arguments placed.
pub(crate) fn say(
    key: &'static str,
    english: &str,
    arguments: &[(&str, &dyn Display)],
) -> DisplayMessage {
    let arguments: Vec<(&str, String)> = arguments
        .iter()
        .map(|(name, value)| (*name, value.to_string()))
        .collect();
    let fallback = place(english, &arguments);
    arguments.into_iter().fold(
        DisplayMessage::new(key, fallback),
        |message, (name, value)| message.with_arg(name, value),
    )
}

/// [`say`], where the argument `name` is a message the app translates too.
pub(crate) fn say_about(
    key: &'static str,
    english: &str,
    (name, inner): (&str, DisplayMessage),
    arguments: &[(&str, &dyn Display)],
) -> DisplayMessage {
    let mut all: Vec<(&str, String)> = arguments
        .iter()
        .map(|(name, value)| (*name, value.to_string()))
        .collect();
    all.push((name, inner.fallback().to_string()));
    let fallback = place(english, &all);
    all.pop();
    all.into_iter()
        .fold(
            DisplayMessage::new(key, fallback),
            |message, (name, value)| message.with_arg(name, value),
        )
        .with_message_arg(name, inner)
}

/// Why a step could not be done.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportError(pub DisplayMessage);

impl ImportError {
    pub fn raw(text: impl Into<String>) -> Self {
        Self(DisplayMessage::raw(text))
    }

    pub fn cancelled() -> Self {
        Self(say(
            "workbench.staged_import.error.cancelled",
            "Stopped at your request.",
            &[],
        ))
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.key() == Some("workbench.staged_import.error.cancelled")
    }
}

impl std::fmt::Display for ImportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0.fallback())
    }
}

impl std::error::Error for ImportError {}

impl From<std::io::Error> for ImportError {
    fn from(error: std::io::Error) -> Self {
        Self::raw(error.to_string())
    }
}

impl From<rusqlite::Error> for ImportError {
    fn from(error: rusqlite::Error) -> Self {
        Self(say(
            "workbench.staged_import.error.stage",
            "The staging area on this computer could not be used: {detail}",
            &[("detail", &error)],
        ))
    }
}

impl From<serde_json::Error> for ImportError {
    fn from(error: serde_json::Error) -> Self {
        Self::raw(error.to_string())
    }
}

/// Write an export or a load to the audit trail. `subject` names the file or
/// table; no value from a row goes in.
pub fn record_in_audit_trail(
    action: AuditAction,
    connection: &stage::ConnectionRef,
    subject: String,
    rows: u64,
) -> Result<(), ImportError> {
    let actor = std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .unwrap_or_else(|_| "unknown".to_string());
    crate::audit_trail::record(AuditEntry {
        at: chrono::Utc::now(),
        action,
        actor,
        connection_id: uuid::Uuid::parse_str(&connection.id).ok(),
        connection_name: Some(connection.name.clone()).filter(|name| !name.is_empty()),
        database: connection.database.clone(),
        sql_sha256: None,
        sql_redacted: None,
        rows: Some(rows),
        subject: Some(subject),
        reason: None,
    })
    .map_err(|error| {
        ImportError(say(
            "workbench.staged_import.error.audit",
            "This could not be written to the audit trail: {detail}",
            &[("detail", &error)],
        ))
    })
}

/// One cell as the file held it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Cell {
    /// The row ended before this column, or the object lacks the key.
    #[serde(rename = "a")]
    Absent,
    /// The format itself says there is no value.
    #[serde(rename = "n")]
    Null,
    /// Text without quotes. May be a NULL marker.
    #[serde(rename = "t")]
    Text(String),
    /// Quoted text: never a NULL marker, and empty means empty.
    #[serde(rename = "q")]
    Quoted(String),
    /// An Excel date cell, as `YYYY-MM-DDTHH:MM:SS`.
    #[serde(rename = "d")]
    Date(String),
    /// An Excel error cell, such as `#N/A`, or `=?` for a
    /// formula that was never calculated.
    #[serde(rename = "e")]
    Error(String),
}

/// What [`Cell::Error`] holds for a formula that was never calculated.
pub(crate) const FORMULA_WITHOUT_RESULT: &str = "=?";

impl Cell {
    /// What a person sees in the staging grid. `None` for no value.
    pub fn shown(&self) -> Option<&str> {
        match self {
            Self::Absent | Self::Null => None,
            Self::Text(s) | Self::Quoted(s) | Self::Date(s) | Self::Error(s) => Some(s),
        }
    }
}

/// Why a row or one of its cells is set aside. Stored, so it holds facts and
/// never translated text.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    TooFew {
        have: usize,
        want: usize,
    },
    TooMany {
        have: usize,
        want: usize,
    },
    /// A quote that opens in this row never closes.
    OpenQuote,
    /// Text follows a closing quote.
    TextAfterQuote,
    /// The bytes are not `encoding`; `read_as` was used to show them.
    Encoding {
        encoding: String,
        read_as: String,
    },
    /// Some bytes had no character and show as a replacement mark.
    LostCharacters {
        encoding: String,
    },
    NotJson {
        detail: String,
    },
    NotAnObject,
    NotType {
        ty: ValueType,
    },
    /// Not a date when read in the chosen order.
    WrongDateOrder {
        order: DateOrder,
    },
    /// A date and time where the column holds only a date.
    HasTime,
    /// Seconds where the column holds whole minutes.
    HasSeconds,
    /// A date the column's type cannot hold.
    DateOutOfRange,
    OutOfRange,
    /// More digits after the decimal mark than the column keeps.
    TooPrecise {
        scale: u32,
    },
    TooLong {
        have: u64,
        max: u64,
    },
    Required,
    ErrorCell,
    /// A formula whose result the workbook does not hold.
    NoResult,
    /// The database refused the row.
    Refused {
        message: String,
    },
}

impl Reason {
    pub fn message(&self) -> DisplayMessage {
        match self {
            Self::TooFew { have, want } => say(
                "workbench.staged_import.reason.too_few",
                "The row has {have} values and the file has {want} columns.",
                &[("have", have), ("want", want)],
            ),
            Self::TooMany { have, want } => say(
                "workbench.staged_import.reason.too_many",
                "The row has {have} values, more than the {want} columns.",
                &[("have", have), ("want", want)],
            ),
            Self::OpenQuote => say(
                "workbench.staged_import.reason.open_quote",
                "A quote opens in this row and never closes.",
                &[],
            ),
            Self::TextAfterQuote => say(
                "workbench.staged_import.reason.text_after_quote",
                "There is text after a closing quote.",
                &[],
            ),
            Self::Encoding { encoding, read_as } => say(
                "workbench.staged_import.reason.encoding",
                "This row is not {encoding}. It is shown as {read_as}; check it before you accept it.",
                &[("encoding", encoding), ("read_as", read_as)],
            ),
            Self::LostCharacters { encoding } => say(
                "workbench.staged_import.reason.lost_characters",
                "Some bytes in this row are not valid {encoding}.",
                &[("encoding", encoding)],
            ),
            Self::NotJson { detail } => say(
                "workbench.staged_import.reason.not_json",
                "This line is not valid JSON: {detail}",
                &[("detail", detail)],
            ),
            Self::NotAnObject => say(
                "workbench.staged_import.reason.not_an_object",
                "This item is not a JSON object.",
                &[],
            ),
            Self::NotType { ty } => match ty {
                ValueType::Text => say("workbench.staged_import.reason.not_text", "Not text.", &[]),
                ValueType::Integer => say(
                    "workbench.staged_import.reason.not_integer",
                    "Not a whole number.",
                    &[],
                ),
                ValueType::Decimal | ValueType::Float => say(
                    "workbench.staged_import.reason.not_number",
                    "Not a number in the chosen style.",
                    &[],
                ),
                ValueType::Boolean => say(
                    "workbench.staged_import.reason.not_boolean",
                    "Not true or false.",
                    &[],
                ),
                ValueType::Date | ValueType::DateTime | ValueType::DateTimeZone => say(
                    "workbench.staged_import.reason.not_date",
                    "Not a date that exists.",
                    &[],
                ),
                ValueType::Uuid => say(
                    "workbench.staged_import.reason.not_uuid",
                    "Not a UUID.",
                    &[],
                ),
            },
            Self::WrongDateOrder { order } => match order {
                DateOrder::DayFirst => say(
                    "workbench.staged_import.reason.not_day_first",
                    "Not a date when the day comes first.",
                    &[],
                ),
                DateOrder::MonthFirst => say(
                    "workbench.staged_import.reason.not_month_first",
                    "Not a date when the month comes first.",
                    &[],
                ),
            },
            Self::HasTime => say(
                "workbench.staged_import.reason.has_time",
                "Has a time of day, and this column holds only dates.",
                &[],
            ),
            Self::HasSeconds => say(
                "workbench.staged_import.reason.has_seconds",
                "Has seconds, and this column holds only whole minutes.",
                &[],
            ),
            Self::DateOutOfRange => say(
                "workbench.staged_import.reason.date_out_of_range",
                "The date is too early or too late for the column.",
                &[],
            ),
            Self::OutOfRange => say(
                "workbench.staged_import.reason.out_of_range",
                "The number is too large or too small for the column.",
                &[],
            ),
            Self::TooPrecise { scale } => say(
                "workbench.staged_import.reason.too_precise",
                "Has more than {scale} digits after the decimal mark, which the column would round.",
                &[("scale", scale)],
            ),
            Self::TooLong { have, max } => say(
                "workbench.staged_import.reason.too_long",
                "Has {have} characters; the column holds {max}.",
                &[("have", have), ("max", max)],
            ),
            Self::Required => say(
                "workbench.staged_import.reason.required",
                "No value, and the column needs one.",
                &[],
            ),
            Self::ErrorCell => say(
                "workbench.staged_import.reason.error_cell",
                "The cell holds an Excel error.",
                &[],
            ),
            Self::NoResult => say(
                "workbench.staged_import.reason.no_result",
                "The cell holds a formula, and the file does not hold its result. Open the file in Excel, save it, and read it again.",
                &[],
            ),
            Self::Refused { message } => say(
                "workbench.staged_import.reason.refused",
                "The database refused this row: {message}",
                &[("message", message)],
            ),
        }
    }
}

/// What happens to one source column.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ColumnPlan {
    pub source: String,
    /// The table column it goes to. `None` leaves the source column out.
    pub target: Option<String>,
    pub ty: ValueType,
    #[serde(default)]
    pub date_order: Option<DateOrder>,
    #[serde(default)]
    pub number: Option<NumberStyle>,
    /// Read bare numbers as Excel dates. `None` is not decided.
    #[serde(default)]
    pub serial_dates: Option<bool>,
    #[serde(default = "yes")]
    pub nullable: bool,
    #[serde(default)]
    pub max_chars: Option<u32>,
    /// The least and the greatest whole number, or for a column with dates
    /// the seconds since 1970.
    #[serde(default)]
    pub range: Option<(i64, i64)>,
    /// Digits in all, and after the point. For a column with times only the
    /// second counts: the digits of a second it keeps.
    #[serde(default)]
    pub precision: Option<(u32, u32)>,
    /// The existing column's type as the database spells it.
    #[serde(default)]
    pub native: Option<String>,
}

fn yes() -> bool {
    true
}

impl ColumnPlan {
    pub fn text(source: impl Into<String>) -> Self {
        let source = source.into();
        Self {
            target: Some(source.clone()),
            source,
            ty: ValueType::Text,
            date_order: None,
            number: None,
            serial_dates: None,
            nullable: true,
            max_chars: None,
            range: None,
            precision: None,
            native: None,
        }
    }
}

/// How raw cells become values, for the whole file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rules {
    /// Unquoted text that means NULL, besides an empty cell.
    pub null_tokens: Vec<String>,
    /// An empty cell without quotes is NULL. When false it is empty text in
    /// a text column. Quoted empty text is always empty text there.
    pub empty_is_null: bool,
    /// Take a row that is too short, with NULL for what it lacks.
    pub fill_short_rows: bool,
    /// Read Excel error cells as NULL instead of setting the row aside.
    pub errors_as_null: bool,
    /// The workbook counts dates from 1904.
    #[serde(default)]
    pub epoch_1904: bool,
}

impl Default for Rules {
    fn default() -> Self {
        Self {
            null_tokens: vec!["NULL".into(), "\\N".into()],
            empty_is_null: true,
            fill_short_rows: false,
            errors_as_null: false,
            epoch_1904: false,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetTable {
    pub schema: String,
    pub table: String,
    pub create: bool,
}

impl TargetTable {
    pub fn label(&self) -> String {
        if self.schema.trim().is_empty() {
            self.table.clone()
        } else {
            format!("{}.{}", self.schema, self.table)
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Settings {
    pub rules: Rules,
    pub columns: Vec<ColumnPlan>,
    pub target: TargetTable,
}

impl Settings {
    /// `(source position, plan)` of every column that is loaded.
    pub fn mapped(&self) -> impl Iterator<Item = (usize, &ColumnPlan)> {
        self.columns
            .iter()
            .enumerate()
            .filter(|(_, column)| column.target.is_some())
    }

    /// The mapping as a problem to show, or `None` when it can be used.
    pub fn problem(&self) -> Option<DisplayMessage> {
        let mut seen = std::collections::HashSet::new();
        for (_, column) in self.mapped() {
            let target = column.target.as_deref().unwrap_or_default().trim();
            if target.is_empty() {
                return Some(say(
                    "workbench.staged_import.problem.blank_target",
                    "Give the column {column} a name in the table, or leave it out.",
                    &[("column", &column.source)],
                ));
            }
            if !seen.insert(target.to_lowercase()) {
                return Some(say(
                    "workbench.staged_import.problem.duplicate_target",
                    "Two columns go to {column}. Change one of them.",
                    &[("column", &target)],
                ));
            }
        }
        if seen.is_empty() {
            return Some(say(
                "workbench.staged_import.problem.no_columns",
                "Every column is left out. Choose at least one to load.",
                &[],
            ));
        }
        if self.target.table.trim().is_empty() {
            return Some(say(
                "workbench.staged_import.problem.no_table",
                "Enter the table to load into.",
                &[],
            ));
        }
        None
    }

    /// Whether `next` would send rows somewhere else, or as something else,
    /// than this. Not allowed once rows are in the table.
    pub fn moves_target(&self, next: &Settings) -> bool {
        let shape = |s: &Settings| {
            s.mapped()
                .map(|(i, c)| (i, c.target.clone(), c.ty))
                .collect::<Vec<_>>()
        };
        self.target.schema != next.target.schema
            || self.target.table != next.target.table
            || shape(self) != shape(next)
    }
}

/// Where every row that was read is now.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Totals {
    pub read: u64,
    pub loaded: u64,
    pub quarantined: u64,
    pub skipped: u64,
    /// Passed the checks and not sent yet.
    pub waiting: u64,
    /// Sent, and the database never said whether it kept them.
    pub unsure: u64,
}

impl Totals {
    /// Every row is counted once. False only if the staging area is damaged.
    pub fn adds_up(&self) -> bool {
        self.read == self.loaded + self.quarantined + self.skipped + self.waiting + self.unsure
    }

    /// Nothing is left to send: read = loaded + quarantined + skipped.
    pub fn settled(&self) -> bool {
        self.waiting == 0 && self.unsure == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_value_with_braces_is_not_expanded_again() {
        let message = say("k", "{a} and {b}", &[("a", &"{b}"), ("b", &"x")]);
        assert_eq!(message.fallback(), "{b} and x");
    }

    #[test]
    fn two_columns_to_one_target_are_refused() {
        let mut settings = Settings {
            columns: vec![ColumnPlan::text("a"), ColumnPlan::text("b")],
            ..Settings::default()
        };
        settings.target.table = "t".into();
        assert_eq!(settings.problem(), None);
        settings.columns[1].target = Some("A".into());
        assert!(settings.problem().is_some());
    }

    #[test]
    fn a_new_type_moves_the_target_and_a_new_null_marker_does_not() {
        let old = Settings {
            columns: vec![ColumnPlan::text("a")],
            ..Settings::default()
        };
        let mut next = old.clone();
        next.rules.null_tokens.push("-".into());
        assert!(!old.moves_target(&next));
        next.columns[0].ty = ValueType::Integer;
        assert!(old.moves_target(&next));
    }
}
