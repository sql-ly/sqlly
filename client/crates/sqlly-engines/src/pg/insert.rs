//! Rows for an `INSERT` whose values come from another database.
//!
//! The server reads an untyped parameter of an `INSERT` as the type of its
//! target column. Every value is therefore sent as text, and the column's own
//! type reads it: exact for `numeric`, and right for `integer`, `uuid`, enums
//! or arrays alike. What PostgreSQL would accept but silently store as
//! something else is refused before it is sent.

use bytes::BytesMut;
use sqlly_core::{SqlParam, StudioError, StudioResult};
use tokio_postgres::types::{Format, IsNull, Kind, ToSql, Type, to_sql_checked};

use super::{PgClient, to_query_error};

/// What an insert wrote. `rounded` holds the columns (by position) whose times
/// had more than the six decimal places PostgreSQL keeps.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Inserted {
    pub rows: u64,
    pub rounded: Vec<usize>,
}

/// Why nothing was inserted; `column` is its position in the column list.
#[derive(Debug)]
pub enum InsertError {
    /// The column would hold something else than the source.
    WouldChange {
        column: usize,
        value: String,
        data_type: String,
    },
    /// The server refused a value or the statement.
    Refused {
        column: Option<usize>,
        error: StudioError,
    },
}

/// The target's column types, with length or precision. `select` reads the
/// columns in the order of the insert; it is prepared, never run.
pub async fn insert_columns(client: &PgClient, select: &str) -> StudioResult<Vec<(Type, i32)>> {
    let statement = client
        .client
        .prepare(select)
        .await
        .map_err(to_query_error)?;
    let columns = statement.columns().iter();
    Ok(columns
        .map(|column| (column.type_().clone(), column.type_modifier()))
        .collect())
}

/// Run a multi-row `INSERT … VALUES ($1, $2), …`. No safety policy.
pub async fn insert_rows_on_client(
    client: &PgClient,
    sql: &str,
    params: &[SqlParam],
    columns: &[(Type, i32)],
) -> Result<Inserted, InsertError> {
    let mut rounded = Vec::new();
    let mut values = Vec::with_capacity(params.len());
    for (i, param) in params.iter().enumerate() {
        let column = i % columns.len().max(1);
        let Some((ty, modifier)) = columns.get(column) else {
            break;
        };
        match as_text(param, ty, *modifier) {
            Ok((text, was_rounded)) => {
                if was_rounded && !rounded.contains(&column) {
                    rounded.push(column);
                }
                values.push(Text(text));
            }
            Err(Changed) => {
                return Err(InsertError::WouldChange {
                    column,
                    value: shown(param),
                    data_type: ty.name().to_string(),
                });
            }
        }
    }
    let refs: Vec<&(dyn ToSql + Sync)> = values.iter().map(|v| v as _).collect();
    match client.client.execute(sql, &refs).await {
        Ok(rows) => Ok(Inserted { rows, rounded }),
        Err(error) => Err(InsertError::Refused {
            column: refused_parameter(&error).map(|n| n % columns.len().max(1)),
            error: to_query_error(error),
        }),
    }
}

/// The parameter a server error is about, counted from 0: PostgreSQL names it
/// in the context, as in `unnamed portal parameter $3 = '…'`.
fn refused_parameter(error: &tokio_postgres::Error) -> Option<usize> {
    parameter_in(error.as_db_error()?.where_()?)
}

fn parameter_in(context: &str) -> Option<usize> {
    let (before, after) = context.split_once(" parameter $")?;
    if !before.contains("portal") {
        return None;
    }
    let digits = after.split(|c: char| !c.is_ascii_digit()).next()?;
    digits.parse::<usize>().ok()?.checked_sub(1)
}

/// A value in PostgreSQL's text format.
#[derive(Debug)]
struct Text(Option<String>);

impl ToSql for Text {
    fn to_sql(
        &self,
        _: &Type,
        out: &mut BytesMut,
    ) -> Result<IsNull, Box<dyn std::error::Error + Sync + Send>> {
        Ok(match &self.0 {
            Some(text) => {
                out.extend_from_slice(text.as_bytes());
                IsNull::No
            }
            None => IsNull::Yes,
        })
    }

    fn accepts(_: &Type) -> bool {
        true
    }

    fn encode_format(&self, _: &Type) -> Format {
        Format::Text
    }

    to_sql_checked!();
}

#[derive(Debug, PartialEq, Eq)]
struct Changed;

