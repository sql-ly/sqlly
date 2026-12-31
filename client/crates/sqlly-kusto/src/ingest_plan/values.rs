//! One value against one column type: the exact text to send, or why the
//! value would not arrive as it is.

use chrono::{Datelike as _, NaiveDate, TimeDelta, Timelike as _};

use super::reader::{Raw, value_end};

/// Past this many bytes the service cuts a string short and still reports
/// success (the default `MaxValueSize` of the encoding policy).
pub const MAX_VALUE_BYTES: usize = 1024 * 1024;
/// Digits an IEEE 128-bit decimal holds; a cluster keeps all of them.
const DECIMAL_DIGITS: usize = 34;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ScalarType {
    Bool,
    Int,
    Long,
    Real,
    Decimal,
    DateTime,
    TimeSpan,
    Guid,
    Dynamic,
    String,
}

impl ScalarType {
    pub const ALL: [Self; 10] = [
        Self::String,
        Self::Long,
        Self::Int,
        Self::Real,
        Self::Decimal,
        Self::Bool,
        Self::DateTime,
        Self::TimeSpan,
        Self::Guid,
        Self::Dynamic,
    ];

    /// The type's name in KQL.
    pub fn kql(self) -> &'static str {
        match self {
            Self::Bool => "bool",
            Self::Int => "int",
            Self::Long => "long",
            Self::Real => "real",
            Self::Decimal => "decimal",
            Self::DateTime => "datetime",
            Self::TimeSpan => "timespan",
            Self::Guid => "guid",
            Self::Dynamic => "dynamic",
            Self::String => "string",
        }
    }

    /// From a KQL or .NET type name, as schemas report either.
    pub fn parse(name: &str) -> Option<Self> {
        let name = name.trim().to_ascii_lowercase();
        Some(match name.strip_prefix("system.").unwrap_or(&name) {
            "bool" | "boolean" | "sbyte" => Self::Bool,
            "int" | "int32" => Self::Int,
            "long" | "int64" => Self::Long,
            "real" | "double" => Self::Real,
            "decimal" | "data.sqltypes.sqldecimal" => Self::Decimal,
            "datetime" | "date" => Self::DateTime,
            "timespan" | "time" => Self::TimeSpan,
            "guid" | "uuid" | "uniqueid" => Self::Guid,
            "dynamic" | "object" => Self::Dynamic,
            "string" => Self::String,
            _ => return None,
        })
    }
}

/// Why a value cannot be sent as it is. The service would store null, a
/// rounded number or a shortened text without saying so.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Problem {
    /// The text is not a value of the type.
    WrongType,
    /// A whole number, date or decimal outside what the type holds.
    OutOfRange,
    /// More digits than the type keeps.
    LosesDigits,
    /// NaN or infinity.
    NotFinite,
    /// Longer than 1 MB.
    TooLong,
}

/// Something that changes on the way in and is worth telling, but is not an
/// error: Kusto cannot represent it otherwise.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Notes {
    /// JSON null in a string column: stored as an empty string.
    pub null_to_empty: bool,
    /// Empty text in a column that is not a string: stored as null.
    pub empty_to_null: bool,
    /// A date with no time zone, read as UTC.
    pub assumed_utc: bool,
    /// Digits dropped because rounding was allowed.
    pub rounded: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Converted {
    /// `None` is null.
    pub text: Option<String>,
    pub notes: Notes,
}

impl Converted {
    fn plain(text: impl Into<String>) -> Self {
        Self {
            text: Some(text.into()),
            notes: Notes::default(),
        }
    }
}

