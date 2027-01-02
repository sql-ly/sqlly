//! One raw cell to one typed value, or the reason it is not one.

use chrono::{Duration, NaiveDate, NaiveDateTime, NaiveTime, Timelike};
use serde::{Deserialize, Serialize};

use super::{Cell, ColumnPlan, FORMULA_WITHOUT_RESULT, Reason, Rules};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ValueType {
    Text,
    Integer,
    Decimal,
    Float,
    Boolean,
    Date,
    DateTime,
    DateTimeZone,
    Uuid,
}

impl ValueType {
    pub const ALL: [Self; 9] = [
        Self::Text,
        Self::Integer,
        Self::Decimal,
        Self::Float,
        Self::Boolean,
        Self::Date,
        Self::DateTime,
        Self::DateTimeZone,
        Self::Uuid,
    ];

    /// The stable name: used by templates and the command line.
    pub fn id(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Integer => "int",
            Self::Decimal => "decimal",
            Self::Float => "float",
            Self::Boolean => "bool",
            Self::Date => "date",
            Self::DateTime => "datetime",
            Self::DateTimeZone => "datetimetz",
            Self::Uuid => "uuid",
        }
    }

    /// Reads [`Self::id`] and the names the import wizard's profiles use.
    pub fn from_id(id: &str) -> Option<Self> {
        Some(match id.trim().to_ascii_lowercase().as_str() {
            "text" | "string" | "str" => Self::Text,
            "int" | "integer" | "bigint" => Self::Integer,
            "decimal" | "number" | "numeric" => Self::Decimal,
            "float" | "double" => Self::Float,
            "bool" | "boolean" | "bit" => Self::Boolean,
            "date" => Self::Date,
            "datetime" | "timestamp" => Self::DateTime,
            "datetimetz" | "timestamptz" => Self::DateTimeZone,
            "uuid" | "guid" => Self::Uuid,
            _ => return None,
        })
    }

    pub fn is_date(self) -> bool {
        matches!(self, Self::Date | Self::DateTime | Self::DateTimeZone)
    }

    pub fn is_number(self) -> bool {
        matches!(self, Self::Integer | Self::Decimal | Self::Float)
    }
}

/// How `03/04/2024` is read.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DateOrder {
    DayFirst,
    MonthFirst,
}

/// Which mark separates the decimals.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NumberStyle {
    /// `1,234.56`
    Point,
    /// `1.234,56`
    Comma,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Null,
    Bool(bool),
    Integer(i64),
    /// Plain digits, so no value passes through a float.
    Decimal(String),
    Float(f64),
    Text(String),
    Date(NaiveDate),
    DateTime(NaiveDateTime),
    /// Local time and its offset from UTC in minutes.
    Zoned(NaiveDateTime, i32),
}

/// The value of `cell` in `column`, or why it has none.
pub fn convert(cell: &Cell, column: &ColumnPlan, rules: &Rules) -> Result<Value, Reason> {
    let value = read(cell, column, rules)?;
    if value == Value::Null && !column.nullable {
        return Err(Reason::Required);
    }
    match &value {
        Value::Date(day) => fits_time(day.and_time(NaiveTime::MIN), 0, column)?,
        Value::DateTime(at) => fits_time(*at, 0, column)?,
        Value::Zoned(at, offset) => fits_time(*at, *offset, column)?,
        _ => {}
    }
    Ok(value)
}

/// Whether the column keeps `at` as it is. A database rounds a time to the
/// digits of the column without a word.
fn fits_time(at: NaiveDateTime, offset: i32, column: &ColumnPlan) -> Result<(), Reason> {
    if let Some((low, high)) = column.range {
        let seconds = at.and_utc().timestamp() - i64::from(offset) * 60;
        if seconds < low || seconds > high {
            return Err(Reason::DateOutOfRange);
        }
    }
    if let Some((_, digits)) = column.precision
        && !at.nanosecond().is_multiple_of(10u32.pow(9 - digits.min(9)))
    {
        return Err(Reason::TooPrecise { scale: digits });
    }
    let whole_minutes = column
        .native
        .as_deref()
        .is_some_and(|native| native.trim().eq_ignore_ascii_case("smalldatetime"));
    if whole_minutes && at.second() != 0 {
        return Err(Reason::HasSeconds);
    }
    Ok(())
}