/// The value as the server should read it, and whether PostgreSQL will round
/// its time to microseconds.
fn as_text(param: &SqlParam, ty: &Type, modifier: i32) -> Result<(Option<String>, bool), Changed> {
    let mut ty = ty;
    while let Kind::Domain(base) = ty.kind() {
        ty = base;
    }
    let temporal = [
        Type::DATE,
        Type::TIME,
        Type::TIMETZ,
        Type::TIMESTAMP,
        Type::TIMESTAMPTZ,
        Type::INTERVAL,
    ]
    .contains(ty);
    let whole = [Type::INT2, Type::INT4, Type::INT8].contains(ty);
    let text = match param {
        SqlParam::Null => return Ok((None, false)),
        SqlParam::Bytes(bytes) if *ty == Type::BYTEA => hex(bytes),
        SqlParam::Bytes(_) => return Err(Changed),
        // A number is not a date, though the server reads 20260102 as one.
        SqlParam::Bool(_) | SqlParam::I64(_) | SqlParam::F64(_)
            if temporal || *ty == Type::BYTEA =>
        {
            return Err(Changed);
        }
        SqlParam::Bool(b) => b.to_string(),
        SqlParam::I64(n) => n.to_string(),
        SqlParam::F64(f) if whole && f.fract() == 0.0 => format!("{f:.0}"),
        // The shortest digits that read back as the same number.
        SqlParam::F64(f) => format!("{f:?}"),
        SqlParam::String(s) if s.contains('\0') => return Err(Changed),
        SqlParam::String(s) => s.clone(),
    };
    let same = match *ty {
        Type::FLOAT4 => {
            // A `real` that was read as a double.
            matches!(param, SqlParam::F64(f) if f64::from(*f as f32) == *f)
                || kept(&text, text.parse::<f32>().ok().map(|f| format!("{f:?}")))
        }
        Type::FLOAT8 => kept(&text, text.parse::<f64>().ok().map(|f| format!("{f:?}"))),
        Type::NUMERIC => fits_numeric(&text, modifier),
        Type::VARCHAR if modifier >= 4 => text.chars().count() <= (modifier - 4) as usize,
        // The server's locale decides whether a point ends the whole part.
        Type::MONEY => text
            .strip_prefix('-')
            .unwrap_or(&text)
            .bytes()
            .all(|b| b.is_ascii_digit()),
        // Anything else would be read with backslash escapes.
        Type::BYTEA => is_hex(&text),
        _ => true,
    };
    if !same {
        return Err(Changed);
    }
    let rounded = temporal && *ty != Type::INTERVAL && time_is_rounded(text.trim(), ty, modifier)?;
    Ok((Some(text), rounded))
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut text = String::with_capacity(2 + bytes.len() * 2);
    text.push_str("\\x");
    for byte in bytes {
        let _ = write!(text, "{byte:02x}");
    }
    text
}

fn is_hex(text: &str) -> bool {
    text.strip_prefix("\\x")
        .is_some_and(|h| h.len() % 2 == 0 && h.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// A decimal number as its digits and power of ten, without needless zeros.
/// `None` for anything else, `NaN` and `Infinity` included.
fn decimal(text: &str) -> Option<(bool, String, i64)> {
    let text = text.trim();
    let (negative, text) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text.strip_prefix('+').unwrap_or(text)),
    };
    let (mantissa, exponent) = match text.split_once(['e', 'E']) {
        Some((mantissa, exponent)) => (mantissa, exponent.parse::<i64>().ok()?),
        None => (text, 0),
    };
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let digits = format!("{whole}{fraction}");
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let significant = digits.trim_end_matches('0');
    if significant.is_empty() {
        return Some((false, String::new(), 0));
    }
    let power = exponent - fraction.len() as i64 + (digits.len() - significant.len()) as i64;
    let significant = significant.trim_start_matches('0').to_string();
    Some((negative, significant, power))
}

/// Whether a number survives as the float it is read as. Text that is not a
/// number is left to the server.
fn kept(text: &str, read_back: Option<String>) -> bool {
    match decimal(text) {
        Some(number) => read_back.and_then(|back| decimal(&back)) == Some(number),
        None => true,
    }
}

/// `numeric(precision, scale)` rounds what has more decimal places.
fn fits_numeric(text: &str, modifier: i32) -> bool {
    let Some((_, digits, power)) = decimal(text) else {
        return true;
    };
    if modifier < 4 || digits.is_empty() {
        return true;
    }
    let packed = modifier - 4;
    let precision = i64::from((packed >> 16) & 0xffff);
    let scale = i64::from(((packed & 0x7ff) ^ 1024) - 1024);
    -power <= scale && digits.len() as i64 + power <= precision - scale
}

