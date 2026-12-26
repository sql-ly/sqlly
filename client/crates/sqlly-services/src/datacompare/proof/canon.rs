//! The reference encoding: one byte string per value, the same for every
//! engine. Two values are equal exactly when their encodings are equal.
//!
//! A value that cannot be read as its declared kind is not dropped or
//! guessed: it is kept as `!` plus its raw text, which no valid encoding of a
//! non-text kind starts with, so it can only equal the same raw text.

use std::borrow::Cow;

use sqlly_core::CellValue;

use super::rules::{Digits, Kind, Rounding, Tolerances, UuidByteOrder};
use super::sql::UNRENDERED;
use super::types::{Dialect, TypeClass};

/// The canonical form of one value; `None` is NULL.
pub type Canonical = Option<Vec<u8>>;

/// How many sides of a text pair are fixed-length types.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FixedChar {
    Neither,
    /// The padding is part of the value the other side should hold.
    One,
    /// Padding says nothing on either side, and servers count it differently
    /// (bytes, UTF-16 units, characters), so it is dropped.
    Both,
}

/// Everything needed to encode one column of one side.
#[derive(Debug, Clone)]
pub struct ColumnCodec {
    pub dialect: Dialect,
    pub class: TypeClass,
    pub kind: Kind,
    pub fixed_char: FixedChar,
    pub is_key: bool,
    pub tolerances: Tolerances,
    pub zone: Option<chrono_tz::Tz>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Encoded {
    pub value: Canonical,
    /// A tolerance changed this value.
    pub tolerated: bool,
}

/// A value the driver could not read. The table cannot be judged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unreadable(pub String);

impl ColumnCodec {
    pub fn encode(&self, cell: &CellValue) -> Result<Encoded, Unreadable> {
        if matches!(cell, CellValue::Null) {
            return Ok(Encoded {
                value: None,
                tolerated: false,
            });
        }
        if let (Dialect::Oracle, CellValue::String(text)) = (self.dialect, cell)
            // An engine on another machine may still send its error as text.
            && ["<unreadable: ", "<ORA-", "<DPI-", "<OCI "]
                .iter()
                .any(|start| text.starts_with(start))
        {
            return Err(Unreadable(text.clone()));
        }
        // Two values the servers could not show are not two equal values.
        if matches!(
            self.class,
            TypeClass::Timestamp | TypeClass::Date | TypeClass::Instant { .. } | TypeClass::Other
        ) && matches!(cell, CellValue::String(text) if text == UNRENDERED)
        {
            return Err(Unreadable("the server gave no exact text for it".into()));
        }
        if self.kind == Kind::ZonedInstant {
            let (value, tolerated) = self.zoned(&cell_text(cell, &self.class));
            return Ok(Encoded {
                value: Some(value),
                tolerated,
            });
        }
        let bytes = self.postgres_bytes(cell)?;
        let strict = self.strict(bytes.as_ref().unwrap_or(cell));
        let tolerant = self.tolerate(&strict);
        Ok(match tolerant {
            Cow::Borrowed(_) => Encoded {
                value: strict,
                tolerated: false,
            },
            Cow::Owned(value) => Encoded {
                tolerated: value != strict,
                value,
            },
        })
    }

    /// PostgreSQL sends every value as text, so `read_expr` asks for bytes and
    /// floating point in hex, whatever `bytea_output` the server uses.
    fn postgres_bytes(&self, cell: &CellValue) -> Result<Option<CellValue>, Unreadable> {
        let (Dialect::Postgres, CellValue::String(text)) = (self.dialect, cell) else {
            return Ok(None);
        };
        let (TypeClass::Float32 | TypeClass::Float64 | TypeClass::Binary { .. }) = self.class
        else {
            return Ok(None);
        };
        let bytes = unhex(text).ok_or_else(|| Unreadable("not hexadecimal".into()))?;
        let short = |_| Unreadable("a floating point value of the wrong size".into());
        Ok(Some(match self.class {
            TypeClass::Float32 => CellValue::F64(f64::from(f32::from_be_bytes(
                bytes.as_slice().try_into().map_err(short)?,
            ))),
            TypeClass::Float64 => CellValue::F64(f64::from_be_bytes(
                bytes.as_slice().try_into().map_err(short)?,
            )),
            _ => CellValue::Bytes(bytes),
        }))
    }

