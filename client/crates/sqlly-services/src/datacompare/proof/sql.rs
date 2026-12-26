//! The SELECT statements the check sends. Nothing here writes.
//!
//! [`read_expr`] gives a column's lossless value for SQLly to encode.
//! [`hash_input`] gives the server's own rendering of the canonical form, for
//! the types where one exists; [`probe_sql`] checks on the live server that
//! the rendering really is the canonical one before it is relied on.

use super::rules::{Kind, PairRule, Tolerances};
use super::types::{ColumnType, Dialect, PgText, TypeClass, pg_text};

/// Oracle limits a VARCHAR2 to 4,000 bytes; the row text holds 32 per column.
pub const MAX_HASHED_COLUMNS: usize = 120;

/// Stands for a value the server gave no text for. Reading one stops the
/// table: it says nothing about what the value is.
pub const UNRENDERED: &str = "!unrendered";

/// Keep a value the expression could not render apart from NULL.
fn guarded(operand: &str, expr: &str) -> String {
    format!("CASE WHEN {operand} IS NULL THEN NULL ELSE COALESCE({expr}, '{UNRENDERED}') END")
}

/// A `sql_variant` with its base type, size and exact value.
fn variant_expr(x: &str) -> String {
    let about = |name: &str| {
        format!("COALESCE(CONVERT(nvarchar(128), SQL_VARIANT_PROPERTY({x}, '{name}')), N'-')")
    };
    // Style 2 of a binary is its hex digits; for floating point those are
    // the bits, which no decimal text of older servers gives.
    let bits = |ty: &str, size: u8| {
        format!("CONVERT(nvarchar(max), CONVERT(varbinary({size}), CONVERT({ty}, {x})), 2)")
    };
    let dated = |ty: &str| format!("CONVERT(nvarchar(40), CONVERT({ty}, {x}), 121)");
    format!(
        "{} + N'(' + {} + N',' + {} + N',' + {} + N') ' + CASE CONVERT(nvarchar(128), SQL_VARIANT_PROPERTY({x}, 'BaseType')) WHEN 'float' THEN {} WHEN 'real' THEN {} WHEN 'money' THEN CONVERT(nvarchar(40), CONVERT(money, {x}), 2) WHEN 'smallmoney' THEN CONVERT(nvarchar(40), CONVERT(smallmoney, {x}), 2) WHEN 'datetime' THEN {} WHEN 'smalldatetime' THEN {} WHEN 'datetime2' THEN {} WHEN 'datetimeoffset' THEN {} WHEN 'time' THEN {} WHEN 'date' THEN CONVERT(nvarchar(10), CONVERT(date, {x}), 23) WHEN 'binary' THEN {} WHEN 'varbinary' THEN {} WHEN 'char' THEN {} WHEN 'varchar' THEN {} WHEN 'nchar' THEN {} WHEN 'nvarchar' THEN {} WHEN 'uniqueidentifier' THEN CONVERT(nvarchar(36), {x}) WHEN 'bit' THEN CONVERT(nvarchar(1), {x}) WHEN 'tinyint' THEN CONVERT(nvarchar(40), {x}) WHEN 'smallint' THEN CONVERT(nvarchar(40), {x}) WHEN 'int' THEN CONVERT(nvarchar(40), {x}) WHEN 'bigint' THEN CONVERT(nvarchar(40), {x}) WHEN 'decimal' THEN CONVERT(nvarchar(80), {x}) WHEN 'numeric' THEN CONVERT(nvarchar(80), {x}) END",
        about("BaseType"),
        about("Precision"),
        about("Scale"),
        about("MaxLength"),
        bits("float", 8),
        bits("real", 4),
        dated("datetime"),
        dated("smalldatetime"),
        dated("datetime2(7)"),
        dated("datetimeoffset(7)"),
        dated("time(7)"),
        format_args!("CONVERT(nvarchar(max), CONVERT(varbinary(8000), {x}), 2)"),
        format_args!("CONVERT(nvarchar(max), CONVERT(varbinary(8000), {x}), 2)"),
        // 8,000 characters do not fit an nvarchar with a length.
        format_args!("CONVERT(nvarchar(max), {x})"),
        format_args!("CONVERT(nvarchar(max), {x})"),
        format_args!("CONVERT(nvarchar(4000), {x})"),
        format_args!("CONVERT(nvarchar(4000), {x})"),
    )
}

/// The settings PostgreSQL text is rendered under.
const PG_SETTINGS: [(&str, &str); 3] = [
    ("DateStyle", "ISO, YMD"),
    ("IntervalStyle", "postgres"),
    ("extra_float_digits", "3"),
];

fn set_pg(setting: &str, value: &str) -> String {
    format!("set_config('{setting}', '{value}', true) IS NOT NULL")
}

