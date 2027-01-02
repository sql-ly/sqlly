//! Writing a value the way the target stores it: from the check's canonical
//! form, so what is written is what will be compared.

use chrono::{NaiveDateTime, TimeZone as _};
use sqlly_core::{CellValue, DisplayMessage, SqlParam};

use super::plan::Mask;
use super::say;
use crate::datacompare::proof::canon::{ColumnCodec, cell_text, hex};
use crate::datacompare::proof::rules::{BooleanWords, Kind, Tolerances, UuidByteOrder};
use crate::datacompare::proof::types::{ColumnType, Dialect, TypeClass};

/// Why a value cannot be written. Never holds the value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unwritable {
    NotExact,
    NotBoolean,
}

const NOT_EXACT: Unwritable = Unwritable::NotExact;

impl Unwritable {
    pub fn message(self) -> DisplayMessage {
        match self {
            Self::NotExact => say(
                "services.sync.value_not_exact",
                "a value on the source cannot be read as its column's type",
                &[],
            ),
            Self::NotBoolean => say(
                "services.sync.value_not_boolean",
                "a number other than 0 and 1 cannot be written to a true or false column",
                &[],
            ),
        }
    }
}

/// Everything needed to write one column's values.
#[derive(Debug, Clone)]
pub struct Writer {
    /// Reads the source value strictly: tolerances change what counts as
    /// equal, never what is written.
    pub codec: ColumnCodec,
    pub dialect: Dialect,
    pub target: ColumnType,
}

/// The tolerances that say how a value is read, without those that round it.
pub fn reading_only(tolerances: &Tolerances) -> Tolerances {
    Tolerances {
        assume_time_zone: tolerances.assume_time_zone.clone(),
        boolean_words: tolerances.boolean_words.clone(),
        uuid_byte_order: tolerances.uuid_byte_order,
        ..Tolerances::default()
    }
}

impl Writer {
    pub fn param(&self, cell: &CellValue) -> Result<SqlParam, Unwritable> {
        if matches!(cell, CellValue::Null) {
            return Ok(SqlParam::Null);
        }
        match (self.codec.kind, cell) {
            // SQLite keeps what it was given, whatever the column says: text
            // in an untyped column must not arrive as bytes.
            (Kind::Text | Kind::Binary, _)
                if self.codec.dialect == Dialect::Sqlite && self.dialect == Dialect::Sqlite =>
            {
                return Ok(as_stored(cell));
            }
            // These would be written as the text of their hexadecimal digits
            // or decimals, and then compare equal to it.
            (Kind::Text | Kind::Json, CellValue::Bytes(bytes))
                if std::str::from_utf8(bytes).is_err() =>
            {
                return Err(NOT_EXACT);
            }
            (Kind::Binary, CellValue::I64(_) | CellValue::F64(_) | CellValue::Bool(_)) => {
                return Err(NOT_EXACT);
            }
            _ => {}
        }
        let encoded = self.codec.encode(cell).map_err(|_| NOT_EXACT)?;
        let Some(bytes) = encoded.value else {
            return Ok(SqlParam::Null);
        };
        match self.codec.kind {
            // Its own spelling: the canonical one has other spacing.
            Kind::Json => {
                return Ok(SqlParam::String(
                    cell_text(cell, &self.codec.class).into_owned(),
                ));
            }
            Kind::Binary => return Ok(self.bytes(bytes)),
            _ => {}
        }
        let text = String::from_utf8(bytes).map_err(|_| NOT_EXACT)?;
        if self.codec.kind == Kind::Text {
            return Ok(SqlParam::String(text));
        }
        if text.starts_with('!') {
            return Err(NOT_EXACT);
        }
        match self.codec.kind {
            Kind::Number => self.number(text),
            Kind::BooleanWords => {
                match (&self.target.class, &self.codec.tolerances.boolean_words) {
                    (TypeClass::Boolean, _) => self.number(text),
                    (_, Some(BooleanWords { yes, no })) => {
                        Ok(SqlParam::String(if text == "1" { yes } else { no }.clone()))
                    }
                    _ => Err(NOT_EXACT),
                }
            }
            Kind::Float => {
                let bits = u64::from_str_radix(&text, 16).map_err(|_| NOT_EXACT)?;
                Ok(self.float(f64::from_bits(bits)))
            }
            Kind::Timestamp | Kind::Time => Ok(SqlParam::String(self.moment(&text))),
            Kind::Instant { offset } => self.instant(&text, offset),
            Kind::ZonedInstant => self.zoned(&text),
            Kind::Uuid => self.uuid(text),
            Kind::Text | Kind::Json | Kind::Binary => Err(NOT_EXACT),
        }
    }

