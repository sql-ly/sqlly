//! Catalog SQL for [`MetadataQuery::ObjectComments`]: the descriptions of
//! tables, views, and their columns in one round trip, per metadata dialect.
//!
//! Every dialect answers with the same row shape — `schema_name`,
//! `table_name`, `column_name` (empty, or NULL on Oracle, for the table's own
//! description), `comment` — ordered table by table with the table's own
//! description first. Name filters compare lower-cased, so a reference typed
//! `Orders` finds the catalog's `orders` (and `ORDERS` on Oracle). The text
//! search uses each engine's substring function rather than `LIKE`, so `%`
//! and `_` in the searched text are plain characters.
//!
//! [`MetadataQuery::ObjectComments`]: crate::metadata::MetadataQuery::ObjectComments

use crate::metadata::MetadataDialect;

/// The filters of one comment lookup, already lower-cased and trimmed; an
/// empty search means "no search".
struct Filters {
    schema: Option<String>,
    table: Option<String>,
    search: Option<String>,
}

impl Filters {
    fn new(schema: Option<&str>, table: Option<&str>, search: Option<&str>) -> Self {
        let fold = |value: Option<&str>| {
            value
                .map(|v| v.trim().to_lowercase())
                .filter(|v| !v.is_empty())
        };
        Self {
            schema: fold(schema),
            table: fold(table),
            search: fold(search),
        }
    }
}

/// Single quotes doubled (SQL Server, PostgreSQL, DuckDB, Oracle).
fn quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// MySQL and ClickHouse also treat backslash as an escape in literals.
fn quote_backslash(value: &str) -> String {
    format!("'{}'", value.replace('\\', "\\\\").replace('\'', "''"))
}

/// The comment SQL for `dialect`. See [`MetadataQuery::ObjectComments`] for
/// the row shape and filter semantics.
///
/// [`MetadataQuery::ObjectComments`]: crate::metadata::MetadataQuery::ObjectComments
pub fn object_comments_sql(
    dialect: MetadataDialect,
    schema: Option<&str>,
    table: Option<&str>,
    search: Option<&str>,
) -> String {
    let f = Filters::new(schema, table, search);
    let query = || crate::metadata::MetadataQuery::ObjectComments {
        schema: schema.map(str::to_string),
        table: table.map(str::to_string),
        search: search.map(str::to_string),
    };
    match dialect {
        MetadataDialect::SqlServer => sql_server(&f),
        MetadataDialect::Postgres => postgres(&f),
        MetadataDialect::MySql => mysql(&f),
        MetadataDialect::Sqlite => "SELECT '' AS schema_name, '' AS table_name, '' AS column_name, '' AS comment WHERE 1 = 0".to_string(),
        MetadataDialect::DuckDb => duckdb(&f),
        MetadataDialect::ClickHouse => clickhouse(&f),
        MetadataDialect::Oracle => oracle(&f),
        MetadataDialect::SemanticModel => crate::semantic_model::model_sql(&query()),
        MetadataDialect::Kusto => crate::metadata::kusto_dialect::kusto_sql(&query()),
        MetadataDialect::Snowflake => {
            crate::metadata::snowflake_dialect::snowflake_sql(&query())
        }
        MetadataDialect::BigQuery => crate::metadata::bigquery_dialect::bigquery_sql(&query()),
        MetadataDialect::Databricks => {
            crate::metadata::databricks_dialect::databricks_sql(&query())
        }
        MetadataDialect::Redshift => crate::metadata::redshift_dialect::redshift_sql(&query()),
    }
}

