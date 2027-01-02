//! Per-dialect SQL text: identifier quoting, the one escaped-literal
//! function per dialect (G17), row limits, string building for path
//! accumulators, and the parameter list the Parameters panel shows.
//!
//! Everything a value contributes to a statement goes through
//! [`Ctx::lit`] (or [`Ctx::key_lit`]), which renders it with
//! [`render_literal`] and records it as a [`QueryParam`]; nothing else in
//! the compiler turns a value into SQL text.

use super::{CompileError, QueryParam};
use crate::graph::studio::identity::KeyValue;
use serde_json::Value;
use sqlly_lang::graph::TableRef;
use sqlly_lang::sqlmodel::DatabaseType;

/// The SQL spelling family a statement is written in. Finer than
/// `Dialect`: literal escaping and row limiting differ inside families.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flavor {
    SqlServer,
    Access,
    Postgres,
    /// MySQL, MariaDB, TiDB, PlanetScale and the hosted MySQL variants.
    MySql,
    Sqlite,
    DuckDb,
    Oracle,
    Db2,
    Snowflake,
    ClickHouse,
    /// Spanner GoogleSQL.
    Spanner,
    Databricks,
    /// Teradata, Informix, SAP HANA: ANSI quoting and literals.
    Ansi,
}

impl Flavor {
    pub fn for_db(db: DatabaseType) -> Option<Flavor> {
        use DatabaseType::*;
        Some(match db {
            SqlServer | AzureSqlDatabase => Flavor::SqlServer,
            Access => Flavor::Access,
            Postgres
            | CockroachDb
            | YugabyteDb
            | AmazonAuroraPostgres
            | AmazonRdsPostgres
            | AzurePostgresFlexible
            | CloudSqlPostgres
            | Neon
            | Supabase
            | WarehousePg => Flavor::Postgres,
            MySql | MariaDb | AmazonAurora | AmazonRds | AzureMySqlFlexible | CloudSqlMySql
            | PlanetScale | TiDb => Flavor::MySql,
            Sqlite | LibSql => Flavor::Sqlite,
            DuckDb => Flavor::DuckDb,
            Oracle => Flavor::Oracle,
            Db2 => Flavor::Db2,
            Snowflake => Flavor::Snowflake,
            ClickHouse => Flavor::ClickHouse,
            Spanner | BigQuery => Flavor::Spanner,
            Databricks => Flavor::Databricks,
            Teradata | Informix | SapHana => Flavor::Ansi,
            Redis | Valkey | KeyDb | DragonflyDb | AmazonElastiCache | AmazonMemoryDb | Kusto
            | AnalysisServices | Lance | LanceDb | MongoDb | DynamoDb | Firestore | CosmosDb
            | Cassandra | Qdrant | Pinecone => {
                return None;
            }
            // PostgreSQL's literal, bytea and recursion forms are not safe to
            // assume on Redshift; no flavor has been written for it.
            Redshift => {
                return None;
            }
        })
    }

    pub fn quote_ident(self, name: &str) -> String {
        match self {
            Flavor::SqlServer | Flavor::Access => format!("[{}]", name.replace(']', "]]")),
            Flavor::MySql | Flavor::Databricks => {
                format!("`{}`", name.replace('`', "``"))
            }
            // GoogleSQL has no doubled-backtick form.
            Flavor::Spanner => {
                format!("`{}`", name.replace('\\', "\\\\").replace('`', "\\`"))
            }
            _ => format!("\"{}\"", name.replace('"', "\"\"")),
        }
    }

    pub fn quote_table(self, t: &TableRef) -> String {
        match &t.schema {
            Some(s) if !s.is_empty() => {
                format!("{}.{}", self.quote_ident(s), self.quote_ident(&t.name))
            }
            _ => self.quote_ident(&t.name),
        }
    }

    /// A string literal. Every dialect's own escape rules, so the value can
    /// never end the literal early (G17).
    pub fn string_literal(self, s: &str) -> String {
        match self {
            Flavor::SqlServer => format!("N'{}'", s.replace('\'', "''")),
            // `standard_conforming_strings` decides whether a backslash
            // escapes in '…'; an E'…' literal means the same either way.
            Flavor::Postgres if s.contains('\\') => {
                format!("E'{}'", s.replace('\\', "\\\\").replace('\'', "''"))
            }
            // Backslash escapes unless NO_BACKSLASH_ESCAPES is set; a hex
            // literal reads the same in both modes.
            Flavor::MySql if s.contains('\\') => {
                let hex: String = s.bytes().map(|b| format!("{b:02X}")).collect();
                format!("_utf8mb4 X'{hex}'")
            }
            Flavor::ClickHouse | Flavor::Spanner | Flavor::Databricks => {
                format!("'{}'", backslash_escape(s))
            }
            Flavor::Snowflake => format!("'{}'", s.replace('\\', "\\\\").replace('\'', "''")),
            _ => format!("'{}'", s.replace('\'', "''")),
        }
    }

