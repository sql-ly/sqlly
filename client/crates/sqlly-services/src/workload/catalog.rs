//! Columns, indexes and write activity of the tables a workload touches.

use std::collections::{BTreeMap, BTreeSet};

use sqlly_intel::plans::{
    PlanDialect, SchemaColumn, SchemaContext, SchemaIndex, SchemaIndexColumn, SchemaTable,
};
use tokio_util::sync::CancellationToken;

use super::{Engine, Target, flag, literal};
use crate::tool_read::{ReadError, ToolTable};

/// Tables whose definitions are read. The ones that cost the most come first.
pub const TABLE_CAP: usize = 200;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct TableFacts {
    /// Writes since the server last started counting: rows, but statements on
    /// SQL Server.
    pub writes: Option<f64>,
}

#[derive(Clone, Debug, Default)]
pub struct Catalog {
    pub schema: SchemaContext,
    /// Keyed by lower-case schema and table.
    pub facts: BTreeMap<(String, String), TableFacts>,
    /// The definitions were cut off, so an index may exist and be missing
    /// here.
    pub truncated: bool,
}

impl Catalog {
    pub fn facts(&self, schema: &str, table: &str) -> Option<&TableFacts> {
        self.facts
            .get(&(schema.to_lowercase(), table.to_lowercase()))
    }
}

/// Read the definitions of `tables`, matched by name in any schema. Write
/// counts are left unknown when this login may not read them.
pub async fn read_catalog(
    target: &Target,
    dialect: PlanDialect,
    tables: &BTreeSet<String>,
    cancel: &CancellationToken,
) -> Result<Catalog, ReadError> {
    let names: Vec<&str> = tables.iter().take(TABLE_CAP).map(String::as_str).collect();
    let Some(sql) = catalog_sql(target.engine, &names) else {
        return Ok(Catalog::default());
    };
    let columns = target.read(&sql.columns, cancel).await?;
    let indexes = target.read(&sql.indexes, cancel).await?;
    let writes = match target.read(&sql.writes, cancel).await {
        Err(ReadError::Cancelled) => return Err(ReadError::Cancelled),
        writes => writes.unwrap_or_default(),
    };
    let mut catalog = build(dialect, &columns, &indexes, &writes);
    catalog.truncated |= tables.len() > TABLE_CAP;
    Ok(catalog)
}

struct CatalogSql {
    columns: String,
    indexes: String,
    writes: String,
}

