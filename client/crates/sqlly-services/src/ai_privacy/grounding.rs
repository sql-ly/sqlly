//! Facts about the tables a statement reads, for an AI question about it:
//! columns, keys, indexes, foreign keys, and how large the server thinks each
//! table is. Structure and statistics only, never a value from a row.
//!
//! A fact that could not be read is said to be unknown, so a model does not
//! take a missing index list for "no indexes".

use std::sync::Arc;

use sqlly_core::{ConnectionProfile, DatabaseType};
use sqlly_lang::sqlmodel::{Dialect, ObjectRef};
use sqlly_lang::sqlparse::{UseKind, parse};
use tokio_util::sync::CancellationToken;

use crate::alter::snapshot::TableSnapshot;
use crate::tool_read::{ReadError, ToolTable, read_table};
use crate::{QueryExecutor, load_table_snapshot};

/// Tables described in one question. The rest are named, not described.
const MAX_TABLES: usize = 8;
const MAX_COLUMNS: usize = 80;

/// What the server's statistics say about one table.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Statistics {
    rows: Option<i64>,
    updated: Option<String>,
    changed_since: Option<i64>,
}

/// The facts for the tables `sql` reads, or `None` when it names none.
pub async fn catalog_facts(
    executor: Arc<dyn QueryExecutor>,
    profile: &ConnectionProfile,
    database: &str,
    sql: &str,
    cancel: &CancellationToken,
) -> Option<String> {
    let dialect = profile.database_type.family();
    let tables = tables_in(sql, dialect);
    if tables.is_empty() {
        return None;
    }
    let mut out =
        String::from("Read from the database just now. Row counts are the server's estimates.\n");
    for table in tables.iter().take(MAX_TABLES) {
        if cancel.is_cancelled() {
            return None;
        }
        let name = table.name.clone();
        out.push_str(&format!("\nTable {}\n", table.label()));
        if table
            .database
            .as_deref()
            .is_some_and(|other| !other.eq_ignore_ascii_case(database))
        {
            out.push_str("  In another database, so not read.\n");
            continue;
        }
        let schema = table
            .schema
            .as_deref()
            .or_else(|| default_schema(profile.database_type, database));
        if schema.is_none() {
            out.push_str("  Not read: the query does not say which schema it is in.\n");
            continue;
        }
        match load_table_snapshot(&*executor, profile, database, schema, &name).await {
            Ok(snapshot) if snapshot.columns.is_empty() => {
                out.push_str("  Not found, or not visible to this login.\n");
                continue;
            }
            Ok(snapshot) => out.push_str(&structure(&snapshot)),
            Err(_) => out.push_str("  Columns and indexes: could not be read.\n"),
        }
        let statistics = match statistics_sql(profile.database_type, schema, &name) {
            Some(sql) => read_table(executor.clone(), profile, &sql, 1, cancel)
                .await
                .map(Some),
            None => Ok(None),
        };
        out.push_str(&statistics_text(statistics));
    }
    if tables.len() > MAX_TABLES {
        let rest: Vec<String> = tables[MAX_TABLES..].iter().map(TableName::label).collect();
        out.push_str(&format!("\nNot described: {}\n", rest.join(", ")));
    }
    Some(out)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TableName {
    database: Option<String>,
    schema: Option<String>,
    name: String,
}

impl TableName {
    fn new(reference: &ObjectRef, dialect: Dialect) -> Self {
        // PostgreSQL and Oracle store an unquoted name folded.
        let stored = |name: &sqlly_lang::sqlmodel::SqlName| match dialect {
            Dialect::Postgres | Dialect::Oracle => name.fold_key().to_string(),
            Dialect::SqlServer | Dialect::MySql | Dialect::Sqlite => name.spelling().to_string(),
        };
        Self {
            database: reference.catalog.as_ref().map(stored),
            schema: reference.namespace.as_ref().map(stored),
            name: stored(&reference.name),
        }
    }

    fn label(&self) -> String {
        [&self.database, &self.schema]
            .into_iter()
            .flatten()
            .chain([&self.name])
            .cloned()
            .collect::<Vec<_>>()
            .join(".")
    }
}

/// The catalog tables `sql` names, once each, without its CTEs.
fn tables_in(sql: &str, dialect: Dialect) -> Vec<TableName> {
    let tree = parse(sql, dialect);
    let mut tables: Vec<TableName> = Vec::new();
    for used in &tree.references {
        if used.use_kind != UseKind::TableSource {
            continue;
        }
        let table = TableName::new(&used.reference, dialect);
        let is_cte = table.schema.is_none()
            && tree
                .cte_definitions
                .iter()
                .any(|cte| cte.name.eq_ignore_ascii_case(&table.name));
        if !is_cte && !table.name.is_empty() && !tables.contains(&table) {
            tables.push(table);
        }
    }
    tables
}

/// Where an unqualified name is looked up, or `None` when that depends on the
/// login and is not known here.
fn default_schema(engine: DatabaseType, database: &str) -> Option<&str> {
    match (engine, engine.family()) {
        (DatabaseType::DuckDb, _) | (_, Dialect::Sqlite) => Some("main"),
        (_, Dialect::Postgres) => Some("public"),
        (_, Dialect::SqlServer) => Some("dbo"),
        (_, Dialect::MySql) => Some(database),
        (_, Dialect::Oracle) => None,
    }
}

fn structure(table: &TableSnapshot) -> String {
    let mut out = String::from("  Columns: ");
    let columns: Vec<String> = table
        .columns
        .iter()
        .take(MAX_COLUMNS)
        .map(|column| {
            let null = if column.nullable { "" } else { " not null" };
            format!("{} {}{null}", column.name, column.data_type)
        })
        .collect();
    out.push_str(&columns.join(", "));
    if table.columns.len() > MAX_COLUMNS {
        out.push_str(&format!(", and {} more", table.columns.len() - MAX_COLUMNS));
    }
    out.push('\n');
    if table.primary_key.is_empty() {
        out.push_str("  Primary key: none\n");
    } else {
        out.push_str(&format!(
            "  Primary key: ({})\n",
            table.primary_key.join(", ")
        ));
    }
    if table.indexes.is_empty() && table.opaque_index_ddl.is_empty() {
        out.push_str("  Indexes: none found besides the primary key\n");
    }
    for index in &table.indexes {
        let unique = if index.unique { "unique " } else { "" };
        let method = index.method.as_deref().unwrap_or_default();
        out.push_str(&format!(
            "  Index {}: {unique}{method}({})",
            index.name,
            index.columns.join(", ")
        ));
        if !index.include.is_empty() {
            out.push_str(&format!(" include ({})", index.include.join(", ")));
        }
        if index.filter.is_some() {
            // The condition can hold a value from the data.
            out.push_str(" with a filter");
        }
        out.push('\n');
    }
    if !table.opaque_index_ddl.is_empty() {
        out.push_str(&format!(
            "  Plus {} indexes on expressions or with descending keys\n",
            table.opaque_index_ddl.len()
        ));
    }
    for key in &table.foreign_keys {
        let schema = key.ref_schema.as_deref().map(|s| format!("{s}."));
        out.push_str(&format!(
            "  Foreign key ({}) to {}{}({})\n",
            key.columns.join(", "),
            schema.unwrap_or_default(),
            key.ref_table,
            key.ref_columns.join(", ")
        ));
    }
    out
}

/// One row with `table_rows`, and `stats_updated` and `rows_changed` where the
/// engine keeps them. `None` for an engine whose statistics are not read here.
fn statistics_sql(engine: DatabaseType, schema: Option<&str>, table: &str) -> Option<String> {
    let literal = |text: &str| text.replace('\'', "''");
    match engine {
        DatabaseType::Postgres
        | DatabaseType::AmazonAuroraPostgres
        | DatabaseType::AmazonRdsPostgres
        | DatabaseType::AzurePostgresFlexible => {
            let quoted = |name: &str| format!("\"{}\"", name.replace('"', "\"\""));
            let name = format!("{}.{}", quoted(schema.unwrap_or("public")), quoted(table));
            Some(format!(
                "SELECT c.reltuples::bigint AS table_rows, \
                 to_char(GREATEST(s.last_analyze, s.last_autoanalyze), 'YYYY-MM-DD HH24:MI') AS stats_updated, \
                 s.n_mod_since_analyze AS rows_changed \
                 FROM pg_catalog.pg_class c \
                 LEFT JOIN pg_catalog.pg_stat_all_tables s ON s.relid = c.oid \
                 WHERE c.oid = to_regclass('{}')",
                literal(&name)
            ))
        }
        DatabaseType::SqlServer | DatabaseType::AzureSqlDatabase => {
            let quoted = |name: &str| format!("[{}]", name.replace(']', "]]"));
            let name = format!("{}.{}", quoted(schema.unwrap_or("dbo")), quoted(table));
            Some(format!(
                "SELECT (SELECT SUM(p.rows) FROM sys.partitions p WHERE p.object_id = t.object_id AND p.index_id IN (0, 1)) AS table_rows, \
                 (SELECT CONVERT(varchar(16), MIN(STATS_DATE(s.object_id, s.stats_id)), 120) FROM sys.stats s WHERE s.object_id = t.object_id) AS stats_updated, \
                 (SELECT MAX(d.modification_counter) FROM sys.stats s CROSS APPLY sys.dm_db_stats_properties(s.object_id, s.stats_id) d WHERE s.object_id = t.object_id) AS rows_changed \
                 FROM sys.tables t WHERE t.object_id = OBJECT_ID(N'{}')",
                literal(&name)
            ))
        }
        DatabaseType::MySql | DatabaseType::MariaDb | DatabaseType::AzureMySqlFlexible => {
            let escaped = |text: &str| literal(&text.replace('\\', "\\\\"));
            let schema = schema.map_or("DATABASE()".to_string(), |s| format!("'{}'", escaped(s)));
            Some(format!(
                "SELECT TABLE_ROWS AS table_rows FROM information_schema.TABLES \
                 WHERE TABLE_SCHEMA = {schema} AND TABLE_NAME = '{}'",
                escaped(table)
            ))
        }
        _ => None,
    }
}

fn statistics_text(read: Result<Option<ToolTable>, ReadError>) -> String {
    let table = match read {
        Ok(Some(table)) if !table.rows.is_empty() => table,
        Ok(_) => return "  Statistics: not available here\n".to_string(),
        Err(_) => return "  Statistics: could not be read\n".to_string(),
    };
    let facts = Statistics {
        // PostgreSQL uses -1 for "never analyzed".
        rows: table.integer(0, &["table_rows"]).filter(|rows| *rows >= 0),
        updated: table.text(0, &["stats_updated"]),
        changed_since: table.integer(0, &["rows_changed"]),
    };
    let mut out = match facts.rows {
        Some(rows) => format!("  Rows: about {rows}"),
        None => "  Rows: unknown, the table has no statistics yet".to_string(),
    };
    if let Some(updated) = facts.updated {
        out.push_str(&format!("; oldest statistics from {updated}"));
    }
    if let Some(changed) = facts.changed_since {
        out.push_str(&format!("; {changed} rows changed since"));
    }
    out.push('\n');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_core::{CellValue, ResultColumn};

    fn labels(sql: &str, dialect: Dialect) -> Vec<String> {
        let tables = tables_in(sql, dialect);
        tables.iter().map(TableName::label).collect()
    }

    #[test]
    fn finds_each_table_once_and_leaves_ctes_out() {
        let sql = "WITH recent AS (SELECT * FROM Sales.Orders) \
                   SELECT * FROM recent r JOIN Sales.Orders o ON o.id = r.id JOIN \"Mixed\" m ON true";
        assert_eq!(labels(sql, Dialect::Postgres), ["sales.orders", "Mixed"]);
        assert_eq!(
            labels("SELECT * FROM dbo.Orders", Dialect::SqlServer),
            ["dbo.Orders"]
        );
        assert!(labels("SELECT 1", Dialect::Postgres).is_empty());
    }

    #[test]
    fn statistics_reads_are_reads_and_quote_names() {
        for engine in [
            DatabaseType::Postgres,
            DatabaseType::SqlServer,
            DatabaseType::MySql,
        ] {
            let sql = statistics_sql(engine, Some("s"), "o'; DROP TABLE x --").unwrap();
            assert!(sql.contains("o''; DROP"), "{sql}");
            let verdict = sqlly_intel::query::safety::classify_select_only_for(engine, &sql);
            assert!(verdict.select_only, "{engine:?}: {:?}", verdict.reason);
        }
        assert_eq!(statistics_sql(DatabaseType::Sqlite, None, "t"), None);
    }

    fn row(cells: Vec<(&str, CellValue)>) -> ToolTable {
        let (names, values): (Vec<_>, Vec<_>) = cells.into_iter().unzip();
        ToolTable {
            columns: names
                .into_iter()
                .map(|name| ResultColumn {
                    name: name.to_string(),
                    data_type: String::new(),
                    nullable: true,
                })
                .collect(),
            rows: vec![values],
            truncated: false,
        }
    }

    #[test]
    fn unknown_statistics_are_called_unknown() {
        let never = row(vec![
            ("table_rows", CellValue::I64(-1)),
            ("stats_updated", CellValue::Null),
        ]);
        assert!(statistics_text(Ok(Some(never))).contains("unknown"));
        assert!(statistics_text(Ok(None)).contains("not available"));
        assert!(statistics_text(Err(ReadError::EndedEarly)).contains("could not be read"));

        let known = row(vec![
            ("table_rows", CellValue::I64(1200)),
            (
                "stats_updated",
                CellValue::String("2026-01-02 03:04".into()),
            ),
            ("rows_changed", CellValue::I64(7)),
        ]);
        assert_eq!(
            statistics_text(Ok(Some(known))),
            "  Rows: about 1200; oldest statistics from 2026-01-02 03:04; 7 rows changed since\n"
        );
    }
}