    fn bytes(&self, bytes: Vec<u8>) -> SqlParam {
        // PostgreSQL: a NULL and a value must both arrive as text.
        if self.dialect == Dialect::Postgres {
            SqlParam::String(hex(&bytes))
        } else {
            SqlParam::Bytes(bytes)
        }
    }

    fn number(&self, text: String) -> Result<SqlParam, Unwritable> {
        match self.target.class {
            TypeClass::Float32 | TypeClass::Float64 => {
                let value = match text.as_str() {
                    "NaN" => f64::NAN,
                    "Infinity" => f64::INFINITY,
                    "-Infinity" => f64::NEG_INFINITY,
                    other => other.parse().map_err(|_| NOT_EXACT)?,
                };
                return Ok(self.float(value));
            }
            TypeClass::Boolean if text != "0" && text != "1" => return Err(Unwritable::NotBoolean),
            _ => {}
        }
        let takes_integers = matches!(self.dialect, Dialect::MySql | Dialect::Sqlite)
            || self.target.class == TypeClass::Boolean && self.dialect == Dialect::Oracle;
        Ok(match text.parse::<i64>() {
            Ok(whole) if takes_integers => SqlParam::I64(whole),
            _ => SqlParam::String(text),
        })
    }

    fn float(&self, value: f64) -> SqlParam {
        if self.dialect != Dialect::Postgres {
            return SqlParam::F64(value);
        }
        SqlParam::String(if value.is_nan() {
            "NaN".into()
        } else if value.is_infinite() {
            if value > 0.0 { "Infinity" } else { "-Infinity" }.into()
        } else {
            // The shortest text that reads back as the same double.
            format!("{value}")
        })
    }

    /// Fractional digits the target can hold at most.
    fn fraction(&self) -> usize {
        match self.dialect {
            Dialect::SqlServer => 7,
            Dialect::Postgres | Dialect::MySql => 6,
            Dialect::Oracle | Dialect::Sqlite => 9,
        }
    }

    /// A canonical date and time, cut to what the target column holds.
    fn moment(&self, text: &str) -> String {
        if self.target.class == TypeClass::Date {
            return text.split(' ').next().unwrap_or(text).to_string();
        }
        // Oracle's DATE has a time of day and no fraction.
        if self.dialect == Dialect::Oracle && self.target.base() == "date" {
            return text.split('.').next().unwrap_or(text).to_string();
        }
        match text.split_once('.') {
            Some((clock, fraction)) => {
                let kept = &fraction[..fraction.len().min(self.fraction())];
                let kept = kept.trim_end_matches('0');
                if kept.is_empty() {
                    clock.to_string()
                } else {
                    format!("{clock}.{kept}")
                }
            }
            None => text.to_string(),
        }
    }

    /// `offset`: the canonical text is UTC, then the offset it was written in.
    fn instant(&self, text: &str, offset: bool) -> Result<SqlParam, Unwritable> {
        if !offset {
            return Ok(self.utc(text));
        }
        let (utc, zone) = text.rsplit_once(' ').ok_or(NOT_EXACT)?;
        let zone: chrono::FixedOffset = zone.parse().map_err(|_| NOT_EXACT)?;
        let local = zone.from_utc_datetime(&naive(utc)?).naive_local();
        Ok(SqlParam::String(format!(
            "{} {}",
            self.moment(&canonical(local)),
            text.rsplit_once(' ').map_or("+00:00", |(_, zone)| zone)
        )))
    }

    fn utc(&self, text: &str) -> SqlParam {
        let moment = self.moment(text);
        // MySQL's session is set to UTC; it has no offsets before 8.0.19.
        SqlParam::String(if self.dialect == Dialect::MySql {
            moment
        } else {
            format!("{moment} +00:00")
        })
    }

    /// The canonical text is UTC; one of the two columns holds clock time.
    fn zoned(&self, text: &str) -> Result<SqlParam, Unwritable> {
        if matches!(self.target.class, TypeClass::Instant { .. }) {
            return Ok(self.utc(text));
        }
        let zone = self.codec.zone.ok_or(NOT_EXACT)?;
        let local = zone.from_utc_datetime(&naive(text)?).naive_local();
        Ok(SqlParam::String(self.moment(&canonical(local))))
    }