/// `None` for no tables, or an engine without B-tree indexes.
fn catalog_sql(engine: Engine, tables: &[&str]) -> Option<CatalogSql> {
    if tables.is_empty() {
        return None;
    }
    let list = tables
        .iter()
        .map(|name| literal(engine, name))
        .collect::<Vec<_>>()
        .join(", ");
    Some(match engine {
        Engine::ClickHouse => return None,
        Engine::Postgres => {
            let user_tables = "n.nspname NOT IN ('pg_catalog', 'information_schema')";
            CatalogSql {
                columns: format!(
                    "SELECT n.nspname AS schema_name, c.relname AS table_name, \
                     a.attname AS column_name, format_type(a.atttypid, a.atttypmod) AS type_name, \
                     NOT a.attnotnull AS is_nullable, c.reltuples::float8 AS row_estimate \
                     FROM pg_catalog.pg_attribute a \
                     JOIN pg_catalog.pg_class c ON c.oid = a.attrelid \
                     JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
                     WHERE c.relkind IN ('r', 'p', 'm') AND a.attnum > 0 AND NOT a.attisdropped \
                     AND {user_tables} AND c.relname IN ({list}) \
                     ORDER BY n.nspname, c.relname, a.attnum"
                ),
                indexes: format!(
                    "SELECT n.nspname AS schema_name, c.relname AS table_name, \
                     i.relname AS index_name, m.amname AS method, \
                     x.indisunique AS is_unique, x.indisprimary AS is_primary, \
                     k.n AS key_position, k.n > x.indnkeyatts AS is_included, \
                     a.attname IS NULL AS is_expression, \
                     COALESCE(a.attname, pg_get_indexdef(x.indexrelid, k.n, true)) AS column_name, \
                     COALESCE((x.indoption[k.n - 1] & 1) = 1, false) AS is_descending, \
                     pg_get_expr(x.indpred, x.indrelid) AS filter_text \
                     FROM pg_catalog.pg_index x \
                     JOIN pg_catalog.pg_class i ON i.oid = x.indexrelid \
                     JOIN pg_catalog.pg_am m ON m.oid = i.relam \
                     JOIN pg_catalog.pg_class c ON c.oid = x.indrelid \
                     JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
                     CROSS JOIN LATERAL generate_series(1, x.indnatts::int) AS k(n) \
                     LEFT JOIN pg_catalog.pg_attribute a \
                     ON a.attrelid = c.oid AND a.attnum = x.indkey[k.n - 1] AND a.attnum > 0 \
                     WHERE x.indisvalid AND {user_tables} AND c.relname IN ({list}) \
                     ORDER BY n.nspname, c.relname, i.relname, k.n"
                ),
                writes: format!(
                    // A partitioned table counts nothing itself: unknown, not
                    // zero.
                    "SELECT s.schemaname AS schema_name, s.relname AS table_name, \
                     s.n_tup_ins + s.n_tup_upd + s.n_tup_del AS writes \
                     FROM pg_catalog.pg_stat_user_tables s \
                     JOIN pg_catalog.pg_class c ON c.oid = s.relid \
                     WHERE c.relkind <> 'p' AND s.relname IN ({list})"
                ),
            }
        }
        Engine::SqlServer => CatalogSql {
            columns: format!(
                "SELECT s.name AS schema_name, t.name AS table_name, c.name AS column_name, \
                 TYPE_NAME(c.user_type_id) + CASE \
                 WHEN TYPE_NAME(c.user_type_id) IN ('varchar', 'nvarchar', 'varbinary') \
                 AND c.max_length = -1 THEN '(max)' ELSE '' END AS type_name, \
                 c.is_nullable, (SELECT SUM(p.rows) FROM sys.partitions p \
                 WHERE p.object_id = t.object_id AND p.index_id IN (0, 1)) AS row_estimate \
                 FROM sys.tables t JOIN sys.schemas s ON s.schema_id = t.schema_id \
                 JOIN sys.columns c ON c.object_id = t.object_id \
                 WHERE t.name IN ({list}) ORDER BY s.name, t.name, c.column_id"
            ),
            indexes: format!(
                "SELECT s.name AS schema_name, t.name AS table_name, i.name AS index_name, \
                 LOWER(i.type_desc) AS method, i.is_unique, i.is_primary_key AS is_primary, \
                 CASE WHEN i.type = 1 THEN 1 ELSE 0 END AS is_clustered, \
                 ic.key_ordinal AS key_position, ic.is_included_column AS is_included, \
                 0 AS is_expression, c.name AS column_name, \
                 ic.is_descending_key AS is_descending, i.filter_definition AS filter_text \
                 FROM sys.indexes i JOIN sys.tables t ON t.object_id = i.object_id \
                 JOIN sys.schemas s ON s.schema_id = t.schema_id \
                 JOIN sys.index_columns ic ON ic.object_id = i.object_id \
                 AND ic.index_id = i.index_id \
                 JOIN sys.columns c ON c.object_id = ic.object_id AND c.column_id = ic.column_id \
                 WHERE i.is_disabled = 0 AND i.is_hypothetical = 0 AND i.type IN (1, 2) \
                 AND t.name IN ({list}) \
                 ORDER BY s.name, t.name, i.index_id, ic.is_included_column, ic.key_ordinal, \
                 ic.index_column_id"
            ),
            writes: format!(
                "SELECT s.name AS schema_name, t.name AS table_name, \
                 SUM(u.user_updates) AS writes \
                 FROM sys.dm_db_index_usage_stats u \
                 JOIN sys.tables t ON t.object_id = u.object_id \
                 JOIN sys.schemas s ON s.schema_id = t.schema_id \
                 WHERE u.database_id = DB_ID() AND u.index_id IN (0, 1) AND t.name IN ({list}) \
                 GROUP BY s.name, t.name"
            ),
        },
        Engine::MySql | Engine::MariaDb => {
            let system = "('mysql', 'sys', 'information_schema', 'performance_schema')";
            CatalogSql {
                columns: format!(
                    "SELECT c.TABLE_SCHEMA AS schema_name, c.TABLE_NAME AS table_name, \
                     c.COLUMN_NAME AS column_name, c.COLUMN_TYPE AS type_name, \
                     c.IS_NULLABLE AS is_nullable, t.TABLE_ROWS AS row_estimate \
                     FROM information_schema.COLUMNS c \
                     JOIN information_schema.TABLES t \
                     ON t.TABLE_SCHEMA = c.TABLE_SCHEMA AND t.TABLE_NAME = c.TABLE_NAME \
                     WHERE c.TABLE_SCHEMA NOT IN {system} AND c.TABLE_NAME IN ({list}) \
                     ORDER BY c.TABLE_SCHEMA, c.TABLE_NAME, c.ORDINAL_POSITION"
                ),
                // An expression key has no column name and is left out by
                // the reader; its text has a column only from MySQL 8.0.13.
                indexes: format!(
                    "SELECT TABLE_SCHEMA AS schema_name, TABLE_NAME AS table_name, \
                     INDEX_NAME AS index_name, LOWER(INDEX_TYPE) AS method, \
                     CASE WHEN NON_UNIQUE = 0 THEN 1 ELSE 0 END AS is_unique, \
                     CASE WHEN INDEX_NAME = 'PRIMARY' THEN 1 ELSE 0 END AS is_primary, \
                     SEQ_IN_INDEX AS key_position, 0 AS is_included, 0 AS is_expression, \
                     COLUMN_NAME AS column_name, SUB_PART AS prefix_length, \
                     CASE WHEN COLLATION = 'D' THEN 1 ELSE 0 END AS is_descending, \
                     NULL AS filter_text \
                     FROM information_schema.STATISTICS \
                     WHERE TABLE_SCHEMA NOT IN {system} AND TABLE_NAME IN ({list}) \
                     ORDER BY TABLE_SCHEMA, TABLE_NAME, INDEX_NAME, SEQ_IN_INDEX"
                ),
                writes: format!(
                    "SELECT OBJECT_SCHEMA AS schema_name, OBJECT_NAME AS table_name, \
                     COUNT_WRITE AS writes \
                     FROM performance_schema.table_io_waits_summary_by_table \
                     WHERE OBJECT_NAME IN ({list})"
                ),
            }
        }
        Engine::Oracle => CatalogSql {
            columns: format!(
                "SELECT c.owner AS schema_name, c.table_name, c.column_name, \
                 c.data_type AS type_name, \
                 CASE c.nullable WHEN 'Y' THEN 1 ELSE 0 END AS is_nullable, \
                 t.num_rows AS row_estimate \
                 FROM all_tab_columns c JOIN all_tables t \
                 ON t.owner = c.owner AND t.table_name = c.table_name \
                 WHERE c.owner NOT IN ('SYS', 'SYSTEM') AND c.table_name IN ({list}) \
                 ORDER BY c.owner, c.table_name, c.column_id"
            ),
            indexes: format!(
                "SELECT i.table_owner AS schema_name, i.table_name, i.index_name, \
                 LOWER(i.index_type) AS method, \
                 CASE i.uniqueness WHEN 'UNIQUE' THEN 1 ELSE 0 END AS is_unique, \
                 0 AS is_primary, ic.column_position AS key_position, 0 AS is_included, \
                 CASE WHEN ic.column_name LIKE 'SYS_NC%' THEN 1 ELSE 0 END AS is_expression, \
                 ic.column_name, CASE ic.descend WHEN 'DESC' THEN 1 ELSE 0 END AS is_descending, \
                 NULL AS filter_text \
                 FROM all_indexes i JOIN all_ind_columns ic \
                 ON ic.index_owner = i.owner AND ic.index_name = i.index_name \
                 WHERE i.table_owner NOT IN ('SYS', 'SYSTEM') AND i.table_name IN ({list}) \
                 ORDER BY i.table_owner, i.table_name, i.index_name, ic.column_position"
            ),
            writes: format!(
                "SELECT table_owner AS schema_name, table_name, \
                 SUM(inserts + updates + deletes) AS writes \
                 FROM all_tab_modifications WHERE partition_name IS NULL \
                 AND table_name IN ({list}) GROUP BY table_owner, table_name"
            ),
        },
    })
}

