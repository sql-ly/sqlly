//! Engines and column types as the migration check sees them.

use serde::{Deserialize, Serialize};
use sqlly_lang::sqlmodel::{ConnectionKind, DatabaseType};

/// The engine families the check can read losslessly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Dialect {
    SqlServer,
    Postgres,
    MySql,
    Oracle,
    Sqlite,
}

impl Dialect {
    pub fn for_database(database_type: DatabaseType) -> Option<Self> {
        match database_type.connection_kind() {
            ConnectionKind::Tds => Some(Self::SqlServer),
            ConnectionKind::PostgresWire => Some(Self::Postgres),
            ConnectionKind::MySqlWire => Some(Self::MySql),
            ConnectionKind::OracleNet => Some(Self::Oracle),
            ConnectionKind::SqliteFile => Some(Self::Sqlite),
            _ => None,
        }
    }

    pub fn quote(self, identifier: &str) -> String {
        match self {
            Self::SqlServer => format!("[{}]", identifier.replace(']', "]]")),
            Self::MySql => format!("`{}`", identifier.replace('`', "``")),
            _ => format!("\"{}\"", identifier.replace('"', "\"\"")),
        }
    }

    pub fn table(self, schema: &str, table: &str) -> String {
        if schema.is_empty() {
            self.quote(table)
        } else {
            format!("{}.{}", self.quote(schema), self.quote(table))
        }
    }
}

/// What a declared column type holds, independent of the engine's spelling.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "class", rename_all = "snake_case")]
pub enum TypeClass {
    /// Whole and exact decimal numbers. `scale` is absent when the type does
    /// not limit it (PostgreSQL `numeric`, Oracle `NUMBER`).
    Exact {
        scale: Option<i32>,
    },
    Float32,
    Float64,
    Boolean,
    /// Fixed-length character data; the padding is part of the stored value.
    Char {
        length: u32,
    },
    /// Variable-length character data. `large` marks types read as LOBs.
    Text {
        large: bool,
    },
    Date,
    Time,
    /// Date and time with no zone.
    Timestamp,
    /// A point in time. `keeps_offset` is true when the server stores the
    /// offset the value was written with.
    Instant {
        keeps_offset: bool,
    },
    Uuid,
    Binary {
        large: bool,
    },
    Json,
    Xml,
    /// SQL Server `rowversion`: the server writes it, a copy never keeps it.
    RowVersion,
    /// No engine-independent meaning (arrays, geometry, intervals…), but the
    /// server gives an exact text of it, so it can be compared with itself.
    Other,
    /// No text of it is known to be exact. Never compared.
    Opaque,
}

/// PostgreSQL types whose text depends on nothing but the value.
const PG_EXACT: [&str; 41] = [
    "\"char\"",
    "bit",
    "bit varying",
    "cidr",
    "enum[]",
    "halfvec",
    "hstore",
    "inet",
    "int4multirange",
    "int4range",
    "int8multirange",
    "int8range",
    "jsonpath",
    "ltree",
    "macaddr",
    "macaddr8",
    "nummultirange",
    "numrange",
    "pg_lsn",
    "sparsevec",
    "time with time zone",
    "tsquery",
    "tsvector",
    "vector",
    "xid",
    "xid8",
    "bigint[]",
    "boolean[]",
    "character varying[]",
    "character[]",
    "cidr[]",
    "inet[]",
    "integer[]",
    "json[]",
    "jsonb[]",
    "numeric[]",
    "smallint[]",
    "text[]",
    "time without time zone[]",
    "uuid[]",
    "citext[]",
];
/// Exact while the session prints dates the ISO way.
const PG_DATED: [&str; 6] = [
    "date[]",
    "datemultirange",
    "daterange",
    "timestamp without time zone[]",
    "tsmultirange",
    "tsrange",
];
/// Exact while the session prints every digit of a floating point number.
const PG_FLOATS: [&str; 10] = [
    "box",
    "circle",
    "cube",
    "double precision[]",
    "line",
    "lseg",
    "path",
    "point",
    "polygon",
    "real[]",
];

/// How PostgreSQL has to be asked for the text of a [`TypeClass::Other`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PgText {
    Plain,
    /// Only while a setting of the session has the right value.
    Dated,
    Floats,
    Interval,
    /// `tstzrange`: its ends are printed in the session's time zone.
    ZonedRange,
    Money,
}

/// `None` for a type whose text is not known to be exact.
pub fn pg_text(base: &str) -> Option<PgText> {
    // Extension types carry their schema when it is not on the search path.
    let name = match base.rsplit_once('.') {
        Some((_, name))
            if matches!(
                name,
                "citext"
                    | "cube"
                    | "geography"
                    | "geometry"
                    | "halfvec"
                    | "hstore"
                    | "ltree"
                    | "sparsevec"
                    | "vector"
            ) =>
        {
            name
        }
        _ => base,
    };
    match name {
        // The text of these two is their binary form, with the SRID.
        "geometry" | "geography" => Some(PgText::Plain),
        "interval" => Some(PgText::Interval),
        "money" => Some(PgText::Money),
        "tstzrange" => Some(PgText::ZonedRange),
        _ if PG_EXACT.contains(&name) => Some(PgText::Plain),
        _ if PG_DATED.contains(&name) => Some(PgText::Dated),
        _ if PG_FLOATS.contains(&name) => Some(PgText::Floats),
        _ => None,
    }
}