    fn uuid(&self, text: String) -> Result<SqlParam, Unwritable> {
        if !matches!(self.target.class, TypeClass::Binary { .. }) {
            return Ok(SqlParam::String(text));
        }
        let id = uuid::Uuid::parse_str(&text).map_err(|_| NOT_EXACT)?;
        let b = *id.as_bytes();
        let bytes = match self.codec.tolerances.uuid_byte_order {
            UuidByteOrder::Standard => b.to_vec(),
            UuidByteOrder::SqlServer => id.to_bytes_le().to_vec(),
            UuidByteOrder::MysqlSwapped => [&b[6..8], &b[4..6], &b[0..4], &b[8..16]].concat(),
        };
        Ok(self.bytes(bytes))
    }
}

fn as_stored(cell: &CellValue) -> SqlParam {
    match cell {
        CellValue::Null => SqlParam::Null,
        CellValue::Bool(v) => SqlParam::Bool(*v),
        CellValue::I64(v) => SqlParam::I64(*v),
        CellValue::F64(v) => SqlParam::F64(*v),
        CellValue::String(v) => SqlParam::String(v.clone()),
        CellValue::Bytes(v) => SqlParam::Bytes(v.clone()),
    }
}

fn naive(text: &str) -> Result<NaiveDateTime, Unwritable> {
    NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S%.f").map_err(|_| NOT_EXACT)
}

fn canonical(value: NaiveDateTime) -> String {
    value.format("%Y-%m-%d %H:%M:%S%.9f").to_string()
}

/// `bind` turned into the target column's type. `cast` is PostgreSQL's own
/// name for that type.
pub fn expr(dialect: Dialect, ty: &ColumnType, cast: Option<&str>, bind: &str) -> String {
    let class = &ty.class;
    match dialect {
        Dialect::Postgres => {
            let cast = cast.unwrap_or(ty.base());
            match class {
                TypeClass::Binary { .. } => format!("decode({bind}::text, 'hex')"),
                // Uncast, so that a text too long is an error and is not cut.
                TypeClass::Char { .. } | TypeClass::Text { .. } if is_plain_text(ty) => {
                    format!("{bind}::text")
                }
                TypeClass::Other if ty.base() == "money" => {
                    format!("CAST(CAST({bind}::text AS numeric) AS money)")
                }
                _ => format!("CAST({bind}::text AS {cast})"),
            }
        }
        Dialect::SqlServer => match class {
            TypeClass::Exact { .. } | TypeClass::Boolean | TypeClass::Uuid => {
                format!("CONVERT({}, {bind})", ty.declared)
            }
            TypeClass::Timestamp | TypeClass::Date => {
                let base = match ty.base() {
                    "datetime2" => return format!("CONVERT(datetime2(7), {bind}, 121)"),
                    base => base,
                };
                format!("CONVERT({base}, CONVERT(datetime2(7), {bind}, 121))")
            }
            TypeClass::Instant { .. } => format!("CONVERT(datetimeoffset(7), {bind}, 121)"),
            TypeClass::Time => format!("CONVERT(time(7), {bind}, 121)"),
            TypeClass::Binary { .. } => format!("CONVERT(varbinary(max), {bind})"),
            // Read as the hexadecimal of its binary form.
            TypeClass::Other => {
                format!("CONVERT({}, CONVERT(varbinary(max), {bind}, 2))", ty.base())
            }
            _ => bind.to_string(),
        },
        Dialect::MySql => match class {
            TypeClass::Exact { .. } if ty.base() == "bit" => format!("CAST({bind} AS UNSIGNED)"),
            TypeClass::Json => format!("CONVERT({bind} USING utf8mb4)"),
            TypeClass::Other if !ty.base().starts_with("inet") => format!("UNHEX({bind})"),
            _ => bind.to_string(),
        },
        Dialect::Oracle => match class {
            TypeClass::Exact { .. } => format!("TO_NUMBER({bind})"),
            TypeClass::Float32 | TypeClass::Float64 => format!("TO_BINARY_DOUBLE({bind})"),
            TypeClass::Timestamp if ty.base() == "date" => {
                format!("TO_DATE({bind}, 'YYYY-MM-DD HH24:MI:SS')")
            }
            TypeClass::Timestamp => {
                format!("TO_TIMESTAMP({bind}, 'YYYY-MM-DD HH24:MI:SS.FF9')")
            }
            TypeClass::Instant { .. } => {
                format!("TO_TIMESTAMP_TZ({bind}, 'YYYY-MM-DD HH24:MI:SS.FF9 TZH:TZM')")
            }
            TypeClass::Json => format!("JSON({bind})"),
            TypeClass::Other if ty.base().starts_with("interval year") => {
                format!("TO_YMINTERVAL({bind})")
            }
            TypeClass::Other => format!("TO_DSINTERVAL({bind})"),
            _ => bind.to_string(),
        },
        Dialect::Sqlite => bind.to_string(),
    }
}