fn read(cell: &Cell, column: &ColumnPlan, rules: &Rules) -> Result<Value, Reason> {
    let ty = column.ty;
    let text = match cell {
        Cell::Absent | Cell::Null => return Ok(Value::Null),
        Cell::Error(_) if rules.errors_as_null => return Ok(Value::Null),
        Cell::Error(text) if text == FORMULA_WITHOUT_RESULT => return Err(Reason::NoResult),
        Cell::Error(_) => return Err(Reason::ErrorCell),
        Cell::Text(text) => {
            if is_null_marker(text, rules) {
                return Ok(Value::Null);
            }
            text
        }
        Cell::Quoted(text) => text,
        Cell::Date(text) => {
            let at = NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S%.f")
                .map_err(|_| Reason::NotType { ty })?;
            return from_date_time(at, None, ty).unwrap_or_else(|| match ty {
                ValueType::Text => Ok(Value::Text(shown_date(at))),
                _ => Err(Reason::NotType { ty }),
            });
        }
    };
    if ty == ValueType::Text {
        if let Some(max) = column.max_chars {
            let have = text.chars().count() as u64;
            if have > u64::from(max) {
                return Err(Reason::TooLong {
                    have,
                    max: u64::from(max),
                });
            }
        }
        return Ok(Value::Text(text.clone()));
    }
    let text = text.trim();
    // Only text can hold an empty value; anywhere else it is no value.
    if text.is_empty() {
        return Ok(Value::Null);
    }
    let style = column.number.unwrap_or(NumberStyle::Point);
    match ty {
        ValueType::Text => Ok(Value::Text(text.to_string())),
        ValueType::Boolean => boolean(text).map(Value::Bool).ok_or(Reason::NotType { ty }),
        ValueType::Uuid => uuid::Uuid::parse_str(text)
            .map(|id| Value::Text(id.to_string()))
            .map_err(|_| Reason::NotType { ty }),
        ValueType::Integer => {
            let digits = whole(text, style).ok_or(Reason::NotType { ty })?;
            let n: i64 = digits.parse().map_err(|_| Reason::OutOfRange)?;
            match column.range {
                Some((low, high)) if n < low || n > high => Err(Reason::OutOfRange),
                _ => Ok(Value::Integer(n)),
            }
        }
        ValueType::Decimal => {
            let digits = decimal(text, style).ok_or(Reason::NotType { ty })?;
            if let Some((precision, scale)) = column.precision {
                let (whole, fraction) = digits.split_once('.').unwrap_or((&digits, ""));
                // The database would round it without a word.
                if fraction.trim_end_matches('0').len() > scale as usize {
                    return Err(Reason::TooPrecise { scale });
                }
                let whole = whole.trim_start_matches(['-', '0']);
                if whole.len() > precision.saturating_sub(scale) as usize {
                    return Err(Reason::OutOfRange);
                }
            }
            Ok(Value::Decimal(digits))
        }
        ValueType::Float => float(text, style)
            .map(Value::Float)
            .ok_or(Reason::NotType { ty }),
        ValueType::Date | ValueType::DateTime | ValueType::DateTimeZone => {
            read_date(text, column, rules)
        }
    }
}

/// Whether unquoted `text` stands for NULL.
pub fn is_null_marker(text: &str, rules: &Rules) -> bool {
    (text.is_empty() && rules.empty_is_null)
        || (!text.is_empty() && rules.null_tokens.iter().any(|token| token == text.trim()))
}

fn shown_date(at: NaiveDateTime) -> String {
    if at.time() == NaiveTime::MIN {
        at.format("%Y-%m-%d").to_string()
    } else {
        at.format("%Y-%m-%d %H:%M:%S%.f").to_string()
    }
}

