//! How each engine's values become text and back without losing anything.
//!
//! Every cell is captured as `Option<String>` through a projection chosen from
//! the column's type, and restored through a literal typed as that column. A
//! type SQLLY cannot carry through that round trip is marked
//! [`ValueClass::Unsupported`]; it is never captured approximately.

use serde::{Deserialize, Serialize};
use sqlly_core::{CellValue, ConnectionKind, DatabaseType};

use super::request::Cell;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ValueClass {
    Text,
    /// Blank-padded text, where trailing spaces carry no meaning.
    FixedText,
    Number,
    Float,
    Bool,
    Date,
    DateTime,
    /// A moment with an offset, captured in UTC.
    Instant,
    Time,
    Binary,
    /// Captured through the engine's own text form (uuid, json, enum, …).
    Other,
    /// SQLite: a column holds any type, captured as an SQL literal.
    Dynamic,
    Unsupported,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ColumnShape {
    pub name: String,
    /// The declared type, spelled so it can be used in a cast.
    pub type_sql: String,
    pub class: ValueClass,
    pub identity: bool,
    /// Computed, generated or version columns: never written.
    pub computed: bool,
    /// The column's own collation (SQL Server) or character set (MySQL), when
    /// it decides which characters the column can hold.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub charset: Option<String>,
}

impl ColumnShape {
    pub fn captured(&self) -> bool {
        !self.computed && self.class != ValueClass::Unsupported
    }

    /// The name goes into SQL without quotes, also from a file.
    fn charset(&self) -> Option<&str> {
        self.charset.as_deref().filter(|name| {
            !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        })
    }
}

/// Classifies a type from its bare lower-case name.
pub(super) fn classify(db: DatabaseType, base: &str) -> ValueClass {
    use ValueClass::*;
    let base = base.trim();
    match db.connection_kind() {
        ConnectionKind::Tds => match base {
            "varchar" | "nvarchar" | "text" | "ntext" | "sysname" => Text,
            "char" | "nchar" => FixedText,
            "tinyint" | "smallint" | "int" | "bigint" | "decimal" | "numeric" | "money"
            | "smallmoney" => Number,
            "float" | "real" => Float,
            "bit" => Bool,
            "date" => Date,
            "datetime" | "datetime2" | "smalldatetime" => DateTime,
            "datetimeoffset" => Instant,
            "time" => Time,
            "binary" | "varbinary" | "image" => Binary,
            "uniqueidentifier" | "xml" => Other,
            _ => Unsupported,
        },
        ConnectionKind::PostgresWire => match base {
            "text" | "varchar" | "name" | "citext" => Text,
            "bpchar" => FixedText,
            "int2" | "int4" | "int8" | "numeric" | "oid" => Number,
            "float4" | "float8" => Float,
            "bool" => Bool,
            "date" => Date,
            "timestamp" => DateTime,
            "timestamptz" => Instant,
            "time" | "timetz" => Time,
            "bytea" => Binary,
            // Text forms PostgreSQL reads back only to a rounded or
            // locale-dependent value.
            "money" => Unsupported,
            _ => Other,
        },
        ConnectionKind::MySqlWire => match base {
            "varchar" | "text" | "tinytext" | "mediumtext" | "longtext" => Text,
            "char" => FixedText,
            "tinyint" | "smallint" | "mediumint" | "int" | "bigint" | "decimal" | "year"
            | "bit" => Number,
            "float" | "double" => Float,
            "date" => Date,
            "datetime" => DateTime,
            "timestamp" => Instant,
            "time" => Time,
            "binary" | "varbinary" | "blob" | "tinyblob" | "mediumblob" | "longblob" => Binary,
            "enum" | "set" | "json" | "uuid" | "inet4" | "inet6" => Other,
            _ => Unsupported,
        },
        ConnectionKind::SqliteFile => Dynamic,
        _ => match base {
            "varchar" => Text,
            "tinyint" | "smallint" | "integer" | "bigint" | "hugeint" | "utinyint"
            | "usmallint" | "uinteger" | "ubigint" | "uhugeint" | "decimal" => Number,
            "float" | "double" => Float,
            "boolean" => Bool,
            "date" => Date,
            "timestamp" | "timestamp_s" | "timestamp_ms" | "timestamp_ns" => DateTime,
            "timestamp with time zone" => Instant,
            "time" => Time,
            "blob" => Binary,
            "uuid" | "json" | "interval" | "enum" => Other,
            _ => Unsupported,
        },
    }
}

/// SQL that turns `expr`, already of the column's type, into exact text.
pub(super) fn project(db: DatabaseType, column: &ColumnShape, expr: &str) -> String {
    use ValueClass::*;
    let base = base_type(&column.type_sql);
    match db.connection_kind() {
        ConnectionKind::Tds => match (column.class, base.as_str()) {
            (Text | FixedText, "text") => format!("CONVERT(varchar(max), {expr})"),
            (Text | FixedText, "ntext") => format!("CONVERT(nvarchar(max), {expr})"),
            (Text | FixedText, _) => format!("CONVERT(nvarchar(max), {expr})"),
            (Float, _) => format!("CONVERT(varchar(64), {expr}, 3)"),
            (Date, _) => format!("CONVERT(varchar(64), {expr}, 23)"),
            (DateTime, "datetime2") => format!("CONVERT(varchar(64), {expr}, 126)"),
            (DateTime, _) => {
                format!("CONVERT(varchar(64), CONVERT(datetime2(3), {expr}), 126)")
            }
            // The stored offset is part of the value.
            (Instant | Time, _) => format!("CONVERT(varchar(64), {expr}, 121)"),
            (Binary, _) => {
                format!("CONVERT(varchar(max), CONVERT(varbinary(max), {expr}), 2)")
            }
            (Number, "money" | "smallmoney") => format!("CONVERT(varchar(64), {expr}, 2)"),
            (Other, "xml") => format!("CONVERT(nvarchar(max), {expr})"),
            _ => format!("CONVERT(varchar(64), {expr})"),
        },
        ConnectionKind::PostgresWire => match column.class {
            Binary => format!("encode({expr}, 'hex')"),
            Instant => format!("CAST(timezone('UTC', {expr}) AS text)"),
            _ => format!("CAST({expr} AS text)"),
        },
        ConnectionKind::MySqlWire => match (column.class, base.as_str()) {
            (Binary, _) => format!("HEX({expr})"),
            (Number, "bit") => format!("CAST(({expr}) + 0 AS CHAR)"),
            // The stored moment itself, spelled in UTC. The column's own text
            // form uses the session's time zone and repeats an hour each autumn.
            (Instant, _) => format!(
                "CASE WHEN CAST({expr} AS CHAR) LIKE '0000%' THEN CAST({expr} AS CHAR) ELSE \
                 CAST(CAST(DATE_ADD(CAST('1970-01-01' AS DATETIME(6)), INTERVAL UNIX_TIMESTAMP({expr}) SECOND) \
                 AS DATETIME{}) AS CHAR) END",
                fraction(&column.type_sql)
            ),
            // As a double: MySQL prints a FLOAT to six digits only.
            (Float, _) => format!("CAST(({expr}) + 0e0 AS CHAR)"),
            _ => format!("CONVERT({expr} USING utf8mb4)"),
        },
        // quote() stops at a NUL character inside text.
        ConnectionKind::SqliteFile => format!(
            "CASE WHEN typeof({expr}) = 'text' AND instr(CAST({expr} AS BLOB), X'00') > 0 \
             THEN 'CAST(X''' || hex(CAST({expr} AS BLOB)) || ''' AS TEXT)' ELSE quote({expr}) END"
        ),
        _ => match column.class {
            Binary => format!("hex({expr})"),
            _ => format!("CAST({expr} AS VARCHAR)"),
        },
    }
}

/// One projected cell. `Err` when its text is not text at all.
pub(super) fn captured(db: DatabaseType, value: Option<&CellValue>) -> Result<Cell, ()> {
    let Some(CellValue::Bytes(bytes)) = value else {
        return Ok(super::catalog::text(value));
    };
    if let Ok(text) = std::str::from_utf8(bytes) {
        return Ok(Some(text.to_string()));
    }
    // SQLite keeps any bytes as text; `quote()` put them between quotes.
    let quoted = (db.connection_kind() == ConnectionKind::SqliteFile)
        .then(|| bytes.strip_prefix(b"'")?.strip_suffix(b"'"))
        .flatten()
        .ok_or(())?;
    let mut raw = Vec::with_capacity(quoted.len());
    let mut rest = quoted.iter();
    while let Some(byte) = rest.next() {
        raw.push(*byte);
        if *byte == b'\'' {
            rest.next();
        }
    }
    Ok(Some(format!("CAST(X'{}' AS TEXT)", hex(&raw))))
}

/// The value `expression` will have once stored, as exact text. The cast is
/// left uncapped for text so a value the column would refuse is shown whole.
pub(super) fn project_new_value(
    db: DatabaseType,
    column: &ColumnShape,
    expression: &str,
) -> String {
    use ValueClass::*;
    let kind = db.connection_kind();
    let base = base_type(&column.type_sql);
    let cast = match kind {
        ConnectionKind::SqliteFile => format!("({expression})"),
        ConnectionKind::Tds => {
            let target = match column.class {
                Text | FixedText => "nvarchar(max)",
                Binary => "varbinary(max)",
                _ => column.type_sql.as_str(),
            };
            format!("CONVERT({target}, ({expression}))")
        }
        ConnectionKind::PostgresWire => match column.class {
            Text | FixedText => format!("CAST(({expression}) AS text)"),
            _ => format!("CAST(({expression}) AS {})", column.type_sql),
        },
        ConnectionKind::MySqlWire => match column.class {
            Date => format!("CAST(({expression}) AS DATE)"),
            DateTime | Instant => {
                format!(
                    "CAST(({expression}) AS DATETIME{})",
                    fraction(&column.type_sql)
                )
            }
            Time => format!("CAST(({expression}) AS TIME{})", fraction(&column.type_sql)),
            Number if base == "decimal" => {
                format!(
                    "CAST(({expression}) AS DECIMAL{})",
                    arguments(&column.type_sql)
                )
            }
            // Stored JSON is respaced and reordered; so is this.
            Other if base == "json" => format!("CAST(({expression}) AS JSON)"),
            _ => format!("({expression})"),
        },
        _ => match column.class {
            Text => format!("CAST(({expression}) AS VARCHAR)"),
            _ => format!("CAST(({expression}) AS {})", column.type_sql),
        },
    };
    project(db, column, &cast)
}

/// A condition that holds when a value does not survive the trip through
/// Unicode text and back, for example because its code page gives two bytes
/// the same character. `None` where that cannot happen.
pub(super) fn inexact(db: DatabaseType, column: &ColumnShape, expr: &str) -> Option<String> {
    use ValueClass::*;
    if !matches!(column.class, Text | FixedText) {
        return None;
    }
    let charset = column.charset()?;
    match (db.connection_kind(), base_type(&column.type_sql).as_str()) {
        (ConnectionKind::Tds, "varchar" | "char" | "text") => Some(format!(
            "CONVERT(varbinary(max), CONVERT(varchar(max), {expr})) <> CONVERT(varbinary(max), \
             CONVERT(varchar(max), CONVERT(nvarchar(max), {expr}) COLLATE {charset}))"
        )),
        (ConnectionKind::MySqlWire, _) if !charset.starts_with("utf8") => Some(format!(
            "HEX({expr}) <> HEX(CONVERT(CONVERT({expr} USING utf8mb4) USING {charset}))"
        )),
        _ => None,
    }
}

/// The number of bytes a value takes, for the size limit.
pub(super) fn byte_length(db: DatabaseType, column: &ColumnShape, expr: &str) -> String {
    match db.connection_kind() {
        ConnectionKind::Tds => format!("CONVERT(bigint, DATALENGTH({expr}))"),
        ConnectionKind::PostgresWire => {
            format!(
                "CAST(octet_length({}) AS bigint)",
                project(db, column, expr)
            )
        }
        ConnectionKind::MySqlWire => format!("LENGTH({expr})"),
        ConnectionKind::SqliteFile => format!("LENGTH({expr})"),
        _ => format!("LENGTH({})", project(db, column, expr)),
    }
}

/// A literal that stores exactly `value` in the column.
pub(super) fn literal(db: DatabaseType, column: &ColumnShape, value: &Cell) -> String {
    use ValueClass::*;
    let Some(value) = value else {
        return "NULL".to_string();
    };
    match db.connection_kind() {
        ConnectionKind::Tds => {
            let text = format!("N'{}'", value.replace('\'', "''"));
            let ty = &column.type_sql;
            match (column.class, base_type(ty).as_str()) {
                (Text | FixedText, "text" | "ntext") => text,
                (Float, _) => format!("CONVERT({ty}, {text}, 3)"),
                (Date, _) => format!("CONVERT({ty}, {text}, 23)"),
                (DateTime, _) => format!("CONVERT({ty}, CONVERT(datetime2(7), {text}, 126))"),
                (Instant | Time, _) => format!("CONVERT({ty}, {text}, 121)"),
                (Binary, _) => format!("CONVERT(varbinary(max), '{}', 2)", hex_only(value)),
                (Number, "money" | "smallmoney") => format!("CONVERT({ty}, {text}, 2)"),
                // Without the collation the text goes through the database's
                // code page, which turns what it lacks into question marks.
                (Text | FixedText, "varchar" | "char") => match column.charset() {
                    Some(collation) => format!("CONVERT({ty}, {text} COLLATE {collation})"),
                    None => format!("CONVERT({ty}, {text})"),
                },
                _ => format!("CONVERT({ty}, {text})"),
            }
        }
        ConnectionKind::PostgresWire => {
            // Sessions set standard_conforming_strings on.
            let text = format!("'{}'", value.replace('\'', "''"));
            match column.class {
                Binary => format!("decode('{}', 'hex')", hex_only(value)),
                Instant => format!("(CAST({text} AS timestamp) AT TIME ZONE 'UTC')"),
                _ => format!("CAST({text} AS {})", column.type_sql),
            }
        }
        ConnectionKind::MySqlWire => {
            // Hex keeps the text out of reach of NO_BACKSLASH_ESCAPES.
            let text = || format!("_utf8mb4 X'{}'", hex(value.as_bytes()));
            match column.class {
                Binary => format!("X'{}'", hex_only(value)),
                Number | Float if plain_number(value) => value.clone(),
                // In the repeated hour this may miss; reading it back tells.
                Instant if !value.starts_with("0000") => {
                    format!("CONVERT_TZ({}, '+00:00', @@session.time_zone)", text())
                }
                Other if base_type(&column.type_sql) == "json" => {
                    format!("CAST({} AS JSON)", text())
                }
                _ => text(),
            }
        }
        // `quote()` already wrote a literal; anything else is re-quoted.
        ConnectionKind::SqliteFile => {
            if sqlite_literal(value) {
                value.clone()
            } else {
                format!("'{}'", value.replace('\'', "''"))
            }
        }
        _ => {
            // DuckDB takes no statement with a NUL character in it. One call
            // with many arguments, because `||` nests a level per NUL and
            // DuckDB limits the depth.
            let mut text = value
                .split('\0')
                .map(|part| format!("'{}'", part.replace('\'', "''")))
                .collect::<Vec<_>>()
                .join(", chr(0), ");
            if value.contains('\0') {
                text = format!("concat({text})");
            }
            match column.class {
                Binary => format!("unhex('{}')", hex_only(value)),
                _ => format!("CAST({text} AS {})", column.type_sql),
            }
        }
    }
}

/// Whether the column stored `found` when given `wanted`.
pub(super) fn stored_as(
    db: DatabaseType,
    column: &ColumnShape,
    wanted: &Cell,
    found: &Cell,
) -> bool {
    if equivalent(column.class, wanted, found) {
        return true;
    }
    // A MySQL FLOAT keeps the nearest single-precision value.
    let single = |cell: &Cell| {
        cell.as_ref()
            .and_then(|v| v.trim().parse::<f64>().ok())
            .map(|v| v as f32)
    };
    db.connection_kind() == ConnectionKind::MySqlWire
        && column.class == ValueClass::Float
        && base_type(&column.type_sql) == "float"
        && single(wanted).is_some()
        && single(wanted) == single(found)
}

/// Whether two captured cells are the same value of the column's type.
pub(super) fn equivalent(class: ValueClass, a: &Cell, b: &Cell) -> bool {
    let (Some(a), Some(b)) = (a, b) else {
        return a.is_none() && b.is_none();
    };
    if a == b {
        return true;
    }
    match class {
        ValueClass::FixedText => a.trim_end_matches(' ') == b.trim_end_matches(' '),
        ValueClass::Number => match (normal_number(a), normal_number(b)) {
            (Some(a), Some(b)) => a == b,
            _ => false,
        },
        ValueClass::Float => same_float(a, b),
        ValueClass::DateTime | ValueClass::Instant | ValueClass::Time => {
            trim_fraction(a) == trim_fraction(b)
        }
        ValueClass::Dynamic => {
            // Column affinity turns '5' into 5 and 5 into '5', or 5 into 5.0.
            // Two different texts are never the same value, nor is NULL.
            let quoted = |v: &str| v.starts_with('\'');
            if a == "NULL" || b == "NULL" || (quoted(a) && quoted(b)) {
                return false;
            }
            let bare = |v: &str| {
                v.strip_prefix('\'')
                    .and_then(|v| v.strip_suffix('\''))
                    .unwrap_or(v)
                    .to_string()
            };
            let (x, y) = (bare(a), bare(b));
            x == y
                || match (normal_number(&x), normal_number(&y)) {
                    (Some(x), Some(y)) => x == y,
                    _ => same_float(&x, &y),
                }
        }
        _ => false,
    }
}

fn same_float(a: &str, b: &str) -> bool {
    match (a.trim().parse::<f64>(), b.trim().parse::<f64>()) {
        (Ok(a), Ok(b)) => a == b || (a.is_nan() && b.is_nan()),
        _ => false,
    }
}

/// Sign, digits and scale without redundant zeros: `+01.50` is `1.5`.
fn normal_number(text: &str) -> Option<String> {
    let text = text.trim();
    let (negative, digits) = match text.as_bytes().first()? {
        b'-' => (true, &text[1..]),
        b'+' => (false, &text[1..]),
        _ => (false, text),
    };
    let (whole, fraction) = digits.split_once('.').unwrap_or((digits, ""));
    if whole.len() + fraction.len() == 0
        || !(whole.bytes().chain(fraction.bytes())).all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let whole = whole.trim_start_matches('0');
    let fraction = fraction.trim_end_matches('0');
    if whole.is_empty() && fraction.is_empty() {
        return Some("0".into());
    }
    Some(format!(
        "{}{whole}.{fraction}",
        if negative { "-" } else { "" }
    ))
}

/// Drops trailing zeros of a fractional second and the `T` separator.
fn trim_fraction(text: &str) -> String {
    let text = text.replace('T', " ");
    match text.split_once('.') {
        Some((head, tail)) => {
            let digits = tail.bytes().take_while(u8::is_ascii_digit).count();
            let kept = tail[..digits].trim_end_matches('0');
            let dot = if kept.is_empty() { "" } else { "." };
            format!("{head}{dot}{kept}{}", &tail[digits..])
        }
        None => text,
    }
}

pub(super) fn base_type(type_sql: &str) -> String {
    type_sql
        .split('(')
        .next()
        .unwrap_or(type_sql)
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .trim_matches(['[', ']', '"'])
        .to_ascii_lowercase()
}

fn arguments(type_sql: &str) -> &str {
    match (type_sql.find('('), type_sql.find(')')) {
        (Some(open), Some(close)) if open < close => &type_sql[open..=close],
        _ => "",
    }
}

fn fraction(type_sql: &str) -> &str {
    arguments(type_sql)
}

fn plain_number(value: &str) -> bool {
    !value.is_empty()
        && value.parse::<f64>().is_ok_and(f64::is_finite)
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'-' | b'+' | b'.' | b'e' | b'E'))
}