/// The same statement for a connection that may not call `set_config`. It
/// still renders a value only under the right setting, which now has to be
/// there already; any other value counts as unread.
pub fn without_set_config(sql: &str) -> String {
    PG_SETTINGS
        .iter()
        .fold(sql.to_string(), |sql, (setting, value)| {
            sql.replace(&set_pg(setting, value), "TRUE")
        })
}

/// The exact text of a type only its own engine knows.
fn other_expr(dialect: Dialect, ty: &ColumnType, x: &str) -> String {
    let text = match dialect {
        Dialect::SqlServer if ty.base() == "sql_variant" => variant_expr(x),
        // The stored form; it holds the SRID, which the text leaves out.
        Dialect::SqlServer => {
            format!("CONVERT(varchar(max), CONVERT(varbinary(max), {x}), 2)")
        }
        Dialect::Postgres => {
            // The server, the database or the login may set these otherwise.
            // Set for this statement alone, before the value is rendered.
            let with = |setting: usize, test: &str, text: &str| {
                let (setting, value) = PG_SETTINGS[setting];
                let set = set_pg(setting, value);
                format!("CASE WHEN {set} THEN CASE WHEN {test} THEN {text} END END")
            };
            let plain = format!("({x})::text");
            let iso = "current_setting('DateStyle') LIKE 'ISO%'";
            match pg_text(&ty.declared) {
                None => "NULL::text".to_string(),
                Some(PgText::Plain) => plain,
                Some(PgText::Money) => format!("({x})::numeric::text"),
                Some(PgText::Dated) => with(0, iso, &plain),
                Some(PgText::Interval) => {
                    with(1, "current_setting('IntervalStyle') = 'postgres'", &plain)
                }
                Some(PgText::Floats) => with(
                    2,
                    // From version 12 on, every setting above 0 writes all digits.
                    "current_setting('extra_float_digits') = '3' OR (current_setting('server_version_num')::int >= 120000 AND current_setting('extra_float_digits')::int > 0)",
                    &plain,
                ),
                Some(PgText::ZonedRange) => format!(
                    "CASE WHEN isempty({x}) THEN 'empty' WHEN {} AND {iso} THEN tsrange(lower({x}) AT TIME ZONE 'UTC', upper({x}) AT TIME ZONE 'UTC', CASE WHEN lower_inc({x}) THEN '[' ELSE '(' END || CASE WHEN upper_inc({x}) THEN ']' ELSE ')' END)::text END",
                    set_pg(PG_SETTINGS[0].0, PG_SETTINGS[0].1)
                ),
            }
        }
        Dialect::MySql if ty.base().starts_with("inet") => format!("CAST({x} AS CHAR)"),
        // The stored form: SRID first, then the shape.
        Dialect::MySql => format!("HEX({x})"),
        // An interval may show the session's decimal character.
        Dialect::Oracle => format!("REPLACE(TO_CHAR({x}), ',', '.')"),
        Dialect::Sqlite => return x.to_string(),
    };
    guarded(x, &text)
}

/// Whether text of this type may hold what UTF-8 cannot.
fn is_national(ty: &ColumnType) -> bool {
    matches!(
        ty.base(),
        "nchar" | "nvarchar" | "ntext" | "sysname" | "nvarchar2" | "nclob"
    )
}

/// SQL Server text for a checksum. Half a character pair turns into a
/// question mark on the way to UTF-8; such a value gives NULL instead, which
/// leaves the checksum's row count short and has the rows read.
fn hashable_text(ty: &ColumnType, operand: &str) -> String {
    let text = format!("CONVERT(nvarchar(max), {operand})");
    if !is_national(ty) {
        return text;
    }
    format!(
        "CASE WHEN CONVERT(varbinary(max), CONVERT(nvarchar(max), CONVERT(varchar(max), {text} COLLATE Latin1_General_100_BIN2_UTF8))) = CONVERT(varbinary(max), {text}) THEN {text} END"
    )
}

/// Whatever calendar the session or the server uses.
const CALENDAR: &str = "'NLS_CALENDAR=GREGORIAN'";