    fn strict(&self, cell: &CellValue) -> Canonical {
        let text = cell_text(cell, &self.class);
        Some(match self.kind {
            Kind::Number => match (&self.class, &*text.to_ascii_lowercase()) {
                (TypeClass::Boolean, "true" | "t") => b"1".to_vec(),
                (TypeClass::Boolean, "false" | "f") => b"0".to_vec(),
                _ => canonical_number(&text).unwrap_or_else(|| raw(&text)),
            },
            Kind::Float => canonical_float(cell, &self.class).unwrap_or_else(|| raw(&text)),
            Kind::Text => match (&self.class, cell) {
                (TypeClass::Char { .. }, _) if self.fixed_char == FixedChar::Both => {
                    // The bar keeps an all-blank value apart from NULL in the
                    // same form Oracle's own hash input needs.
                    format!("{}|", text.trim_end_matches(' ')).into_bytes()
                }
                // MySQL strips the padding it stored; put it back.
                (TypeClass::Char { length }, _) if self.dialect == Dialect::MySql => {
                    pad(&text, *length).into_bytes()
                }
                (TypeClass::Binary { .. }, CellValue::Bytes(bytes)) => bytes.clone(),
                (TypeClass::Char { .. } | TypeClass::Text { .. } | TypeClass::Other, _) => {
                    text.into_owned().into_bytes()
                }
                // Forced to text: use the value's own canonical form.
                (TypeClass::Exact { .. } | TypeClass::Boolean, _) => {
                    canonical_number(&text).unwrap_or_else(|| text.into_owned().into_bytes())
                }
                _ => text.into_owned().into_bytes(),
            },
            Kind::BooleanWords => self.boolean_word(&text),
            Kind::Timestamp => canonical_timestamp(&text).unwrap_or_else(|| raw(&text)),
            Kind::Instant { offset } => {
                canonical_instant(&text, offset).unwrap_or_else(|| raw(&text))
            }
            Kind::ZonedInstant => self.zoned(&text).0,
            Kind::Time => canonical_time(&text).unwrap_or_else(|| raw(&text)),
            Kind::Uuid => match cell {
                CellValue::Bytes(bytes) if bytes.len() == 16 => {
                    uuid_from_bytes(bytes, self.tolerances.uuid_byte_order).into_bytes()
                }
                _ => canonical_uuid(&text).unwrap_or_else(|| raw(&text)),
            },
            Kind::Binary => match cell {
                CellValue::Bytes(bytes) => bytes.clone(),
                _ => text.into_owned().into_bytes(),
            },
            Kind::Json => canonical_json(&text).unwrap_or_else(|| raw(&text)),
        })
    }

    /// A clock time that happens twice, when clocks are set back, could be
    /// either of two moments. Both sides use the earlier, and the clock time
    /// counts as tolerated. One that never happens is left as it is.
    fn zoned(&self, text: &str) -> (Vec<u8>, bool) {
        let read = || {
            let Some(zone) = self.zone else {
                // Without the zone a clock time is no moment, and never
                // equals one.
                return match self.class {
                    TypeClass::Instant { .. } => Some((canonical_instant(text, false)?, false)),
                    _ => None,
                };
            };
            if matches!(self.class, TypeClass::Timestamp | TypeClass::Date) {
                let (first, twice) = local_to_utc(text, zone)?;
                return Some((format_naive(first), twice));
            }
            let instant = canonical_instant(text, false)?;
            let first = std::str::from_utf8(&instant)
                .ok()
                .and_then(parse_naive)
                .map(|moment| format_naive(earlier_same_clock_time(moment, zone)));
            Some((first.unwrap_or(instant), false))
        };
        read().unwrap_or_else(|| (raw(text), false))
    }