    pub fn bool_literal(self, b: bool) -> String {
        match self {
            Flavor::SqlServer | Flavor::Access | Flavor::Oracle | Flavor::Db2 | Flavor::Ansi => {
                if b { "1" } else { "0" }.to_string()
            }
            _ => if b { "TRUE" } else { "FALSE" }.to_string(),
        }
    }

    fn bytes_literal(self, hex: &str) -> String {
        match self {
            Flavor::SqlServer | Flavor::Access => format!("0x{hex}"),
            Flavor::Postgres => format!("'\\x{hex}'::bytea"),
            Flavor::Oracle => format!("HEXTORAW('{hex}')"),
            Flavor::DuckDb => format!("unhex('{hex}')"),
            Flavor::ClickHouse => format!("unhex('{hex}')"),
            Flavor::Spanner => format!("FROM_HEX('{hex}')"),
            _ => format!("X'{hex}'"),
        }
    }

    /// `TOP`-style limiting (in the SELECT list) instead of a trailing
    /// clause.
    pub fn uses_top(self, offset: u32) -> bool {
        match self {
            Flavor::Access => true,
            Flavor::SqlServer => offset == 0,
            _ => false,
        }
    }

    /// The trailing row-limit clause (after ORDER BY), or empty when the
    /// flavor limits with `TOP`.
    pub fn limit_clause(self, rows: u32, offset: u32) -> String {
        match self {
            _ if self.uses_top(offset) => String::new(),
            Flavor::SqlServer | Flavor::Oracle | Flavor::Db2 => {
                if offset == 0 {
                    format!("FETCH FIRST {rows} ROWS ONLY")
                } else {
                    format!("OFFSET {offset} ROWS FETCH NEXT {rows} ROWS ONLY")
                }
            }
            _ => {
                if offset == 0 {
                    format!("LIMIT {rows}")
                } else {
                    format!("LIMIT {rows} OFFSET {offset}")
                }
            }
        }
    }

    pub fn has_window_functions(self) -> bool {
        !matches!(self, Flavor::Access)
    }