/// `None` when `ty` is not a date type.
fn from_date_time(
    at: NaiveDateTime,
    offset: Option<i32>,
    ty: ValueType,
) -> Option<Result<Value, Reason>> {
    Some(match ty {
        ValueType::Date if at.time() != NaiveTime::MIN => Err(Reason::HasTime),
        ValueType::Date => Ok(Value::Date(at.date())),
        // The column has no zone, so a time that names one is stored in UTC.
        ValueType::DateTime => match offset {
            None => Ok(Value::DateTime(at)),
            Some(minutes) => at
                .checked_sub_signed(Duration::minutes(i64::from(minutes)))
                .map(Value::DateTime)
                .ok_or(Reason::OutOfRange),
        },
        ValueType::DateTimeZone => Ok(Value::Zoned(at, offset.unwrap_or(0))),
        _ => return None,
    })
}

fn read_date(text: &str, column: &ColumnPlan, rules: &Rules) -> Result<Value, Reason> {
    let ty = column.ty;
    if column.serial_dates == Some(true)
        && let Some(at) = text
            .parse::<f64>()
            .ok()
            .and_then(|serial| serial_date(serial, rules.epoch_1904))
    {
        return from_date_time(at, None, ty).unwrap_or(Err(Reason::NotType { ty }));
    }
    let read = DateText::read(text).ok_or(Reason::NotType { ty })?;
    let date = match (read.fixed, column.date_order) {
        (Some(date), _) => date,
        (None, Some(order)) => read
            .in_order(order)
            .ok_or(Reason::WrongDateOrder { order })?,
        // Undecided: only a date with one reading is taken.
        (None, None) => match (read.day_first, read.month_first) {
            (Some(a), Some(b)) if a == b => a,
            (Some(a), None) | (None, Some(a)) => a,
            _ => return Err(Reason::NotType { ty }),
        },
    };
    let at = date.and_time(read.time.unwrap_or(NaiveTime::MIN));
    from_date_time(at, read.offset, ty).unwrap_or(Err(Reason::NotType { ty }))
}

pub fn boolean(text: &str) -> Option<bool> {
    match text.to_ascii_lowercase().as_str() {
        "true" | "yes" | "t" | "y" | "1" | "on" => Some(true),
        "false" | "no" | "f" | "n" | "0" | "off" => Some(false),
        _ => None,
    }
}

const CURRENCY: [char; 6] = ['$', '€', '£', '¥', '₹', '₩'];

pub fn has_currency(text: &str) -> bool {
    text.contains(CURRENCY)
}

/// `None` for a second minus.
fn strip_sign<'a>(text: &'a str, negative: &mut bool) -> Option<&'a str> {
    if let Some(rest) = text.strip_prefix('-') {
        return (!std::mem::replace(negative, true)).then(|| rest.trim_start());
    }
    Some(text.strip_prefix('+').map_or(text, str::trim_start))
}

/// `text` as plain digits: optional `-`, digits, optional `.` and digits.
/// Accepts thousands marks in groups of three, one currency sign, and
/// accounting brackets for a negative number.
pub fn decimal(text: &str, style: NumberStyle) -> Option<String> {
    let mut text = text.trim();
    let mut negative = false;
    if let Some(inner) = text.strip_prefix('(').and_then(|t| t.strip_suffix(')')) {
        negative = true;
        text = inner.trim();
    }
    text = strip_sign(text, &mut negative)?;
    if let Some(rest) = text.strip_prefix(CURRENCY) {
        text = strip_sign(rest.trim_start(), &mut negative)?;
    } else if let Some(rest) = text.strip_suffix(CURRENCY) {
        text = rest.trim_end();
    }
    let (point, group) = match style {
        NumberStyle::Point => ('.', ','),
        NumberStyle::Comma => (',', '.'),
    };
    let (whole, fraction) = match text.split_once(point) {
        Some((whole, fraction)) => (whole, fraction),
        None => (text, ""),
    };
    if !fraction.bytes().all(|b| b.is_ascii_digit()) || (whole.is_empty() && fraction.is_empty()) {
        return None;
    }
    let marks = [group, ' ', '\u{a0}', '\u{202f}', '\'', '\u{2019}'];
    let mut digits = String::with_capacity(whole.len());
    match whole.chars().find(|c| marks.contains(c)) {
        None => digits.push_str(whole),
        Some(mark) => {
            for (i, part) in whole.split(mark).enumerate() {
                let fits = if i == 0 {
                    (1..=3).contains(&part.len())
                } else {
                    part.len() == 3
                };
                if !fits {
                    return None;
                }
                digits.push_str(part);
            }
        }
    }
    if !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let digits = digits.trim_start_matches('0');
    let digits = if digits.is_empty() { "0" } else { digits };
    let mut out = String::with_capacity(digits.len() + fraction.len() + 2);
    if negative && !(digits == "0" && fraction.bytes().all(|b| b == b'0')) {
        out.push('-');
    }
    out.push_str(digits);
    if !fraction.is_empty() {
        out.push('.');
        out.push_str(fraction);
    }
    Some(out)
}