/// `raw` as the text to send for a column of type `ty`. `allow_rounding`
/// lets a real, a dynamic number or a time lose digits it cannot keep.
pub fn convert(raw: &Raw, ty: ScalarType, allow_rounding: bool) -> Result<Converted, Problem> {
    if ty == ScalarType::String {
        let (text, null) = match raw {
            Raw::Missing | Raw::Null => ("", true),
            Raw::Text(t) | Raw::JsonString(t) | Raw::Json(t) => (t.as_str(), false),
        };
        if text.len() > MAX_VALUE_BYTES {
            return Err(Problem::TooLong);
        }
        let mut converted = Converted::plain(text);
        converted.notes.null_to_empty = null;
        return Ok(converted);
    }
    if ty == ScalarType::Dynamic {
        return dynamic(raw, allow_rounding);
    }
    let text = match raw {
        Raw::Missing | Raw::Null => "",
        Raw::Text(t) | Raw::JsonString(t) | Raw::Json(t) => t.trim(),
    };
    if text.is_empty() {
        return Ok(Converted {
            text: None,
            notes: Notes {
                empty_to_null: matches!(raw, Raw::Text(_) | Raw::JsonString(_)),
                ..Notes::default()
            },
        });
    }
    match ty {
        ScalarType::Bool => match text.to_ascii_lowercase().as_str() {
            "true" | "1" => Ok(Converted::plain("true")),
            "false" | "0" => Ok(Converted::plain("false")),
            _ => Err(Problem::WrongType),
        },
        ScalarType::Int => whole(text).and_then(|n| {
            i32::try_from(n)
                .map(|n| Converted::plain(n.to_string()))
                .map_err(|_| Problem::OutOfRange)
        }),
        ScalarType::Long => whole(text).map(|n| Converted::plain(n.to_string())),
        ScalarType::Real => real(text, allow_rounding),
        ScalarType::Decimal => decimal(text).map(Converted::plain),
        ScalarType::DateTime => datetime(text, allow_rounding),
        ScalarType::TimeSpan => timespan(text, allow_rounding),
        ScalarType::Guid => uuid::Uuid::parse_str(text)
            .map(|id| Converted::plain(id.hyphenated().to_string()))
            .map_err(|_| Problem::WrongType),
        ScalarType::Dynamic | ScalarType::String => unreachable!("handled above"),
    }
}

/// A number's text split up: sign, digits without leading or trailing
/// zeros, and the power of ten of the first digit.
struct Digits {
    negative: bool,
    digits: String,
    /// `digits` reads `0.<digits> * 10^scale`.
    scale: i64,
}

fn number(text: &str) -> Option<Digits> {
    let (negative, body) = match text.as_bytes().first()? {
        b'-' => (true, &text[1..]),
        b'+' => (false, &text[1..]),
        _ => (false, text),
    };
    let (mantissa, exponent) = match body.find(['e', 'E']) {
        Some(at) => (&body[..at], body[at + 1..].parse::<i32>().ok()?),
        None => (body, 0),
    };
    let (int, frac) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    if int.is_empty() && frac.is_empty()
        || !int.bytes().chain(frac.bytes()).all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let all = format!("{int}{frac}");
    let leading = all.len() - all.trim_start_matches('0').len();
    let digits = all.trim_matches('0').to_string();
    let scale = if digits.is_empty() {
        0
    } else {
        int.len() as i64 - leading as i64 + i64::from(exponent)
    };
    Some(Digits {
        negative,
        digits,
        scale,
    })
}

/// Not `+1`, `.5` or `5.`, which parsers disagree about.
fn is_plain(text: &str) -> bool {
    !text.starts_with(['+', '.'])
        && !text.starts_with("-.")
        && !text.contains(".e")
        && !text.contains(".E")
        && !text.ends_with('.')
}

/// A whole number, also written `42.0`; never by rounding.
fn whole(text: &str) -> Result<i64, Problem> {
    if let Ok(n) = text.parse::<i64>() {
        return Ok(n);
    }
    let parts = number(text).ok_or(Problem::WrongType)?;
    if text.contains(['e', 'E']) || parts.digits.len() as i64 > parts.scale.max(0) {
        return Err(Problem::WrongType);
    }
    let int = text.split('.').next().unwrap_or(text);
    int.parse().map_err(|_| Problem::OutOfRange)
}