    fn boolean_word(&self, text: &str) -> Vec<u8> {
        if matches!(self.class, TypeClass::Boolean) {
            return canonical_number(text).unwrap_or_else(|| raw(text));
        }
        let word = text.trim_end_matches(' ');
        match &self.tolerances.boolean_words {
            Some(words) if word == words.yes => b"1".to_vec(),
            Some(words) if word == words.no => b"0".to_vec(),
            _ => raw(text),
        }
    }

    /// Apply the user's tolerances to an already strict encoding.
    fn tolerate<'a>(&self, strict: &'a Canonical) -> Cow<'a, Canonical> {
        let t = &self.tolerances;
        if !t.touches(
            self.kind,
            self.fixed_char != FixedChar::Neither,
            self.is_key,
        ) {
            return Cow::Borrowed(strict);
        }
        let Some(bytes) = strict else {
            return Cow::Borrowed(strict);
        };
        let ascii = || std::str::from_utf8(bytes).unwrap_or("");
        let changed = match self.kind {
            Kind::Number => t
                .number_scale
                .and_then(|digits| round_number(ascii(), digits))
                .map(Some),
            Kind::Timestamp | Kind::Instant { .. } | Kind::Time => t
                .time_precision
                .and_then(|digits| round_time(ascii(), digits))
                .map(Some),
            Kind::Text => {
                let mut text = String::from_utf8_lossy(bytes).into_owned();
                if t.ignore_char_padding && (self.fixed_char != FixedChar::Neither) {
                    text.truncate(text.trim_end_matches(' ').len());
                }
                if t.ignore_key_case && self.is_key {
                    text = text.to_lowercase();
                }
                Some(if t.empty_text_is_null && text.is_empty() {
                    None
                } else {
                    Some(text.into_bytes())
                })
            }
            // Zone and words are applied while encoding.
            _ => None,
        };
        match changed {
            Some(value) => Cow::Owned(value),
            None => Cow::Borrowed(strict),
        }
    }
}

fn raw(text: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len() + 1);
    out.push(b'!');
    out.extend_from_slice(text.strip_prefix('!').unwrap_or(text).as_bytes());
    out
}

fn pad(text: &str, length: u32) -> String {
    let have = text.chars().count();
    let mut out = text.to_string();
    out.extend(std::iter::repeat_n(
        ' ',
        (length as usize).saturating_sub(have),
    ));
    out
}

/// The driver's value as text, without going through a lossy form.
pub fn cell_text<'a>(cell: &'a CellValue, class: &TypeClass) -> Cow<'a, str> {
    match cell {
        CellValue::Null => Cow::Borrowed(""),
        CellValue::Bool(value) => Cow::Borrowed(if *value { "1" } else { "0" }),
        CellValue::I64(value) => Cow::Owned(value.to_string()),
        CellValue::F64(value) => Cow::Owned(match class {
            // The shortest text that reads back as the same stored value.
            TypeClass::Float32 => format!("{}", *value as f32),
            _ => format!("{value}"),
        }),
        CellValue::String(value) => Cow::Borrowed(value),
        CellValue::Bytes(value) => match std::str::from_utf8(value) {
            Ok(text) if !matches!(class, TypeClass::Binary { .. }) => Cow::Borrowed(text),
            _ => Cow::Owned(hex(value)),
        },
    }
}

pub fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut out, byte| {
            let _ = write!(out, "{byte:02x}");
            out
        })
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    let (pairs, rest) = text.as_bytes().as_chunks::<2>();
    let digit = |b: u8| char::from(b).to_digit(16);
    rest.is_empty().then_some(())?;
    pairs
        .iter()
        .map(|[a, b]| u8::try_from(digit(*a)? * 16 + digit(*b)?).ok())
        .collect()
}

// ---------------------------------------------------------------- numbers

/// Sign, digits before the point, digits after it, with no spare zeros.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decimal {
    negative: bool,
    whole: String,
    fraction: String,
}

/// Exponents past this would only build an enormous string.
const MAX_EXPONENT: i64 = 5_000;

