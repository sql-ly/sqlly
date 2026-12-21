//! What comes back: the reply's JSON, gzip partitions and the text encoding
//! of every value type. Pure.
//!
//! Every value arrives as text. Numbers, dates and times are rebuilt from
//! that text with integer arithmetic, never through a float, and a value that
//! does not look as documented is shown as it came.

use std::borrow::Cow;
use std::io::Read;

use chrono::NaiveDate;
use serde::Deserialize;
use serde_json::Value;
use sqlly_core::{CellValue, ResultColumn};

/// Reply code for a result that the server cut short.
pub const INCOMPLETE_RESULT: &str = "391908";

/// One reply. Snowflake documents these fields by example, so all of them
/// may be missing.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct StatementReply {
    pub code: Option<String>,
    pub message: Option<String>,
    pub sql_state: Option<String>,
    pub statement_handle: Option<String>,
    pub statement_handles: Option<Vec<String>>,
    pub created_on: Option<i64>,
    pub result_set_meta_data: Option<ResultSetMetaData>,
    pub data: Option<Vec<Vec<Value>>>,
    pub stats: Option<DmlStats>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ResultSetMetaData {
    pub num_rows: Option<u64>,
    pub row_type: Option<Vec<ColumnType>>,
    pub partition_info: Option<Vec<PartitionInfo>>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PartitionInfo {
    pub row_count: Option<u64>,
    pub uncompressed_size: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct ColumnType {
    pub name: Option<String>,
    #[serde(rename = "type")]
    pub kind: Option<String>,
    pub length: Option<i64>,
    pub precision: Option<i64>,
    pub scale: Option<i64>,
    pub nullable: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct DmlStats {
    pub num_rows_inserted: Option<u64>,
    pub num_rows_updated: Option<u64>,
    pub num_rows_deleted: Option<u64>,
    pub num_duplicate_rows_updated: Option<u64>,
}

impl DmlStats {
    /// Rows the statement changed; `None` when no count was reported.
    pub fn rows_changed(&self) -> Option<u64> {
        [
            self.num_rows_inserted,
            self.num_rows_updated,
            self.num_rows_deleted,
        ]
        .into_iter()
        .flatten()
        .reduce(u64::saturating_add)
    }
}

impl StatementReply {
    pub fn columns(&self) -> &[ColumnType] {
        self.result_set_meta_data
            .as_ref()
            .and_then(|m| m.row_type.as_deref())
            .unwrap_or_default()
    }

    pub fn partitions(&self) -> &[PartitionInfo] {
        self.result_set_meta_data
            .as_ref()
            .and_then(|m| m.partition_info.as_deref())
            .unwrap_or_default()
    }

    /// Whether the result only repeats the row counts of a DML statement
    /// (`number of rows inserted`). `COPY` reports counts too, but its result
    /// lists the files and is worth showing.
    pub fn only_counts_rows(&self) -> bool {
        self.columns().iter().all(|c| {
            c.name
                .as_deref()
                .is_some_and(|n| n.to_ascii_lowercase().starts_with("number of "))
        })
    }

    /// The text of a reply that only says a statement worked: one column
    /// named `status` with one row, as DDL and `USE` return.
    pub fn status_text(&self) -> Option<&str> {
        let [column] = self.columns() else {
            return None;
        };
        if !column.name.as_deref()?.eq_ignore_ascii_case("status") {
            return None;
        }
        match self.data.as_deref()? {
            [row] => row.first()?.as_str(),
            _ => None,
        }
    }
}

/// The rows of a later partition, which arrive without metadata: an object
/// holding `data`, or the bare array.
pub fn parse_partition(body: &[u8]) -> Result<Vec<Vec<Value>>, String> {
    #[derive(Deserialize)]
    struct Partition {
        data: Vec<Vec<Value>>,
    }
    let bare = body
        .iter()
        .find(|b| !b.is_ascii_whitespace())
        .is_some_and(|b| *b == b'[');
    if bare {
        return serde_json::from_slice(body).map_err(|e| e.to_string());
    }
    serde_json::from_slice::<Partition>(body)
        .map(|p| p.data)
        .map_err(|e| e.to_string())
}

#[derive(Debug, PartialEq, Eq)]
pub enum InflateError {
    Corrupt(String),
    TooLarge,
}

/// The body as plain bytes. Gzip is recognised by its first bytes rather than
/// by header, since JSON can never start with them.
pub fn inflate(body: &[u8], limit: usize) -> Result<Cow<'_, [u8]>, InflateError> {
    if !body.starts_with(&[0x1f, 0x8b]) {
        return Ok(Cow::Borrowed(body));
    }
    let mut out = Vec::new();
    flate2::read::MultiGzDecoder::new(body)
        .take(limit as u64 + 1)
        .read_to_end(&mut out)
        .map_err(|e| InflateError::Corrupt(e.to_string()))?;
    if out.len() > limit {
        return Err(InflateError::TooLarge);
    }
    Ok(Cow::Owned(out))
}

/// The longest text length Snowflake gives a column declared without one.
const DEFAULT_TEXT_LENGTHS: [i64; 2] = [16_777_216, 134_217_728];

impl ColumnType {
    fn is(&self, kind: &str) -> bool {
        self.kind
            .as_deref()
            .is_some_and(|k| k.eq_ignore_ascii_case(kind))
    }

    /// The SQL spelling of the type (`NUMBER(38,0)`, `VARCHAR(20)`).
    pub fn label(&self) -> String {
        let kind = self.kind.as_deref().unwrap_or("").to_ascii_uppercase();
        match kind.as_str() {
            "FIXED" => match (self.precision, self.scale) {
                (Some(p), Some(s)) => format!("NUMBER({p},{s})"),
                (Some(p), None) => format!("NUMBER({p})"),
                _ => "NUMBER".to_string(),
            },
            "REAL" => "FLOAT".to_string(),
            "TEXT" => match self.length {
                Some(n) if n > 0 && !DEFAULT_TEXT_LENGTHS.contains(&n) => {
                    format!("VARCHAR({n})")
                }
                _ => "VARCHAR".to_string(),
            },
            "TIME" | "TIMESTAMP_NTZ" | "TIMESTAMP_LTZ" | "TIMESTAMP_TZ" => match self.scale {
                Some(s) => format!("{kind}({s})"),
                None => kind,
            },
            "" => "unknown".to_string(),
            _ => kind,
        }
    }

    pub fn to_result_column(&self) -> ResultColumn {
        ResultColumn {
            name: self.name.clone().unwrap_or_default(),
            data_type: self.label(),
            nullable: self.nullable.unwrap_or(true),
        }
    }

    pub fn decode(&self, value: &Value) -> CellValue {
        let text = match value {
            Value::Null => return CellValue::Null,
            Value::String(text) => text,
            // Not documented: kept readable instead of failing the result.
            other => return CellValue::String(other.to_string()),
        };
        self.decode_text(text)
            .unwrap_or_else(|| CellValue::String(text.clone()))
    }

    /// `None` when `text` is not in the documented form.
    fn decode_text(&self, text: &str) -> Option<CellValue> {
        if self.is("fixed") {
            let whole: i64 = text.parse().ok()?;
            // `007` or `+7` would change when printed back.
            return (whole.to_string() == text).then_some(CellValue::I64(whole));
        }
        if self.is("real") {
            let number: f64 = text.parse().ok()?;
            return number.is_finite().then_some(CellValue::F64(number));
        }
        if self.is("boolean") {
            return match text.to_ascii_lowercase().as_str() {
                "true" | "1" => Some(CellValue::Bool(true)),
                "false" | "0" => Some(CellValue::Bool(false)),
                _ => None,
            };
        }
        if self.is("binary") {
            return hex(text).map(CellValue::Bytes);
        }
        let shown = if self.is("date") {
            date(text.parse().ok()?)
        } else if self.is("time") {
            let nanos = nanoseconds(text)?;
            (0..DAY_NANOS).contains(&nanos).then(|| self.clock(nanos))
        } else if self.is("timestamp_ntz") {
            self.moment(nanoseconds(text)?)
        } else if self.is("timestamp_ltz") {
            // Shown in UTC and marked so: the session's time zone is not part
            // of the reply.
            Some(format!("{} +00:00", self.moment(nanoseconds(text)?)?))
        } else if self.is("timestamp_tz") {
            let (seconds, offset) = text.split_once(' ')?;
            let minutes = offset.parse::<i128>().ok()? - 1440;
            if !(-1440..=1440).contains(&minutes) {
                return None;
            }
            let local = nanoseconds(seconds)? + minutes * 60 * SECOND_NANOS;
            let sign = if minutes < 0 { '-' } else { '+' };
            let away = minutes.abs();
            Some(format!(
                "{} {sign}{:02}:{:02}",
                self.moment(local)?,
                away / 60,
                away % 60
            ))
        } else {
            None
        };
        shown.map(CellValue::String)
    }

    fn moment(&self, nanos: i128) -> Option<String> {
        let day = date(i64::try_from(nanos.div_euclid(DAY_NANOS)).ok()?)?;
        Some(format!("{day} {}", self.clock(nanos.rem_euclid(DAY_NANOS))))
    }

    /// Time of day with as many decimals as the column has, or as many as
    /// the value needs when the column does not say.
    fn clock(&self, nanos: i128) -> String {
        let seconds = nanos / SECOND_NANOS;
        let fraction = format!("{:09}", nanos % SECOND_NANOS);
        let wanted = match self.scale {
            Some(scale) => usize::try_from(scale).unwrap_or(0).min(9),
            None => 0,
        };
        let needed = fraction.trim_end_matches('0').len();
        let fraction = &fraction[..wanted.max(needed)];
        let dot = if fraction.is_empty() { "" } else { "." };
        format!(
            "{:02}:{:02}:{:02}{dot}{fraction}",
            seconds / 3600,
            seconds / 60 % 60,
            seconds % 60
        )
    }
}

const SECOND_NANOS: i128 = 1_000_000_000;
const DAY_NANOS: i128 = 86_400 * SECOND_NANOS;

fn date(days: i64) -> Option<String> {
    let epoch = NaiveDate::from_ymd_opt(1970, 1, 1)?;
    let day = epoch.checked_add_signed(chrono::Duration::try_days(days)?)?;
    Some(day.format("%Y-%m-%d").to_string())
}

/// `[-]seconds.fraction` as nanoseconds. A value without a decimal point is
/// refused: one documented example uses that form for whole nanoseconds, and
/// guessing the unit could show a wrong time.
fn nanoseconds(text: &str) -> Option<i128> {
    let (negative, digits) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text),
    };
    let (seconds, fraction) = digits.split_once('.')?;
    let all_digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if !all_digits(seconds) || !all_digits(fraction) || seconds.len() > 18 || fraction.len() > 9 {
        return None;
    }
    let total = seconds.parse::<i128>().ok()? * SECOND_NANOS
        + format!("{fraction:0<9}").parse::<i128>().ok()?;
    Some(if negative { -total } else { total })
}