fn real(text: &str, allow_rounding: bool) -> Result<Converted, Problem> {
    let lower = text.to_ascii_lowercase();
    if matches!(
        lower.trim_start_matches(['+', '-']),
        "nan" | "inf" | "infinity"
    ) {
        return Err(Problem::NotFinite);
    }
    let written = number(text).ok_or(Problem::WrongType)?;
    let value: f64 = text.parse().map_err(|_| Problem::WrongType)?;
    if !value.is_finite() {
        return Err(Problem::OutOfRange);
    }
    // The shortest text that names this float: when its digits are not the
    // file's digits, the float is a different number.
    let shortest = format!("{value:e}");
    let kept = number(&shortest).is_some_and(|k| {
        k.digits == written.digits && k.scale == written.scale && k.negative == written.negative
    });
    if !kept && !allow_rounding {
        return Err(Problem::LosesDigits);
    }
    let mut converted = Converted::plain(if kept && is_plain(text) {
        text.to_string()
    } else {
        shortest
    });
    converted.notes.rounded = !kept;
    Ok(converted)
}

/// A decimal as plain digits, exponent written out.
fn decimal(text: &str) -> Result<String, Problem> {
    let parts = number(text).ok_or(Problem::WrongType)?;
    if !text.contains(['e', 'E']) {
        // Trailing zeros count: the column keeps them.
        let digits = text.bytes().filter(u8::is_ascii_digit).count();
        return if digits > DECIMAL_DIGITS && parts.digits.len() > DECIMAL_DIGITS {
            Err(Problem::LosesDigits)
        } else if digits > DECIMAL_DIGITS || !is_plain(text) {
            plain_decimal(&parts)
        } else {
            Ok(text.to_string())
        };
    }
    plain_decimal(&parts)
}

fn plain_decimal(parts: &Digits) -> Result<String, Problem> {
    let count = parts.digits.len() as i64;
    if count == 0 {
        return Ok("0".to_string());
    }
    if count as usize > DECIMAL_DIGITS {
        return Err(Problem::LosesDigits);
    }
    let limit = DECIMAL_DIGITS as i64;
    if parts.scale > limit || count - parts.scale > limit {
        return Err(Problem::OutOfRange);
    }
    let sign = if parts.negative { "-" } else { "" };
    let digits = &parts.digits;
    Ok(if parts.scale <= 0 {
        format!("{sign}0.{}{digits}", "0".repeat(-parts.scale as usize))
    } else if parts.scale >= count {
        format!(
            "{sign}{digits}{}",
            "0".repeat((parts.scale - count) as usize)
        )
    } else {
        let (int, frac) = digits.split_at(parts.scale as usize);
        format!("{sign}{int}.{frac}")
    })
}

/// Fraction digits as 100-nanosecond ticks.
fn ticks(fraction: &str, allow_rounding: bool) -> Result<(u32, bool), Problem> {
    if !fraction.bytes().all(|b| b.is_ascii_digit()) {
        return Err(Problem::WrongType);
    }
    let (kept, dropped) = fraction.split_at(fraction.len().min(7));
    let lossy = dropped.bytes().any(|b| b != b'0');
    if lossy && !allow_rounding {
        return Err(Problem::LosesDigits);
    }
    let ticks = format!("{kept:0<7}")
        .parse()
        .map_err(|_| Problem::WrongType)?;
    Ok((ticks, lossy))
}

/// `hh`, `mm` or `ss`: exactly two digits.
fn two(text: &str) -> Result<u32, Problem> {
    if text.len() == 2 && text.bytes().all(|b| b.is_ascii_digit()) {
        text.parse().map_err(|_| Problem::WrongType)
    } else {
        Err(Problem::WrongType)
    }
}

