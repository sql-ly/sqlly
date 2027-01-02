//! What a writer has to know about the target beyond its tables and keys:
//! triggers, deletes that spread, tables that cannot roll back, and columns
//! the server insists on numbering itself.

use tokio_util::sync::CancellationToken;

use crate::datacompare::proof::plan::TableName;
use crate::datacompare::proof::reader::{ReadError, Side, cell};
use crate::datacompare::proof::types::Dialect;

/// A foreign key whose delete reaches into the referencing table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Spread {
    pub child: TableName,
    pub parent: TableName,
    pub constraint: String,
}

/// PostgreSQL: the type to cast to, and whether the column is an identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PgColumn {
    pub table: TableName,
    pub column: String,
    pub cast: String,
    pub identity: bool,
}

#[derive(Debug, Clone, Default)]
pub struct Facts {
    pub triggers: Vec<(TableName, String)>,
    pub spreads: Vec<Spread>,
    pub pg_columns: Vec<PgColumn>,
    /// Tables whose engine keeps every row the moment it is written.
    pub no_rollback: Vec<TableName>,
    /// Oracle `GENERATED ALWAYS AS IDENTITY` columns.
    pub always_numbered: Vec<(TableName, String)>,
    /// `false` when the statement for it failed: unknown, not absent.
    pub triggers_read: bool,
    pub spreads_read: bool,
}

/// Schema, table, trigger.
fn triggers_sql(dialect: Dialect) -> &'static str {
    match dialect {
        Dialect::SqlServer => {
            "SELECT s.name, t.name, r.name FROM sys.triggers r JOIN sys.tables t ON t.object_id = r.parent_id JOIN sys.schemas s ON s.schema_id = t.schema_id WHERE r.is_disabled = 0"
        }
        Dialect::Postgres => {
            "SELECT n.nspname, c.relname, t.tgname FROM pg_catalog.pg_trigger t JOIN pg_catalog.pg_class c ON c.oid = t.tgrelid JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE NOT t.tgisinternal AND t.tgenabled <> 'D'"
        }
        Dialect::MySql => {
            "SELECT event_object_schema, event_object_table, trigger_name FROM information_schema.triggers"
        }
        Dialect::Oracle => {
            "SELECT table_owner, table_name, trigger_name FROM all_triggers WHERE status = 'ENABLED' AND base_object_type LIKE 'TABLE%' AND table_name IS NOT NULL"
        }
        Dialect::Sqlite => "SELECT '', tbl_name, name FROM sqlite_master WHERE type = 'trigger'",
    }
}

/// Child schema and table, parent schema and table, constraint.
fn spreads_sql(dialect: Dialect) -> &'static str {
    match dialect {
        Dialect::SqlServer => {
            "SELECT cs.name, ct.name, ps.name, pt.name, f.name FROM sys.foreign_keys f JOIN sys.tables ct ON ct.object_id = f.parent_object_id JOIN sys.schemas cs ON cs.schema_id = ct.schema_id JOIN sys.tables pt ON pt.object_id = f.referenced_object_id JOIN sys.schemas ps ON ps.schema_id = pt.schema_id WHERE f.delete_referential_action <> 0"
        }
        Dialect::Postgres => {
            "SELECT cn.nspname, c.relname, pn.nspname, p.relname, k.conname FROM pg_catalog.pg_constraint k JOIN pg_catalog.pg_class c ON c.oid = k.conrelid JOIN pg_catalog.pg_namespace cn ON cn.oid = c.relnamespace JOIN pg_catalog.pg_class p ON p.oid = k.confrelid JOIN pg_catalog.pg_namespace pn ON pn.oid = p.relnamespace WHERE k.contype = 'f' AND k.confdeltype IN ('c', 'n', 'd')"
        }
        Dialect::MySql => {
            "SELECT constraint_schema, table_name, unique_constraint_schema, referenced_table_name, constraint_name FROM information_schema.referential_constraints WHERE delete_rule IN ('CASCADE', 'SET NULL', 'SET DEFAULT')"
        }
        Dialect::Oracle => {
            "SELECT k.owner, k.table_name, r.owner, r.table_name, k.constraint_name FROM all_constraints k JOIN all_constraints r ON r.owner = k.r_owner AND r.constraint_name = k.r_constraint_name WHERE k.constraint_type = 'R' AND k.delete_rule IN ('CASCADE', 'SET NULL')"
        }
        Dialect::Sqlite => {
            "SELECT '', m.name, '', f.\"table\", 'foreign key ' || f.id FROM sqlite_master m JOIN pragma_foreign_key_list(m.name) f WHERE m.type = 'table' AND f.on_delete IN ('CASCADE', 'SET NULL', 'SET DEFAULT') AND f.seq = 0"
        }
    }
}