/// As [`expr`], for finding a row by its key.
pub fn key_expr(dialect: Dialect, ty: &ColumnType, cast: Option<&str>, bind: &str) -> String {
    match (dialect, &ty.class) {
        // Compared as fixed-length text, where the padding does not count.
        (Dialect::Postgres, TypeClass::Char { .. }) => format!("{bind}::text::bpchar"),
        // In the column's own type, so that its index can be used.
        (Dialect::SqlServer, TypeClass::Char { .. } | TypeClass::Text { large: false }) => {
            format!("CONVERT({}, {bind})", ty.declared)
        }
        _ => expr(dialect, ty, cast, bind),
    }
}

fn is_plain_text(ty: &ColumnType) -> bool {
    matches!(
        ty.base(),
        "character" | "bpchar" | "character varying" | "varchar" | "text"
    )
}

/// Whether this engine and type can be written at all.
pub fn is_writable(dialect: Dialect, ty: &ColumnType) -> bool {
    !matches!(ty.class, TypeClass::RowVersion | TypeClass::Opaque)
        && !(dialect == Dialect::SqlServer && ty.base() == "sql_variant")
}

/// Whether a mask fits the target column.
pub fn mask_fits(mask: &Mask, ty: &ColumnType, nullable: bool) -> bool {
    let text = matches!(ty.class, TypeClass::Char { .. } | TypeClass::Text { .. });
    match mask {
        Mask::Null => nullable,
        Mask::Fixed { value } => {
            text || matches!(ty.class, TypeClass::Exact { .. })
                && !value.is_empty()
                && value
                    .trim_start_matches('-')
                    .bytes()
                    .all(|b| b.is_ascii_digit() || b == b'.')
        }
        Mask::Hash => text && length_of(ty).is_none_or(|length| length >= HASH_SHORTEST),
        Mask::Real => true,
    }
}

const HASH_SHORTEST: u64 = 16;
const HASH_LENGTH: u64 = 32;

/// The declared length of a text type, if it has one.
pub fn length_of(ty: &ColumnType) -> Option<u64> {
    let (_, rest) = ty.declared.split_once('(')?;
    rest.split([')', ',']).next()?.trim().parse().ok()
}