/// The digits of a whole number. `12.0` is whole, `12.5` is not.
pub fn whole(text: &str, style: NumberStyle) -> Option<String> {
    let number = decimal(text, style)?;
    match number.split_once('.') {
        None => Some(number),
        Some((whole, fraction)) => fraction
            .bytes()
            .all(|b| b == b'0')
            .then(|| whole.to_string()),
    }
}

pub fn float(text: &str, style: NumberStyle) -> Option<f64> {
    if let Some(number) = decimal(text, style) {
        return number.parse().ok();
    }
    let text = match style {
        NumberStyle::Point => text.to_string(),
        NumberStyle::Comma => text.replace(',', "."),
    };
    let plain = text
        .bytes()
        .all(|b| b.is_ascii_digit() || matches!(b, b'+' | b'-' | b'.' | b'e' | b'E'));
    text.parse::<f64>().ok().filter(|n| plain && n.is_finite())
}

/// The day an Excel serial number stands for. `None` for a number that is
/// not a day, and for serial 60, the 29 February 1900 that never was.
pub fn serial_date(serial: f64, epoch_1904: bool) -> Option<NaiveDateTime> {
    if !(1.0..2_958_466.0).contains(&serial) {
        return None;
    }
    let mut days = serial.floor() as i64;
    // Excel shows a time to the millisecond.
    let mut millis = ((serial - serial.floor()) * 86_400_000.0).round() as i64;
    if millis == 86_400_000 {
        millis = 0;
        days += 1;
    }
    let base = if epoch_1904 {
        NaiveDate::from_ymd_opt(1904, 1, 1)?
    } else if days < 60 {
        NaiveDate::from_ymd_opt(1899, 12, 31)?
    } else if days == 60 {
        return None;
    } else {
        NaiveDate::from_ymd_opt(1899, 12, 30)?
    };
    base.and_time(NaiveTime::MIN)
        .checked_add_signed(Duration::days(days))?
        .checked_add_signed(Duration::milliseconds(millis))
}

/// Text that is a date, with every way to read it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DateText {
    /// Written so that it has one reading: year first, or a month by name.
    pub fixed: Option<NaiveDate>,
    pub day_first: Option<NaiveDate>,
    pub month_first: Option<NaiveDate>,
    pub two_digit_year: bool,
    pub time: Option<NaiveTime>,
    /// Minutes from UTC.
    pub offset: Option<i32>,
}

impl DateText {
    pub fn in_order(&self, order: DateOrder) -> Option<NaiveDate> {
        self.fixed.or(match order {
            DateOrder::DayFirst => self.day_first,
            DateOrder::MonthFirst => self.month_first,
        })
    }