    /// `WITH RECURSIVE` vs plain `WITH` (SQL Server, Oracle, Db2).
    pub fn with_recursive(self) -> &'static str {
        match self {
            Flavor::SqlServer | Flavor::Oracle | Flavor::Db2 | Flavor::Ansi => "WITH",
            _ => "WITH RECURSIVE",
        }
    }

    pub fn has_recursive_cte(self) -> bool {
        // ClickHouse's WITH RECURSIVE (24.4+, new analyzer only) is not
        // verified here and cannot carry a string path accumulator through
        // a self-join reliably, so the Studio refuses it; Access has none.
        !matches!(self, Flavor::Access | Flavor::ClickHouse)
    }

    /// Bounded text type for path accumulators and casts. Recursive CTE
    /// anchor and recursive members must agree on it exactly.
    pub fn text_type(self) -> &'static str {
        match self {
            Flavor::SqlServer => "nvarchar(4000)",
            Flavor::MySql => "CHAR(4000)",
            Flavor::Oracle => "VARCHAR2(4000)",
            Flavor::Db2 | Flavor::Ansi => "VARCHAR(4000)",
            Flavor::ClickHouse | Flavor::Spanner | Flavor::Databricks => "STRING",
            Flavor::Access => "TEXT",
            Flavor::Postgres | Flavor::Sqlite => "TEXT",
            Flavor::DuckDb | Flavor::Snowflake => "VARCHAR",
        }
    }

    pub fn cast_text(self, expr: &str) -> String {
        if self == Flavor::ClickHouse {
            return format!("toString({expr})");
        }
        format!("CAST({expr} AS {})", self.text_type())
    }

    /// String concatenation of already-rendered parts.
    pub fn concat(self, parts: &[String]) -> String {
        match self {
            Flavor::SqlServer | Flavor::MySql | Flavor::ClickHouse | Flavor::Databricks => {
                format!("CONCAT({})", parts.join(", "))
            }
            Flavor::Access => parts.join(" & "),
            _ => parts.join(" || "),
        }
    }

    /// Position of `needle` in `hay`, 0 when absent.
    pub fn position(self, needle: &str, hay: &str) -> String {
        match self {
            Flavor::SqlServer => format!("CHARINDEX({needle}, {hay})"),
            Flavor::Postgres | Flavor::DuckDb | Flavor::Snowflake | Flavor::Ansi => {
                format!("POSITION({needle} IN {hay})")
            }
            Flavor::ClickHouse => format!("position({hay}, {needle})"),
            Flavor::Spanner => format!("STRPOS({hay}, {needle})"),
            Flavor::Access => format!("InStr({hay}, {needle})"),
            _ => format!("INSTR({hay}, {needle})"),
        }
    }

    /// `FROM` for a one-row anchor select, if the flavor needs one.
    pub fn dual(self) -> &'static str {
        match self {
            Flavor::Oracle => " FROM DUAL",
            Flavor::Db2 => " FROM SYSIBM.SYSDUMMY1",
            _ => "",
        }
    }

    /// Case-insensitive LIKE: `ILIKE` where it exists, plain `LIKE` where the
    /// default collation already ignores case, `LOWER()` otherwise.
    pub fn ilike(self, expr: &str, pattern_lit: &str) -> String {
        match self {
            // ClickHouse has no ESCAPE clause; its LIKE escapes with `\`.
            Flavor::ClickHouse => format!("{expr} ILIKE {pattern_lit}"),
            Flavor::Postgres | Flavor::DuckDb | Flavor::Snowflake => {
                format!("{expr} ILIKE {pattern_lit} ESCAPE '!'")
            }
            Flavor::SqlServer | Flavor::MySql | Flavor::Sqlite | Flavor::Access => {
                format!("{expr} LIKE {pattern_lit} ESCAPE '!'")
            }
            _ => format!("LOWER({expr}) LIKE {pattern_lit} ESCAPE '!'"),
        }
    }

    /// Whether [`Flavor::ilike`] wants the pattern lower-cased in advance.
    pub fn ilike_lowers_pattern(self) -> bool {
        !matches!(
            self,
            Flavor::Postgres
                | Flavor::DuckDb
                | Flavor::Snowflake
                | Flavor::ClickHouse
                | Flavor::SqlServer
                | Flavor::MySql
                | Flavor::Sqlite
                | Flavor::Access
        )
    }

    /// LIKE wildcards in this flavor that a literal prefix must escape.
    pub fn like_escape(self, s: &str) -> String {
        let mut out = String::with_capacity(s.len());
        for c in s.chars() {
            let special = matches!(c, '!' | '%' | '_')
                || (matches!(self, Flavor::SqlServer | Flavor::Access) && c == '[');
            if special && self != Flavor::ClickHouse {
                out.push('!');
            } else if special {
                out.push('\\');
            }
            out.push(c);
        }
        out
    }
}

fn backslash_escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('\'', "\\'")
}

/// Render one JSON value as a literal of `flavor` (G17). Arrays and
/// objects are refused: a filter compares against one scalar.
pub fn render_literal(flavor: Flavor, value: &Value) -> Result<String, CompileError> {
    Ok(match value {
        Value::Null => "NULL".to_string(),
        Value::Bool(b) => flavor.bool_literal(*b),
        Value::Number(n) => n.to_string(),
        Value::String(s) => flavor.string_literal(s),
        Value::Array(_) | Value::Object(_) => {
            return Err(CompileError::Invalid(
                "a filter value must be a single text, number or boolean".into(),
            ));
        }
    })
}

/// Render one typed key component of `flavor`.
pub fn render_key_literal(flavor: Flavor, key: &KeyValue) -> Result<String, CompileError> {
    Ok(match key {
        KeyValue::Int(i) => i.to_string(),
        KeyValue::Decimal(d) if is_decimal(d) => d.clone(),
        KeyValue::Bool(b) => flavor.bool_literal(*b),
        KeyValue::Bytes(h) if h.bytes().all(|b| b.is_ascii_hexdigit()) => flavor.bytes_literal(h),
        KeyValue::Decimal(s)
        | KeyValue::Text(s)
        | KeyValue::Uuid(s)
        | KeyValue::Temporal(s)
        | KeyValue::Bytes(s) => flavor.string_literal(s),
        KeyValue::Opaque(s) => {
            return Err(CompileError::Invalid(format!(
                "`{s}` is an engine id from another graph mode and cannot be used as a key here"
            )));
        }
    })
}