fn build(
    dialect: PlanDialect,
    columns: &ToolTable,
    indexes: &ToolTable,
    writes: &ToolTable,
) -> Catalog {
    let mut tables: BTreeMap<(String, String), SchemaTable> = BTreeMap::new();
    for row in 0..columns.rows.len() {
        let (Some(schema), Some(name), Some(column)) = (
            columns.text(row, &["schema_name"]),
            columns.text(row, &["table_name"]),
            columns.text(row, &["column_name"]),
        ) else {
            continue;
        };
        let table = tables
            .entry((schema.clone(), name.clone()))
            .or_insert_with(|| SchemaTable {
                schema,
                name,
                // Negative where the server has not counted yet.
                row_count: columns
                    .number(row, &["row_estimate"])
                    .filter(|rows| *rows >= 0.0),
                ..SchemaTable::default()
            });
        table.columns.push(SchemaColumn {
            name: column,
            type_name: columns.text(row, &["type_name"]).unwrap_or_default(),
            nullable: flag(columns, row, "is_nullable"),
            ..SchemaColumn::default()
        });
    }
    for row in 0..indexes.rows.len() {
        let (Some(schema), Some(name), Some(index), Some(column)) = (
            indexes.text(row, &["schema_name"]),
            indexes.text(row, &["table_name"]),
            indexes.text(row, &["index_name"]),
            indexes.text(row, &["column_name"]),
        ) else {
            continue;
        };
        let Some(table) = tables.get_mut(&(schema, name)) else {
            continue;
        };
        add_index_column(table, indexes, row, index, column);
    }
    let mut facts = BTreeMap::new();
    for row in 0..writes.rows.len() {
        let (Some(schema), Some(name)) = (
            writes.text(row, &["schema_name"]),
            writes.text(row, &["table_name"]),
        ) else {
            continue;
        };
        facts.insert(
            (schema.to_lowercase(), name.to_lowercase()),
            TableFacts {
                writes: writes.number(row, &["writes"]),
            },
        );
    }
    Catalog {
        schema: SchemaContext::from_tables(dialect, tables.into_values().collect()),
        facts,
        truncated: columns.truncated || indexes.truncated,
    }
}

