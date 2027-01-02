//! What each column holds, counted over every row, and what follows from it.
//!
//! The counts are stored; the sentences are made from them when shown. What
//! the data proves is filled in. What it cannot prove becomes a [`Question`].

use serde::{Deserialize, Serialize};
use sqlly_core::DisplayMessage;

use super::values::{self, DateText};
use super::{Cell, ColumnPlan, DateOrder, NumberStyle, Rules, Settings, ValueType, say};

/// How many values passed a test, and the first one that did.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Seen {
    pub count: u64,
    /// Line in the file and the value.
    pub first: Option<(u64, String)>,
}

impl Seen {
    fn add(&mut self, line: u64, text: &str) {
        self.count += 1;
        if self.first.is_none() {
            self.first = Some((line, text.chars().take(60).collect()));
        }
    }

    fn example(&self) -> &str {
        self.first.as_ref().map_or("", |(_, text)| text)
    }

    fn line(&self) -> u64 {
        self.first.as_ref().map_or(0, |(line, _)| *line)
    }
}

/// Numbers as read in one [`NumberStyle`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Numbers {
    /// Readable in this style.
    pub good: u64,
    /// Readable in this style and in no other.
    pub only: Seen,
    /// With digits after the decimal mark.
    pub fractions: u64,
    pub whole_digits: u32,
    pub scale: u32,
}