/// `sys.extended_properties` (class 1 = object or column) on user tables and
/// views; `minor_id` 0 is the object's own description.
fn sql_server(f: &Filters) -> String {
    let lit = |v: &str| format!("N{}", quote(v));
    let value = "CAST(ep.value AS nvarchar(4000))";
    let mut filter = String::new();
    if let Some(schema) = &f.schema {
        filter.push_str(&format!(" AND LOWER(s.name) = {}", lit(schema)));
    }
    if let Some(table) = &f.table {
        filter.push_str(&format!(" AND LOWER(o.name) = {}", lit(table)));
    }
    if let Some(search) = &f.search {
        filter.push_str(&format!(
            " AND CHARINDEX({}, LOWER({value})) > 0",
            lit(search)
        ));
    }
    format!(
        "SELECT s.name AS schema_name, o.name AS table_name, COALESCE(c.name, N'') AS column_name, {value} AS comment FROM sys.extended_properties ep JOIN sys.objects o ON o.object_id = ep.major_id JOIN sys.schemas s ON s.schema_id = o.schema_id LEFT JOIN sys.columns c ON c.object_id = ep.major_id AND c.column_id = ep.minor_id WHERE ep.class = 1 AND ep.name = N'MS_Description' AND o.type IN ('U', 'V') AND o.is_ms_shipped = 0 AND (ep.minor_id = 0 OR c.column_id IS NOT NULL) AND {value} <> N''{filter} ORDER BY schema_name, table_name, ep.minor_id"
    )
}

/// `pg_description` rows on relations: `objsubid` 0 is the relation's own
/// comment, otherwise the column's `attnum`.
fn postgres(f: &Filters) -> String {
    let mut filter = match &f.schema {
        Some(schema) => format!("lower(n.nspname) = {}", quote(schema)),
        None => "n.nspname NOT IN ('pg_catalog', 'information_schema') AND n.nspname NOT LIKE 'pg_toast%' AND n.nspname NOT LIKE 'pg_temp%'".to_string(),
    };
    if let Some(table) = &f.table {
        filter.push_str(&format!(" AND lower(c.relname) = {}", quote(table)));
    }
    if let Some(search) = &f.search {
        filter.push_str(&format!(
            " AND strpos(lower(d.description), {}) > 0",
            quote(search)
        ));
    }
    format!(
        "SELECT n.nspname AS schema_name, c.relname AS table_name, COALESCE(a.attname, '') AS column_name, d.description AS comment FROM pg_catalog.pg_description d JOIN pg_catalog.pg_class c ON c.oid = d.objoid AND d.classoid = 'pg_catalog.pg_class'::regclass JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace LEFT JOIN pg_catalog.pg_attribute a ON a.attrelid = c.oid AND a.attnum = d.objsubid AND d.objsubid > 0 WHERE c.relkind IN ('r', 'p', 'v', 'm', 'f') AND (d.objsubid = 0 OR (a.attnum IS NOT NULL AND NOT a.attisdropped)) AND d.description <> '' AND {filter} ORDER BY schema_name, table_name, d.objsubid"
    )
}

/// `information_schema` comments. A view's `table_comment` is the literal
/// `VIEW`, never a description, so views contribute column comments only.
fn mysql(f: &Filters) -> String {
    let scope = |column: &str| match &f.schema {
        Some(schema) => format!("LOWER({column}) = {}", quote_backslash(schema)),
        None => format!("{column} = DATABASE()"),
    };
    let narrow = |table_column: &str, comment_column: &str| {
        let mut out = String::new();
        if let Some(table) = &f.table {
            out.push_str(&format!(
                " AND LOWER({table_column}) = {}",
                quote_backslash(table)
            ));
        }
        if let Some(search) = &f.search {
            out.push_str(&format!(
                " AND LOCATE({}, LOWER({comment_column})) > 0",
                quote_backslash(search)
            ));
        }
        out
    };
    format!(
        "SELECT schema_name, table_name, column_name, comment FROM (\
         SELECT t.table_schema AS schema_name, t.table_name AS table_name, '' AS column_name, t.table_comment AS comment, 0 AS ord FROM information_schema.tables t WHERE {} AND t.table_type <> 'VIEW' AND t.table_comment <> ''{} \
         UNION ALL \
         SELECT c.table_schema, c.table_name, c.column_name, c.column_comment, c.ordinal_position FROM information_schema.columns c WHERE {} AND c.column_comment <> ''{}\
         ) comments ORDER BY schema_name, table_name, ord",
        scope("t.table_schema"),
        narrow("t.table_name", "t.table_comment"),
        scope("c.table_schema"),
        narrow("c.table_name", "c.column_comment"),
    )
}