/// `hh:mm[:ss[.fff]]`
fn clock(text: &str, allow_rounding: bool) -> Result<([u32; 3], u32, bool), Problem> {
    let mut parts = text.split(':');
    let hours = two(parts.next().unwrap_or_default())?;
    let minutes = two(parts.next().ok_or(Problem::WrongType)?)?;
    let (seconds, (fraction, lossy)) = match parts.next() {
        None => (0, (0, false)),
        Some(rest) => {
            let (seconds, fraction) = match rest.split_once('.') {
                Some((_, "")) => return Err(Problem::WrongType),
                Some((seconds, fraction)) => (seconds, fraction),
                None => (rest, ""),
            };
            (two(seconds)?, ticks(fraction, allow_rounding)?)
        }
    };
    if parts.next().is_some() {
        return Err(Problem::WrongType);
    }
    if hours > 23 || minutes > 59 || seconds > 59 {
        return Err(Problem::OutOfRange);
    }
    Ok(([hours, minutes, seconds], fraction, lossy))
}

/// ISO 8601 only: `03/04/2026` means two different days, so it is refused
/// rather than guessed.
fn datetime(text: &str, allow_rounding: bool) -> Result<Converted, Problem> {
    let wrong = Problem::WrongType;
    let date = text.get(..10).ok_or(wrong)?;
    let bytes = date.as_bytes();
    if bytes[4] != b'-' || bytes[7] != b'-' {
        return Err(wrong);
    }
    let part = |range: std::ops::Range<usize>| -> Result<u32, Problem> {
        let part = date.get(range).ok_or(wrong)?;
        if part.bytes().all(|b| b.is_ascii_digit()) {
            part.parse().map_err(|_| wrong)
        } else {
            Err(wrong)
        }
    };
    let day = NaiveDate::from_ymd_opt(part(0..4)? as i32, part(5..7)?, part(8..10)?)
        .ok_or(Problem::OutOfRange)?;
    let rest = &text[10..];
    let (time, offset) = match rest.as_bytes().first() {
        None => ("00:00", None),
        Some(b'T' | b't' | b' ') => {
            let rest = &rest[1..];
            if let Some(time) = rest.strip_suffix(['Z', 'z']) {
                (time, Some(0))
            } else if let Some(at) = rest.rfind(['+', '-']) {
                let zone = &rest[at + 1..];
                let (hours, minutes) = match zone.split_once(':') {
                    Some((hours, minutes)) => (two(hours)?, two(minutes)?),
                    None if zone.len() == 4 && zone.is_ascii() => {
                        (two(&zone[..2])?, two(&zone[2..])?)
                    }
                    None => (two(zone)?, 0),
                };
                if hours > 14 || minutes > 59 {
                    return Err(Problem::OutOfRange);
                }
                let seconds = i64::from(hours * 60 + minutes) * 60;
                let east = rest.as_bytes()[at] == b'+';
                (&rest[..at], Some(if east { seconds } else { -seconds }))
            } else {
                (rest, None)
            }
        }
        Some(_) => return Err(wrong),
    };
    let ([hours, minutes, seconds], fraction, lossy) = clock(time.trim_end(), allow_rounding)?;
    let local = day
        .and_hms_opt(hours, minutes, seconds)
        .ok_or(Problem::OutOfRange)?;
    let utc = local
        .checked_sub_signed(TimeDelta::seconds(offset.unwrap_or(0)))
        .ok_or(Problem::OutOfRange)?;
    if !(1..=9999).contains(&utc.year()) {
        return Err(Problem::OutOfRange);
    }
    let mut converted = Converted::plain(format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{fraction:07}Z",
        utc.year(),
        utc.month(),
        utc.day(),
        utc.hour(),
        utc.minute(),
        utc.second()
    ));
    // A date alone names no moment either, but there is nothing to shift.
    converted.notes.assumed_utc = offset.is_none() && !rest.is_empty();
    converted.notes.rounded = lossy;
    Ok(converted)
}