impl Decimal {
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        let (negative, text) = match text.as_bytes().first()? {
            b'-' => (true, &text[1..]),
            b'+' => (false, &text[1..]),
            _ => (false, text),
        };
        let (mantissa, exponent) = match text.find(['e', 'E']) {
            Some(at) => (&text[..at], text[at + 1..].parse::<i64>().ok()?),
            None => (text, 0),
        };
        let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
        let digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
        if (whole.is_empty() && fraction.is_empty())
            || !digits(whole)
            || !digits(fraction)
            || exponent.abs() > MAX_EXPONENT
        {
            return None;
        }
        let mut all = format!("{whole}{fraction}");
        let mut point = whole.len() as i64 + exponent;
        if point < 0 {
            all.insert_str(0, &"0".repeat(point.unsigned_abs() as usize));
            point = 0;
        }
        if point as usize > all.len() {
            all.push_str(&"0".repeat(point as usize - all.len()));
        }
        let (whole, fraction) = all.split_at(point as usize);
        Some(Self::tidy(negative, whole, fraction))
    }

    fn tidy(negative: bool, whole: &str, fraction: &str) -> Self {
        let whole = whole.trim_start_matches('0');
        let fraction = fraction.trim_end_matches('0');
        Self {
            negative: negative && !(whole.is_empty() && fraction.is_empty()),
            whole: if whole.is_empty() { "0" } else { whole }.to_string(),
            fraction: fraction.to_string(),
        }
    }

    /// Keep `digits` decimals.
    pub fn rounded(&self, digits: Digits) -> Self {
        let keep = digits.digits as usize;
        if self.fraction.len() <= keep {
            return self.clone();
        }
        let up = digits.mode == Rounding::Round && self.fraction.as_bytes()[keep] >= b'5';
        let mut kept: Vec<u8> = format!("{}{}", self.whole, &self.fraction[..keep]).into_bytes();
        let mut whole_len = self.whole.len();
        if up && increment(&mut kept) {
            kept.insert(0, b'1');
            whole_len += 1;
        }
        let kept = String::from_utf8(kept).expect("ascii digits");
        Self::tidy(self.negative, &kept[..whole_len], &kept[whole_len..])
    }

    /// The largest integer not above this value, when it fits.
    pub fn floor(&self) -> Option<i128> {
        let whole: i128 = self.whole.parse().ok()?;
        if !self.negative {
            return Some(whole);
        }
        let floor = -whole;
        if self.fraction.is_empty() {
            Some(floor)
        } else {
            floor.checked_sub(1)
        }
    }
}

impl std::fmt::Display for Decimal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.negative {
            f.write_str("-")?;
        }
        f.write_str(&self.whole)?;
        if !self.fraction.is_empty() {
            write!(f, ".{}", self.fraction)?;
        }
        Ok(())
    }
}

/// Add one to a digit string; true when it overflowed to all zeros.
fn increment(digits: &mut [u8]) -> bool {
    for digit in digits.iter_mut().rev() {
        if *digit == b'9' {
            *digit = b'0';
        } else {
            *digit += 1;
            return false;
        }
    }
    true
}

fn canonical_number(text: &str) -> Option<Vec<u8>> {
    // NaN and the infinities are values too (PostgreSQL numeric, floats).
    match text.trim().to_ascii_lowercase().as_str() {
        "nan" => return Some(b"NaN".to_vec()),
        "inf" | "infinity" | "+infinity" => return Some(b"Infinity".to_vec()),
        "-inf" | "-infinity" => return Some(b"-Infinity".to_vec()),
        _ => {}
    }
    Decimal::parse(text).map(|value| value.to_string().into_bytes())
}

fn round_number(canonical: &str, digits: Digits) -> Option<Vec<u8>> {
    Decimal::parse(canonical).map(|value| value.rounded(digits).to_string().into_bytes())
}