/// `operand` as a timestamp `YYYY-MM-DD HH:MM:SS.fffffffff`, UTC for instants.
fn timestamp_expr(dialect: Dialect, ty: &ColumnType, operand: &str, offset: bool) -> String {
    let instant = matches!(ty.class, TypeClass::Instant { .. });
    match dialect {
        Dialect::SqlServer => match ty.base() {
            "date" => format!("CONVERT(varchar(10), {operand}, 23) + ' 00:00:00.000000000'"),
            // datetime ticks are 1/300 s; the server shows and copies them as
            // milliseconds, so widening to datetime2 would invent digits.
            "datetime" | "smalldatetime" => {
                format!("CONVERT(varchar(23), {operand}, 121) + '000000'")
            }
            "datetimeoffset" => {
                let utc = format!(
                    "CONVERT(varchar(27), CONVERT(datetime2(7), SWITCHOFFSET({operand}, '+00:00')), 121) + '00'"
                );
                if offset {
                    format!("{utc} + ' ' + RIGHT(CONVERT(varchar(40), {operand}, 121), 6)")
                } else {
                    utc
                }
            }
            _ => format!("CONVERT(varchar(27), CONVERT(datetime2(7), {operand}), 121) + '00'"),
        },
        Dialect::Postgres => {
            let plain = if instant {
                format!("({operand} AT TIME ZONE 'UTC')")
            } else {
                format!("({operand})::timestamp")
            };
            // Infinity and BC have no four-digit form; say so in a text that
            // no session setting changes.
            format!(
                "CASE WHEN NOT isfinite({operand}) THEN '!' || {plain}::text WHEN {plain} >= timestamp '0001-01-01' THEN to_char({plain}, 'YYYY-MM-DD HH24:MI:SS.US') || '000' ELSE '!' || to_char({plain}, 'YYYY-MM-DD HH24:MI:SS.US BC') END"
            )
        }
        Dialect::MySql => {
            if instant {
                // UNIX_TIMESTAMP reads the stored UTC value, whatever the
                // session zone; 0 is the zero date, not 1970.
                format!(
                    "CASE WHEN UNIX_TIMESTAMP({operand}) = 0 THEN '0000-00-00 00:00:00.000000000' ELSE CONCAT(DATE_FORMAT(DATE_ADD('1970-01-01 00:00:00.000000', INTERVAL UNIX_TIMESTAMP({operand}) SECOND), '%Y-%m-%d %H:%i:%s.%f'), '000') END"
                )
            } else {
                format!("CONCAT(DATE_FORMAT({operand}, '%Y-%m-%d %H:%i:%s.%f'), '000')")
            }
        }
        Dialect::Oracle => {
            if instant {
                let zoned = format!("CAST({operand} AS TIMESTAMP(9) WITH TIME ZONE)");
                let utc = format!(
                    "LTRIM(TO_CHAR(SYS_EXTRACT_UTC({zoned}), 'SYYYY-MM-DD HH24:MI:SS.FF9', {CALENDAR}))"
                );
                if offset {
                    format!("{utc} || ' ' || TO_CHAR({operand}, 'TZH:TZM')")
                } else {
                    utc
                }
            } else {
                format!(
                    "LTRIM(TO_CHAR(CAST({operand} AS TIMESTAMP(9)), 'SYYYY-MM-DD HH24:MI:SS.FF9', {CALENDAR}))"
                )
            }
        }
        Dialect::Sqlite => operand.to_string(),
    }
}

/// The expression SQLly reads for a column.
pub fn read_expr(dialect: Dialect, ty: &ColumnType, kind: Kind, operand: &str) -> String {
    let offset = kind == Kind::Instant { offset: true };
    match (dialect, &ty.class) {
        // SQLite hands over what it stored.
        (Dialect::Sqlite, _) => operand.to_string(),
        (_, TypeClass::Timestamp | TypeClass::Date | TypeClass::Instant { .. }) => {
            guarded(operand, &timestamp_expr(dialect, ty, operand, offset))
        }
        (_, TypeClass::Other) => other_expr(dialect, ty, operand),
        (Dialect::SqlServer, class) => match class {
            TypeClass::Exact { .. } if matches!(ty.base(), "money" | "smallmoney") => {
                format!("CONVERT(varchar(40), {operand}, 2)")
            }
            TypeClass::Exact { .. } => format!("CONVERT(varchar(80), {operand})"),
            TypeClass::Time => format!("CONVERT(varchar(16), {operand}, 121)"),
            TypeClass::Uuid => format!("CONVERT(varchar(36), {operand})"),
            TypeClass::Char { .. } | TypeClass::Text { .. } | TypeClass::Json => {
                format!("CONVERT(nvarchar(max), {operand})")
            }
            TypeClass::Binary { .. } => format!("CONVERT(varbinary(max), {operand})"),
            TypeClass::Xml => format!("CONVERT(nvarchar(max), {operand})"),
            _ => operand.to_string(),
        },
        (Dialect::Postgres, class) => match class {
            // The bits themselves: text output was lossy before version 12.
            // Hex, because the text form of bytea is a server setting.
            TypeClass::Float32 => format!("encode(float4send({operand}), 'hex')"),
            TypeClass::Float64 => format!("encode(float8send({operand}), 'hex')"),
            TypeClass::Binary { .. } => format!("encode({operand}, 'hex')"),
            TypeClass::Exact { .. } | TypeClass::Boolean => operand.to_string(),
            // A cast to text would drop the padding of character(n).
            TypeClass::Char { .. } => operand.to_string(),
            _ => format!("({operand})::text"),
        },
        (Dialect::MySql, class) => match class {
            // + 0 drops ZEROFILL and turns BIT into its number.
            TypeClass::Exact { .. } => format!("CAST({operand} + 0 AS CHAR)"),
            // FLOAT prints six digits; as a double it prints all of them.
            TypeClass::Float32 | TypeClass::Float64 => format!("({operand} + 0E0)"),
            TypeClass::Char { .. } | TypeClass::Text { .. } | TypeClass::Json => {
                format!("CONVERT({operand} USING utf8mb4)")
            }
            TypeClass::Time | TypeClass::Uuid => format!("CAST({operand} AS CHAR)"),
            _ => operand.to_string(),
        },
        (Dialect::Oracle, class) => match class {
            TypeClass::Json => format!("JSON_SERIALIZE({operand} RETURNING CLOB)"),
            _ => operand.to_string(),
        },
    }
}