fn hex(text: &str) -> Option<Vec<u8>> {
    let digits = text.as_bytes();
    if !digits.len().is_multiple_of(2) {
        return None;
    }
    digits
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| {
            let high = char::from(pair[0]).to_digit(16)?;
            let low = char::from(pair[1]).to_digit(16)?;
            u8::try_from(high * 16 + low).ok()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn column(kind: &str, scale: Option<i64>) -> ColumnType {
        ColumnType {
            kind: Some(kind.to_string()),
            scale,
            ..ColumnType::default()
        }
    }

    fn decoded(kind: &str, scale: Option<i64>, text: &str) -> CellValue {
        column(kind, scale).decode(&Value::String(text.to_string()))
    }

    fn string(text: &str) -> CellValue {
        CellValue::String(text.to_string())
    }

    #[test]
    fn numbers_stay_exact() {
        assert_eq!(decoded("fixed", Some(0), "-42"), CellValue::I64(-42));
        assert_eq!(decoded("FIXED", Some(0), "42"), CellValue::I64(42));
        for text in [
            "99999999999999999999999999999999999999",
            "123.450",
            "0.10000000000000000000000000001",
        ] {
            assert_eq!(decoded("fixed", Some(2), text), string(text));
        }
        assert_eq!(decoded("real", None, "1.5"), CellValue::F64(1.5));
        assert_eq!(decoded("real", None, "NaN"), string("NaN"));
        assert_eq!(decoded("real", None, "inf"), string("inf"));
        assert_eq!(decoded("decfloat", None, "1.23E+50"), string("1.23E+50"));
    }

    #[test]
    fn dates_and_times_follow_the_documented_encodings() {
        assert_eq!(decoded("date", None, "18262"), string("2020-01-01"));
        assert_eq!(decoded("date", None, "-1"), string("1969-12-31"));
        assert_eq!(
            decoded("time", Some(0), "82919.000000000"),
            string("23:01:59")
        );
        assert_eq!(
            decoded("timestamp_ntz", Some(3), "1616173619.000000000"),
            string("2021-03-19 17:06:59.000")
        );
        assert_eq!(
            decoded("timestamp_ntz", Some(9), "1616173619.123456789"),
            string("2021-03-19 17:06:59.123456789")
        );
        assert_eq!(
            decoded("timestamp_ltz", Some(0), "1616173619.000000000"),
            string("2021-03-19 17:06:59 +00:00")
        );
        assert_eq!(
            decoded("timestamp_tz", Some(0), "1616173619.000000000 1500"),
            string("2021-03-19 18:06:59 +01:00")
        );
        assert_eq!(
            decoded("timestamp_tz", Some(0), "1616173619.000000000 1110"),
            string("2021-03-19 11:36:59 -05:30")
        );
    }

    #[test]
    fn times_before_1970_round_down_not_towards_zero() {
        assert_eq!(
            decoded("timestamp_ntz", Some(1), "-0.500000000"),
            string("1969-12-31 23:59:59.5")
        );
        assert_eq!(
            decoded("timestamp_ntz", Some(0), "-86400.000000000"),
            string("1969-12-31 00:00:00")
        );
    }

    #[test]
    fn a_value_in_an_undocumented_form_is_shown_as_it_came() {
        for (kind, text) in [
            ("timestamp_ntz", "1616173619000000000"),
            ("timestamp_tz", "1616173619.000000000"),
            ("timestamp_tz", "1616173619.000000000 9999"),
            ("time", "99999.000000000"),
            ("date", "2020-01-01"),
            ("date", "999999999999"),
            ("boolean", "maybe"),
            ("binary", "ABC"),
            ("binary", "zz"),
            ("fixed", "007"),
            ("variant", "{\"a\": 1}"),
            ("a_future_type", "x"),
        ] {
            assert_eq!(decoded(kind, None, text), string(text), "{kind}");
        }
        assert_eq!(
            column("text", None).decode(&serde_json::json!({"a": 1})),
            string("{\"a\":1}")
        );
    }

    #[test]
    fn null_text_and_null_differ() {
        assert_eq!(column("text", None).decode(&Value::Null), CellValue::Null);
        assert_eq!(decoded("text", None, "null"), string("null"));
        assert_eq!(decoded("text", None, ""), string(""));
        assert_eq!(decoded("boolean", None, "true"), CellValue::Bool(true));
        assert_eq!(
            decoded("binary", None, "48656C"),
            CellValue::Bytes(b"Hel".to_vec())
        );
    }

    #[test]
    fn labels_read_like_sql() {
        let label = |json: &str| serde_json::from_str::<ColumnType>(json).unwrap().label();
        assert_eq!(
            label(r#"{"type":"fixed","precision":38,"scale":0}"#),
            "NUMBER(38,0)"
        );
        assert_eq!(label(r#"{"type":"TEXT","length":20}"#), "VARCHAR(20)");
        assert_eq!(label(r#"{"type":"text","length":16777216}"#), "VARCHAR");
        assert_eq!(label(r#"{"type":"real"}"#), "FLOAT");
        assert_eq!(label(r#"{"type":"variant"}"#), "VARIANT");
        assert_eq!(label("{}"), "unknown");
    }

    #[test]
    fn partitions_come_gzipped_or_plain() {
        let plain = br#"{"data":[["1",null]]}"#;
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(plain).unwrap();
        let packed = encoder.finish().unwrap();
        let rows = parse_partition(&inflate(&packed, 1024).unwrap()).unwrap();
        assert_eq!(rows, parse_partition(br#" [["1",null]]"#).unwrap());
        assert_eq!(&*inflate(plain, 1024).unwrap(), plain);
        assert!(matches!(
            inflate(&packed[..packed.len() - 9], 1024),
            Err(InflateError::Corrupt(_))
        ));
        assert_eq!(inflate(&packed, 4), Err(InflateError::TooLarge));
        assert!(parse_partition(br#"{"data":[["1""#).is_err());
        assert!(parse_partition(b"{}").is_err());
    }

    #[test]
    fn changed_rows_are_unknown_until_reported() {
        assert_eq!(DmlStats::default().rows_changed(), None);
        let stats: DmlStats =
            serde_json::from_str(r#"{"numRowsInserted":2,"numRowsDeleted":1}"#).unwrap();
        assert_eq!(stats.rows_changed(), Some(3));
    }
}
