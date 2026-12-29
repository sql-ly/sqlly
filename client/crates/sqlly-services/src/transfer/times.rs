//! Dates and times on their way into another engine.
//!
//! A value with a time zone keeps its moment: SQL Server and Oracle get the
//! offset spelled their way, MySQL and ClickHouse, whose types hold none, get
//! UTC. PostgreSQL checks its values itself (`pg::insert`), and the remaining
//! engines take the text as it is.

use chrono::{DateTime, Datelike as _, FixedOffset, SubsecRound as _, Timelike as _, Utc};
use sqlly_core::CellValue;
use sqlly_lang::sqlmodel::{ConnectionKind, Dialect, LogicalType};

use super::plan::{TransferPlan, TransferTable, column_type};

pub struct Times {
    columns: Vec<LogicalType>,
    target: ConnectionKind,
    keep_offset: bool,
}

/// The moment could not be read, so it could not be kept either.
#[derive(Debug, PartialEq, Eq)]
pub struct Unreadable;

impl Times {
    pub fn new(plan: &TransferPlan, table: &TransferTable) -> Self {
        let columns = table.columns.iter();
        Self {
            columns: columns.map(|c| column_type(plan, c).logical).collect(),
            target: plan.target.connection_kind(),
            // There the offset is part of the value; elsewhere it is only the
            // session's.
            keep_offset: matches!(plan.source.family(), Dialect::SqlServer | Dialect::Oracle),
        }
    }

    /// Whether moments lose their offset on the way, but stay the same moment.
    pub fn stored_as_utc(&self) -> bool {
        let utc = matches!(
            self.target,
            ConnectionKind::MySqlWire | ConnectionKind::ClickHouseHttp
        );
        utc && self.columns.contains(&LogicalType::DateTimeOffset)
    }

    pub fn is_decimal(&self, column: usize) -> bool {
        self.columns.get(column) == Some(&LogicalType::Decimal)
    }

    /// Columns without a zone. In a session set to UTC, a `TIMESTAMP` of MySQL
    /// would take them for UTC.
    pub fn local(&self) -> impl Iterator<Item = usize> {
        let columns = self.columns.iter().enumerate();
        columns.filter_map(|(at, column)| (*column == LogicalType::DateTime).then_some(at))
    }

    /// The text for a value the target would not read as it is, and whether it
    /// will be rounded to microseconds.
    pub fn convert(
        &self,
        column: usize,
        value: &CellValue,
    ) -> Result<Option<(String, bool)>, Unreadable> {
        let CellValue::String(text) = value else {
            return Ok(None);
        };
        let tenths_of_microseconds =
            matches!(self.target, ConnectionKind::Tds | ConnectionKind::OracleNet);
        let utc = matches!(
            self.target,
            ConnectionKind::MySqlWire | ConnectionKind::ClickHouseHttp
        );
        if !tenths_of_microseconds && !utc {
            return Ok(None);
        }
        match self.columns.get(column) {
            Some(LogicalType::DateTimeOffset) => {
                let moment = moment(text).ok_or(Unreadable)?;
                Ok(Some(if utc {
                    let rounded = moment.nanosecond() % 1000 != 0;
                    let text = moment
                        .with_timezone(&Utc)
                        .round_subsecs(6)
                        .format("%Y-%m-%d %H:%M:%S%.6f");
                    (text.to_string(), rounded)
                } else if self.keep_offset {
                    (with_offset(moment), false)
                } else {
                    (with_offset(moment.to_utc().fixed_offset()), false)
                }))
            }
            // A time of day with an offset has no place in a plain `time`.
            Some(LogicalType::Time) if text.get(1..).is_some_and(|t| t.contains(['+', '-'])) => {
                Err(Unreadable)
            }
            Some(LogicalType::DateTime | LogicalType::Time) => {
                let Some((whole, fraction)) = text.rsplit_once('.') else {
                    return Ok(None);
                };
                let digits = fraction.trim_end_matches('0');
                if fraction.len() <= 6 || !fraction.bytes().all(|b| b.is_ascii_digit()) {
                    return Ok(None);
                }
                let text = match digits {
                    "" => whole.to_string(),
                    digits => format!("{whole}.{digits}"),
                };
                Ok(Some((text, utc && digits.len() > 6)))
            }
            _ => Ok(None),
        }
    }
}