/// The server's rendering of the canonical bytes, where there is one that a
/// strict comparison can rely on.
pub fn hash_input(
    dialect: Dialect,
    ty: &ColumnType,
    kind: Kind,
    both_fixed_char: bool,
    operand: &str,
) -> Option<String> {
    let class = &ty.class;
    // Oracle would first squeeze these into the database's own characters.
    if dialect == Dialect::Oracle && is_national(ty) {
        return None;
    }
    let text = match (kind, class) {
        (Kind::Number, TypeClass::Exact { .. }) => {
            let whole = matches!(class, TypeClass::Exact { scale: Some(0) });
            match dialect {
                Dialect::Postgres if whole => format!("({operand})::text"),
                Dialect::Postgres => format!("trim_scale({operand})::text"),
                Dialect::SqlServer => {
                    let text = read_expr(dialect, ty, kind, operand);
                    if whole {
                        text
                    } else {
                        format!(
                            "REPLACE(RTRIM(REPLACE(REPLACE(RTRIM(REPLACE({text}, '0', ' ')), ' ', '0'), '.', ' ')), ' ', '.')"
                        )
                    }
                }
                Dialect::MySql => {
                    let text = read_expr(dialect, ty, kind, operand);
                    if whole {
                        text
                    } else {
                        format!(
                            "CASE WHEN LOCATE('.', {text}) > 0 THEN TRIM(TRAILING '.' FROM TRIM(TRAILING '0' FROM {text})) ELSE {text} END"
                        )
                    }
                }
                Dialect::Oracle => format!(
                    "REGEXP_REPLACE(TO_CHAR({operand}, 'TM9', 'NLS_NUMERIC_CHARACTERS=''.,'''), '^(-?)\\.', '\\10.')"
                ),
                Dialect::Sqlite => return None,
            }
        }
        (Kind::Number, TypeClass::Boolean) => match dialect {
            Dialect::Postgres | Dialect::Oracle => {
                format!("CASE WHEN {operand} THEN '1' ELSE '0' END")
            }
            Dialect::SqlServer => format!("CONVERT(varchar(1), {operand})"),
            _ => return None,
        },
        (Kind::Timestamp | Kind::Instant { .. }, _) if dialect != Dialect::Sqlite => {
            timestamp_expr(dialect, ty, operand, kind == Kind::Instant { offset: true })
        }
        (Kind::Uuid, TypeClass::Uuid) => match dialect {
            Dialect::Postgres => format!("({operand})::text"),
            Dialect::SqlServer => format!("LOWER(CONVERT(varchar(36), {operand}))"),
            Dialect::MySql => format!("CAST({operand} AS CHAR)"),
            _ => return None,
        },
        (Kind::Text, TypeClass::Char { length }) => {
            if both_fixed_char {
                match dialect {
                    Dialect::Postgres => format!("({operand})::text || '|'"),
                    Dialect::SqlServer => {
                        format!("RTRIM({}) + N'|'", hashable_text(ty, operand))
                    }
                    Dialect::MySql => {
                        format!(
                            "CONCAT(TRIM(TRAILING ' ' FROM CONVERT({operand} USING utf8mb4)), '|')"
                        )
                    }
                    Dialect::Oracle => format!("RTRIM(TO_CHAR({operand})) || '|'"),
                    Dialect::Sqlite => return None,
                }
            } else {
                match dialect {
                    Dialect::Postgres => format!("rpad(({operand})::text, {length})"),
                    Dialect::SqlServer => hashable_text(ty, operand),
                    Dialect::MySql => {
                        format!("RPAD(CONVERT({operand} USING utf8mb4), {length}, ' ')")
                    }
                    Dialect::Oracle => format!("TO_CHAR({operand})"),
                    Dialect::Sqlite => return None,
                }
            }
        }
        (Kind::Text, TypeClass::Text { large }) => match dialect {
            Dialect::Postgres => format!("({operand})::text"),
            Dialect::SqlServer => hashable_text(ty, operand),
            Dialect::MySql => format!("CONVERT({operand} USING utf8mb4)"),
            Dialect::Oracle if !large => format!("TO_CHAR({operand})"),
            _ => return None,
        },
        _ => return None,
    };
    Some(text)
}