    pub fn read(text: &str) -> Option<Self> {
        let text = text.trim();
        let mut out = Self::default();
        let date = match text.find(':') {
            None => text,
            Some(colon) => {
                let start = text[..colon]
                    .rfind(|c: char| !c.is_ascii_digit())
                    .map(|i| i + text[i..].chars().next().map_or(1, char::len_utf8))?;
                let (time, offset) = read_time(&text[start..])?;
                out.time = Some(time);
                out.offset = offset;
                text[..start].trim_end_matches(['T', 't', ' ', ','])
            }
        };
        if date.chars().any(char::is_alphabetic) {
            let (date, short) = named_month(date)?;
            out.fixed = Some(date);
            out.two_digit_year = short;
            return Some(out);
        }
        if date.len() == 8 && date.bytes().all(|b| b.is_ascii_digit()) {
            out.fixed = Some(ymd(&date[..4], &date[4..6], &date[6..])?);
            return Some(out);
        }
        let mark = date.chars().find(|c| matches!(c, '-' | '/' | '.'))?;
        let parts: Vec<&str> = date.split(mark).map(str::trim).collect();
        let [a, b, c] = parts.as_slice() else {
            return None;
        };
        if !parts
            .iter()
            .all(|p| (1..=4).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_digit()))
        {
            return None;
        }
        if a.len() == 4 {
            out.fixed = Some(ymd(a, b, c)?);
            return Some(out);
        }
        let year = match c.len() {
            4 => (*c).to_string(),
            2 => {
                out.two_digit_year = true;
                full_year(c)?
            }
            _ => return None,
        };
        out.day_first = ymd(&year, b, a);
        out.month_first = ymd(&year, a, b);
        (out.day_first.is_some() || out.month_first.is_some()).then_some(out)
    }
}

/// 70 to 99 are 19xx, 00 to 69 are 20xx. The column's evidence says so.
fn full_year(two: &str) -> Option<String> {
    let year: u32 = two.parse().ok()?;
    Some(if year >= 70 { 1900 + year } else { 2000 + year }.to_string())
}

fn ymd(year: &str, month: &str, day: &str) -> Option<NaiveDate> {
    if month.len() > 2 || day.len() > 2 {
        return None;
    }
    NaiveDate::from_ymd_opt(
        year.parse::<i32>().ok().filter(|y| *y > 0)?,
        month.parse().ok()?,
        day.parse().ok()?,
    )
}

/// `12 Mar 2024`, `March 12, 2024`, `Tue 12-Mar-24`, with whether the year
/// had two digits.
fn named_month(text: &str) -> Option<(NaiveDate, bool)> {
    const MONTHS: [&str; 12] = [
        "january",
        "february",
        "march",
        "april",
        "may",
        "june",
        "july",
        "august",
        "september",
        "october",
        "november",
        "december",
    ];
    const DAYS: [&str; 7] = ["mon", "tue", "wed", "thu", "fri", "sat", "sun"];
    let lower = text.to_lowercase();
    let mut month = None;
    let mut numbers = Vec::new();
    for word in lower
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
    {
        if word.starts_with(|c: char| c.is_ascii_digit()) {
            let digits = word.trim_end_matches(char::is_alphabetic);
            if digits.len() < word.len()
                && !matches!(&word[digits.len()..], "st" | "nd" | "rd" | "th")
            {
                return None;
            }
            numbers.push(digits.to_string());
        } else if let Some(found) = MONTHS.iter().position(|m| {
            *m == word || (m.get(..3) == Some(word)) || (word == "sept" && *m == "september")
        }) {
            if month.replace(found + 1).is_some() {
                return None;
            }
        } else if !DAYS.iter().any(|d| word.starts_with(d)) || !numbers.is_empty() {
            return None;
        }
    }
    let month = month?.to_string();
    let [first, second] = numbers.as_slice() else {
        return None;
    };
    let (year, day) = if first.len() == 4 {
        (first, second)
    } else {
        (second, first)
    };
    match year.len() {
        4 => ymd(year, &month, day).map(|d| (d, false)),
        2 => ymd(&full_year(year)?, &month, day).map(|d| (d, true)),
        _ => None,
    }
}