/// `[-][d.]hh:mm[:ss[.fffffff]]`
fn timespan(text: &str, allow_rounding: bool) -> Result<Converted, Problem> {
    let (sign, body) = match text.strip_prefix('-') {
        Some(body) => ("-", body),
        None => ("", text),
    };
    let colon = body.find(':').ok_or(Problem::WrongType)?;
    let (days, time) = match body[..colon].split_once('.') {
        Some((days, _)) => (days, &body[days.len() + 1..]),
        None => ("0", body),
    };
    if days.is_empty() || !days.bytes().all(|b| b.is_ascii_digit()) {
        return Err(Problem::WrongType);
    }
    let days: u32 = days.parse().map_err(|_| Problem::OutOfRange)?;
    // The type could hold 10675198 days, but a load stores null from eight
    // digits on.
    if days > 9_999_999 {
        return Err(Problem::OutOfRange);
    }
    let ([hours, minutes, seconds], fraction, lossy) = clock(time, allow_rounding)?;
    let mut converted = Converted::plain(format!(
        "{sign}{days}.{hours:02}:{minutes:02}:{seconds:02}.{fraction:07}"
    ));
    converted.notes.rounded = lossy;
    Ok(converted)
}

fn dynamic(raw: &Raw, allow_rounding: bool) -> Result<Converted, Problem> {
    let (json, empty) = match raw {
        Raw::Missing | Raw::Null => (None, false),
        Raw::Text(t) if t.trim().is_empty() => (None, true),
        Raw::Json(t) => (Some(t.trim().to_string()), false),
        // Text that is JSON is that JSON; any other text is a JSON string.
        Raw::Text(t) if serde_json::from_str::<serde::de::IgnoredAny>(t).is_ok() => {
            (Some(t.trim().to_string()), false)
        }
        // A JSON string stays one, even when it spells a number.
        Raw::Text(t) | Raw::JsonString(t) => (
            Some(serde_json::Value::String(t.clone()).to_string()),
            false,
        ),
    };
    let mut notes = Notes {
        empty_to_null: empty,
        ..Notes::default()
    };
    let Some(json) = json else {
        return Ok(Converted { text: None, notes });
    };
    if json.len() > MAX_VALUE_BYTES {
        return Err(Problem::TooLong);
    }
    if !numbers_survive(&json) {
        if !allow_rounding {
            return Err(Problem::LosesDigits);
        }
        notes.rounded = true;
    }
    Ok(Converted {
        text: Some(json),
        notes,
    })
}

/// Whether every number inside a JSON value fits what a dynamic value keeps:
/// a 64-bit whole number, except the lowest one, or a double.
fn numbers_survive(json: &str) -> bool {
    let bytes = json.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => i = value_end(bytes, i),
            b'-' | b'0'..=b'9' => {
                let end = value_end(bytes, i);
                let token = &json[i..end];
                let whole_number = !token.contains(['.', 'e', 'E']);
                if whole_number && token.parse::<i64>().map_or(true, |n| n == i64::MIN)
                    || !whole_number && (real(token, false).is_err() || !reads_exactly(token))
                {
                    return false;
                }
                i = end;
            }
            _ => i += 1,
        }
    }
    true
}