/// A mask's value for one row.
pub fn masked(mask: &Mask, ty: &ColumnType, salt: &[u8], cell: &CellValue) -> SqlParam {
    use sha2::{Digest as _, Sha256};
    match mask {
        Mask::Null | Mask::Real => SqlParam::Null,
        Mask::Fixed { value } => SqlParam::String(value.clone()),
        Mask::Hash if matches!(cell, CellValue::Null) => SqlParam::Null,
        Mask::Hash => {
            let mut digest = Sha256::new();
            digest.update(salt);
            digest.update(cell_text(cell, &TypeClass::Other).as_bytes());
            let mut text = hex(&digest.finalize());
            let length = length_of(ty).unwrap_or(HASH_LENGTH).min(HASH_LENGTH);
            text.truncate(usize::try_from(length).unwrap_or(32));
            SqlParam::String(text)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::datacompare::proof::canon::FixedChar;

    fn writer(source: (Dialect, &str), target: (Dialect, &str), kind: Kind) -> Writer {
        let ty = |(dialect, base)| ColumnType::new(dialect, base, None, None, None);
        Writer {
            codec: ColumnCodec {
                dialect: source.0,
                class: ty(source).class,
                kind,
                fixed_char: FixedChar::Neither,
                is_key: false,
                tolerances: Tolerances::default(),
                zone: None,
            },
            dialect: target.0,
            target: ty(target),
        }
    }

    fn string(text: &str) -> CellValue {
        CellValue::String(text.into())
    }

    fn sent(text: &str) -> Result<SqlParam, Unwritable> {
        Ok(SqlParam::String(text.into()))
    }

    #[test]
    fn fractions_are_cut_to_what_the_target_holds() {
        let to = |dialect, base| {
            writer(
                (Dialect::Oracle, "timestamp"),
                (dialect, base),
                Kind::Timestamp,
            )
        };
        let cell = string("2024-02-03 04:05:06.123456789");
        assert_eq!(
            to(Dialect::Postgres, "timestamp").param(&cell),
            sent("2024-02-03 04:05:06.123456")
        );
        assert_eq!(
            to(Dialect::SqlServer, "datetime2").param(&cell),
            sent("2024-02-03 04:05:06.1234567")
        );
        assert_eq!(
            to(Dialect::Oracle, "date").param(&cell),
            sent("2024-02-03 04:05:06")
        );
        assert_eq!(
            to(Dialect::Postgres, "date").param(&cell),
            sent("2024-02-03")
        );
    }

    #[test]
    fn an_offset_is_written_with_its_own_clock_time() {
        let writer = writer(
            (Dialect::SqlServer, "datetimeoffset"),
            (Dialect::SqlServer, "datetimeoffset"),
            Kind::Instant { offset: true },
        );
        assert_eq!(
            writer.param(&string("2024-01-01 22:30:00.000000000 +05:30")),
            sent("2024-01-02 04:00:00 +05:30")
        );
    }

    #[test]
    fn values_with_no_exact_form_are_refused_and_not_guessed() {
        let date = writer(
            (Dialect::Sqlite, "datetime"),
            (Dialect::Postgres, "timestamp"),
            Kind::Timestamp,
        );
        assert_eq!(date.param(&string("tomorrow")), Err(NOT_EXACT));
        let flag = writer(
            (Dialect::Sqlite, "integer"),
            (Dialect::Postgres, "boolean"),
            Kind::Number,
        );
        assert_eq!(flag.param(&CellValue::I64(2)), Err(Unwritable::NotBoolean));
        assert_eq!(flag.param(&CellValue::I64(1)), sent("1"));
    }

    #[test]
    fn bytes_in_a_text_column_are_kept_or_refused_and_never_spelled_out() {
        let bytes = CellValue::Bytes(vec![0xff, 0x00]);
        let to = |target, kind| writer((Dialect::Sqlite, "text"), target, kind);
        assert_eq!(
            to((Dialect::Sqlite, "text"), Kind::Text).param(&bytes),
            Ok(SqlParam::Bytes(vec![0xff, 0x00]))
        );
        assert_eq!(
            to((Dialect::Postgres, "text"), Kind::Text).param(&bytes),
            Err(NOT_EXACT)
        );
        let blob = writer(
            (Dialect::Sqlite, "blob"),
            (Dialect::Postgres, "bytea"),
            Kind::Binary,
        );
        assert_eq!(blob.param(&CellValue::I64(5)), Err(NOT_EXACT));
    }

    #[test]
    fn numbers_keep_every_digit() {
        let writer = writer(
            (Dialect::Oracle, "number"),
            (Dialect::SqlServer, "decimal"),
            Kind::Number,
        );
        let long = "12345678901234567890.123456789";
        assert_eq!(writer.param(&string(long)), sent(long));
    }

    #[test]
    fn text_is_never_cast_to_a_length_that_would_cut_it() {
        let ty = ColumnType::new(Dialect::Postgres, "character varying", Some(5), None, None);
        assert_eq!(
            expr(Dialect::Postgres, &ty, Some("character varying"), "$1"),
            "$1::text"
        );
        let mood = ColumnType::new(Dialect::Postgres, "enum", None, None, None);
        assert_eq!(
            expr(Dialect::Postgres, &mood, Some("app.\"Mood\""), "$1"),
            "CAST($1::text AS app.\"Mood\")"
        );
    }

    #[test]
    fn a_hash_mask_hides_the_value_fits_and_keeps_equal_values_equal() {
        let ty = ColumnType::new(Dialect::Postgres, "character varying", Some(20), None, None);
        let mask = |salt: &[u8], text: &str| masked(&Mask::Hash, &ty, salt, &string(text));
        let SqlParam::String(shown) = mask(b"s", "ann@x.org") else {
            panic!("text")
        };
        assert_eq!(shown.len(), 20);
        assert!(!shown.contains("ann"));
        assert_eq!(mask(b"s", "ann@x.org"), SqlParam::String(shown.clone()));
        assert_ne!(mask(b"other", "ann@x.org"), SqlParam::String(shown));
        assert_eq!(
            masked(&Mask::Hash, &ty, b"s", &CellValue::Null),
            SqlParam::Null
        );
        let short = ColumnType::new(Dialect::Postgres, "character varying", Some(5), None, None);
        assert!(!mask_fits(&Mask::Hash, &short, true));
        assert!(!mask_fits(&Mask::Null, &ty, false));
    }
}