/// Accepts ISO dates and times only: the server's reading of `03/04/2026`
/// depends on its settings, a `date` drops a time, and a `timestamp` drops a
/// time zone. Returns whether the time has more digits than microseconds.
fn time_is_rounded(text: &str, ty: &Type, modifier: i32) -> Result<bool, Changed> {
    let has_date = [Type::DATE, Type::TIMESTAMP, Type::TIMESTAMPTZ].contains(ty);
    let has_zone = [Type::TIMETZ, Type::TIMESTAMPTZ].contains(ty);
    if has_date && ["infinity", "-infinity"].contains(&text) {
        return Ok(false);
    }
    let text = if has_date {
        text.strip_suffix(" BC").unwrap_or(text)
    } else {
        text
    };
    let time = if has_date {
        let rest = after_date(text).ok_or(Changed)?;
        if rest.is_empty() {
            return if has_zone { Err(Changed) } else { Ok(false) };
        }
        rest.strip_prefix([' ', 'T']).ok_or(Changed)?
    } else {
        text
    };
    let (clock, fraction, zone) = split_time(time).ok_or(Changed)?;
    let fraction = fraction.trim_end_matches('0');
    if *ty == Type::DATE {
        let midnight = fraction.is_empty() && clock.bytes().all(|b| b == b'0' || b == b':');
        return if midnight && zone.is_empty() {
            Ok(false)
        } else {
            Err(Changed)
        };
    }
    if zone.is_empty() == has_zone {
        return Err(Changed);
    }
    let places = if (0..6).contains(&modifier) {
        modifier as usize
    } else {
        6
    };
    match fraction.len() > places {
        true if places < 6 => Err(Changed),
        rounded => Ok(rounded),
    }
}

/// What follows `YYYY-MM-DD`.
fn after_date(text: &str) -> Option<&str> {
    let year = text.bytes().take_while(u8::is_ascii_digit).count();
    let rest = text.get(year..)?.as_bytes();
    let day = rest.len() >= 6
        && rest[0] == b'-'
        && rest[3] == b'-'
        && [1, 2, 4, 5].iter().all(|&i| rest[i].is_ascii_digit());
    (year >= 4 && day).then(|| &text[year + 6..])
}

/// `HH:MM[:SS]`, the fraction's digits, and the zone.
fn split_time(text: &str) -> Option<(&str, &str, &str)> {
    let end = text
        .find(|c: char| !c.is_ascii_digit() && c != ':')
        .unwrap_or(text.len());
    let (clock, rest) = text.split_at(end);
    let parts: Vec<&str> = clock.split(':').collect();
    if !(2..=3).contains(&parts.len()) || parts.iter().any(|part| part.len() != 2) {
        return None;
    }
    let (fraction, zone) = match rest.strip_prefix('.') {
        Some(rest) => {
            let end = rest
                .find(|c: char| !c.is_ascii_digit())
                .unwrap_or(rest.len());
            rest.split_at(end)
        }
        None => ("", rest),
    };
    // SQL Server writes a space before the offset.
    let zone = zone.trim_start();
    let offset = zone.strip_prefix(['+', '-']).is_some_and(|offset| {
        !offset.is_empty() && offset.bytes().all(|b| b.is_ascii_digit() || b == b':')
    });
    (zone.is_empty() || zone == "Z" || offset).then_some((clock, fraction, zone))
}