fn canonical_float(cell: &CellValue, class: &TypeClass) -> Option<Vec<u8>> {
    let value = match cell {
        CellValue::F64(value) => *value,
        CellValue::I64(value) => *value as f64,
        // PostgreSQL hands over the bits themselves, big-endian.
        CellValue::Bytes(bytes) if bytes.len() == 8 => {
            f64::from_be_bytes(bytes.as_slice().try_into().ok()?)
        }
        CellValue::Bytes(bytes) if bytes.len() == 4 => {
            f64::from(f32::from_be_bytes(bytes.as_slice().try_into().ok()?))
        }
        CellValue::String(text) if matches!(class, TypeClass::Float32) => {
            f64::from(text.trim().parse::<f32>().ok()?)
        }
        CellValue::String(text) => text.trim().parse::<f64>().ok()?,
        _ => return None,
    };
    // One NaN, and no negative zero: SQL compares both as equal.
    let value = if value.is_nan() {
        f64::NAN
    } else if value == 0.0 {
        0.0
    } else {
        value
    };
    Some(hex(&value.to_bits().to_be_bytes()).into_bytes())
}

// -------------------------------------------------------- dates and times

/// `YYYY-MM-DD HH:MM:SS.fffffffff`, always nine fractional digits.
fn split_timestamp(text: &str) -> Option<(String, String, &str)> {
    let text = text.trim();
    let date_end = text.find([' ', 'T']).unwrap_or(text.len());
    let (date, rest) = text.split_at(date_end);
    let negative = date.starts_with('-');
    let mut parts = date.trim_start_matches('-').split('-');
    let (year, month, day) = (parts.next()?, parts.next()?, parts.next()?);
    let digits = |s: &str, n: usize| s.len() == n && s.bytes().all(|b| b.is_ascii_digit());
    if parts.next().is_some()
        || year.len() < 4
        || !year.bytes().all(|b| b.is_ascii_digit())
        || !digits(month, 2)
        || !digits(day, 2)
    {
        return None;
    }
    let date = format!("{}{year}-{month}-{day}", if negative { "-" } else { "" });
    let rest = rest.trim_start_matches([' ', 'T']);
    if rest.is_empty() {
        return Some((date, "00:00:00.000000000".to_string(), ""));
    }
    let time_end = rest
        .find(|c: char| !(c.is_ascii_digit() || c == ':' || c == '.'))
        .unwrap_or(rest.len());
    let (time, zone) = rest.split_at(time_end);
    Some((date, pad_time(time)?, zone.trim()))
}

fn pad_time(time: &str) -> Option<String> {
    let (clock, fraction) = time.split_once('.').unwrap_or((time, ""));
    let mut parts = clock.split(':');
    let (hour, minute, second) = (parts.next()?, parts.next()?, parts.next().unwrap_or("00"));
    if parts.next().is_some()
        || hour.is_empty()
        || !hour.bytes().all(|b| b.is_ascii_digit())
        || minute.len() != 2
        || second.len() != 2
        || !fraction.bytes().all(|b| b.is_ascii_digit())
        || fraction.len() > 9
        || !minute
            .bytes()
            .chain(second.bytes())
            .all(|b| b.is_ascii_digit())
    {
        return None;
    }
    Some(format!("{hour:0>2}:{minute}:{second}.{fraction:0<9}"))
}

fn canonical_timestamp(text: &str) -> Option<Vec<u8>> {
    let (date, time, zone) = split_timestamp(text)?;
    zone.is_empty()
        .then(|| format!("{date} {time}").into_bytes())
}

/// The SQL hands over UTC; an offset follows when the server stored one.
fn canonical_instant(text: &str, keep_offset: bool) -> Option<Vec<u8>> {
    let (date, time, zone) = split_timestamp(text)?;
    let offset = match zone {
        "" | "Z" => "+00:00",
        other if other.len() == 6 && other.starts_with(['+', '-']) => other,
        _ => return None,
    };
    Some(if keep_offset {
        format!("{date} {time} {offset}").into_bytes()
    } else {
        format!("{date} {time}").into_bytes()
    })
}

fn canonical_time(text: &str) -> Option<Vec<u8>> {
    let text = text.trim();
    let (sign, time) = match text.strip_prefix('-') {
        Some(rest) => ("-", rest),
        None => ("", text),
    };
    Some(format!("{sign}{}", pad_time(time)?).into_bytes())
}