/// Exactly one literal as SQLite's `quote()` writes it.
fn sqlite_literal(value: &str) -> bool {
    if value == "NULL" || plain_number(value) || matches!(value, "9.0e+999" | "-9.0e+999") {
        return true;
    }
    if let Some(inner) = value.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')) {
        return !inner.replace("''", "").contains('\'');
    }
    value
        .strip_prefix("CAST(")
        .and_then(|v| v.strip_suffix(" AS TEXT)"))
        .unwrap_or(value)
        .strip_prefix("X'")
        .and_then(|v| v.strip_suffix('\''))
        .is_some_and(|v| v.bytes().all(|b| b.is_ascii_hexdigit()))
}

pub(super) fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::new(), |mut out, b| {
        let _ = write!(out, "{b:02X}");
        out
    })
}

fn hex_only(value: &str) -> String {
    value.chars().filter(char::is_ascii_hexdigit).collect()
}

/// A captured cell as a person should read it.
pub fn display_cell(class: ValueClass, cell: &Cell) -> String {
    match cell {
        None => "NULL".into(),
        Some(v) if class == ValueClass::Dynamic => v
            .strip_prefix('\'')
            .and_then(|v| v.strip_suffix('\''))
            .map_or_else(|| v.clone(), |v| v.replace("''", "'")),
        Some(v) if class == ValueClass::Binary => format!("0x{v}"),
        Some(v) => v.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cell(v: &str) -> Cell {
        Some(v.to_string())
    }

    fn column(type_sql: &str, class: ValueClass) -> ColumnShape {
        ColumnShape {
            name: "c".into(),
            type_sql: type_sql.into(),
            class,
            identity: false,
            computed: false,
            charset: None,
        }
    }

    #[test]
    fn the_same_value_in_two_spellings_is_equal() {
        use ValueClass::*;
        for (class, a, b, same) in [
            (Number, "1.50", "1.5", true),
            (Number, "-0", "0", true),
            (Number, "10", "1", false),
            (Number, "100", "1", false),
            (Number, "9007199254740993", "9007199254740992", false),
            (Float, "1e3", "1000", true),
            (
                DateTime,
                "2026-01-02T03:04:05.120",
                "2026-01-02 03:04:05.12",
                true,
            ),
            (
                DateTime,
                "2026-01-02 03:04:05.10",
                "2026-01-02 03:04:05.1",
                true,
            ),
            (DateTime, "2026-01-02 03:04:10", "2026-01-02 03:04:1", false),
            (Text, "a ", "a", false),
            (FixedText, "a  ", "a", true),
            (Dynamic, "'5'", "5", true),
            (Dynamic, "'5a'", "5", false),
        ] {
            assert_eq!(equivalent(class, &cell(a), &cell(b)), same, "{a} / {b}");
        }
        assert!(!equivalent(Text, &None, &cell("")));
    }

    #[test]
    fn a_literal_cannot_break_out() {
        use DatabaseType::*;
        let hostile = cell("x'); DROP TABLE t; --\\");
        let text = column("text", ValueClass::Text);
        assert_eq!(
            literal(SqlServer, &text, &hostile),
            "N'x''); DROP TABLE t; --\\'"
        );
        assert!(literal(MySql, &text, &hostile).starts_with("_utf8mb4 X'7827"));
        let dynamic = column("", ValueClass::Dynamic);
        assert_eq!(literal(Sqlite, &dynamic, &cell("'it''s'")), "'it''s'");
        assert_eq!(
            literal(Sqlite, &dynamic, &cell("'a'); DROP TABLE t; --'")),
            "'''a''); DROP TABLE t; --'''"
        );
        let number = column("int", ValueClass::Number);
        assert!(!literal(MySql, &number, &cell("1 OR 1=1")).contains("OR"));
        let blob = column("bytea", ValueClass::Binary);
        assert_eq!(
            literal(Postgres, &blob, &cell("00ff'x")),
            "decode('00ff', 'hex')"
        );
    }
}