/// The first 32 hex digits of SHA-256 over the UTF-8 bytes of `text`.
fn hash_hex(dialect: Dialect, text: &str) -> String {
    match dialect {
        Dialect::Postgres => {
            format!("substr(encode(sha256(convert_to({text}, 'UTF8')), 'hex'), 1, 32)")
        }
        // The _UTF8 collations (2019 and later) give the UTF-8 bytes.
        Dialect::SqlServer => format!(
            "LOWER(CONVERT(char(32), CONVERT(binary(16), HASHBYTES('SHA2_256', CONVERT(varbinary(max), CONVERT(varchar(max), CONVERT(nvarchar(max), {text}) COLLATE Latin1_General_100_BIN2_UTF8)))), 2))"
        ),
        Dialect::MySql => format!("LEFT(SHA2(CONVERT({text} USING utf8mb4), 256), 32)"),
        Dialect::Oracle => {
            format!("LOWER(SUBSTR(RAWTOHEX(STANDARD_HASH({text}, 'SHA256')), 1, 32))")
        }
        Dialect::Sqlite => unreachable!("SQLite has no hash function"),
    }
}

/// Hash one column's server rendering; NULL becomes 32 dashes. Fixed-width
/// parts are what keeps neighbouring columns from running together.
pub fn column_hash(dialect: Dialect, operand: &str, input: &str) -> String {
    // Oracle hashes an empty string as NULL, and stores it as NULL anyway.
    format!(
        "CASE WHEN {operand} IS NULL THEN '{}' ELSE {} END",
        "-".repeat(32),
        hash_hex(dialect, input)
    )
}

/// `SELECT count, four word sums` over the rows of one range.
pub fn range_hash_sql(
    dialect: Dialect,
    table: &str,
    column_hashes: &[String],
    predicate: &str,
) -> String {
    let row = match dialect {
        Dialect::Oracle | Dialect::Postgres => column_hashes.join(" || "),
        Dialect::SqlServer => format!("CONVERT(varchar(max), '') + {}", column_hashes.join(" + ")),
        _ => format!("CONCAT({})", column_hashes.join(", ")),
    };
    let row_hash = hash_hex(dialect, &row);
    let words: Vec<String> = [1, 9, 17, 25]
        .iter()
        .map(|at| match dialect {
            Dialect::Postgres => {
                format!("COALESCE(SUM(('x' || substr(h, {at}, 8))::bit(32)::bigint), 0)::text")
            }
            Dialect::SqlServer => format!(
                "CONVERT(varchar(40), COALESCE(SUM(CONVERT(bigint, CONVERT(varbinary(4), SUBSTRING(h, {at}, 8), 2))), 0))"
            ),
            Dialect::MySql => format!(
                "CAST(COALESCE(SUM(CAST(CONV(SUBSTR(h, {at}, 8), 16, 10) AS UNSIGNED)), 0) AS CHAR)"
            ),
            _ => format!("TO_CHAR(COALESCE(SUM(TO_NUMBER(SUBSTR(h, {at}, 8), 'xxxxxxxx')), 0))"),
        })
        .collect();
    // COUNT(h), not COUNT(*): a row whose hash came out NULL must leave the
    // total short, so that the range cannot match.
    let count = match dialect {
        Dialect::SqlServer => "CONVERT(varchar(40), COUNT_BIG(h))",
        Dialect::Postgres => "COUNT(h)::text",
        Dialect::MySql => "CAST(COUNT(h) AS CHAR)",
        _ => "TO_CHAR(COUNT(h))",
    };
    format!(
        "SELECT {count}, {} FROM (SELECT {row_hash} AS h FROM {table}{predicate}) q",
        words.join(", ")
    )
}

/// serde cannot read an `i128` back inside a tagged enum, which is how the
/// resume file stores ranges.
mod as_text {
    use serde::{Deserialize as _, Deserializer, Serialize as _, Serializer, de::Error as _};