fn parse_naive(date_time: &str) -> Option<chrono::NaiveDateTime> {
    chrono::NaiveDateTime::parse_from_str(date_time, "%Y-%m-%d %H:%M:%S%.f").ok()
}

fn format_naive(value: chrono::NaiveDateTime) -> Vec<u8> {
    value
        .format("%Y-%m-%d %H:%M:%S%.9f")
        .to_string()
        .into_bytes()
}

/// The first moment the zone's clocks showed this time, and whether they
/// showed it twice. `None` when they never did.
fn local_to_utc(text: &str, zone: chrono_tz::Tz) -> Option<(chrono::NaiveDateTime, bool)> {
    use chrono::TimeZone as _;
    let (date, time, rest) = split_timestamp(text)?;
    if !rest.is_empty() {
        return None;
    }
    let local = parse_naive(&format!("{date} {time}"))?;
    let moments = zone.from_local_datetime(&local);
    let first = moments.earliest()?.naive_utc();
    Some((first, moments.single().is_none()))
}

/// The first moment that shows the same clock time as `moment` in the zone.
fn earlier_same_clock_time(
    moment: chrono::NaiveDateTime,
    zone: chrono_tz::Tz,
) -> chrono::NaiveDateTime {
    use chrono::TimeZone as _;
    let local = zone.from_utc_datetime(&moment).naive_local();
    zone.from_local_datetime(&local)
        .earliest()
        .map_or(moment, |first| first.naive_utc())
}

/// Works on canonical timestamps, instants and times.
fn round_time(canonical: &str, digits: Digits) -> Option<Vec<u8>> {
    let dot = canonical.find('.')?;
    let fraction_end = dot + 10;
    let (fraction, tail) = (
        canonical.get(dot + 1..fraction_end)?,
        canonical.get(fraction_end..)?,
    );
    let keep = usize::from(digits.digits).min(9);
    let zeros = "0".repeat(9 - keep);
    let cut = format!("{}.{}{zeros}{tail}", &canonical[..dot], &fraction[..keep]);
    if digits.mode == Rounding::Truncate || keep == 9 || fraction.as_bytes()[keep] < b'5' {
        return Some(cut.into_bytes());
    }
    let step = chrono::TimeDelta::nanoseconds(10_i64.pow(9 - keep as u32));
    let base = &cut[..fraction_end];
    if base.contains('-') && !base.starts_with('-') && base.contains(' ') {
        let rounded = parse_naive(base)?.checked_add_signed(step)?;
        let mut out = format_naive(rounded);
        out.extend_from_slice(tail.as_bytes());
        return Some(out);
    }
    // A time of day or a MySQL duration: carry by hand, hours may pass 24.
    let (sign, clock) = match base.strip_prefix('-') {
        Some(rest) => ("-", rest),
        None => ("", base),
    };
    let mut parts = clock.split([':', '.']);
    let mut next = || parts.next()?.parse::<i64>().ok();
    let (h, m, s, f) = (next()?, next()?, next()?, next()?);
    let nanos = ((h * 60 + m) * 60 + s) * 1_000_000_000 + f + step.num_nanoseconds()?;
    let seconds = nanos / 1_000_000_000;
    Some(
        format!(
            "{sign}{:02}:{:02}:{:02}.{:09}",
            seconds / 3600,
            seconds / 60 % 60,
            seconds % 60,
            nanos % 1_000_000_000
        )
        .into_bytes(),
    )
}

// ------------------------------------------------------------------ UUIDs

fn canonical_uuid(text: &str) -> Option<Vec<u8>> {
    let text = text.trim_end_matches(' ');
    let text = text
        .strip_prefix('{')
        .and_then(|t| t.strip_suffix('}'))
        .unwrap_or(text);
    if text.len() != 32 && text.len() != 36 {
        return None;
    }
    uuid::Uuid::parse_str(text)
        .ok()
        .map(|id| id.hyphenated().to_string().into_bytes())
}