fn add_index_column(
    table: &mut SchemaTable,
    indexes: &ToolTable,
    row: usize,
    name: String,
    column: String,
) {
    let primary = flag(indexes, row, "is_primary");
    let new = || SchemaIndex {
        name: name.clone(),
        unique: flag(indexes, row, "is_unique"),
        primary,
        clustered: indexes
            .column(&["is_clustered"])
            .map(|_| flag(indexes, row, "is_clustered")),
        filter: indexes.text(row, &["filter_text"]),
        method: indexes.text(row, &["method"]),
        ..SchemaIndex::default()
    };
    let index = if primary {
        table.primary_key.get_or_insert_with(new)
    } else {
        // Rows of one index arrive together.
        if table.indexes.last().is_none_or(|last| last.name != name) {
            table.indexes.push(new());
        }
        let last = table.indexes.len() - 1;
        &mut table.indexes[last]
    };
    if flag(indexes, row, "is_included") {
        index.include_columns.push(column);
    } else {
        index.columns.push(SchemaIndexColumn {
            name: column,
            descending: flag(indexes, row, "is_descending"),
            expression: flag(indexes, row, "is_expression"),
            prefix_length: indexes
                .integer(row, &["prefix_length"])
                .and_then(|length| u32::try_from(length).ok()),
        });
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use sqlly_core::DatabaseType;

    use super::super::testing::table;
    use super::*;

    pub fn orders() -> Catalog {
        build(
            PlanDialect::Postgres,
            &table(
                &[
                    "schema_name",
                    "table_name",
                    "column_name",
                    "type_name",
                    "is_nullable",
                    "row_estimate",
                ],
                &[
                    &["shop", "orders", "id", "bigint", "f", "1000"],
                    &["shop", "orders", "customer_id", "bigint", "f", "1000"],
                    &["shop", "orders", "status", "text", "t", "1000"],
                    &["shop", "orders", "total", "numeric", "t", "1000"],
                ],
            ),
            &table(
                &[
                    "schema_name",
                    "table_name",
                    "index_name",
                    "is_unique",
                    "is_primary",
                    "is_included",
                    "column_name",
                ],
                &[
                    &["shop", "orders", "orders_pkey", "t", "t", "f", "id"],
                    &["shop", "orders", "by_status", "f", "f", "f", "status"],
                    &["shop", "orders", "by_status", "f", "f", "t", "total"],
                ],
            ),
            &table(
                &["schema_name", "table_name", "writes"],
                &[&["shop", "orders", "250"]],
            ),
        )
    }

    #[test]
    fn indexes_keep_their_key_and_included_columns_apart() {
        let catalog = orders();
        let orders = catalog.schema.table(Some("shop"), "orders").unwrap();
        assert_eq!(orders.columns.len(), 4);
        assert_eq!(orders.primary_key.as_ref().unwrap().columns[0].name, "id");
        assert_eq!(orders.indexes.len(), 1);
        assert_eq!(orders.indexes[0].columns.len(), 1);
        assert_eq!(orders.indexes[0].include_columns, ["total"]);
        assert_eq!(catalog.facts("SHOP", "Orders").unwrap().writes, Some(250.0));
    }

    #[test]
    fn catalog_reads_are_reads_even_with_a_hostile_table_name() {
        for (engine, db) in [
            (Engine::Postgres, DatabaseType::Postgres),
            (Engine::SqlServer, DatabaseType::SqlServer),
            (Engine::MySql, DatabaseType::MySql),
            (Engine::Oracle, DatabaseType::Oracle),
        ] {
            let sql = catalog_sql(engine, &["orders", "x'); DROP TABLE t; --"]).unwrap();
            for text in [&sql.columns, &sql.indexes, &sql.writes] {
                let verdict = sqlly_intel::query::safety::classify_select_only_for(db, text);
                assert!(verdict.select_only, "{db:?}: {:?}", verdict.reason);
            }
        }
        assert!(catalog_sql(Engine::Postgres, &[]).is_none());
    }
}
