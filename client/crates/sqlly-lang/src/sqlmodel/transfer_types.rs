//! Cross-engine column type mapping for data transfer.
//!
//! Pure classification and DDL spelling — no I/O.

use crate::sqlmodel::{
    ConnectionKind, DatabaseType, Dialect, LogicalType, TypeClass, TypeMapping, TypeParams,
    TypeRef, TypeStorage,
};

/// Why a mapping is not exact. Surfaced verbatim in the wizard's summary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MappingNote {
    Widened,
    Narrowed,
    Encoded(TypeStorage),
    /// A number without a precision, which the target has to have.
    DefaultScale,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MappedColumnType {
    pub logical: LogicalType,
    /// Full target DDL spelling, e.g. `nvarchar(120)`, `decimal(18,2)`, `bigint`.
    pub target_ddl: String,
    pub note: Option<MappingNote>,
}

fn base_name(native: &str) -> String {
    let lower = native.trim().to_lowercase();
    lower.split(['(', ' ']).next().unwrap_or("").to_string()
}

fn is_unbounded_character(native: &str, params: &TypeParams) -> bool {
    let lower = native.trim().to_lowercase();
    if lower.contains("(max)") {
        return true;
    }
    matches!(
        base_name(native).as_str(),
        "text" | "ntext" | "longtext" | "mediumtext" | "tinytext" | "clob" | "nclob" | "long"
    ) || (params.length.is_none()
        && matches!(
            base_name(native).as_str(),
            "text" | "longtext" | "clob" | "ntext"
        ))
}

/// Classify a source engine's native type spelling into the logical type used for DDL on another engine.
pub fn logical_type_of(
    native: &str,
    source: DatabaseType,
) -> (LogicalType, TypeParams, Option<MappingNote>) {
    let parsed = TypeRef::parse(native, source.family());
    let base = base_name(native);
    let params = parsed.params;

    // `numeric(10,2)[]` is a list, and no number.
    if native.trim_end().ends_with(']') {
        return (
            LogicalType::Text,
            TypeParams::default(),
            Some(MappingNote::Unknown),
        );
    }
    // Oracle's DATE has a time of day.
    if source == DatabaseType::Oracle && base == "date" {
        return (LogicalType::DateTime, params, None);
    }
    if source.connection_kind() == ConnectionKind::MySqlWire && base == "year" {
        return (LogicalType::Integer, TypeParams::default(), None);
    }
    if source == DatabaseType::Oracle && base == "number" {
        return classify_number(native, params);
    }

    // SQL Server's `timestamp` is `rowversion` by its old name: eight bytes
    // that count changes, and no date.
    if source.family() == Dialect::SqlServer && matches!(base.as_str(), "timestamp" | "rowversion")
    {
        return (LogicalType::Binary, params, None);
    }

    match parsed.class {
        TypeClass::Integer => classify_integer(&base, native, source.family(), params),
        TypeClass::Decimal => {
            let params = whole_and_decimal_places(native, params);
            if matches!(base.as_str(), "money" | "smallmoney") {
                (
                    LogicalType::Decimal,
                    TypeParams {
                        precision: Some(19),
                        scale: Some(4),
                        ..params
                    },
                    Some(MappingNote::Widened),
                )
            } else {
                (LogicalType::Decimal, params, None)
            }
        }
        TypeClass::Float => {
            let note = if matches!(base.as_str(), "real" | "float4") {
                Some(MappingNote::Widened)
            } else {
                None
            };
            (LogicalType::Float, params, note)
        }
        TypeClass::Character => classify_character(native, &base, params),
        TypeClass::Binary => (LogicalType::Binary, params, None),
        // SQL Server's `timestamp` is a row version of eight bytes.
        TypeClass::DateTime if base == "timestamp" && source.family() == Dialect::SqlServer => {
            (LogicalType::Binary, params, None)
        }
        TypeClass::DateTime => classify_datetime(native, &base, params),
        TypeClass::Boolean => (LogicalType::Boolean, params, None),
        TypeClass::Uuid => (LogicalType::Uuid, params, None),
        TypeClass::Json => (LogicalType::Json, params, None),
        TypeClass::Xml => (LogicalType::Xml, params, None),
        TypeClass::Spatial | TypeClass::RowId | TypeClass::Interval | TypeClass::Other => {
            (LogicalType::Text, params, Some(MappingNote::Unknown))
        }
    }
}