/// `duckdb_tables()`, `duckdb_views()`, and `duckdb_columns()` of the
/// current database.
fn duckdb(f: &Filters) -> String {
    let scope = match &f.schema {
        Some(schema) => format!(
            "database_name = current_database() AND NOT internal AND lower(schema_name) = {}",
            quote(schema)
        ),
        None => "database_name = current_database() AND NOT internal".to_string(),
    };
    let narrow = |table_column: &str| {
        let mut out = String::from(" AND comment IS NOT NULL AND comment <> ''");
        if let Some(table) = &f.table {
            out.push_str(&format!(" AND lower({table_column}) = {}", quote(table)));
        }
        if let Some(search) = &f.search {
            out.push_str(&format!(
                " AND strpos(lower(comment), {}) > 0",
                quote(search)
            ));
        }
        out
    };
    format!(
        "SELECT schema_name, table_name, column_name, comment FROM (\
         SELECT schema_name, table_name, '' AS column_name, comment, -1 AS ord FROM duckdb_tables() WHERE {scope}{} \
         UNION ALL SELECT schema_name, view_name, '', comment, -1 FROM duckdb_views() WHERE {scope}{} \
         UNION ALL SELECT schema_name, table_name, column_name, comment, column_index FROM duckdb_columns() WHERE {scope}{}\
         ) comments ORDER BY schema_name, table_name, ord",
        narrow("table_name"),
        narrow("view_name"),
        narrow("table_name"),
    )
}

/// `system.tables.comment` and `system.columns.comment`. ClickHouse resolves
/// SELECT aliases inside WHERE, so the filters name the source columns and
/// no alias shadows one of them.
fn clickhouse(f: &Filters) -> String {
    let scope = match &f.schema {
        Some(schema) => format!("lower(database) = {}", quote_backslash(schema)),
        None => "database = currentDatabase()".to_string(),
    };
    let narrow = |table_column: &str| {
        let mut out = String::from(" AND comment <> ''");
        if let Some(table) = &f.table {
            out.push_str(&format!(
                " AND lower({table_column}) = {}",
                quote_backslash(table)
            ));
        }
        if let Some(search) = &f.search {
            out.push_str(&format!(
                " AND positionCaseInsensitiveUTF8(comment, {}) > 0",
                quote_backslash(search)
            ));
        }
        out
    };
    format!(
        "SELECT schema_name, table_name, column_name, comment FROM (\
         SELECT database AS schema_name, name AS table_name, '' AS column_name, comment, toUInt64(0) AS ord FROM system.tables WHERE {scope} AND NOT is_temporary AND name NOT LIKE '.inner%'{} \
         UNION ALL SELECT database, table, name, comment, toUInt64(position) FROM system.columns WHERE {scope}{}\
         ) ORDER BY schema_name, table_name, ord",
        narrow("name"),
        narrow("table"),
    )
}