    pub fn serialize<S: Serializer>(value: &Option<i128>, s: S) -> Result<S::Ok, S::Error> {
        value.map(|n| n.to_string()).serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<i128>, D::Error> {
        Option::<String>::deserialize(d)?
            .map(|text| text.parse().map_err(D::Error::custom))
            .transpose()
    }
}

/// Half-open range `[from, to)` over the leading key column. An open end is
/// `None`; the last range also takes the rows whose key is NULL, so that the
/// ranges together always cover the whole table.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct KeyRange {
    #[serde(with = "as_text")]
    pub from: Option<i128>,
    #[serde(with = "as_text")]
    pub to: Option<i128>,
}

pub fn range_predicate(column: &str, range: &KeyRange) -> String {
    match (range.from, range.to) {
        (None, None) => String::new(),
        (None, Some(to)) => format!(" WHERE {column} < {to}"),
        (Some(from), Some(to)) => format!(" WHERE {column} >= {from} AND {column} < {to}"),
        (Some(from), None) => format!(" WHERE ({column} >= {from} OR {column} IS NULL)"),
    }
}

/// Split `[min, max]` into about `count` ranges with open outer ends.
pub fn split_ranges(min: i128, max: i128, count: usize) -> Vec<KeyRange> {
    let whole = vec![KeyRange {
        from: None,
        to: None,
    }];
    let count = count.max(1) as i128;
    let Some(span) = max.checked_sub(min).and_then(|s| s.checked_add(1)) else {
        return whole;
    };
    if span < 2 || count < 2 {
        return whole;
    }
    let step = (span + count - 1) / count;
    let mut edges = Vec::new();
    let mut edge = min + step;
    while edge <= max {
        edges.push(edge);
        edge += step;
    }
    let mut ranges = Vec::with_capacity(edges.len() + 1);
    let mut from = None;
    for edge in edges {
        ranges.push(KeyRange {
            from,
            to: Some(edge),
        });
        from = Some(edge);
    }
    ranges.push(KeyRange { from, to: None });
    ranges
}

pub fn count_sql(dialect: Dialect, table: &str) -> String {
    match dialect {
        Dialect::SqlServer => format!("SELECT COUNT_BIG(*) FROM {table}"),
        _ => format!("SELECT COUNT(*) FROM {table}"),
    }
}

/// Counts the rows of a range, but no further than `most`.
pub fn bounded_count_sql(dialect: Dialect, table: &str, predicate: &str, most: u64) -> String {
    match dialect {
        Dialect::SqlServer => format!(
            "SELECT COUNT_BIG(*) FROM (SELECT TOP ({most}) 1 AS x FROM {table}{predicate}) q"
        ),
        Dialect::Oracle => format!(
            "SELECT COUNT(*) FROM (SELECT 1 AS x FROM {table}{predicate}) q WHERE ROWNUM <= {most}"
        ),
        _ => format!("SELECT COUNT(*) FROM (SELECT 1 AS x FROM {table}{predicate} LIMIT {most}) q"),
    }
}

/// `SELECT non-null count, minimum, maximum, sum` for one column. The last
/// three are NULL where the type has no comparable form of them.
pub fn totals_exprs(dialect: Dialect, ty: &ColumnType, kind: Kind, operand: &str) -> [String; 4] {
    let count = match dialect {
        Dialect::SqlServer => format!("COUNT_BIG({operand})"),
        _ => format!("COUNT({operand})"),
    };
    let none = || "NULL".to_string();
    let numeric = kind == Kind::Number && matches!(ty.class, TypeClass::Exact { .. });
    let temporal = matches!(kind, Kind::Timestamp | Kind::Instant { offset: false })
        && dialect != Dialect::Sqlite;
    let edge = |f: &str| {
        if numeric || temporal {
            read_expr(dialect, ty, kind, &format!("{f}({operand})"))
        } else {
            none()
        }
    };
    let sum = match (numeric, &ty.class, dialect) {
        (true, TypeClass::Exact { scale }, Dialect::SqlServer) => format!(
            "CONVERT(varchar(80), SUM(CONVERT(decimal(38,{}), {operand})))",
            scale.unwrap_or(0).clamp(0, 38)
        ),
        (true, _, Dialect::MySql) => format!("CAST(SUM({operand} + 0) AS CHAR)"),
        // SQLite sums decimals as doubles; that is not a total to compare.
        (true, TypeClass::Exact { scale: Some(0) }, Dialect::Sqlite) => format!("SUM({operand})"),
        (true, _, Dialect::Sqlite) => none(),
        (true, _, _) => format!("SUM({operand})"),
        _ => none(),
    };
    [count, edge("MIN"), edge("MAX"), sum]
}

// ------------------------------------------------------------------ probe

/// A value both SQLly and the server can produce, per server literal.
pub struct ProbeValue {
    pub literal: &'static str,
    pub canonical: &'static str,
}