/// Whether the service reads a fraction inside JSON as the nearest double.
/// Unlike for a real column it computes digits times a power of ten, which is
/// exact only while both fit a double. Past that, about one number in three
/// comes out one unit off in its last place.
fn reads_exactly(token: &str) -> bool {
    let (mantissa, exponent) = match token.find(['e', 'E']) {
        Some(at) => (&token[..at], token[at + 1..].parse::<i64>()),
        None => (token, Ok(0)),
    };
    let fraction = mantissa.split_once('.').map_or(0, |(_, f)| f.len()) as i64;
    let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    let small = digits.parse::<u64>().is_ok_and(|n| n <= 1 << 53);
    small && exponent.is_ok_and(|e| (e - fraction).abs() <= 22)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn send(text: &str, ty: ScalarType) -> Result<Option<String>, Problem> {
        convert(&Raw::Text(text.into()), ty, false).map(|c| c.text)
    }

    fn some(text: &str) -> Result<Option<String>, Problem> {
        Ok(Some(text.to_string()))
    }

    #[test]
    fn whole_numbers_keep_all_64_bits() {
        use ScalarType::{Int, Long};
        for n in ["9223372036854775807", "-9223372036854775808", "0"] {
            assert_eq!(send(n, Long), some(n));
        }
        assert_eq!(send("9007199254740993", Long), some("9007199254740993"));
        assert_eq!(send("42.0", Long), some("42"));
        assert_eq!(send("9223372036854775808", Long), Err(Problem::OutOfRange));
        assert_eq!(send("1.5", Long), Err(Problem::WrongType));
        assert_eq!(send("1,000", Long), Err(Problem::WrongType));
        assert_eq!(send("2147483648", Int), Err(Problem::OutOfRange));
        assert_eq!(send("-2147483648", Int), some("-2147483648"));
    }

    #[test]
    fn a_real_is_sent_only_when_it_is_the_same_number() {
        use ScalarType::Real;
        for text in [
            "0.1",
            "0.30000000000000004",
            "1.7976931348623157e308",
            "5e-324",
            "-0.0",
            "100",
            "1.10",
        ] {
            let sent = send(text, Real).unwrap().unwrap();
            assert_eq!(
                sent.parse::<f64>().unwrap().to_bits(),
                text.parse::<f64>().unwrap().to_bits(),
                "{text}"
            );
        }
        assert_eq!(
            send("0.12345678901234567890123", Real),
            Err(Problem::LosesDigits)
        );
        assert_eq!(send("9007199254740993", Real), Err(Problem::LosesDigits));
        assert_eq!(send("1e999", Real), Err(Problem::OutOfRange));
        assert_eq!(send("NaN", Real), Err(Problem::NotFinite));
        assert_eq!(send("1,5", Real), Err(Problem::WrongType));
        let rounded = convert(&Raw::Text("9007199254740993".into()), Real, true).unwrap();
        assert!(rounded.notes.rounded);
    }

    #[test]
    fn decimals_are_never_floats() {
        use ScalarType::Decimal;
        let long = "1234567890123456789012345678.901234";
        assert_eq!(send(long, Decimal), some(long));
        assert_eq!(send("1.10", Decimal), some("1.10"));
        assert_eq!(send("-1.5e-3", Decimal), some("-0.0015"));
        assert_eq!(send("12e2", Decimal), some("1200"));
        assert_eq!(send("1.25e1", Decimal), some("12.5"));
        assert_eq!(send(&"9".repeat(40), Decimal), Err(Problem::LosesDigits));
        assert_eq!(send("1e99", Decimal), Err(Problem::OutOfRange));
    }

    #[test]
    fn times_are_utc_to_the_tick_and_never_guessed() {
        use ScalarType::DateTime;
        for (text, sent) in [
            ("2026-12-24", "2026-12-24T00:00:00.0000000Z"),
            ("2026-12-24 10:05", "2026-12-24T10:05:00.0000000Z"),
            (
                "2026-12-24T10:05:06.1234567Z",
                "2026-12-24T10:05:06.1234567Z",
            ),
            ("2026-12-24T01:00:00+02:00", "2026-12-23T23:00:00.0000000Z"),
            ("2026-12-31T23:30:00.5-0130", "2027-01-01T01:00:00.5000000Z"),
            ("0001-01-01T00:00:00Z", "0001-01-01T00:00:00.0000000Z"),
        ] {
            assert_eq!(send(text, DateTime), some(sent), "{text}");
        }
        assert_eq!(
            send("2026-12-24T10:05:06.123456789Z", DateTime),
            Err(Problem::LosesDigits)
        );
        assert_eq!(send("03/04/2026", DateTime), Err(Problem::WrongType));
        assert_eq!(send("2026-02-30", DateTime), Err(Problem::OutOfRange));
        assert_eq!(
            send("0001-01-01T00:00:00+01:00", DateTime),
            Err(Problem::OutOfRange)
        );
        // A date cut inside a multi-byte character must not panic.
        assert_eq!(send("2026-12-é4", DateTime), Err(Problem::WrongType));
        assert_eq!(
            send("2026-12-24T10:00+é1", DateTime),
            Err(Problem::WrongType)
        );
        let local = convert(&Raw::Text("2026-12-24 10:05".into()), DateTime, false).unwrap();
        assert!(local.notes.assumed_utc);
    }

    #[test]
    fn timespans_and_guids() {
        use ScalarType::{Guid, TimeSpan};
        assert_eq!(send("1.02:03:04.5", TimeSpan), some("1.02:03:04.5000000"));
        assert_eq!(send("-00:00:01", TimeSpan), some("-0.00:00:01.0000000"));
        assert_eq!(send("25:00:00", TimeSpan), Err(Problem::OutOfRange));
        assert_eq!(
            send("-9999999.23:59:59.9999999", TimeSpan),
            some("-9999999.23:59:59.9999999")
        );
        assert_eq!(
            send("10000000.00:00:00", TimeSpan),
            Err(Problem::OutOfRange)
        );
        assert_eq!(send("90", TimeSpan), Err(Problem::WrongType));
        assert_eq!(
            send("{74BE27DE-1E4E-49D9-B579-FE0B331D3642}", Guid),
            some("74be27de-1e4e-49d9-b579-fe0b331d3642")
        );
    }

    #[test]
    fn null_and_empty_are_told_apart_where_kusto_can() {
        let null = convert(&Raw::Null, ScalarType::String, false).unwrap();
        assert_eq!(null.text.as_deref(), Some(""));
        assert!(null.notes.null_to_empty);
        let empty = convert(&Raw::Text(String::new()), ScalarType::String, false).unwrap();
        assert!(!empty.notes.null_to_empty);
        let blank = convert(&Raw::Text(" ".into()), ScalarType::String, false).unwrap();
        assert_eq!(blank.text.as_deref(), Some(" "));
        let empty = convert(&Raw::Text(String::new()), ScalarType::Long, false).unwrap();
        assert_eq!(empty.text, None);
        assert!(empty.notes.empty_to_null);
    }

    #[test]
    fn dynamic_keeps_what_the_json_said() {
        use ScalarType::Dynamic;
        let json = r#"{ "a": [1, 9223372036854775807], "s": "9223372036854775808" }"#;
        assert_eq!(send(json, Dynamic), some(json));
        assert_eq!(send("not json", Dynamic), some("\"not json\""));
        let text = convert(&Raw::JsonString("123".into()), Dynamic, false).unwrap();
        assert_eq!(text.text.as_deref(), Some("\"123\""));
        assert_eq!(
            send(r#"{"a":9223372036854775808}"#, Dynamic),
            Err(Problem::LosesDigits)
        );
        assert_eq!(
            send(r#"[0.12345678901234567890123]"#, Dynamic),
            Err(Problem::LosesDigits)
        );
        for changed in [
            "[-9223372036854775808]",
            "[0.30000000000000004]",
            "[1.7976931348623157e308]",
            // Halfway between two texts of the same length: reads back as either.
            "[9007199254740992e-1]",
        ] {
            assert_eq!(send(changed, Dynamic), Err(Problem::LosesDigits));
        }
        for kept in ["[0.1, -12.5, 1.10]", "[1e22, 9007199254740992e1]"] {
            assert_eq!(send(kept, Dynamic), some(kept));
        }
    }

    #[test]
    fn a_string_the_service_would_cut_is_refused() {
        let fits = "é".repeat(MAX_VALUE_BYTES / 2);
        assert!(send(&fits, ScalarType::String).is_ok());
        assert_eq!(
            send(&format!("{fits}x"), ScalarType::String),
            Err(Problem::TooLong)
        );
    }
}
