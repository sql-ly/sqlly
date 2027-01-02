//! The statements a run sends to the target. Values are always bound.

use sqlly_core::DatabaseType;

use super::resolve::{Carry, Resolved};
use super::values::{expr, key_expr};
use crate::datacompare::proof::types::{Dialect, TypeClass};
use crate::transfer::plan::{placeholder, rows_per_statement};

pub(super) fn target_table(table: &Resolved, dialect: Dialect) -> String {
    dialect.table(&table.table.target.schema, &table.table.target.table)
}

fn bound(db: DatabaseType, dialect: Dialect, carry: &Carry, n: usize) -> String {
    let bind = placeholder(db, n);
    expr(dialect, &carry.target.ty, carry.cast.as_deref(), &bind)
}

pub(super) fn insert_sql(
    db: DatabaseType,
    dialect: Dialect,
    table: &Resolved,
    rows: usize,
) -> String {
    let name = target_table(table, dialect);
    let columns: Vec<String> = table
        .carries
        .iter()
        .map(|c| dialect.quote(&c.target.name))
        .collect();
    let mut n = 0;
    let rows: Vec<String> = (0..rows)
        .map(|_| {
            let values: Vec<String> = table
                .carries
                .iter()
                .map(|carry| {
                    n += 1;
                    bound(db, dialect, carry, n)
                })
                .collect();
            values.join(", ")
        })
        .collect();
    let columns = columns.join(", ");
    if dialect == Dialect::Oracle && rows.len() > 1 {
        let selects: Vec<String> = rows
            .iter()
            .map(|row| format!("SELECT {row} FROM DUAL"))
            .collect();
        return format!(
            "INSERT INTO {name} ({columns}) {}",
            selects.join(" UNION ALL ")
        );
    }
    let own_numbers = if dialect == Dialect::Postgres && table.has_numbered {
        " OVERRIDING SYSTEM VALUE"
    } else {
        ""
    };
    let insert = format!(
        "INSERT INTO {name} ({columns}){own_numbers} VALUES ({})",
        rows.join("), (")
    );
    if dialect == Dialect::SqlServer && table.has_numbered {
        // In one batch: the setting ends with the call that made it.
        format!("SET IDENTITY_INSERT {name} ON; {insert}; SET IDENTITY_INSERT {name} OFF")
    } else {
        insert
    }
}

pub(super) fn where_key(
    db: DatabaseType,
    dialect: Dialect,
    table: &Resolved,
    from: usize,
) -> String {
    let parts: Vec<String> = table
        .key
        .iter()
        .enumerate()
        .map(|(i, at)| {
            let carry = &table.carries[*at];
            let bind = placeholder(db, from + i);
            format!(
                "{} = {}",
                dialect.quote(&carry.target.name),
                key_expr(dialect, &carry.target.ty, carry.cast.as_deref(), &bind)
            )
        })
        .collect();
    parts.join(" AND ")
}

/// `UPDATE` of the given carries by key.
pub(super) fn update_sql(
    db: DatabaseType,
    dialect: Dialect,
    table: &Resolved,
    set: &[usize],
) -> String {
    let values: Vec<String> = set
        .iter()
        .enumerate()
        .map(|(i, at)| {
            let carry = &table.carries[*at];
            format!(
                "{} = {}",
                dialect.quote(&carry.target.name),
                bound(db, dialect, carry, i + 1)
            )
        })
        .collect();
    format!(
        "UPDATE {} SET {} WHERE {}",
        target_table(table, dialect),
        values.join(", "),
        where_key(db, dialect, table, set.len() + 1)
    )
}

pub(super) fn delete_sql(db: DatabaseType, dialect: Dialect, table: &Resolved) -> String {
    let name = target_table(table, dialect);
    // A row that another still points at stays, the count is short by one and
    // the run stops: a cascade would take rows nobody was asked about.
    let free: String = table
        .reached
        .iter()
        .map(|reached| {
            let on: Vec<String> = reached
                .columns
                .iter()
                .map(|(child, own)| {
                    format!(
                        "sync_child.{} = {name}.{}",
                        dialect.quote(child),
                        dialect.quote(own)
                    )
                })
                .collect();
            format!(
                " AND NOT EXISTS (SELECT 1 FROM {} sync_child WHERE {})",
                dialect.table(&reached.child.schema, &reached.child.table),
                on.join(" AND ")
            )
        })
        .collect();
    format!(
        "DELETE FROM {name} WHERE {}{free}",
        where_key(db, dialect, table, 1)
    )
}

/// Empties the table `name`. A SQL Server connection gives no row count for a
/// statement without parameters, so there it checks for the `counted` rows
/// itself and removes nothing when the table holds another number.
pub(super) fn empty_sql(dialect: Dialect, name: &str, counted: u64) -> String {
    let delete = format!("DELETE FROM {name}");
    if dialect != Dialect::SqlServer {
        return delete;
    }
    format!(
        "IF (SELECT COUNT_BIG(*) FROM {name} WITH (TABLOCKX, HOLDLOCK)) <> {counted} THROW 50000, 'The target does not have the rows that were counted. Preview it again.', 1; {delete}"
    )
}

/// Empties the columns of circular foreign keys, so rows can go in any order.
pub(super) fn loosen_sql(dialect: Dialect, table: &Resolved) -> Option<String> {
    let set: Vec<String> = table
        .carries
        .iter()
        .filter(|c| c.deferred)
        .map(|c| format!("{} = NULL", dialect.quote(&c.target.name)))
        .collect();
    (!set.is_empty()).then(|| {
        format!(
            "UPDATE {} SET {}",
            target_table(table, dialect),
            set.join(", ")
        )
    })
}

/// Carries an update writes: not the key, and nothing the server numbers.
pub(super) fn updated(table: &Resolved) -> Vec<usize> {
    let plain = |c: &Carry| !c.is_key && !c.numbered && !c.deferred;
    (0..table.carries.len())
        .filter(|at| plain(&table.carries[*at]))
        .collect()
}

pub(super) fn deferred(table: &Resolved) -> Vec<usize> {
    (0..table.carries.len())
        .filter(|at| table.carries[*at].deferred)
        .collect()
}

pub(super) fn rows_at_once(db: DatabaseType, dialect: Dialect, table: &Resolved) -> usize {
    // Oracle: branches of a UNION must agree on types that a NULL or a long
    // text does not have.
    let alone = dialect == Dialect::Oracle
        && table.carries.iter().any(|c| {
            matches!(
                c.target.ty.class,
                TypeClass::Binary { .. }
                    | TypeClass::Json
                    | TypeClass::Xml
                    | TypeClass::Text { large: true }
                    | TypeClass::Boolean
                    | TypeClass::Other
            )
        });
    if alone {
        1
    } else {
        rows_per_statement(db, table.carries.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sql_server_checks_the_rows_it_is_about_to_remove() {
        let sql = empty_sql(Dialect::SqlServer, "[dbo].[orders]", 7);
        assert!(
            sql.starts_with("IF (SELECT COUNT_BIG(*) FROM [dbo].[orders] WITH (TABLOCKX, HOLDLOCK)) <> 7 THROW 50000,"),
            "{sql}"
        );
        assert!(sql.ends_with("; DELETE FROM [dbo].[orders]"), "{sql}");
        // The others report how many rows went.
        let sql = empty_sql(Dialect::Postgres, "\"orders\"", 7);
        assert_eq!(sql, "DELETE FROM \"orders\"");
    }
}
