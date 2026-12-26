//! Saying why two values differ. A hint never changes a verdict.

use serde::{Deserialize, Serialize};

use super::canon::Decimal;
use super::rules::{Digits, Kind, Rounding};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Hint {
    EmptyAndNull,
    TrailingSpaces,
    LetterCase,
    LineEndings,
    /// One value is the start of the other.
    CutShort,
    Rounded,
    TimePrecision,
    /// The same moment shifted by a whole number of quarter hours.
    TimeShift,
}

pub fn explain(kind: Kind, a: Option<&[u8]>, b: Option<&[u8]>) -> Option<Hint> {
    let (a, b) = match (a, b) {
        (None, Some(value)) | (Some(value), None) => {
            return (value.is_empty() || value == b"|").then_some(Hint::EmptyAndNull);
        }
        (Some(a), Some(b)) => (a, b),
        (None, None) => return None,
    };
    let (Ok(a), Ok(b)) = (std::str::from_utf8(a), std::str::from_utf8(b)) else {
        return (a.starts_with(b) || b.starts_with(a)).then_some(Hint::CutShort);
    };
    match kind {
        Kind::Text | Kind::Binary => {
            let line = |s: &str| s.replace("\r\n", "\n");
            if a.trim_end_matches(' ') == b.trim_end_matches(' ') {
                Some(Hint::TrailingSpaces)
            } else if a.to_lowercase() == b.to_lowercase() {
                Some(Hint::LetterCase)
            } else if line(a) == line(b) {
                Some(Hint::LineEndings)
            } else if !a.is_empty() && !b.is_empty() && (a.starts_with(b) || b.starts_with(a)) {
                Some(Hint::CutShort)
            } else {
                None
            }
        }
        Kind::Number => {
            let (x, y) = (Decimal::parse(a)?, Decimal::parse(b)?);
            let decimals = |s: &str| s.split_once('.').map_or(0, |(_, f)| f.len());
            let digits = u8::try_from(decimals(a).min(decimals(b))).ok()?;
            [Rounding::Round, Rounding::Truncate]
                .into_iter()
                .any(|mode| {
                    let d = Digits { digits, mode };
                    x.rounded(d) == y.rounded(d)
                })
                .then_some(Hint::Rounded)
        }
        Kind::Timestamp | Kind::Instant { .. } | Kind::ZonedInstant => {
            let parse = |s: &str| {
                chrono::NaiveDateTime::parse_from_str(s.get(..29)?, "%Y-%m-%d %H:%M:%S%.f").ok()
            };
            let gap = (parse(a)? - parse(b)?).num_nanoseconds()?.abs();
            const QUARTER: i64 = 900 * 1_000_000_000;
            if gap > 0 && gap < 1_000_000_000 {
                Some(Hint::TimePrecision)
            } else if gap > 0 && gap % QUARTER == 0 && gap <= 56 * QUARTER {
                Some(Hint::TimeShift)
            } else {
                None
            }
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hint(kind: Kind, a: &str, b: &str) -> Option<Hint> {
        explain(kind, Some(a.as_bytes()), Some(b.as_bytes()))
    }

    #[test]
    fn known_causes_are_named() {
        assert_eq!(
            explain(Kind::Text, None, Some(b"")),
            Some(Hint::EmptyAndNull)
        );
        assert_eq!(explain(Kind::Text, None, Some(b"x")), None);
        assert_eq!(hint(Kind::Text, "AB   ", "AB"), Some(Hint::TrailingSpaces));
        assert_eq!(hint(Kind::Text, "Ab", "AB"), Some(Hint::LetterCase));
        assert_eq!(hint(Kind::Text, "abcdef", "abc"), Some(Hint::CutShort));
        assert_eq!(hint(Kind::Text, "a\r\nb", "a\nb"), Some(Hint::LineEndings));
        assert_eq!(hint(Kind::Number, "1.005", "1.01"), Some(Hint::Rounded));
        assert_eq!(hint(Kind::Number, "1.005", "1"), Some(Hint::Rounded));
        assert_eq!(hint(Kind::Number, "1", "2"), None);
        let t = Kind::Timestamp;
        assert_eq!(
            hint(
                t,
                "2024-01-01 10:00:00.123456789",
                "2024-01-01 10:00:00.123000000"
            ),
            Some(Hint::TimePrecision)
        );
        assert_eq!(
            hint(
                t,
                "2024-01-01 10:00:00.000000000",
                "2024-01-01 12:00:00.000000000"
            ),
            Some(Hint::TimeShift)
        );
        assert_eq!(
            hint(
                t,
                "2024-01-01 10:00:00.000000000",
                "2024-03-01 10:00:00.000000000"
            ),
            None
        );
    }
}