impl Numbers {
    fn add(&mut self, digits: &str) {
        self.good += 1;
        let digits = digits.trim_start_matches('-');
        let (whole, fraction) = digits.split_once('.').unwrap_or((digits, ""));
        self.fractions += u64::from(!fraction.is_empty());
        self.whole_digits = self.whole_digits.max(whole.len() as u32);
        self.scale = self.scale.max(fraction.len() as u32);
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ColumnProfile {
    pub name: String,
    /// Cells with a value. NULL, absent and empty cells are not counted.
    pub values: u64,
    pub nulls: u64,
    /// Quoted empty text.
    pub empties: u64,
    /// Excel error cells.
    pub errors: Seen,
    pub max_chars: u64,

    pub point: Numbers,
    pub comma: Numbers,
    /// `1,234`: a different number in each style.
    pub two_way_numbers: Seen,
    pub not_numbers: Seen,
    /// `1.5e10`
    pub exponents: Seen,
    pub leading_zeros: Seen,
    pub leading_plus: Seen,
    /// More than 18 digits.
    pub long_numbers: Seen,

    pub booleans: u64,
    pub not_booleans: Seen,
    pub uuids: u64,
    pub not_uuids: Seen,

    /// Text or Excel dates.
    pub dates: u64,
    /// `20240307`: a date and a number.
    pub compact_dates: Seen,
    pub not_dates: Seen,
    pub only_day_first: Seen,
    pub only_month_first: Seen,
    /// `03/04/2024`: a different day in each order.
    pub two_way_dates: Seen,
    pub short_years: Seen,
    /// With a time of day.
    pub times: Seen,
    pub zones: Seen,
    /// Numbers that Excel would show as a day.
    pub serials: Seen,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum QuestionKind {
    DateOrder,
    NumberStyle,
    SerialDates,
}

/// Something the data cannot answer. Loading waits for it.
#[derive(Clone, Debug, PartialEq)]
pub struct Question {
    /// Position of the source column.
    pub column: usize,
    pub kind: QuestionKind,
    pub text: DisplayMessage,
}

impl ColumnProfile {
    pub fn new(name: &str) -> Self {
        Self {
            name: name.to_string(),
            ..Self::default()
        }
    }

    /// `typed` is for formats that tell text from numbers themselves.
    pub fn add(&mut self, line: u64, cell: &Cell, rules: &Rules, typed: bool) {
        let (text, quoted) = match cell {
            Cell::Absent | Cell::Null => {
                self.nulls += 1;
                return;
            }
            Cell::Error(text) => {
                self.errors.add(line, text);
                return;
            }
            Cell::Date(text) => {
                self.values += 1;
                self.max_chars = self.max_chars.max(text.chars().count() as u64);
                self.dates += 1;
                self.not_numbers.add(line, text);
                self.not_booleans.add(line, text);
                self.not_uuids.add(line, text);
                if !text.ends_with("T00:00:00") {
                    self.times.add(line, text);
                }
                return;
            }
            Cell::Text(text) if values::is_null_marker(text, rules) => {
                self.nulls += 1;
                return;
            }
            Cell::Text(text) => (text.as_str(), false),
            Cell::Quoted(text) => (text.as_str(), true),
        };
        if text.is_empty() {
            self.empties += 1;
            return;
        }
        self.values += 1;
        self.max_chars = self.max_chars.max(text.chars().count() as u64);
        let text = text.trim();
        self.add_number(line, text, typed && quoted);
        if values::boolean(text).is_some() && text.starts_with(char::is_alphabetic) {
            self.booleans += 1;
        } else {
            self.not_booleans.add(line, text);
        }
        if uuid::Uuid::parse_str(text).is_ok() {
            self.uuids += 1;
        } else {
            self.not_uuids.add(line, text);
        }
        self.add_date(line, text);
    }

    fn add_number(&mut self, line: u64, text: &str, is_text: bool) {
        if is_text {
            self.not_numbers.add(line, text);
            return;
        }
        let point = values::decimal(text, NumberStyle::Point);
        let comma = values::decimal(text, NumberStyle::Comma);
        match (&point, &comma) {
            (Some(a), Some(b)) if a != b => self.two_way_numbers.add(line, text),
            (Some(_), None) => self.point.only.add(line, text),
            (None, Some(_)) => self.comma.only.add(line, text),
            _ => {}
        }
        if let Some(digits) = &point {
            self.point.add(digits);
        }
        if let Some(digits) = &comma {
            self.comma.add(digits);
        }
        if point.is_none() && comma.is_none() {
            if values::float(text, NumberStyle::Point).is_some() {
                self.exponents.add(line, text);
            } else {
                self.not_numbers.add(line, text);
            }
            return;
        }
        let digits = text.trim_start_matches(['-', '+']);
        if text.starts_with('+') {
            self.leading_plus.add(line, text);
        }
        if digits.len() > 1 && digits.starts_with('0') && digits.as_bytes()[1].is_ascii_digit() {
            self.leading_zeros.add(line, text);
        }
        if digits.len() > 18 && digits.bytes().all(|b| b.is_ascii_digit()) {
            self.long_numbers.add(line, text);
        }
        if text
            .parse::<f64>()
            .ok()
            .and_then(|n| values::serial_date(n, false))
            .is_some()
        {
            self.serials.add(line, text);
        }
    }

    fn add_date(&mut self, line: u64, text: &str) {
        let Some(date) = DateText::read(text) else {
            self.not_dates.add(line, text);
            return;
        };
        if text.bytes().all(|b| b.is_ascii_digit()) {
            self.compact_dates.add(line, text);
            return;
        }
        self.dates += 1;
        if date.fixed.is_none() {
            match (date.day_first, date.month_first) {
                (Some(a), Some(b)) if a != b => self.two_way_dates.add(line, text),
                (Some(_), None) => self.only_day_first.add(line, text),
                (None, Some(_)) => self.only_month_first.add(line, text),
                _ => {}
            }
        }
        if date.two_digit_year {
            self.short_years.add(line, text);
        }
        if date.time.is_some_and(|t| t != chrono::NaiveTime::MIN) {
            self.times.add(line, text);
        }
        if date.offset.is_some() {
            self.zones.add(line, text);
        }
    }

    /// All of the values, or at least 95 in 100.
    fn mostly(&self, count: u64) -> bool {
        count > 0 && count * 100 >= self.values * 95
    }

    /// The order the dates prove. `None` when they prove none or both.
    pub fn proven_order(&self) -> Option<DateOrder> {
        match (self.only_day_first.count, self.only_month_first.count) {
            (0, 0) => None,
            (_, 0) => Some(DateOrder::DayFirst),
            (0, _) => Some(DateOrder::MonthFirst),
            _ => None,
        }
    }

    pub fn proven_style(&self) -> Option<NumberStyle> {
        match (self.point.only.count, self.comma.only.count) {
            (0, 0) => None,
            (_, 0) => Some(NumberStyle::Point),
            (0, _) => Some(NumberStyle::Comma),
            _ => None,
        }
    }

    fn numbers(&self, style: Option<NumberStyle>) -> &Numbers {
        match style {
            Some(NumberStyle::Comma) => &self.comma,
            _ => &self.point,
        }
    }

    fn mixed_zones(&self) -> bool {
        self.zones.count > 0 && self.zones.count < self.dates
    }

    pub fn suggested_type(&self) -> ValueType {
        if self.values == 0 {
            return ValueType::Text;
        }
        if self.mostly(self.booleans) {
            return ValueType::Boolean;
        }
        if self.mostly(self.uuids) {
            return ValueType::Uuid;
        }
        let numbers = self.numbers(self.proven_style());
        if self.mostly(numbers.good + self.exponents.count) {
            return if self.leading_zeros.count + self.leading_plus.count + self.long_numbers.count
                > 0
            {
                ValueType::Text
            } else if self.exponents.count > 0 {
                ValueType::Float
            } else if numbers.fractions > 0 {
                ValueType::Decimal
            } else {
                ValueType::Integer
            };
        }
        let dates = self.dates + self.compact_dates.count;
        if self.dates > 0 && self.mostly(dates + self.serials.count) && !self.mixed_zones() {
            return if self.zones.count > 0 {
                ValueType::DateTimeZone
            } else if self.times.count > 0 {
                ValueType::DateTime
            } else {
                ValueType::Date
            };
        }
        ValueType::Text
    }

    /// `plan` with type `ty`, and everything about it that the data proves.
    pub fn retype(&self, plan: &mut ColumnPlan, ty: ValueType) {
        plan.ty = ty;
        plan.date_order = self.proven_order().filter(|_| ty.is_date());
        plan.number = self.proven_style().filter(|_| ty.is_number());
        plan.serial_dates = None;
        plan.max_chars = None;
        plan.range = None;
        plan.precision = None;
        match ty {
            ValueType::Text => {
                plan.max_chars = [50, 255, 1000]
                    .into_iter()
                    .find(|room| self.max_chars <= u64::from(*room));
            }
            ValueType::Integer => plan.range = Some((i64::MIN, i64::MAX)),
            ValueType::Decimal => {
                let numbers = self.numbers(plan.number);
                let scale = numbers.scale.max(2);
                let digits = (numbers.whole_digits.max(1) + scale).max(18);
                plan.precision = Some((digits.min(38), scale.min(37)));
            }
            _ => {}
        }
    }

    /// The plan for a column nobody has touched yet.
    pub fn suggest(&self) -> ColumnPlan {
        let mut plan = ColumnPlan::text(&self.name);
        self.retype(&mut plan, self.suggested_type());
        plan
    }

    /// Why the type is what it is, and what to look out for.
    pub fn evidence(&self, plan: &ColumnPlan) -> Vec<DisplayMessage> {
        let mut out = Vec::new();
        if self.values == 0 {
            out.push(say(
                "workbench.staged_import.evidence.no_values",
                "The column holds no values.",
                &[],
            ));
        } else if plan.ty == ValueType::Text {
            self.text_evidence(&mut out);
        } else {
            self.typed_evidence(plan, &mut out);
        }
        if self.nulls > 0 {
            out.push(say(
                "workbench.staged_import.evidence.nulls",
                "{count} cells are NULL.",
                &[("count", &self.nulls)],
            ));
        }
        if self.empties > 0 {
            out.push(say(
                "workbench.staged_import.evidence.empties",
                "{count} cells hold empty text in quotes. That is not NULL in a text column.",
                &[("count", &self.empties)],
            ));
        }
        if self.errors.count > 0 {
            out.push(say(
                "workbench.staged_import.evidence.errors",
                "{count} cells hold an Excel error, the first is {example} on line {line}.",
                &[
                    ("count", &self.errors.count),
                    ("example", &self.errors.example()),
                    ("line", &self.errors.line()),
                ],
            ));
        }
        out
    }

    fn text_evidence(&self, out: &mut Vec<DisplayMessage>) {
        out.push(say(
            "workbench.staged_import.evidence.longest",
            "The longest value has {count} characters.",
            &[("count", &self.max_chars)],
        ));
        let numbers = self.point.good.max(self.comma.good);
        if self.mostly(numbers) {
            if self.leading_zeros.count > 0 {
                out.push(say(
                    "workbench.staged_import.evidence.leading_zeros",
                    "{count} values start with a zero, such as {example}. As numbers they would lose it.",
                    &[
                        ("count", &self.leading_zeros.count),
                        ("example", &self.leading_zeros.example()),
                    ],
                ));
            } else if self.leading_plus.count > 0 {
                out.push(say(
                    "workbench.staged_import.evidence.leading_plus",
                    "{count} values start with a plus sign, such as {example}. As numbers they would lose it.",
                    &[
                        ("count", &self.leading_plus.count),
                        ("example", &self.leading_plus.example()),
                    ],
                ));
            } else if self.long_numbers.count > 0 {
                out.push(say(
                    "workbench.staged_import.evidence.long_numbers",
                    "{count} values have more than 18 digits, such as {example}. A number column may not hold them.",
                    &[
                        ("count", &self.long_numbers.count),
                        ("example", &self.long_numbers.example()),
                    ],
                ));
            }
        }
        if self.dates > 0 && self.mostly(self.dates) && self.mixed_zones() {
            out.push(say(
                "workbench.staged_import.evidence.mixed_zones",
                "{count} of {total} dates name a time zone and the others do not, so they cannot be compared safely.",
                &[("count", &self.zones.count), ("total", &self.dates)],
            ));
        }
    }

    fn typed_evidence(&self, plan: &ColumnPlan, out: &mut Vec<DisplayMessage>) {
        let (good, miss) = match plan.ty {
            ValueType::Boolean => (self.booleans, &self.not_booleans),
            ValueType::Uuid => (self.uuids, &self.not_uuids),
            ValueType::Integer | ValueType::Decimal => {
                (self.numbers(plan.number).good, &self.not_numbers)
            }
            ValueType::Float => (
                self.numbers(plan.number).good + self.exponents.count,
                &self.not_numbers,
            ),
            ValueType::Date | ValueType::DateTime | ValueType::DateTimeZone => {
                (self.dates + self.compact_dates.count, &self.not_dates)
            }
            ValueType::Text => return,
        };
        out.push(say(
            "workbench.staged_import.evidence.fits",
            "{count} of {total} values fit this type.",
            &[("count", &good), ("total", &self.values)],
        ));
        if good < self.values && miss.count > 0 {
            out.push(say(
                "workbench.staged_import.evidence.misfit",
                "The first that does not fit is {example} on line {line}.",
                &[("example", &miss.example()), ("line", &miss.line())],
            ));
        }
        if plan.ty.is_number() {
            let proof = match plan.number {
                Some(NumberStyle::Comma) => &self.comma.only,
                _ => &self.point.only,
            };
            if proof.count > 0
                && self.proven_style() == plan.number
                && self.two_way_numbers.count > 0
            {
                out.push(say(
                    "workbench.staged_import.evidence.number_proof",
                    "{example} on line {line} can be read only one way, so the others are read the same way.",
                    &[("example", &proof.example()), ("line", &proof.line())],
                ));
            }
            if plan.ty == ValueType::Integer && self.compact_dates.count == self.values {
                out.push(say(
                    "workbench.staged_import.evidence.compact_dates",
                    "Every value could also be a date, such as {example}. Choose the date type if they are dates.",
                    &[("example", &self.compact_dates.example())],
                ));
            }
            if self.leading_zeros.count > 0 {
                out.push(say(
                    "workbench.staged_import.evidence.zeros_lost",
                    "{count} values start with a zero, such as {example}. As numbers they lose it.",
                    &[
                        ("count", &self.leading_zeros.count),
                        ("example", &self.leading_zeros.example()),
                    ],
                ));
            }
        }
        if plan.ty.is_date() {
            self.date_evidence(plan, out);
        }
    }

    fn date_evidence(&self, plan: &ColumnPlan, out: &mut Vec<DisplayMessage>) {
        match self.proven_order() {
            Some(DateOrder::DayFirst) if plan.date_order == Some(DateOrder::DayFirst) => {
                out.push(say(
                    "workbench.staged_import.evidence.day_first",
                    "The day comes first: {example} on line {line} is a date only that way.",
                    &[
                        ("example", &self.only_day_first.example()),
                        ("line", &self.only_day_first.line()),
                    ],
                ));
            }
            Some(DateOrder::MonthFirst) if plan.date_order == Some(DateOrder::MonthFirst) => {
                out.push(say(
                    "workbench.staged_import.evidence.month_first",
                    "The month comes first: {example} on line {line} is a date only that way.",
                    &[
                        ("example", &self.only_month_first.example()),
                        ("line", &self.only_month_first.line()),
                    ],
                ));
            }
            _ => {}
        }
        if self.only_day_first.count > 0 && self.only_month_first.count > 0 {
            out.push(say(
                "workbench.staged_import.evidence.both_orders",
                "The dates disagree: {day} on line {day_line} needs the day first, {month} on line {month_line} needs the month first.",
                &[
                    ("day", &self.only_day_first.example()),
                    ("day_line", &self.only_day_first.line()),
                    ("month", &self.only_month_first.example()),
                    ("month_line", &self.only_month_first.line()),
                ],
            ));
        }
        if self.short_years.count > 0 {
            out.push(say(
                "workbench.staged_import.evidence.short_years",
                "{count} dates have a two digit year, such as {example}. 70 to 99 mean 1970 to 1999, 00 to 69 mean 2000 to 2069.",
                &[
                    ("count", &self.short_years.count),
                    ("example", &self.short_years.example()),
                ],
            ));
        }
        if plan.ty == ValueType::Date && self.times.count > 0 {
            out.push(say(
                "workbench.staged_import.evidence.times_do_not_fit",
                "{count} values have a time of day, such as {example}. A date column cannot hold it.",
                &[
                    ("count", &self.times.count),
                    ("example", &self.times.example()),
                ],
            ));
        }
        if plan.ty == ValueType::DateTime && self.zones.count > 0 {
            out.push(say(
                "workbench.staged_import.evidence.zones_to_utc",
                "{count} values name a time zone, such as {example}. They are stored in UTC.",
                &[
                    ("count", &self.zones.count),
                    ("example", &self.zones.example()),
                ],
            ));
        }
        if plan.ty == ValueType::DateTimeZone && self.zones.count < self.dates {
            out.push(say(
                "workbench.staged_import.evidence.no_zone",
                "{count} values name no time zone. They are stored as UTC.",
                &[("count", &(self.dates - self.zones.count))],
            ));
        }
    }

    fn questions(&self, column: usize, plan: &ColumnPlan, rules: &Rules) -> Vec<Question> {
        let mut out = Vec::new();
        if plan.target.is_none() {
            return out;
        }
        if plan.ty.is_date() && plan.date_order.is_none() {
            let example = [
                &self.two_way_dates,
                &self.only_day_first,
                &self.only_month_first,
            ]
            .into_iter()
            .find(|seen| seen.count > 0);
            if let Some(seen) = example {
                let read = DateText::read(seen.example()).unwrap_or_default();
                let shown = |date: Option<chrono::NaiveDate>| {
                    date.map_or_else(|| "?".to_string(), |d| d.format("%Y-%m-%d").to_string())
                };
                out.push(Question {
                    column,
                    kind: QuestionKind::DateOrder,
                    text: say(
                        "workbench.staged_import.question.date_order",
                        "{column}: is {example} day first ({day_first}) or month first ({month_first})?",
                        &[
                            ("column", &plan.source),
                            ("example", &seen.example()),
                            ("day_first", &shown(read.day_first)),
                            ("month_first", &shown(read.month_first)),
                        ],
                    ),
                });
            }
        }
        if plan.ty.is_number() && plan.number.is_none() {
            let clash = self.point.only.count > 0 && self.comma.only.count > 0;
            let seen = if self.two_way_numbers.count > 0 {
                Some(&self.two_way_numbers)
            } else if clash {
                Some(&self.comma.only)
            } else {
                None
            };
            if let Some(seen) = seen {
                let shown = |style| {
                    values::decimal(seen.example(), style).unwrap_or_else(|| "?".to_string())
                };
                out.push(Question {
                    column,
                    kind: QuestionKind::NumberStyle,
                    text: say(
                        "workbench.staged_import.question.number_style",
                        "{column}: with a decimal point {example} is {point}, with a decimal comma it is {comma}. Which is it?",
                        &[
                            ("column", &plan.source),
                            ("example", &seen.example()),
                            ("point", &shown(NumberStyle::Point)),
                            ("comma", &shown(NumberStyle::Comma)),
                        ],
                    ),
                });
            }
        }
        if plan.ty.is_date() && plan.serial_dates.is_none() && self.serials.count > 0 {
            let day = self
                .serials
                .example()
                .parse::<f64>()
                .ok()
                .and_then(|n| values::serial_date(n, rules.epoch_1904))
                .map_or_else(|| "?".to_string(), |at| at.format("%Y-%m-%d").to_string());
            out.push(Question {
                column,
                kind: QuestionKind::SerialDates,
                text: say(
                    "workbench.staged_import.question.serial_dates",
                    "{column}: {count} values are plain numbers. Is {example} the Excel date {day}?",
                    &[
                        ("column", &plan.source),
                        ("count", &self.serials.count),
                        ("example", &self.serials.example()),
                        ("day", &day),
                    ],
                ),
            });
        }
        out
    }
}

/// Everything still open for `settings`.
pub fn questions(profiles: &[ColumnProfile], settings: &Settings) -> Vec<Question> {
    profiles
        .iter()
        .zip(&settings.columns)
        .enumerate()
        .flat_map(|(i, (profile, plan))| profile.questions(i, plan, &settings.rules))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile(values: &[&str]) -> ColumnProfile {
        let mut out = ColumnProfile::new("c");
        for (i, value) in values.iter().enumerate() {
            out.add(
                i as u64 + 2,
                &Cell::Text((*value).into()),
                &Rules::default(),
                false,
            );
        }
        out
    }

    fn open(profile: &ColumnProfile, plan: ColumnPlan) -> Vec<QuestionKind> {
        let settings = Settings {
            columns: vec![plan],
            ..Settings::default()
        };
        questions(std::slice::from_ref(profile), &settings)
            .into_iter()
            .map(|q| q.kind)
            .collect()
    }

    #[test]
    fn two_way_dates_are_asked_about_and_never_guessed() {
        let found = profile(&["03/04/2024", "05/06/2024"]);
        let plan = found.suggest();
        assert_eq!(plan.ty, ValueType::Date);
        assert_eq!(plan.date_order, None);
        assert_eq!(open(&found, plan.clone()), [QuestionKind::DateOrder]);
        let answered = ColumnPlan {
            date_order: Some(DateOrder::DayFirst),
            ..plan
        };
        assert!(open(&found, answered).is_empty());
    }

    #[test]
    fn one_clear_date_settles_the_order_and_a_clash_does_not() {
        let found = profile(&["03/04/2024", "25/06/2024"]);
        assert_eq!(found.suggest().date_order, Some(DateOrder::DayFirst));
        let clash = profile(&["12/25/2024", "25/06/2024"]);
        let plan = clash.suggest();
        assert_eq!(plan.date_order, None);
        assert_eq!(open(&clash, plan), [QuestionKind::DateOrder]);
    }

    #[test]
    fn a_clear_date_in_the_last_row_counts() {
        let mut values = vec!["03/04/2024"; 5000];
        values.push("04/25/2024");
        assert_eq!(
            profile(&values).suggest().date_order,
            Some(DateOrder::MonthFirst)
        );
    }

    #[test]
    fn codes_stay_text() {
        assert_eq!(profile(&["007", "12"]).suggested_type(), ValueType::Text);
        assert_eq!(profile(&["+4912345678"]).suggested_type(), ValueType::Text);
        assert_eq!(
            profile(&["1234567890123456789"]).suggested_type(),
            ValueType::Text
        );
        assert_eq!(profile(&["0.5", "0"]).suggested_type(), ValueType::Decimal);
    }

    #[test]
    fn two_way_numbers_are_asked_about() {
        let found = profile(&["1,234", "5,678"]);
        let plan = found.suggest();
        assert_eq!(plan.number, None);
        assert_eq!(open(&found, plan), [QuestionKind::NumberStyle]);
        let settled = profile(&["1,234", "5,67"]);
        let plan = settled.suggest();
        assert_eq!(plan.number, Some(NumberStyle::Comma));
        assert_eq!(plan.ty, ValueType::Decimal);
    }

    #[test]
    fn numbers_among_dates_are_asked_about() {
        let found = profile(&["2024-01-02", "45000", "2024-02-03"]);
        let plan = found.suggest();
        assert_eq!(plan.ty, ValueType::Date);
        assert_eq!(open(&found, plan), [QuestionKind::SerialDates]);
    }

    #[test]
    fn a_few_bad_values_do_not_change_the_type() {
        let mut values = vec!["12"; 99];
        values.push("n/a");
        let found = profile(&values);
        assert_eq!(found.suggested_type(), ValueType::Integer);
        assert_eq!(found.not_numbers.first, Some((101, "n/a".into())));
        assert_eq!(profile(&["12", "n/a"]).suggested_type(), ValueType::Text);
    }

    #[test]
    fn json_text_that_looks_like_a_number_stays_text() {
        let mut found = ColumnProfile::new("c");
        found.add(1, &Cell::Quoted("42".into()), &Rules::default(), true);
        assert_eq!(found.suggested_type(), ValueType::Text);
        let mut csv = ColumnProfile::new("c");
        csv.add(1, &Cell::Quoted("42".into()), &Rules::default(), false);
        assert_eq!(csv.suggested_type(), ValueType::Integer);
    }

    #[test]
    fn times_and_zones_pick_the_type() {
        assert_eq!(
            profile(&["2024-01-01 10:00"]).suggested_type(),
            ValueType::DateTime
        );
        assert_eq!(
            profile(&["2024-01-01T10:00Z"]).suggested_type(),
            ValueType::DateTimeZone
        );
        assert_eq!(
            profile(&["2024-01-01T10:00Z", "2024-01-01 10:00"]).suggested_type(),
            ValueType::Text
        );
    }
}