/// Values that expose the known ways servers render things differently.
pub fn probe_values(dialect: Dialect, ty: &ColumnType, kind: Kind) -> Vec<ProbeValue> {
    let v = |literal, canonical| ProbeValue { literal, canonical };
    match (kind, &ty.class) {
        (Kind::Number, TypeClass::Exact { scale: Some(0) }) => vec![
            v("0", "0"),
            v("-1", "-1"),
            v("10", "10"),
            v("1200", "1200"),
            v("2147483647", "2147483647"),
        ],
        (Kind::Number, TypeClass::Exact { .. }) => vec![
            v("0.00", "0"),
            v("-0.50", "-0.5"),
            v("0.71", "0.71"),
            v("100.00", "100"),
            v("1234567.8900", "1234567.89"),
        ],
        (Kind::Text, _) => match dialect {
            Dialect::Postgres => vec![
                v("'Az 09'", "Az 09"),
                v("U&'\\00E9\\20AC'", "\u{e9}\u{20ac}"),
                v("U&'\\+01F600'", "\u{1f600}"),
                v("U&'a\\000Ab'", "a\nb"),
            ],
            Dialect::SqlServer => vec![
                v("N'Az 09'", "Az 09"),
                v("NCHAR(233) + NCHAR(8364)", "\u{e9}\u{20ac}"),
                v("NCHAR(55357) + NCHAR(56832)", "\u{1f600}"),
                v("N'a' + NCHAR(10) + N'b'", "a\nb"),
            ],
            Dialect::MySql => vec![
                v("_utf8mb4'Az 09'", "Az 09"),
                v("_utf8mb4 X'C3A9E282AC'", "\u{e9}\u{20ac}"),
                v("_utf8mb4 X'F09F9880'", "\u{1f600}"),
                v("_utf8mb4 X'610A62'", "a\nb"),
            ],
            Dialect::Oracle => vec![
                v("'Az 09'", "Az 09"),
                v("UNISTR('\\00E9\\20AC')", "\u{e9}\u{20ac}"),
                v("UNISTR('\\D83D\\DE00')", "\u{1f600}"),
                v("'a' || CHR(10) || 'b'", "a\nb"),
            ],
            Dialect::Sqlite => Vec::new(),
        },
        _ => Vec::new(),
    }
}

/// Typed literals for the date and time probe: `(literal, canonical)`.
fn time_probe(dialect: Dialect, ty: &ColumnType, kind: Kind) -> Vec<(String, String)> {
    let offset = kind == Kind::Instant { offset: true };
    let instant = matches!(ty.class, TypeClass::Instant { .. });
    let date_only = matches!(ty.class, TypeClass::Date);
    let base = ty.base().to_string();
    ["2024-02-29 13:05:06", "1969-12-31 23:59:58"]
        .into_iter()
        // MySQL TIMESTAMP starts in 1970.
        .filter(|text| !(dialect == Dialect::MySql && instant && text.starts_with("1969")))
        .map(|text| {
            let day = &text[..10];
            let literal = match dialect {
                Dialect::SqlServer if instant => {
                    format!("CONVERT(datetimeoffset(7), '{text} +00:00')")
                }
                Dialect::SqlServer => format!("CONVERT({base}, '{}')", text.replace(' ', "T")),
                Dialect::Postgres if instant => format!("timestamptz '{text}+00'"),
                Dialect::Postgres if date_only => format!("date '{day}'"),
                Dialect::Postgres => format!("timestamp '{text}'"),
                Dialect::MySql if instant => {
                    // A TIMESTAMP only exists in a table; this is the same
                    // stored second read back through the session zone.
                    "FROM_UNIXTIME(1709211906)".to_string()
                }
                Dialect::MySql if date_only => format!("DATE '{day}'"),
                Dialect::MySql => format!("TIMESTAMP '{text}'"),
                Dialect::Oracle if instant => {
                    format!("TIMESTAMP '{text} +00:00'")
                }
                Dialect::Oracle if base == "date" => {
                    format!("TO_DATE('{text}', 'YYYY-MM-DD HH24:MI:SS')")
                }
                _ => format!("TIMESTAMP '{text}'"),
            };
            // smalldatetime rounds to the minute; it is probed at midnight.
            let shown = if date_only {
                format!("{day} 00:00:00.000000000")
            } else {
                format!("{text}.000000000")
            };
            (
                literal,
                if offset {
                    format!("{shown} +00:00")
                } else {
                    shown
                },
            )
        })
        .collect()
}