/// `HH:MM[:SS[.fraction]]`, then AM or PM, then `Z` or an offset.
fn read_time(text: &str) -> Option<(NaiveTime, Option<i32>)> {
    let mut rest = text.trim();
    let mut offset = None;
    let upper = rest.to_ascii_uppercase();
    if upper.ends_with('Z') || upper.ends_with("UTC") || upper.ends_with("GMT") {
        let cut = if upper.ends_with('Z') { 1 } else { 3 };
        rest = rest[..rest.len() - cut].trim_end();
        offset = Some(0);
    } else if let Some(at) = rest.rfind(['+', '-']) {
        let sign = if rest[at..].starts_with('-') { -1 } else { 1 };
        let digits: String = rest[at + 1..].chars().filter(|c| *c != ':').collect();
        if !matches!(digits.len(), 2 | 4) || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let hours: i32 = digits[..2].parse().ok()?;
        let minutes: i32 = digits
            .get(2..)
            .filter(|m| !m.is_empty())
            .map_or(Some(0), |m| m.parse().ok())?;
        if hours > 14 || minutes > 59 {
            return None;
        }
        offset = Some(sign * (hours * 60 + minutes));
        rest = rest[..at].trim_end();
    }
    let upper = rest.to_ascii_uppercase();
    let half = if upper.ends_with("AM") {
        Some(false)
    } else if upper.ends_with("PM") {
        Some(true)
    } else {
        None
    };
    if half.is_some() {
        rest = rest[..rest.len() - 2].trim_end();
    }
    let (clock, fraction) = rest.split_once(['.', ',']).unwrap_or((rest, ""));
    let parts: Vec<&str> = clock.split(':').collect();
    if !(2..=3).contains(&parts.len())
        || !parts
            .iter()
            .all(|p| (1..=2).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_digit()))
        || fraction.len() > 9
        || !fraction.bytes().all(|b| b.is_ascii_digit())
        || (parts.len() == 2 && !fraction.is_empty())
    {
        return None;
    }
    let mut hour: u32 = parts[0].parse().ok()?;
    if let Some(afternoon) = half {
        if !(1..=12).contains(&hour) {
            return None;
        }
        hour = hour % 12 + if afternoon { 12 } else { 0 };
    }
    let nanos: u32 = if fraction.is_empty() {
        0
    } else {
        format!("{fraction:0<9}").parse().ok()?
    };
    let time = NaiveTime::from_hms_nano_opt(
        hour,
        parts[1].parse().ok()?,
        parts.get(2).map_or(Some(0), |s| s.parse().ok())?,
        nanos,
    )?;
    Some((time, offset))
}