fn moment(text: &str) -> Option<DateTime<FixedOffset>> {
    let text = text.replacen('T', " ", 1);
    let moment = DateTime::parse_from_str(&text, "%Y-%m-%d %H:%M:%S%.f %#z").ok()?;
    (1..=9999)
        .contains(&moment.to_utc().year())
        .then_some(moment)
}

/// `2026-01-02 03:04:05.1234567 +05:30`, as SQL Server and the session formats
/// of the Oracle sink read it.
fn with_offset(moment: DateTime<FixedOffset>) -> String {
    format!(
        "{}.{:07} {}",
        moment.format("%Y-%m-%d %H:%M:%S"),
        moment.nanosecond() / 100,
        moment.format("%:z")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use LogicalType::{DateTime as Local, DateTimeOffset as Moment, Text, Time};

    fn converted(
        target: ConnectionKind,
        keep_offset: bool,
        column: LogicalType,
        text: &str,
    ) -> Result<Option<(String, bool)>, Unreadable> {
        let times = Times {
            columns: vec![column],
            target,
            keep_offset,
        };
        times.convert(0, &CellValue::String(text.into()))
    }

    #[test]
    fn a_moment_stays_the_same_moment() {
        use ConnectionKind::{MySqlWire, PostgresWire, Tds};
        for (target, keep, text, expected) in [
            (
                Tds,
                false,
                "2026-07-02 03:04:05.5+05:30",
                "2026-07-01 21:34:05.5000000 +00:00",
            ),
            (
                Tds,
                false,
                "2026-07-02 03:04:05+00",
                "2026-07-02 03:04:05.0000000 +00:00",
            ),
            (
                Tds,
                true,
                "2026-07-02T03:04:05.123456700+05:30",
                "2026-07-02 03:04:05.1234567 +05:30",
            ),
            (
                MySqlWire,
                false,
                "2026-07-02 03:04:05.5+05:30",
                "2026-07-01 21:34:05.500000",
            ),
            (
                MySqlWire,
                false,
                "2026-12-31 23:30:00-01",
                "2027-01-01 00:30:00.000000",
            ),
        ] {
            let got = converted(target, keep, Moment, text);
            assert_eq!(got, Ok(Some((expected.into(), false))), "{text}");
        }
        for unreadable in [
            "infinity",
            "0044-03-15 01:02:03+00 BC",
            "2026-07-02 03:04:05",
        ] {
            assert_eq!(
                converted(MySqlWire, false, Moment, unreadable),
                Err(Unreadable)
            );
        }
        assert_eq!(converted(PostgresWire, false, Moment, "infinity"), Ok(None));
    }

    #[test]
    fn a_fraction_is_cut_only_of_zeros() {
        use ConnectionKind::{MySqlWire, Tds};
        let time = |target, text| converted(target, false, Time, text).unwrap();
        assert_eq!(
            time(Tds, "03:04:05.123456700"),
            Some(("03:04:05.1234567".into(), false))
        );
        assert_eq!(
            time(MySqlWire, "03:04:05.123456700"),
            Some(("03:04:05.1234567".into(), true))
        );
        assert_eq!(
            time(MySqlWire, "03:04:05.123456000"),
            Some(("03:04:05.123456".into(), false))
        );
        assert_eq!(time(MySqlWire, "03:04:05.5"), None);
        let nanos = "2026-07-02 03:04:05.123456789+00";
        assert!(
            converted(MySqlWire, false, Moment, nanos)
                .unwrap()
                .unwrap()
                .1
        );
        assert_eq!(
            converted(Tds, false, Local, "2026-07-02 03:04:05"),
            Ok(None)
        );
        assert_eq!(converted(Tds, false, Text, "v1.1234567890"), Ok(None));
        assert_eq!(converted(MySqlWire, false, Time, "-12:30:00"), Ok(None));
        assert_eq!(
            converted(MySqlWire, false, Time, "03:04:05+02"),
            Err(Unreadable)
        );
    }
}