/// Oracle's NUMBER(p,0) by the digits it holds.
fn classify_number(
    native: &str,
    params: TypeParams,
) -> (LogicalType, TypeParams, Option<MappingNote>) {
    let params = whole_and_decimal_places(native, params);
    let logical = match (params.precision, params.scale.unwrap_or(0)) {
        (Some(0..=9), 0) => LogicalType::Integer,
        (Some(10..=18), 0) => LogicalType::BigInt,
        _ => LogicalType::Decimal,
    };
    (logical, params, None)
}

/// A scale below zero or above the precision, which PostgreSQL and Oracle
/// allow, as a precision and scale any engine takes: `(3,-2)` holds five
/// digits, and `(2,5)` five decimal places.
fn whole_and_decimal_places(native: &str, params: TypeParams) -> TypeParams {
    let inner = native
        .split_once('(')
        .and_then(|(_, rest)| rest.split_once(')'));
    let Some((precision, scale)) = inner.and_then(|(inner, _)| inner.split_once(',')) else {
        return params;
    };
    let (Ok(precision), Ok(scale)) = (precision.trim().parse::<u32>(), scale.trim().parse::<i32>())
    else {
        return params;
    };
    let places = scale.max(0).unsigned_abs();
    TypeParams {
        precision: Some((precision + scale.min(0).unsigned_abs()).max(places)),
        scale: Some(places),
        ..params
    }
}

fn classify_integer(
    base: &str,
    native: &str,
    family: Dialect,
    params: TypeParams,
) -> (LogicalType, TypeParams, Option<MappingNote>) {
    let lower_native = native.to_ascii_lowercase();
    match base {
        "bigint" if lower_native.contains("unsigned") => (
            LogicalType::Decimal,
            TypeParams {
                precision: Some(20),
                scale: Some(0),
                ..params
            },
            None,
        ),
        "bigint" | "int8" | "serial8" | "bigserial" => (LogicalType::BigInt, params, None),
        "bit" if family == Dialect::SqlServer => (LogicalType::Boolean, params, None),
        "boolean" | "bool" => (LogicalType::Boolean, params, None),
        "int" | "integer" if lower_native.contains("unsigned") => {
            (LogicalType::BigInt, params, None)
        }
        _ => (LogicalType::Integer, params, None),
    }
}

fn classify_character(
    native: &str,
    base: &str,
    params: TypeParams,
) -> (LogicalType, TypeParams, Option<MappingNote>) {
    let varying = native
        .trim()
        .to_lowercase()
        .starts_with("character varying");
    if matches!(base, "char" | "nchar" | "character") && !varying {
        return (LogicalType::VarChar, params, Some(MappingNote::Widened));
    }
    if is_unbounded_character(native, &params) {
        (LogicalType::Text, params, None)
    } else if params.length.is_some() {
        (LogicalType::VarChar, params, None)
    } else {
        (LogicalType::Text, params, None)
    }
}

fn classify_datetime(
    native: &str,
    base: &str,
    params: TypeParams,
) -> (LogicalType, TypeParams, Option<MappingNote>) {
    let lower = native.trim().to_lowercase();
    match base {
        "date" => return (LogicalType::Date, params, None),
        "time" | "timetz" => return (LogicalType::Time, params, None),
        _ => {}
    }
    // Oracle's `with local time zone` is a moment in time too.
    if params.with_timezone
        || matches!(base, "datetimeoffset" | "timestamptz")
        || lower.contains("with local time zone")
    {
        return (LogicalType::DateTimeOffset, params, None);
    }
    (LogicalType::DateTime, params, None)
}