/// The value for the error message, cut to a readable length.
fn shown(param: &SqlParam) -> String {
    let text = match param {
        SqlParam::Null => "NULL".to_string(),
        SqlParam::Bool(b) => b.to_string(),
        SqlParam::I64(n) => n.to_string(),
        SqlParam::F64(f) => format!("{f:?}"),
        SqlParam::String(s) => s.replace('\0', "\u{2400}"),
        SqlParam::Bytes(bytes) => hex(&bytes[..bytes.len().min(32)]),
    };
    match text.char_indices().nth(60) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(s: &str) -> SqlParam {
        SqlParam::String(s.into())
    }

    fn numeric(precision: i32, scale: i32) -> i32 {
        ((precision << 16) | (scale & 0x7ff)) + 4
    }

    #[test]
    fn values_keep_their_digits() {
        for (param, ty, modifier, sent) in [
            (SqlParam::I64(7), Type::INT4, -1, "7"),
            (SqlParam::I64(1), Type::BOOL, -1, "1"),
            (SqlParam::F64(3.0), Type::INT2, -1, "3"),
            (SqlParam::F64(1.5), Type::INT4, -1, "1.5"),
            (SqlParam::F64(0.1), Type::FLOAT4, -1, "0.1"),
            (
                SqlParam::F64(f64::from(0.1f32)),
                Type::FLOAT4,
                -1,
                "0.10000000149011612",
            ),
            (SqlParam::F64(1e300), Type::FLOAT8, -1, "1e300"),
            (SqlParam::Bool(true), Type::BOOL, -1, "true"),
            (SqlParam::Bytes(vec![0, 255]), Type::BYTEA, -1, "\\x00ff"),
            (text("\\x00ff"), Type::BYTEA, -1, "\\x00ff"),
            (
                text("12345678901234567890.12"),
                Type::NUMERIC,
                -1,
                "12345678901234567890.12",
            ),
            (text("12.50"), Type::NUMERIC, numeric(4, 1), "12.50"),
            (text("1200"), Type::NUMERIC, numeric(2, -2), "1200"),
            (text("NaN"), Type::FLOAT8, -1, "NaN"),
            (text("abc"), Type::VARCHAR, 7, "abc"),
            (
                text("2026-01-02 00:00:00"),
                Type::DATE,
                -1,
                "2026-01-02 00:00:00",
            ),
            (text("infinity"), Type::DATE, -1, "infinity"),
            (text("0044-03-15 BC"), Type::DATE, -1, "0044-03-15 BC"),
            (
                text("2026-01-02T03:04:05.123456"),
                Type::TIMESTAMP,
                -1,
                "2026-01-02T03:04:05.123456",
            ),
            (
                text("2026-01-02 03:04:05+02"),
                Type::TIMESTAMPTZ,
                -1,
                "2026-01-02 03:04:05+02",
            ),
            (text("03:04"), Type::TIME, -1, "03:04"),
            (text("-15"), Type::MONEY, -1, "-15"),
            (text("{1,2}"), Type::INT4_ARRAY, -1, "{1,2}"),
        ] {
            let got = as_text(&param, &ty, modifier);
            assert_eq!(got, Ok((Some(sent.into()), false)), "{param:?} as {ty}");
        }
        for ty in [Type::INT8, Type::DATE, Type::BYTEA, Type::JSONB, Type::UUID] {
            assert_eq!(as_text(&SqlParam::Null, &ty, -1), Ok((None, false)));
        }
    }

    #[test]
    fn what_the_column_would_change_is_refused() {
        for (param, ty, modifier) in [
            (SqlParam::I64(20260102), Type::DATE, -1),
            (SqlParam::I64(9_007_199_254_740_993), Type::FLOAT8, -1),
            (SqlParam::F64(1.0 / 3.0), Type::FLOAT4, -1),
            (SqlParam::F64(1e300), Type::FLOAT4, -1),
            (text("0.12345678901234567890"), Type::FLOAT8, -1),
            (text("1.255"), Type::NUMERIC, numeric(10, 2)),
            (text("123"), Type::NUMERIC, numeric(4, 2)),
            (text("1.255"), Type::MONEY, -1),
            (text("1.50"), Type::MONEY, -1),
            (text("1250"), Type::NUMERIC, numeric(2, -2)),
            (text("a\0b"), Type::TEXT, -1),
            (text("abc "), Type::VARCHAR, 7),
            (text("a\\134b"), Type::BYTEA, -1),
            (SqlParam::Bytes(vec![1]), Type::TEXT, -1),
            (text("2026-01-02 03:04:05"), Type::DATE, -1),
            (text("03/04/2026"), Type::DATE, -1),
            (text("today"), Type::DATE, -1),
            (text("2026-01-02 03:04:05+02"), Type::TIMESTAMP, -1),
            (text("2026-01-02 03:04:05"), Type::TIMESTAMPTZ, -1),
            (text("2026-01-02 03:04:05.7"), Type::TIMESTAMP, 0),
            (text("2026-01-02 03:04:05"), Type::TIME, -1),
            (text("03:04+02"), Type::TIME, -1),
        ] {
            let got = as_text(&param, &ty, modifier);
            assert_eq!(got, Err(Changed), "{param:?} as {ty}");
        }
    }

    #[test]
    fn a_time_finer_than_microseconds_is_reported() {
        let time = text("2026-01-02 03:04:05.1234567");
        let got = as_text(&time, &Type::TIMESTAMP, -1).unwrap();
        assert!(got.1);
    }

    #[test]
    fn the_server_names_the_parameter() {
        assert_eq!(parameter_in("unnamed portal parameter $3 = '1.5'"), Some(2));
        assert_eq!(parameter_in("portal \"p\" parameter $12"), Some(11));
        assert_eq!(parameter_in("PL/pgSQL function f() parameter $1"), None);
        assert_eq!(parameter_in("COPY t, line 1"), None);
    }
}