/// One SELECT whose cells are server hashes, with the canonical text each
/// must be the hash of. `None` when the type cannot be hashed there.
pub fn probe_sql(
    dialect: Dialect,
    ty: &ColumnType,
    kind: Kind,
    both_fixed_char: bool,
) -> Option<(String, Vec<String>)> {
    let mut wanted: Vec<(String, String)> = probe_values(dialect, ty, kind)
        .into_iter()
        .map(|p| (p.literal.to_string(), p.canonical.to_string()))
        .collect();
    match kind {
        Kind::Timestamp | Kind::Instant { .. } if ty.base() == "smalldatetime" => wanted.push((
            "CONVERT(smalldatetime, '2024-02-29T13:05:00')".into(),
            "2024-02-29 13:05:00.000000000".into(),
        )),
        Kind::Timestamp | Kind::Instant { .. } => wanted = time_probe(dialect, ty, kind),
        Kind::Uuid => {
            let id = "6f9619ff-8b86-d011-b42d-00c04fc964ff";
            let literal = match dialect {
                Dialect::SqlServer => format!("CONVERT(uniqueidentifier, '{id}')"),
                Dialect::Postgres => format!("'{id}'::uuid"),
                _ => format!("CAST('{id}' AS UUID)"),
            };
            wanted.push((literal, id.into()));
        }
        Kind::Number if matches!(ty.class, TypeClass::Boolean) => {
            let (yes, no) = match dialect {
                Dialect::SqlServer => ("CONVERT(bit, 1)", "CONVERT(bit, 0)"),
                _ => ("TRUE", "FALSE"),
            };
            wanted = vec![(yes.into(), "1".into()), (no.into(), "0".into())];
        }
        _ => {}
    }
    if wanted.is_empty() {
        return None;
    }
    let mut cells = Vec::new();
    let mut canonical = Vec::new();
    for (literal, text) in wanted {
        let operand = match (kind, &ty.class) {
            (Kind::Number, TypeClass::Exact { scale: Some(0) }) => literal,
            (Kind::Number, TypeClass::Exact { .. }) => match dialect {
                Dialect::Oracle => literal,
                Dialect::Postgres => format!("({literal})::numeric"),
                _ => format!("CAST({literal} AS decimal(20,4))"),
            },
            _ => literal,
        };
        // Character probes use unpadded values; the padding rules are checked
        // against real rows by the first range.
        let probed = match &ty.class {
            TypeClass::Char { .. } => ColumnType {
                declared: ty.declared.clone(),
                class: TypeClass::Text { large: false },
            },
            _ => ty.clone(),
        };
        let input = hash_input(dialect, &probed, kind, both_fixed_char, &operand)?;
        cells.push(hash_hex(dialect, &input));
        canonical.push(text);
    }
    let from = if dialect == Dialect::Oracle {
        " FROM DUAL"
    } else {
        ""
    };
    Some((format!("SELECT {}{from}", cells.join(", ")), canonical))
}

/// Whether a strict server hash exists for this column pair side.
pub fn can_hash(
    dialect: Dialect,
    ty: &ColumnType,
    rule: &PairRule,
    both_fixed_char: bool,
    tolerances: &Tolerances,
    either_fixed_char: bool,
    is_key: bool,
) -> bool {
    !tolerances.touches(rule.kind, either_fixed_char, is_key)
        && hash_input(dialect, ty, rule.kind, both_fixed_char, "x").is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_cover_everything_once() {
        for (min, max, count) in [(1, 1_000, 7), (-5, 5, 3), (0, 1, 50), (10, 10, 4)] {
            let ranges = split_ranges(min, max, count);
            assert_eq!(ranges.first().unwrap().from, None);
            assert_eq!(ranges.last().unwrap().to, None);
            for pair in ranges.windows(2) {
                assert_eq!(pair[0].to, pair[1].from);
                assert!(pair[0].to.is_some());
            }
        }
        // An extreme span must not overflow or loop.
        assert_eq!(split_ranges(i128::MIN, i128::MAX, 9).len(), 1);
        assert!(split_ranges(i64::MIN.into(), i64::MAX.into(), 9).len() <= 9);
    }

    #[test]
    fn the_last_range_takes_null_keys() {
        let last = KeyRange {
            from: Some(5),
            to: None,
        };
        assert_eq!(
            range_predicate("\"id\"", &last),
            " WHERE (\"id\" >= 5 OR \"id\" IS NULL)"
        );
    }

    #[test]
    fn oracle_large_objects_are_never_hashed_on_the_server() {
        let clob = ColumnType::new(Dialect::Oracle, "clob", None, None, None);
        assert_eq!(
            hash_input(Dialect::Oracle, &clob, Kind::Text, false, "c"),
            None
        );
    }

    #[test]
    fn values_that_fail_to_render_do_not_become_null() {
        let ty = ColumnType::new(Dialect::MySql, "datetime", None, None, None);
        let sql = read_expr(Dialect::MySql, &ty, Kind::Timestamp, "`d`");
        assert!(sql.contains("COALESCE("), "{sql}");
        assert!(sql.starts_with("CASE WHEN `d` IS NULL THEN NULL"), "{sql}");
    }
}