/// A column type: the engine's own spelling and the class it falls in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ColumnType {
    pub declared: String,
    pub class: TypeClass,
}

impl ColumnType {
    /// `base` is the type name with no arguments; `length`, `precision` and
    /// `scale` come from the catalog.
    pub fn new(
        dialect: Dialect,
        base: &str,
        length: Option<i64>,
        precision: Option<i64>,
        scale: Option<i64>,
    ) -> Self {
        let base = base.trim().to_ascii_lowercase();
        let class = classify(dialect, &base, length, precision, scale);
        Self {
            declared: declared(&base, &class, length, precision, scale),
            class,
        }
    }

    /// The type name without arguments, as given by the catalog.
    pub fn base(&self) -> &str {
        self.declared.split('(').next().unwrap_or("").trim()
    }
}

fn declared(
    base: &str,
    class: &TypeClass,
    length: Option<i64>,
    precision: Option<i64>,
    scale: Option<i64>,
) -> String {
    if base.contains('(') {
        return base.to_string();
    }
    match class {
        TypeClass::Char { length } => format!("{base}({length})"),
        TypeClass::Text { .. } | TypeClass::Binary { .. } => match length {
            Some(n) if n > 0 && n < i64::from(i32::MAX) => format!("{base}({n})"),
            Some(-1) => format!("{base}(max)"),
            _ => base.to_string(),
        },
        TypeClass::Exact { scale: Some(_) }
            if matches!(base, "numeric" | "decimal" | "number") && precision.is_some() =>
        {
            format!(
                "{base}({},{})",
                precision.unwrap_or_default(),
                scale.unwrap_or_default()
            )
        }
        _ => base.to_string(),
    }
}