/// `ALL_TAB_COMMENTS` and `ALL_COL_COMMENTS`. Oracle reads `''` as NULL, so
/// the table's own row carries a NULL column name; `COMMENT` is reserved and
/// is quoted as an alias.
fn oracle(f: &Filters) -> String {
    let scope = match &f.schema {
        Some(schema) => format!("LOWER(c.owner) = {}", quote(schema)),
        None => "c.owner IN (SELECT username FROM all_users WHERE oracle_maintained = 'N' OR username = USER)".to_string(),
    };
    let mut narrow = String::from(" AND c.comments IS NOT NULL AND c.table_name NOT LIKE 'BIN$%'");
    if let Some(table) = &f.table {
        narrow.push_str(&format!(" AND LOWER(c.table_name) = {}", quote(table)));
    }
    if let Some(search) = &f.search {
        narrow.push_str(&format!(
            " AND INSTR(LOWER(c.comments), {}) > 0",
            quote(search)
        ));
    }
    format!(
        "SELECT owner AS schema_name, table_name, column_name, comments AS \"COMMENT\" FROM (\
         SELECT c.owner, c.table_name, CAST(NULL AS VARCHAR2(128)) AS column_name, c.comments, 0 AS ord FROM all_tab_comments c WHERE {scope}{narrow} \
         UNION ALL SELECT c.owner, c.table_name, c.column_name, c.comments, 1 FROM all_col_comments c WHERE {scope}{narrow}\
         ) ORDER BY schema_name, table_name, ord, column_name"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metadata::{MetadataQuery, sql_for_dialect};

    const ALL: [MetadataDialect; 7] = [
        MetadataDialect::SqlServer,
        MetadataDialect::Postgres,
        MetadataDialect::MySql,
        MetadataDialect::Sqlite,
        MetadataDialect::DuckDb,
        MetadataDialect::ClickHouse,
        MetadataDialect::Oracle,
    ];

    fn one_table(dialect: MetadataDialect) -> String {
        sql_for_dialect(
            &MetadataQuery::ObjectComments {
                schema: Some("Sales".into()),
                table: Some("Orders".into()),
                search: None,
            },
            dialect,
        )
        .unwrap()
    }

    /// Every dialect answers the variant with the four-column row shape.
    #[test]
    fn every_dialect_returns_the_shared_row_shape() {
        for dialect in ALL {
            let sql = one_table(dialect);
            for column in ["schema_name", "table_name", "column_name"] {
                assert!(sql.contains(column), "{dialect:?} lacks {column}: {sql}");
            }
            assert!(
                sql.contains("comment") || sql.contains("\"COMMENT\""),
                "{dialect:?}: {sql}"
            );
        }
    }

    /// The table and schema of a result column come from SQL text, where
    /// case rarely matches the catalog, so both compare lower-cased.
    #[test]
    fn one_table_lookup_matches_names_ignoring_case() {
        let cases = [
            (
                MetadataDialect::SqlServer,
                &["LOWER(s.name) = N'sales'", "LOWER(o.name) = N'orders'"][..],
            ),
            (
                MetadataDialect::Postgres,
                &["lower(n.nspname) = 'sales'", "lower(c.relname) = 'orders'"][..],
            ),
            (
                MetadataDialect::MySql,
                &[
                    "LOWER(t.table_schema) = 'sales'",
                    "LOWER(t.table_name) = 'orders'",
                    "LOWER(c.table_name) = 'orders'",
                ][..],
            ),
            (
                MetadataDialect::DuckDb,
                &[
                    "lower(schema_name) = 'sales'",
                    "lower(table_name) = 'orders'",
                    "lower(view_name) = 'orders'",
                ][..],
            ),
            (
                MetadataDialect::ClickHouse,
                &[
                    "lower(database) = 'sales'",
                    "lower(name) = 'orders'",
                    "lower(table) = 'orders'",
                ][..],
            ),
            (
                MetadataDialect::Oracle,
                &["LOWER(c.owner) = 'sales'", "LOWER(c.table_name) = 'orders'"][..],
            ),
        ];
        for (dialect, needles) in cases {
            let sql = one_table(dialect);
            for needle in needles {
                assert!(sql.contains(needle), "{dialect:?} lacks {needle}: {sql}");
            }
        }
    }

    /// Each engine's own comment store is the source.
    #[test]
    fn each_dialect_reads_its_own_comment_catalog() {
        let cases = [
            (MetadataDialect::SqlServer, "N'MS_Description'"),
            (MetadataDialect::Postgres, "pg_catalog.pg_description"),
            (MetadataDialect::MySql, "c.column_comment"),
            (MetadataDialect::DuckDb, "duckdb_columns()"),
            (MetadataDialect::ClickHouse, "system.columns"),
            (MetadataDialect::Oracle, "all_col_comments"),
        ];
        for (dialect, needle) in cases {
            let sql = one_table(dialect);
            assert!(sql.contains(needle), "{dialect:?} lacks {needle}: {sql}");
        }
        assert!(one_table(MetadataDialect::Sqlite).contains("WHERE 1 = 0"));
    }

    /// Without a schema the lookup covers the current database's user
    /// schemas, never the system catalogs (whose objects are heavily
    /// commented on PostgreSQL and Oracle).
    #[test]
    fn unscoped_lookup_skips_system_schemas() {
        let sql = |dialect| object_comments_sql(dialect, None, None, None);
        assert!(
            sql(MetadataDialect::Postgres)
                .contains("n.nspname NOT IN ('pg_catalog', 'information_schema')")
        );
        assert!(sql(MetadataDialect::SqlServer).contains("o.is_ms_shipped = 0"));
        assert!(sql(MetadataDialect::MySql).contains("t.table_schema = DATABASE()"));
        assert!(sql(MetadataDialect::ClickHouse).contains("database = currentDatabase()"));
        assert!(
            sql(MetadataDialect::DuckDb)
                .contains("database_name = current_database() AND NOT internal")
        );
        assert!(sql(MetadataDialect::Oracle).contains("oracle_maintained = 'N'"));
    }

    /// The comment search is one query per engine, using its own substring
    /// function on the lower-cased comment, so `%` and `_` in the text are
    /// literal and case never matters.
    #[test]
    fn search_uses_each_engines_substring_function() {
        let cases = [
            (
                MetadataDialect::SqlServer,
                "CHARINDEX(N'50%_off', LOWER(CAST(ep.value AS nvarchar(4000)))) > 0",
            ),
            (
                MetadataDialect::Postgres,
                "strpos(lower(d.description), '50%_off') > 0",
            ),
            (
                MetadataDialect::MySql,
                "LOCATE('50%_off', LOWER(c.column_comment)) > 0",
            ),
            (
                MetadataDialect::DuckDb,
                "strpos(lower(comment), '50%_off') > 0",
            ),
            (
                MetadataDialect::ClickHouse,
                "positionCaseInsensitiveUTF8(comment, '50%_off') > 0",
            ),
            (
                MetadataDialect::Oracle,
                "INSTR(LOWER(c.comments), '50%_off') > 0",
            ),
        ];
        for (dialect, needle) in cases {
            let sql = sql_for_dialect(
                &MetadataQuery::ObjectComments {
                    schema: None,
                    table: None,
                    search: Some(" 50%_OFF ".into()),
                },
                dialect,
            )
            .unwrap();
            assert!(sql.contains(needle), "{dialect:?} lacks {needle}: {sql}");
            assert!(!sql.contains(" LIKE '%50"), "{dialect:?}: {sql}");
        }
        // MySQL searches table and column comments alike.
        let mysql = object_comments_sql(MetadataDialect::MySql, None, None, Some("x"));
        assert!(mysql.contains("LOCATE('x', LOWER(t.table_comment)) > 0"));
        // Searching a schema keeps the schema filter.
        let pg = object_comments_sql(MetadataDialect::Postgres, Some("Sales"), None, Some("x"));
        assert!(pg.contains("lower(n.nspname) = 'sales'"));
        assert!(pg.contains("strpos(lower(d.description), 'x') > 0"));
    }

    /// MySQL reports every view's table comment as 'VIEW'.
    #[test]
    fn mysql_view_table_comment_is_not_a_description() {
        assert!(one_table(MetadataDialect::MySql).contains("t.table_type <> 'VIEW'"));
    }

    /// Quotes in names are escaped per dialect; MySQL and ClickHouse also
    /// double backslashes.
    #[test]
    fn names_are_escaped_as_literals() {
        let sql = |dialect| object_comments_sql(dialect, None, Some("O'Brien\\x"), None);
        assert!(sql(MetadataDialect::Postgres).contains("'o''brien\\x'"));
        assert!(sql(MetadataDialect::SqlServer).contains("N'o''brien\\x'"));
        assert!(sql(MetadataDialect::MySql).contains("'o''brien\\\\x'"));
        assert!(sql(MetadataDialect::ClickHouse).contains("'o''brien\\\\x'"));
    }

    /// Blank filters mean "no filter".
    #[test]
    fn blank_filters_are_ignored() {
        for dialect in ALL {
            assert_eq!(
                object_comments_sql(dialect, Some("  "), Some(""), Some(" ")),
                object_comments_sql(dialect, None, None, None),
                "{dialect:?}"
            );
        }
    }
}