fn uuid_from_bytes(bytes: &[u8], order: UuidByteOrder) -> String {
    let mut b: [u8; 16] = bytes.try_into().expect("checked length");
    match order {
        UuidByteOrder::Standard => {}
        UuidByteOrder::SqlServer => {
            b[0..4].reverse();
            b[4..6].reverse();
            b[6..8].reverse();
        }
        UuidByteOrder::MysqlSwapped => {
            let s = b;
            b[0..4].copy_from_slice(&s[4..8]);
            b[4..6].copy_from_slice(&s[2..4]);
            b[6..8].copy_from_slice(&s[0..2]);
        }
    }
    uuid::Uuid::from_bytes(b).hyphenated().to_string()
}

// ------------------------------------------------------------------- JSON

const MAX_JSON_DEPTH: usize = 256;

/// Object keys sorted, spacing removed, numbers in canonical decimal, string
/// escapes resolved. A repeated key keeps its last value, as `jsonb` does.
fn canonical_json(text: &str) -> Option<Vec<u8>> {
    let mut parser = JsonParser {
        bytes: text.as_bytes(),
        at: 0,
    };
    let mut out = Vec::with_capacity(text.len());
    parser.value(&mut out, 0)?;
    parser.space();
    (parser.at == parser.bytes.len()).then_some(out)
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl JsonParser<'_> {
    fn space(&mut self) {
        while matches!(self.bytes.get(self.at), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.at += 1;
        }
    }

    fn eat(&mut self, byte: u8) -> Option<()> {
        self.space();
        (self.bytes.get(self.at) == Some(&byte)).then(|| self.at += 1)
    }

    fn string(&mut self) -> Option<String> {
        self.space();
        let start = self.at;
        (self.bytes.get(self.at) == Some(&b'"')).then_some(())?;
        self.at += 1;
        loop {
            match self.bytes.get(self.at)? {
                b'"' => break,
                b'\\' => self.at += 2,
                _ => self.at += 1,
            }
        }
        self.at += 1;
        serde_json::from_slice(self.bytes.get(start..self.at)?).ok()
    }

    fn value(&mut self, out: &mut Vec<u8>, depth: usize) -> Option<()> {
        if depth > MAX_JSON_DEPTH {
            return None;
        }
        self.space();
        match self.bytes.get(self.at)? {
            b'{' => {
                self.at += 1;
                let mut members = std::collections::BTreeMap::new();
                if self.eat(b'}').is_none() {
                    loop {
                        let key = self.string()?;
                        self.eat(b':')?;
                        let mut value = Vec::new();
                        self.value(&mut value, depth + 1)?;
                        members.insert(key, value);
                        if self.eat(b',').is_none() {
                            self.eat(b'}')?;
                            break;
                        }
                    }
                }
                out.push(b'{');
                for (i, (key, value)) in members.into_iter().enumerate() {
                    if i > 0 {
                        out.push(b',');
                    }
                    out.extend(serde_json::to_vec(&key).ok()?);
                    out.push(b':');
                    out.extend(value);
                }
                out.push(b'}');
            }
            b'[' => {
                self.at += 1;
                out.push(b'[');
                if self.eat(b']').is_none() {
                    loop {
                        self.value(out, depth + 1)?;
                        if self.eat(b',').is_none() {
                            self.eat(b']')?;
                            break;
                        }
                        out.push(b',');
                    }
                }
                out.push(b']');
            }
            b'"' => {
                let text = self.string()?;
                out.extend(serde_json::to_vec(&text).ok()?);
            }
            b't' | b'f' | b'n' => {
                let word = [&b"true"[..], b"false", b"null"]
                    .into_iter()
                    .find(|word| self.bytes[self.at..].starts_with(word))?;
                self.at += word.len();
                out.extend_from_slice(word);
            }
            b'-' | b'0'..=b'9' => {
                let start = self.at;
                while matches!(
                    self.bytes.get(self.at),
                    Some(b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9')
                ) {
                    self.at += 1;
                }
                let text = std::str::from_utf8(&self.bytes[start..self.at]).ok()?;
                out.extend(Decimal::parse(text)?.to_string().into_bytes());
            }
            _ => return None,
        }
        Some(())
    }
}

#[cfg(test)]
#[path = "canon_tests.rs"]
mod tests;