/// Whether the target has a `varchar` for this many characters. One that is
/// too narrow would refuse or cut long values.
fn fits_varchar(target: DatabaseType, length: Option<u32>) -> bool {
    match target.connection_kind() {
        ConnectionKind::Tds => length.is_some_and(|n| n <= 4000),
        // 3072 bytes, the most an index takes.
        ConnectionKind::MySqlWire => length.is_some_and(|n| n <= 768),
        // 4000 bytes.
        ConnectionKind::OracleNet => length.is_none_or(|n| n <= 1000),
        _ => true,
    }
}

fn clamp_varchar_length(target: DatabaseType, length: u32) -> u32 {
    use DatabaseType::*;
    match target {
        Databricks => length.min(65535),
        // Bytes there, and up to four of them for one character.
        Redshift => length.saturating_mul(4).min(65535),
        _ => length,
    }
}

/// The length a character column gets when the source declared none:
/// Oracle's `VARCHAR2` and Databricks' `VARCHAR` require one (the widest
/// standard size), and a bare `VARCHAR` on Redshift holds only 256 bytes.
/// Every other engine accepts the bare type.
fn default_varchar_length(target: DatabaseType) -> Option<u32> {
    match target {
        DatabaseType::Oracle => Some(4000),
        DatabaseType::Databricks | DatabaseType::Redshift => Some(65535),
        _ => None,
    }
}

fn format_target_ddl(
    target: DatabaseType,
    logical: LogicalType,
    mapping: &TypeMapping,
    params: &TypeParams,
) -> String {
    match logical {
        LogicalType::VarChar if !fits_varchar(target, params.length) => {
            target.map_type(LogicalType::Text).native_name.to_string()
        }
        LogicalType::VarChar if target == DatabaseType::Oracle && params.length.is_some() => {
            format!("varchar2({} char)", params.length.unwrap_or_default())
        }
        LogicalType::VarChar => {
            if let Some(len) = params.length.or_else(|| default_varchar_length(target)) {
                format!(
                    "{}({})",
                    mapping.native_name,
                    clamp_varchar_length(target, len)
                )
            } else {
                mapping.native_name.to_string()
            }
        }
        LogicalType::Decimal => {
            let (precision, scale) = if params.precision.is_some() || params.scale.is_some() {
                (params.precision.unwrap_or(18), params.scale.unwrap_or(0))
            } else if target.connection_kind() == ConnectionKind::PostgresWire
                && target != DatabaseType::Redshift
            {
                // Without a precision it stores every digit. DuckDB's has three
                // decimal places.
                return "numeric".to_string();
            } else if target == DatabaseType::Oracle {
                return mapping.native_name.to_string();
            } else if target != DatabaseType::Sqlite {
                (18, 4)
            } else {
                return mapping.native_name.to_string();
            };
            if target == DatabaseType::Sqlite {
                // `real` keeps about 15 digits, `integer` 18.
                match params.scale {
                    Some(0) => "integer".to_string(),
                    _ => mapping.native_name.to_string(),
                }
            } else if target == DatabaseType::ClickHouse {
                format!("Decimal({precision}, {scale})")
            } else if target == DatabaseType::BigQuery
                && (scale > 9 || precision.saturating_sub(scale) > 29)
            {
                // NUMERIC holds 29 integer and 9 fractional digits.
                format!("bignumeric({precision},{scale})")
            } else {
                format!("{}({},{})", mapping.native_name, precision, scale)
            }
        }
        // Without a precision they keep whole seconds only.
        LogicalType::Time | LogicalType::DateTime if is_mysql(target) => {
            format!("{}({})", mapping.native_name, microseconds(params))
        }
        // In UTC: `timestamp` ends in 2038.
        LogicalType::DateTimeOffset if is_mysql(target) => {
            format!("datetime({})", microseconds(params))
        }
        // The default is milliseconds.
        LogicalType::DateTime if target == DatabaseType::ClickHouse => "DateTime64(6)".into(),
        LogicalType::DateTimeOffset if target == DatabaseType::ClickHouse => {
            "DateTime64(6, 'UTC')".into()
        }
        _ => mapping.native_name.to_string(),
    }
}