fn classify(
    dialect: Dialect,
    base: &str,
    length: Option<i64>,
    precision: Option<i64>,
    scale: Option<i64>,
) -> TypeClass {
    let whole = TypeClass::Exact { scale: Some(0) };
    let exact = TypeClass::Exact {
        scale: scale.and_then(|s| i32::try_from(s).ok()),
    };
    let fixed = TypeClass::Char {
        length: length.and_then(|n| u32::try_from(n).ok()).unwrap_or(1),
    };
    let text = TypeClass::Text { large: false };
    let clob = TypeClass::Text { large: true };
    let bytes = TypeClass::Binary { large: false };
    let blob = TypeClass::Binary { large: true };
    match dialect {
        Dialect::SqlServer => match base {
            "tinyint" | "smallint" | "int" | "bigint" => whole,
            "decimal" | "numeric" => exact,
            "money" | "smallmoney" => TypeClass::Exact { scale: Some(4) },
            "real" => TypeClass::Float32,
            // float(1..24) is stored as real.
            "float" if precision.is_some_and(|p| p <= 24) => TypeClass::Float32,
            "float" => TypeClass::Float64,
            "bit" => TypeClass::Boolean,
            "char" | "nchar" => fixed,
            "varchar" | "nvarchar" if length == Some(-1) => clob,
            "varchar" | "nvarchar" | "sysname" => text,
            "text" | "ntext" => clob,
            "date" => TypeClass::Date,
            "time" => TypeClass::Time,
            "datetime" | "datetime2" | "smalldatetime" => TypeClass::Timestamp,
            "datetimeoffset" => TypeClass::Instant { keeps_offset: true },
            "uniqueidentifier" => TypeClass::Uuid,
            "binary" | "varbinary" if length != Some(-1) => bytes,
            "varbinary" | "image" => blob,
            "json" => TypeClass::Json,
            "xml" => TypeClass::Xml,
            "timestamp" | "rowversion" => TypeClass::RowVersion,
            "sql_variant" | "geometry" | "geography" | "hierarchyid" => TypeClass::Other,
            _ => TypeClass::Opaque,
        },
        Dialect::Postgres => match base {
            "smallint" | "integer" | "bigint" | "int2" | "int4" | "int8" | "oid" => whole,
            "numeric" | "decimal" => exact,
            "real" | "float4" => TypeClass::Float32,
            "double precision" | "float8" => TypeClass::Float64,
            "boolean" | "bool" => TypeClass::Boolean,
            "character" | "bpchar" if length.is_some() => fixed,
            "character" | "bpchar" | "character varying" | "varchar" | "text" | "name"
            | "citext" | "enum" => text,
            "date" => TypeClass::Date,
            "time without time zone" | "time" => TypeClass::Time,
            "timestamp without time zone" | "timestamp" => TypeClass::Timestamp,
            "timestamp with time zone" | "timestamptz" => TypeClass::Instant {
                keeps_offset: false,
            },
            "uuid" => TypeClass::Uuid,
            "bytea" => bytes,
            "json" | "jsonb" => TypeClass::Json,
            "xml" => TypeClass::Xml,
            _ if base.ends_with(".citext") => text,
            _ if pg_text(base).is_some() => TypeClass::Other,
            _ => TypeClass::Opaque,
        },
        Dialect::MySql => match base {
            "tinyint" | "smallint" | "mediumint" | "int" | "integer" | "bigint" | "year"
            | "bit" => whole,
            "decimal" | "numeric" => exact,
            "float" => TypeClass::Float32,
            "double" | "real" => TypeClass::Float64,
            "char" => fixed,
            "varchar" | "enum" | "set" => text,
            "tinytext" | "text" | "mediumtext" | "longtext" => clob,
            "date" => TypeClass::Date,
            "time" => TypeClass::Time,
            "datetime" => TypeClass::Timestamp,
            "timestamp" => TypeClass::Instant {
                keeps_offset: false,
            },
            "uuid" => TypeClass::Uuid,
            "binary" | "varbinary" => bytes,
            "tinyblob" | "blob" | "mediumblob" | "longblob" => blob,
            "json" => TypeClass::Json,
            "geometry" | "point" | "linestring" | "polygon" | "multipoint" | "multilinestring"
            | "multipolygon" | "geometrycollection" | "geomcollection" | "vector" | "inet4"
            | "inet6" => TypeClass::Other,
            _ => TypeClass::Opaque,
        },
        Dialect::Oracle => match base {
            "number" => exact,
            // FLOAT is a NUMBER with a binary precision: still exact decimal.
            "float" => TypeClass::Exact { scale: None },
            "binary_float" => TypeClass::Float32,
            "binary_double" => TypeClass::Float64,
            "boolean" => TypeClass::Boolean,
            "char" | "nchar" => fixed,
            "varchar2" | "nvarchar2" | "varchar" => text,
            "clob" | "nclob" => clob,
            // Oracle DATE carries a time of day.
            "date" => TypeClass::Timestamp,
            "raw" => bytes,
            "blob" => blob,
            "json" => TypeClass::Json,
            "xmltype" => TypeClass::Xml,
            _ if base.starts_with("timestamp") => {
                if base.ends_with("with local time zone") {
                    TypeClass::Instant {
                        keeps_offset: false,
                    }
                } else if base.ends_with("with time zone") {
                    TypeClass::Instant { keeps_offset: true }
                } else {
                    TypeClass::Timestamp
                }
            }
            _ if base.starts_with("interval") => TypeClass::Other,
            _ => TypeClass::Opaque,
        },
        // SQLite's own affinity rules, plus the date and boolean spellings
        // people declare on top of them.
        Dialect::Sqlite => {
            let has = |needle: &str| base.contains(needle);
            if has("bool") {
                TypeClass::Boolean
            } else if has("uuid") || has("guid") {
                TypeClass::Uuid
            } else if has("json") {
                TypeClass::Json
            } else if has("datetime") || has("timestamp") {
                TypeClass::Timestamp
            } else if base == "date" {
                TypeClass::Date
            } else if base == "time" {
                TypeClass::Time
            } else if has("int") {
                whole
            } else if has("char") || has("clob") || has("text") {
                text
            } else if has("blob") || base.is_empty() {
                bytes
            } else if has("real") || has("floa") || has("doub") {
                TypeClass::Float64
            } else {
                TypeClass::Exact { scale: None }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn class(dialect: Dialect, base: &str, length: Option<i64>, scale: Option<i64>) -> TypeClass {
        ColumnType::new(dialect, base, length, Some(10), scale).class
    }

    #[test]
    fn the_same_name_means_different_things_per_engine() {
        assert_eq!(
            class(Dialect::SqlServer, "timestamp", None, None),
            TypeClass::RowVersion
        );
        assert_eq!(
            class(Dialect::MySql, "timestamp", None, None),
            TypeClass::Instant {
                keeps_offset: false
            }
        );
        assert_eq!(
            class(Dialect::Postgres, "timestamp without time zone", None, None),
            TypeClass::Timestamp
        );
        assert_eq!(
            class(Dialect::Oracle, "DATE", None, None),
            TypeClass::Timestamp
        );
        assert_eq!(class(Dialect::MySql, "date", None, None), TypeClass::Date);
        assert_eq!(
            class(Dialect::Oracle, "TIMESTAMP(6) WITH TIME ZONE", None, None),
            TypeClass::Instant { keeps_offset: true }
        );
    }

    #[test]
    fn declared_types_keep_their_size() {
        let t = ColumnType::new(Dialect::Oracle, "NUMBER", Some(22), Some(10), Some(2));
        assert_eq!(t.declared, "number(10,2)");
        assert_eq!(t.base(), "number");
        let t = ColumnType::new(Dialect::SqlServer, "varchar", Some(-1), None, None);
        assert_eq!(t.declared, "varchar(max)");
        assert_eq!(t.class, TypeClass::Text { large: true });
    }

    #[test]
    fn identifiers_are_quoted_per_engine() {
        assert_eq!(Dialect::SqlServer.table("d]b", "t"), "[d]]b].[t]");
        assert_eq!(Dialect::Postgres.table("", "a\"b"), "\"a\"\"b\"");
        assert_eq!(Dialect::MySql.quote("a`b"), "`a``b`");
    }
}