/// Schema, table, column, type to cast to, identity letter. A type with no
/// arguments: a cast to `varchar(5)` would cut a longer text without a word.
const PG_COLUMNS: &str = "SELECT n.nspname, c.relname, a.attname, format_type(a.atttypid, NULL), COALESCE(to_jsonb(a) ->> 'attidentity', '') FROM pg_catalog.pg_attribute a JOIN pg_catalog.pg_class c ON c.oid = a.attrelid JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE c.relkind IN ('r', 'p') AND a.attnum > 0 AND NOT a.attisdropped AND n.nspname NOT IN ('pg_catalog', 'information_schema')";

const MYSQL_NO_ROLLBACK: &str = "SELECT table_schema, table_name FROM information_schema.tables WHERE table_type = 'BASE TABLE' AND UPPER(engine) NOT IN ('INNODB', 'NDB', 'NDBCLUSTER', 'ROCKSDB', 'TOKUDB') AND table_schema NOT IN ('mysql', 'sys', 'information_schema', 'performance_schema')";

const ORACLE_ALWAYS: &str = "SELECT owner, table_name, column_name FROM all_tab_identity_cols WHERE generation_type = 'ALWAYS'";

/// MySQL and SQLite may write a table's name in another case than it has.
pub fn same_table(dialect: Dialect, a: &TableName, b: &TableName) -> bool {
    match dialect {
        Dialect::MySql | Dialect::Sqlite => {
            a.schema.eq_ignore_ascii_case(&b.schema) && a.table.eq_ignore_ascii_case(&b.table)
        }
        _ => a == b,
    }
}

fn name(row: &[sqlly_core::CellValue], at: usize) -> TableName {
    TableName {
        schema: cell(row, at).unwrap_or_default(),
        table: cell(row, at + 1).unwrap_or_default(),
    }
}

pub async fn read(
    side: &Side,
    session: &str,
    cancel: &CancellationToken,
) -> Result<Facts, ReadError> {
    let mut facts = Facts::default();
    match side.rows(session, triggers_sql(side.dialect), cancel).await {
        Ok(rows) => {
            facts.triggers_read = true;
            facts.triggers = rows
                .iter()
                .map(|row| (name(row, 0), cell(row, 2).unwrap_or_default()))
                .collect();
        }
        Err(ReadError::Cancelled) => return Err(ReadError::Cancelled),
        Err(_) => {}
    }
    match side.rows(session, spreads_sql(side.dialect), cancel).await {
        Ok(rows) => {
            facts.spreads_read = true;
            facts.spreads = rows
                .iter()
                .map(|row| Spread {
                    child: name(row, 0),
                    parent: name(row, 2),
                    constraint: cell(row, 4).unwrap_or_default(),
                })
                .collect();
        }
        Err(ReadError::Cancelled) => return Err(ReadError::Cancelled),
        Err(_) => {}
    }
    match side.dialect {
        Dialect::Postgres => {
            facts.pg_columns = side
                .rows(session, PG_COLUMNS, cancel)
                .await?
                .iter()
                .map(|row| PgColumn {
                    table: name(row, 0),
                    column: cell(row, 2).unwrap_or_default(),
                    cast: cell(row, 3).unwrap_or_default(),
                    identity: cell(row, 4).is_some_and(|letter| !letter.is_empty()),
                })
                .collect();
        }
        Dialect::MySql => {
            facts.no_rollback = side
                .rows(session, MYSQL_NO_ROLLBACK, cancel)
                .await?
                .iter()
                .map(|row| name(row, 0))
                .collect();
        }
        Dialect::Oracle => match side.rows(session, ORACLE_ALWAYS, cancel).await {
            Ok(rows) => {
                facts.always_numbered = rows
                    .iter()
                    .map(|row| (name(row, 0), cell(row, 2).unwrap_or_default()))
                    .collect();
            }
            Err(ReadError::Cancelled) => return Err(ReadError::Cancelled),
            // Oracle before 12.1 has neither the view nor such columns.
            Err(ReadError::Failed(message)) if message.contains("ORA-00942") => {}
            Err(error) => return Err(error),
        },
        Dialect::SqlServer | Dialect::Sqlite => {}
    }
    Ok(facts)
}