fn is_mysql(target: DatabaseType) -> bool {
    target.connection_kind() == ConnectionKind::MySqlWire
}

/// Decimal places of the seconds: the source's, or the most there are.
fn microseconds(params: &TypeParams) -> u32 {
    let places = params.precision.or(params.length);
    places.unwrap_or(6).min(6)
}

/// The target column type for a source column: `map_type` for the base name plus carried length/precision/scale.
pub fn map_column_type(
    native: &str,
    source: DatabaseType,
    target: DatabaseType,
) -> MappedColumnType {
    let (logical, params, classifier_note) = logical_type_of(native, source);
    let mapping = target.map_type(logical);
    let mut target_ddl = format_target_ddl(target, logical, &mapping, &params);
    // `jsonb` would drop spelling, key order and repeated keys.
    if target_ddl == "jsonb"
        && source.family() == Dialect::Postgres
        && native.trim().eq_ignore_ascii_case("json")
    {
        target_ddl = "json".into();
    }
    // Spelled as there: a `boolean` holds no 5, and MySQL has the wide number.
    if is_mysql(target) && is_mysql(source) {
        let native = native.trim().to_lowercase();
        if native == "tinyint(1)" || native == "bigint unsigned" {
            target_ddl = native;
        }
    }
    let unlimited = logical == LogicalType::Decimal
        && params.precision.is_none()
        && params.scale.is_none()
        && target_ddl.contains('(');
    let note = if unlimited {
        Some(MappingNote::DefaultScale)
    } else if mapping.storage != TypeStorage::Native {
        Some(MappingNote::Encoded(mapping.storage))
    } else {
        classifier_note
    };
    MappedColumnType {
        logical,
        target_ddl,
        note,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sqlmodel::TypeStorage;

    const MATRIX_ENGINES: [DatabaseType; 6] = [
        DatabaseType::SqlServer,
        DatabaseType::AzureSqlDatabase,
        DatabaseType::Postgres,
        DatabaseType::MySql,
        DatabaseType::MariaDb,
        DatabaseType::Sqlite,
    ];

    const MATRIX_SOURCE_TYPES: [&str; 24] = [
        "int",
        "bigint",
        "bit",
        "tinyint(1)",
        "decimal(18,2)",
        "numeric(10)",
        "money",
        "float",
        "real",
        "nvarchar(120)",
        "varchar(255)",
        "char(3)",
        "nvarchar(max)",
        "text",
        "longtext",
        "varbinary(max)",
        "bytea",
        "blob",
        "date",
        "time",
        "datetime2",
        "timestamp with time zone",
        "uniqueidentifier",
        "jsonb",
    ];

    #[test]
    fn matrix_never_panics_and_emits_valid_ddl() {
        for source in MATRIX_ENGINES {
            for native in MATRIX_SOURCE_TYPES {
                for target in MATRIX_ENGINES {
                    let mapped = map_column_type(native, source, target);
                    assert!(
                        !mapped.target_ddl.is_empty(),
                        "{native} {source:?} -> {target:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn nvarchar_to_postgres_varchar() {
        let mapped = map_column_type(
            "nvarchar(120)",
            DatabaseType::SqlServer,
            DatabaseType::Postgres,
        );
        assert_eq!(mapped.target_ddl, "varchar(120)");
    }

    #[test]
    fn bit_to_mysql_tinyint() {
        let mapped = map_column_type("bit", DatabaseType::SqlServer, DatabaseType::MySql);
        assert_eq!(mapped.target_ddl, "tinyint(1)");
        assert_eq!(
            mapped.note,
            Some(MappingNote::Encoded(TypeStorage::IntegerEncoded))
        );
    }

    #[test]
    fn jsonb_to_sql_server_nvarchar_max() {
        let mapped = map_column_type("jsonb", DatabaseType::Postgres, DatabaseType::SqlServer);
        assert_eq!(mapped.target_ddl, "nvarchar(max)");
        assert_eq!(
            mapped.note,
            Some(MappingNote::Encoded(TypeStorage::TextEncoded))
        );
    }

    #[test]
    fn oracle_varchar2_always_carries_a_length() {
        // A fixed-width character type with no declared length still needs
        // one on Oracle; a length-less `varchar` is unbounded text (CLOB).
        let mapped = map_column_type("nchar", DatabaseType::Sqlite, DatabaseType::Oracle);
        assert_eq!(mapped.target_ddl, "varchar2(4000)");
        let mapped = map_column_type("varchar", DatabaseType::Sqlite, DatabaseType::Oracle);
        assert_eq!(mapped.target_ddl, "clob");
        let mapped = map_column_type(
            "nvarchar(120)",
            DatabaseType::SqlServer,
            DatabaseType::Oracle,
        );
        // Characters, not bytes: the CAST around each value would cut it.
        assert_eq!(mapped.target_ddl, "varchar2(120 char)");
        let mapped = map_column_type("varchar(65535)", DatabaseType::MySql, DatabaseType::Oracle);
        assert_eq!(mapped.target_ddl, "clob");
        // Other engines keep the bare type when the source had no length.
        let mapped = map_column_type("nchar", DatabaseType::Sqlite, DatabaseType::Postgres);
        assert_eq!(mapped.target_ddl, "varchar");
    }

    /// The types as `full_column_types_sql` spells them.
    #[test]
    fn a_full_source_type_keeps_every_value() {
        use DatabaseType::*;
        let to = |native, source, target| map_column_type(native, source, target).target_ddl;
        for (native, source, target, expected) in [
            ("decimal(38,10)", SqlServer, SqlServer, "decimal(38,10)"),
            ("decimal(38,10)", SqlServer, ClickHouse, "Decimal(38, 10)"),
            ("numeric", Postgres, ClickHouse, "Decimal(18, 4)"),
            ("numeric(9,6)", Postgres, MySql, "decimal(9,6)"),
            ("numeric(3,-2)", Postgres, SqlServer, "decimal(5,0)"),
            ("numeric(2,5)", Postgres, SqlServer, "decimal(5,5)"),
            ("numeric(10,2)[]", Postgres, Postgres, "text"),
            ("numeric", Postgres, DuckDb, "decimal(18,4)"),
            ("numeric", Postgres, Oracle, "number"),
            ("NUMBER", Oracle, Oracle, "number"),
            ("NUMBER(9,0)", Oracle, Postgres, "integer"),
            ("NUMBER(10,0)", Oracle, Postgres, "bigint"),
            ("NUMBER(38,0)", Oracle, SqlServer, "decimal(38,0)"),
            ("NUMBER(3,-2)", Oracle, Postgres, "integer"),
            ("NUMBER(9,6)", Oracle, MariaDb, "decimal(9,6)"),
            ("DATE", Oracle, Postgres, "timestamp"),
            ("DATE", Oracle, SqlServer, "datetime2"),
            ("DATE", Oracle, MySql, "datetime(6)"),
            ("character varying(50)", Postgres, SqlServer, "nvarchar(50)"),
            ("character varying", Postgres, SqlServer, "nvarchar(max)"),
            ("character varying", Postgres, MySql, "longtext"),
            ("character(5)", Postgres, MySql, "varchar(5)"),
            ("char", Sqlite, MySql, "longtext"),
            ("varchar(8000)", SqlServer, SqlServer, "nvarchar(max)"),
            ("varchar(8000)", SqlServer, MySql, "longtext"),
            ("nvarchar(50)", SqlServer, Oracle, "varchar2(50 char)"),
            ("nvarchar(2000)", SqlServer, Oracle, "clob"),
            ("varchar(20)", MySql, Redshift, "varchar(80)"),
            ("datetime2(3)", SqlServer, MySql, "datetime(3)"),
            ("time(7)", SqlServer, MySql, "time(6)"),
            ("tinyint(1)", MySql, Postgres, "integer"),
            ("tinyint(1)", MySql, MariaDb, "tinyint(1)"),
            ("int(10) unsigned", MariaDb, Postgres, "bigint"),
            ("bigint unsigned", MySql, Postgres, "decimal(20,0)"),
            ("bigint(20) unsigned", MariaDb, SqlServer, "decimal(20,0)"),
            ("bigint unsigned", MySql, Sqlite, "integer"),
            ("decimal(18,0)", SqlServer, Sqlite, "integer"),
            ("decimal(18,2)", SqlServer, Sqlite, "real"),
            ("bigint unsigned", MySql, MariaDb, "bigint unsigned"),
            ("decimal(10,2) unsigned", MySql, SqlServer, "decimal(10,2)"),
            ("year", MySql, Postgres, "integer"),
            ("year(4)", MariaDb, MySql, "integer"),
            ("enum('a','it''s')", MySql, SqlServer, "nvarchar(max)"),
            ("set('a','b')", MySql, Postgres, "text"),
        ] {
            assert_eq!(
                to(native, source, target),
                expected,
                "{native} {source:?} -> {target:?}"
            );
        }
        let varying = map_column_type("character varying(5)", Postgres, SqlServer);
        assert_eq!(varying.note, None);
    }

    /// Every spelling of a date or time type, by the engine that uses it.
    #[test]
    fn a_date_never_becomes_a_time_of_day() {
        use DatabaseType::*;
        use LogicalType::{Binary, Date, DateTime, DateTimeOffset, Time};
        let postgres_like = [Postgres, CockroachDb, DuckDb, Oracle];
        let mysql_like = [MySql, MariaDb];
        let tds = [SqlServer, AzureSqlDatabase];
        let mut cases: Vec<(&str, &[DatabaseType], LogicalType)> = Vec::new();
        for native in [
            "timestamp",
            "TIMESTAMP",
            "timestamp(6)",
            "timestamp without time zone",
            "timestamp(3) without time zone",
        ] {
            cases.push((native, &postgres_like, DateTime));
        }
        for native in [
            "timestamptz",
            "timestamptz(3)",
            "timestamp with time zone",
            "timestamp(3) with time zone",
            "timestamp(6) with local time zone",
        ] {
            cases.push((native, &postgres_like, DateTimeOffset));
        }
        for native in [
            "time",
            "time(6)",
            "time without time zone",
            "time with time zone",
            "time(3) with time zone",
            "timetz",
        ] {
            cases.push((native, &postgres_like, Time));
        }
        for native in ["timestamp", "timestamp(6)", "datetime", "datetime(6)"] {
            cases.push((native, &mysql_like, DateTime));
        }
        cases.push(("time(6)", &mysql_like, Time));
        for native in ["datetime", "datetime2", "datetime2(7)", "smalldatetime"] {
            cases.push((native, &tds, DateTime));
        }
        cases.push(("datetimeoffset", &tds, DateTimeOffset));
        cases.push(("datetimeoffset(7)", &tds, DateTimeOffset));
        cases.push(("time(7)", &tds, Time));
        cases.push(("timestamp", &tds, Binary));
        cases.push(("rowversion", &tds, Binary));
        cases.push(("DATETIME", &[Sqlite, LibSql], DateTime));
        cases.push(("TIMESTAMP", &[Sqlite, LibSql], DateTime));
        cases.push(("date", &[Postgres, MySql, SqlServer, Sqlite], Date));
        for (native, sources, expected) in cases {
            for &source in sources {
                assert_eq!(
                    logical_type_of(native, source).0,
                    expected,
                    "{native} of {source:?}"
                );
                if !matches!(expected, DateTime | DateTimeOffset) {
                    continue;
                }
                for target in DatabaseType::ALL {
                    let made = map_column_type(native, source, target);
                    assert_eq!(made.logical, expected);
                    assert!(
                        made.target_ddl != "time" && !made.target_ddl.starts_with("time("),
                        "{native} of {source:?} on {target:?}: {}",
                        made.target_ddl
                    );
                }
            }
        }
    }

    #[test]
    fn json_keeps_its_text_between_postgres_databases() {
        use DatabaseType::*;
        let made = |native, source, target| map_column_type(native, source, target).target_ddl;
        assert_eq!(made("json", Postgres, Postgres), "json");
        assert_eq!(made("jsonb", Postgres, Postgres), "jsonb");
        assert_eq!(made("json", MySql, Postgres), "jsonb");
        assert_ne!(made("json", Postgres, Redshift), "json");
    }

    #[test]
    fn mysql_keeps_the_fraction_of_a_second() {
        use DatabaseType::*;
        for target in [MySql, MariaDb] {
            for (native, source, ddl) in [
                ("timestamp", Postgres, "datetime(6)"),
                ("timestamp(3) without time zone", Postgres, "datetime(3)"),
                ("timestamp with time zone", Postgres, "datetime(6)"),
                ("time", Postgres, "time(6)"),
                ("datetime2(7)", SqlServer, "datetime(6)"),
                ("datetime2(0)", SqlServer, "datetime(0)"),
                ("datetimeoffset(7)", SqlServer, "datetime(6)"),
                ("datetime(6)", MySql, "datetime(6)"),
                ("timestamp", MySql, "datetime(6)"),
                ("date", Postgres, "date"),
            ] {
                assert_eq!(
                    map_column_type(native, source, target).target_ddl,
                    ddl,
                    "{native}"
                );
            }
        }
    }

    #[test]
    fn a_number_without_precision_keeps_its_digits() {
        let note = |native, target| map_column_type(native, DatabaseType::Postgres, target).note;
        assert_eq!(
            note("numeric", DatabaseType::SqlServer),
            Some(MappingNote::DefaultScale)
        );
        assert_eq!(note("numeric(10,2)", DatabaseType::SqlServer), None);
        assert_eq!(note("numeric", DatabaseType::Postgres), None);
        assert_ne!(
            note("numeric", DatabaseType::Sqlite),
            Some(MappingNote::DefaultScale)
        );
        let to = |target| map_column_type("numeric", DatabaseType::Postgres, target).target_ddl;
        assert_eq!(to(DatabaseType::Postgres), "numeric");
        assert_eq!(to(DatabaseType::SqlServer), "decimal(18,4)");
    }

    #[test]
    fn datetime2_to_sqlite_text() {
        let mapped = map_column_type("datetime2", DatabaseType::SqlServer, DatabaseType::Sqlite);
        assert_eq!(mapped.target_ddl, "text");
    }

    #[test]
    fn a_timestamp_is_not_a_time_of_day() {
        use DatabaseType::*;
        for (native, source, want) in [
            ("timestamp", Postgres, LogicalType::DateTime),
            ("timestamp(3)", Postgres, LogicalType::DateTime),
            (
                "timestamp without time zone",
                Postgres,
                LogicalType::DateTime,
            ),
            (
                "timestamp with time zone",
                Postgres,
                LogicalType::DateTimeOffset,
            ),
            ("timestamptz", Postgres, LogicalType::DateTimeOffset),
            ("timestamp", MySql, LogicalType::DateTime),
            ("TIMESTAMP(6)", Oracle, LogicalType::DateTime),
            ("timestamp", SqlServer, LogicalType::Binary),
            ("time", Postgres, LogicalType::Time),
            ("time(6) without time zone", Postgres, LogicalType::Time),
            ("timetz", Postgres, LogicalType::Time),
        ] {
            assert_eq!(
                logical_type_of(native, source).0,
                want,
                "{native} {source:?}"
            );
        }
    }

    #[test]
    fn geometry_to_mysql_unknown() {
        let mapped = map_column_type("geometry", DatabaseType::Postgres, DatabaseType::MySql);
        assert_eq!(mapped.note, Some(MappingNote::Unknown));
    }

    #[test]
    fn money_maps_to_decimal_with_scale() {
        let mapped = map_column_type("money", DatabaseType::SqlServer, DatabaseType::Postgres);
        assert_eq!(mapped.logical, LogicalType::Decimal);
        assert!(mapped.target_ddl.starts_with("decimal"));
    }
}