/// `HH:MM:SS`, with the fraction only when there is one.
pub(super) fn clock(at: NaiveDateTime) -> String {
    if at.nanosecond() == 0 {
        return at.format("%H:%M:%S").to_string();
    }
    let text = at.format("%H:%M:%S%.9f").to_string();
    text.trim_end_matches('0').to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan(ty: ValueType) -> ColumnPlan {
        ColumnPlan {
            ty,
            ..ColumnPlan::text("c")
        }
    }

    fn text(s: &str) -> Cell {
        Cell::Text(s.into())
    }

    fn day(y: i32, m: u32, d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, d).unwrap()
    }

    #[test]
    fn null_and_empty_stay_apart() {
        let rules = Rules::default();
        let column = plan(ValueType::Text);
        assert_eq!(convert(&text(""), &column, &rules), Ok(Value::Null));
        assert_eq!(convert(&text("NULL"), &column, &rules), Ok(Value::Null));
        assert_eq!(
            convert(&Cell::Quoted(String::new()), &column, &rules),
            Ok(Value::Text(String::new()))
        );
        assert_eq!(
            convert(&Cell::Quoted("NULL".into()), &column, &rules),
            Ok(Value::Text("NULL".into()))
        );
        let keep_empty = Rules {
            empty_is_null: false,
            ..Rules::default()
        };
        assert_eq!(
            convert(&text(""), &column, &keep_empty),
            Ok(Value::Text(String::new()))
        );
        assert_eq!(
            convert(&text(""), &plan(ValueType::Integer), &keep_empty),
            Ok(Value::Null)
        );
    }

    #[test]
    fn a_required_column_refuses_null() {
        let mut column = plan(ValueType::Text);
        column.nullable = false;
        assert_eq!(
            convert(&Cell::Absent, &column, &Rules::default()),
            Err(Reason::Required)
        );
    }

    #[test]
    fn numbers_keep_every_digit_and_reject_loose_groups() {
        use NumberStyle::{Comma, Point};
        let cases = [
            ("1,234.50", Point, Some("1234.50")),
            ("1.234,50", Comma, Some("1234.50")),
            ("1 234,5", Comma, Some("1234.5")),
            ("$ 1,234", Point, Some("1234")),
            ("(12.5)", Point, Some("-12.5")),
            ("-$5", Point, Some("-5")),
            (".5", Point, Some("0.5")),
            ("-0", Point, Some("0")),
            (
                "12345678901234567890.123456789",
                Point,
                Some("12345678901234567890.123456789"),
            ),
            ("12,34", Point, None),
            ("1,2345", Point, None),
            ("1.2.3", Point, None),
            ("--5", Point, None),
            ("", Point, None),
            (".", Point, None),
            ("1e5", Point, None),
        ];
        for (input, style, want) in cases {
            assert_eq!(decimal(input, style).as_deref(), want, "{input}");
        }
        assert_eq!(whole("12.0", Point).as_deref(), Some("12"));
        assert_eq!(whole("12.5", Point), None);
        assert_eq!(float("1.5e3", Point), Some(1500.0));
        assert_eq!(float("nan", Point), None);
    }

    #[test]
    fn a_whole_number_outside_the_column_is_refused() {
        let mut column = plan(ValueType::Integer);
        column.range = Some((-32_768, 32_767));
        let rules = Rules::default();
        assert_eq!(
            convert(&text("32768"), &column, &rules),
            Err(Reason::OutOfRange)
        );
        assert_eq!(
            convert(&text("99999999999999999999"), &column, &rules),
            Err(Reason::OutOfRange)
        );
        assert_eq!(
            convert(&text("-7"), &column, &rules),
            Ok(Value::Integer(-7))
        );
    }

    #[test]
    fn a_decimal_that_the_column_would_round_is_refused() {
        let mut column = plan(ValueType::Decimal);
        column.precision = Some((5, 2));
        let rules = Rules::default();
        assert_eq!(
            convert(&text("1.239"), &column, &rules),
            Err(Reason::TooPrecise { scale: 2 })
        );
        assert_eq!(
            convert(&text("1.2300"), &column, &rules),
            Ok(Value::Decimal("1.2300".into()))
        );
        assert_eq!(
            convert(&text("-1234.5"), &column, &rules),
            Err(Reason::OutOfRange)
        );
        assert!(convert(&text("-0999.99"), &column, &rules).is_ok());
    }

    #[test]
    fn a_time_that_the_column_would_round_is_refused() {
        let rules = Rules::default();
        let mut column = plan(ValueType::DateTime);
        column.precision = Some((0, 0));
        let read = |s: &str, column: &ColumnPlan| convert(&text(s), column, &rules);
        assert_eq!(
            read("2024-01-01 10:00:00.7", &column),
            Err(Reason::TooPrecise { scale: 0 })
        );
        assert!(read("2024-01-01 10:00:07", &column).is_ok());
        column.precision = Some((0, 3));
        assert!(read("2024-01-01 10:00:00.123", &column).is_ok());
        assert!(read("2024-01-01 10:00:00.1234", &column).is_err());
        column.native = Some("smalldatetime".into());
        assert_eq!(
            read("2024-01-01 10:00:07", &column),
            Err(Reason::HasSeconds)
        );
        let mut column = plan(ValueType::Date);
        column.range = Some((0, 65_535 * 86_400));
        assert!(read("1970-01-01", &column).is_ok());
        assert_eq!(read("1950-01-01", &column), Err(Reason::DateOutOfRange));
    }

    #[test]
    fn a_date_with_two_readings_is_refused_until_the_order_is_chosen() {
        let rules = Rules::default();
        let mut column = plan(ValueType::Date);
        assert!(convert(&text("03/04/2024"), &column, &rules).is_err());
        column.date_order = Some(DateOrder::DayFirst);
        assert_eq!(
            convert(&text("03/04/2024"), &column, &rules),
            Ok(Value::Date(day(2024, 4, 3)))
        );
        column.date_order = Some(DateOrder::MonthFirst);
        assert_eq!(
            convert(&text("03/04/2024"), &column, &rules),
            Ok(Value::Date(day(2024, 3, 4)))
        );
        assert_eq!(
            convert(&text("25/03/2024"), &column, &rules),
            Err(Reason::WrongDateOrder {
                order: DateOrder::MonthFirst
            })
        );
    }

    #[test]
    fn date_shapes() {
        let fixed = |s: &str| DateText::read(s).and_then(|d| d.fixed);
        assert_eq!(fixed("2024-02-29"), Some(day(2024, 2, 29)));
        assert_eq!(fixed("2023-02-29"), None);
        assert_eq!(fixed("2024/3/7"), Some(day(2024, 3, 7)));
        assert_eq!(fixed("20240307"), Some(day(2024, 3, 7)));
        assert_eq!(fixed("7 Mar 2024"), Some(day(2024, 3, 7)));
        assert_eq!(fixed("March 7th, 2024"), Some(day(2024, 3, 7)));
        assert_eq!(fixed("Thu, 07-Mar-24"), Some(day(2024, 3, 7)));
        assert_eq!(fixed("7 Foo 2024"), None);
        assert_eq!(fixed("Mar 2024"), None);
        let short = DateText::read("1.2.71").unwrap();
        assert!(short.two_digit_year);
        assert_eq!(short.day_first, Some(day(1971, 2, 1)));
        assert_eq!(DateText::read("1.2.3"), None);
        assert_eq!(DateText::read("12:30"), None);
        assert_eq!(DateText::read("名:30"), None);
    }

    #[test]
    fn times_and_zones() {
        let read = DateText::read("2024-03-07T16:05:06.25+05:30").unwrap();
        assert_eq!(read.offset, Some(330));
        let at = read.fixed.unwrap().and_time(read.time.unwrap());
        assert_eq!(clock(at), "16:05:06.25");
        let read = DateText::read("3/7/2024 12:05 AM").unwrap();
        assert_eq!(read.time, NaiveTime::from_hms_opt(0, 5, 0));
        assert_eq!(DateText::read("2024-03-07 25:00"), None);

        let rules = Rules::default();
        let Ok(Value::DateTime(utc)) = convert(
            &text("2024-03-07T01:00:00+02:00"),
            &plan(ValueType::DateTime),
            &rules,
        ) else {
            panic!("a zoned time fits a column without a zone");
        };
        assert_eq!(utc.to_string(), "2024-03-06 23:00:00");
        assert_eq!(
            convert(&text("2024-03-07 01:00"), &plan(ValueType::Date), &rules),
            Err(Reason::HasTime)
        );
    }

    #[test]
    fn excel_serial_dates_in_both_calendars() {
        let at = |n, e| serial_date(n, e).map(|d| d.to_string());
        assert_eq!(at(45_000.0, false).unwrap(), "2023-03-15 00:00:00");
        assert_eq!(at(45_000.5, false).unwrap(), "2023-03-15 12:00:00");
        assert_eq!(
            at(45_000.0 + 0.25 / 86_400.0, false).unwrap(),
            "2023-03-15 00:00:00.250"
        );
        assert_eq!(at(1.0, false).unwrap(), "1900-01-01 00:00:00");
        assert_eq!(at(59.0, false).unwrap(), "1900-02-28 00:00:00");
        assert_eq!(at(60.0, false), None);
        assert_eq!(at(61.0, false).unwrap(), "1900-03-01 00:00:00");
        assert_eq!(at(43_538.0, true).unwrap(), "2023-03-15 00:00:00");
        assert_eq!(at(0.5, false), None);
        assert_eq!(at(f64::NAN, false), None);
    }

    #[test]
    fn an_excel_error_is_set_aside_unless_told_otherwise() {
        let cell = Cell::Error("#N/A".into());
        let column = plan(ValueType::Integer);
        assert_eq!(
            convert(&cell, &column, &Rules::default()),
            Err(Reason::ErrorCell)
        );
        let rules = Rules {
            errors_as_null: true,
            ..Rules::default()
        };
        assert_eq!(convert(&cell, &column, &rules), Ok(Value::Null));
        assert_eq!(
            convert(
                &Cell::Error(FORMULA_WITHOUT_RESULT.into()),
                &column,
                &Rules::default()
            ),
            Err(Reason::NoResult)
        );
    }
}