pub fn is_decimal(s: &str) -> bool {
    let body = s.strip_prefix('-').unwrap_or(s);
    !body.is_empty()
        && body.bytes().filter(|b| *b == b'.').count() <= 1
        && body.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        && body.bytes().any(|b| b.is_ascii_digit())
}

/// An engine-opaque integer id (SQL Server graph id, AGE graphid, FalkorDB
/// id), validated to be a plain integer before it is written into SQL.
pub fn opaque_int(key: &KeyValue) -> Result<i64, CompileError> {
    let text = match key {
        KeyValue::Opaque(s) | KeyValue::Text(s) | KeyValue::Decimal(s) => s.trim(),
        KeyValue::Int(i) => return Ok(*i),
        _ => "",
    };
    text.parse::<i64>()
        .map_err(|_| CompileError::Invalid(format!("`{text}` is not a graph id")))
}

/// Parameters and notes collected while one statement is built.
#[derive(Debug, Default)]
pub struct Ctx {
    pub params: Vec<QueryParam>,
    pub notes: Vec<String>,
}

impl Ctx {
    /// Render `value` for a column of `sql_type` and list it.
    pub fn lit(
        &mut self,
        flavor: Flavor,
        value: &Value,
        sql_type: Option<&str>,
    ) -> Result<String, CompileError> {
        let text = render_literal(flavor, value)?;
        self.push(value.clone(), sql_type.unwrap_or_else(|| json_type(value)));
        Ok(text)
    }

    pub fn key_lit(
        &mut self,
        flavor: Flavor,
        key: &KeyValue,
        sql_type: Option<&str>,
    ) -> Result<String, CompileError> {
        let text = render_key_literal(flavor, key)?;
        self.push(key.as_json(), sql_type.unwrap_or_else(|| key_type(key)));
        Ok(text)
    }

    /// A value written by another literal syntax (Cypher, graph ids).
    pub fn record(&mut self, value: Value, sql_type: &str) {
        self.push(value, sql_type);
    }

    fn push(&mut self, value: Value, sql_type: &str) {
        let name = format!("p{}", self.params.len() + 1);
        self.params.push(QueryParam {
            name,
            value,
            sql_type: sql_type.to_string(),
        });
    }

    pub fn note(&mut self, note: impl Into<String>) {
        let note = note.into();
        if !self.notes.contains(&note) {
            self.notes.push(note);
        }
    }
}

fn json_type(v: &Value) -> &'static str {
    match v {
        Value::Bool(_) => "boolean",
        Value::Number(n) if n.is_i64() => "integer",
        Value::Number(_) => "numeric",
        _ => "text",
    }
}

fn key_type(k: &KeyValue) -> &'static str {
    match k {
        KeyValue::Int(_) => "integer",
        KeyValue::Decimal(_) => "numeric",
        KeyValue::Bool(_) => "boolean",
        KeyValue::Uuid(_) => "uuid",
        KeyValue::Temporal(_) => "timestamp",
        KeyValue::Bytes(_) => "binary",
        KeyValue::Opaque(_) => "graph id",
        KeyValue::Text(_) => "text",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoting_escapes_closing_quotes() {
        assert_eq!(Flavor::SqlServer.quote_ident("a]b c"), "[a]]b c]");
        assert_eq!(Flavor::Postgres.quote_ident("a\"b"), "\"a\"\"b\"");
        assert_eq!(Flavor::MySql.quote_ident("a`b"), "`a``b`");
    }

    #[test]
    fn literals_never_end_early() {
        let evil = "x'; DROP TABLE t; --";
        assert_eq!(
            Flavor::SqlServer.string_literal(evil),
            "N'x''; DROP TABLE t; --'"
        );
        assert_eq!(Flavor::Postgres.string_literal("a\\'b"), "E'a\\\\''b'");
        assert_eq!(Flavor::MySql.string_literal("a\\b"), "_utf8mb4 X'615C62'");
        assert_eq!(Flavor::MySql.string_literal("it's"), "'it''s'");
        assert_eq!(Flavor::Spanner.string_literal("a'b\\"), "'a\\'b\\\\'");
    }

    #[test]
    fn decimals_are_validated() {
        assert!(is_decimal("-12.50"));
        assert!(!is_decimal("1; DROP"));
        assert_eq!(
            render_key_literal(Flavor::Postgres, &KeyValue::Decimal("1 OR 1=1".into())).unwrap(),
            "'1 OR 1=1'"
        );
    }
}
