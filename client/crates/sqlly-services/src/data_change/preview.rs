//! Works out, by reading only, which rows a change touches and what they
//! become. The run uses the same code inside its own transaction, with locks,
//! and compares the two.

use std::collections::HashSet;

use sqlly_core::{ConnectionKind, ConnectionProfile, DatabaseType};

use super::catalog::{self, TableShape, TriggerShape, number, shape_table_sql};
use super::dialect::{self, ColumnShape};
use super::request::{
    Cell, Change, Effect, EffectKind, EffectRow, Source, Target, Warning, address, rows_digest,
};
use super::server_hidden::{self, RowPolicy};
use super::session::{ChangeSession, Connector, ProfileConnector, begin_read_sql, rollback_sql};
use super::statement::{ChangeStatement, StatementKind, parse_change};
use super::{ChangeResult, FILE_ROWS, MAX_ROWS, refuse};
use crate::masking::same_name;

/// Most data one change may cover, before and after together held in memory.
const MAX_BYTES: u64 = 64 * 1024 * 1024;
/// Most cell text written into a request file.
const FILE_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone, Default)]
pub struct PreviewOptions {
    /// Columns whose values must not be written into the request file.
    pub hidden: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct Preview {
    pub target: Target,
    pub change: Change,
    /// What goes into the request.
    pub effect: Effect,
    /// Every row, for the person who ran the preview.
    pub rows: Vec<EffectRow>,
    pub columns: Vec<ColumnShape>,
}

/// One statement of a run and how many rows it must change.
pub(super) struct Step {
    pub sql: String,
    pub expected: u64,
}

/// A change worked out against the database as it is now.
pub(super) struct Plan {
    pub kind: EffectKind,
    pub shape: TableShape,
    /// The captured columns; every row's cells line up with these.
    pub columns: Vec<ColumnShape>,
    pub changed: Vec<String>,
    /// Changed columns whose new value is known in advance.
    pub pinned: Vec<String>,
    pub rows: Vec<EffectRow>,
    pub warnings: Vec<Warning>,
    pub steps: Vec<Step>,
    /// Session statements around the steps.
    pub before: Option<String>,
    pub after: Option<String>,
    /// Where the new values come from, when that is known.
    pub sources: Option<Vec<Source>>,
    /// The WHERE clause may match other rows the second time it is read.
    pub filter_decided_at_run: bool,
}

/// What a change does to a table, for finding the triggers it fires.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Event {
    Insert,
    Update,
    Delete,
}

/// The triggers that `event` fires. One that replaces the statement, commits
/// or cannot be read is refused.
pub(super) fn trigger_warnings(
    triggers: &[TriggerShape],
    event: Event,
) -> ChangeResult<Vec<Warning>> {
    let mut warnings = Vec::new();
    for trigger in triggers {
        let fires = match event {
            Event::Insert => trigger.on_insert,
            Event::Update => trigger.on_update,
            Event::Delete => trigger.on_delete,
        };
        if !fires {
            continue;
        }
        if trigger.instead {
            return Err(refuse(
                "services.data_change.errors.instead_trigger",
                format!(
                    "The trigger {} replaces this statement with its own work, so SQLLY cannot tell what would change",
                    trigger.name
                ),
            )
            .with_arg("name", trigger.name.clone()));
        }
        match trigger.commits {
            Some(false) => {}
            // It would keep the change before SQLLY has checked it.
            Some(true) => {
                return Err(super::statement::unsupported(&format!(
                    "COMMIT (trigger {})",
                    trigger.name
                )));
            }
            None => {
                return Err(refuse(
                    "services.data_change.errors.trigger_unreadable",
                    format!(
                        "SQLLY may not read the trigger {}, so it cannot check that a rollback would hold. Use a login with VIEW DEFINITION on the table",
                        trigger.name
                    ),
                )
                .with_arg("name", trigger.name.clone()));
            }
        }
        warnings.push(Warning::Trigger {
            name: trigger.name.clone(),
        });
    }
    Ok(warnings)
}

/// What foreign keys do because of a change, to any depth, and the triggers
/// that fires on the way. `changed` are the columns an update sets.
pub(super) async fn cascade_warnings(
    session: &mut dyn ChangeSession,
    shape: &TableShape,
    event: Event,
    changed: &[String],
    filter: Option<(&str, &str)>,
) -> ChangeResult<Vec<Warning>> {
    let db = session.database_type();
    let mut warnings = Vec::new();
    // A generated column can change with the ones it is made from.
    let mut touched = changed.to_vec();
    if event == Event::Update {
        let generated = shape.columns.iter().filter(|c| c.computed);
        touched.extend(generated.map(|c| c.name.clone()));
    }
    for reached in catalog::reached(session, shape, event, &touched).await? {
        let cascade = &reached.cascade;
        let triggers = catalog::triggers_behind(session, cascade).await?;
        let fired = trigger_warnings(&triggers, reached.event)?;
        let rows = match (
            filter,
            cascade.child_columns.as_slice(),
            cascade.columns.as_slice(),
        ) {
            (Some((from, filter)), [child], [parent]) if reached.direct => {
                let sql = format!(
                    "SELECT COUNT(*) FROM {} WHERE {} IN (SELECT {} FROM {from} WHERE ({filter}))",
                    cascade.child_sql,
                    db.quote_identifier(child),
                    db.quote_identifier(parent),
                );
                server_hidden::child_rows(session, &cascade.child, child, &sql).await?
            }
            _ => None,
        };
        warnings.push(Warning::Cascade {
            table: cascade.child_sql.clone(),
            action: reached.action.clone(),
            rows,
        });
        warnings.extend(fired);
    }
    let could_be_hidden = shape.hidden_foreign_keys.as_ref().is_some_and(|columns| {
        event == Event::Delete || columns.iter().any(|c| touched.contains(c))
    });
    if could_be_hidden {
        warnings.push(Warning::HiddenForeignKeys);
    }
    Ok(warnings)
}

/// Whether the reviewed values say this row ends up different.
pub(super) fn would_change(db: DatabaseType, plan: &Plan, row: &EffectRow) -> bool {
    differs(db, &plan.columns, &plan.changed, row)
}

fn differs(db: DatabaseType, columns: &[ColumnShape], changed: &[String], row: &EffectRow) -> bool {
    let (Some(before), Some(after)) = (&row.before, &row.after) else {
        return true;
    };
    columns.iter().enumerate().any(|(i, column)| {
        changed.contains(&column.name) && !dialect::stored_as(db, column, &before[i], &after[i])
    })
}

/// Reads one projected row, whose cells belong to `columns` in turn.
fn read_cells<'a>(
    db: DatabaseType,
    columns: impl Iterator<Item = &'a ColumnShape>,
    row: &[sqlly_core::CellValue],
) -> ChangeResult<Vec<Cell>> {
    columns
        .enumerate()
        .map(|(i, column)| {
            dialect::captured(db, row.get(i)).map_err(|()| text_not_exact(&column.name))
        })
        .collect()
}

fn text_not_exact(column: &str) -> super::ChangeError {
    refuse(
        "services.data_change.errors.text_not_exact",
        format!(
            "{column} holds text that does not survive being read and written back, so SQLLY could not restore it exactly"
        ),
    )
    .with_arg("column", column)
}

/// Every reviewed row must be found again by its key. The check after the
/// statement, the undo and the look after a lost connection all depend on it:
/// a key that is spelled wrongly would look like a deleted row.
async fn check_lookup(
    session: &mut dyn ChangeSession,
    shape: &TableShape,
    rows: &[EffectRow],
) -> ChangeResult<()> {
    let keys: Vec<Vec<Cell>> = rows.iter().map(|r| r.key.clone()).collect();
    let found = read_by_key(session, shape, &[], &keys, false).await?.len();
    if found == rows.len() {
        Ok(())
    } else {
        Err(key_lookup(rows.len() - found.min(rows.len())))
    }
}

pub(super) fn key_lookup(missing: usize) -> super::ChangeError {
    refuse(
        "services.data_change.errors.key_lookup",
        format!(
            "SQLLY could not find {missing} of the matching rows again by their key, so it could not check the result or undo it"
        ),
    )
    .with_arg("row_count", missing.to_string())
}

/// What this login or its session settings change about the outcome.
pub(super) fn session_warnings(shape: &TableShape) -> Vec<Warning> {
    // Rows out of sight are neither counted nor changed.
    let policy = match shape.row_policy {
        RowPolicy::None => None,
        RowPolicy::Active => Some(Warning::RowPolicy),
        RowPolicy::Unknown => Some(Warning::HiddenRowPolicies),
    };
    let checks = shape
        .key_checks_were_off
        .then_some(Warning::KeyChecksWereOff);
    let replica = shape.replica_role.then_some(Warning::ReplicaRole);
    policy.into_iter().chain(checks).chain(replica).collect()
}

/// Columns the database updates by itself although `changed` leaves them out.
pub(super) fn automatic_warnings(shape: &TableShape, changed: &[String]) -> Vec<Warning> {
    shape
        .auto_updated
        .iter()
        .filter(|name| !changed.contains(name))
        .map(|column| Warning::Automatic {
            column: column.clone(),
        })
        .collect()
}

impl Plan {
    /// Assigned, but to a value nobody could know in advance.
    pub fn undecided(&self, column: &str) -> bool {
        self.changed.iter().any(|c| c == column) && !self.pinned.iter().any(|c| c == column)
    }

    fn names(&self) -> Vec<String> {
        self.columns.iter().map(|c| c.name.clone()).collect()
    }

    pub fn before_digest(&self) -> String {
        rows_digest(
            &self.names(),
            self.rows.iter().map(|r| {
                (
                    r.key.as_slice(),
                    r.before.as_ref().map(|cells| cells.iter().collect()),
                )
            }),
        )
    }

    /// Covers what is decided in advance: whole rows for an insert, the
    /// pinned columns for an update, absence for a delete.
    pub fn after_digest(&self) -> String {
        let pinned: Vec<usize> = self
            .columns
            .iter()
            .enumerate()
            .filter(|(_, c)| self.kind == EffectKind::Insert || self.pinned.contains(&c.name))
            .map(|(i, _)| i)
            .collect();
        let names: Vec<String> = pinned
            .iter()
            .map(|i| self.columns[*i].name.clone())
            .collect();
        rows_digest(
            &names,
            self.rows.iter().map(|r| {
                (
                    r.key.as_slice(),
                    r.after
                        .as_ref()
                        .map(|cells| pinned.iter().map(|i| &cells[*i]).collect()),
                )
            }),
        )
    }

    pub fn effect(&self, hidden: &[String]) -> Effect {
        let mut hidden = hidden.to_vec();
        spread(&mut hidden, self.sources.as_deref().unwrap_or_default());
        let is_hidden = |name: &str| hidden.iter().any(|h| same_name(h, name));
        let hide = |cells: &[Cell], names: &[String]| -> Vec<Cell> {
            cells
                .iter()
                .zip(names)
                .map(|(cell, name)| cell.clone().filter(|_| !is_hidden(name)))
                .collect()
        };
        let names = self.names();
        let mut bytes = 0usize;
        let mut rows = Vec::new();
        for row in self.rows.iter().take(FILE_ROWS) {
            let shown = EffectRow {
                key: hide(&row.key, &self.shape.key),
                before: row.before.as_ref().map(|cells| hide(cells, &names)),
                // A guess at a value that is only decided later would mislead.
                after: row.after.as_ref().map(|cells| {
                    hide(cells, &names)
                        .into_iter()
                        .zip(&names)
                        .map(|(cell, name)| cell.filter(|_| !self.undecided(name)))
                        .collect()
                }),
            };
            bytes += row_bytes(&shown);
            if bytes > FILE_BYTES {
                break;
            }
            rows.push(shown);
        }
        Effect {
            kind: self.kind,
            key_columns: self.shape.key.clone(),
            changed: self.changed.clone(),
            row_count: self.rows.len() as u64,
            before_digest: self.before_digest(),
            after_digest: self.after_digest(),
            rows,
            hidden: names
                .iter()
                .chain(&self.shape.key)
                .filter(|n| is_hidden(n))
                .cloned()
                .collect::<std::collections::BTreeSet<_>>()
                .into_iter()
                .collect(),
            warnings: self.warnings.clone(),
            columns: names,
        }
    }
}

/// A new value copied out of a hidden column would give it away.
pub(super) fn spread(hidden: &mut Vec<String>, sources: &[Source]) {
    while let Some(copy) = sources.iter().find(|source| {
        let has = |n: &String| hidden.iter().any(|h| same_name(h, n));
        !has(&source.column) && source.reads.iter().any(has)
    }) {
        hidden.push(copy.column.clone());
    }
}

fn row_bytes(row: &EffectRow) -> usize {
    [Some(&row.key), row.before.as_ref(), row.after.as_ref()]
        .into_iter()
        .flatten()
        .flatten()
        .flatten()
        .map(String::len)
        .sum()
}

/// Previews `sql` on its own connection. Nothing is written and no
/// transaction stays open.
pub async fn preview(
    profile: &ConnectionProfile,
    sql: &str,
    options: &PreviewOptions,
) -> ChangeResult<Preview> {
    super::check_connection(profile)?;
    // Refuse a bad statement before connecting.
    parse_change(profile.database_type, sql)?;
    let connector = ProfileConnector(profile.clone());
    let mut session = connector.open().await?;
    preview_on(session.as_mut(), &address(profile), sql, options).await
}

pub async fn preview_on(
    session: &mut dyn ChangeSession,
    address: &str,
    sql: &str,
    options: &PreviewOptions,
) -> ChangeResult<Preview> {
    let db = session.database_type();
    let statement = parse_change(db, sql)?;
    let (database, server_id) = catalog::identity(session).await?;
    session.batch(begin_read_sql(db)).await?;
    let plan = plan_statement(session, &statement, false).await;
    let _ = session.batch(rollback_sql(db)).await;
    let plan = plan?;
    let target = target(db, address, database, server_id, &plan.shape);
    Ok(finish(
        plan,
        target,
        Change::Statement { sql: statement.sql },
        options,
    ))
}

pub(super) fn finish(
    plan: Plan,
    target: Target,
    change: Change,
    options: &PreviewOptions,
) -> Preview {
    Preview {
        target,
        change,
        effect: plan.effect(&options.hidden),
        rows: plan.rows,
        columns: plan.columns,
    }
}

pub(super) fn target(
    db: DatabaseType,
    address: &str,
    database: String,
    server_id: Option<String>,
    shape: &TableShape,
) -> Target {
    Target {
        engine: db,
        address: address.to_string(),
        database,
        server_id,
        schema: shape.schema.clone(),
        table: shape.table.clone(),
        shape: shape.digest(),
    }
}

/// Works out a statement's effect. With `lock`, the rows stay locked until
/// the transaction ends.
pub(super) async fn plan_statement(
    session: &mut dyn ChangeSession,
    statement: &ChangeStatement,
    lock: bool,
) -> ChangeResult<Plan> {
    let db = session.database_type();
    catalog::check_functions(session, &statement.calls).await?;
    super::row_function::check(session, &statement.fields).await?;
    let shape = catalog::load(session, &statement.table_parts).await?;
    let columns: Vec<ColumnShape> = shape
        .columns
        .iter()
        .filter(|c| c.captured())
        .cloned()
        .collect();
    let update = statement.kind == StatementKind::Update;

    let event = if update { Event::Update } else { Event::Delete };
    let mut warnings = trigger_warnings(&shape.triggers, event)?;
    if shape.hidden_triggers {
        warnings.push(Warning::HiddenTriggers);
    }
    warnings.extend(session_warnings(&shape));

    // Resolve every assignment to a column that can be written and compared.
    let mut assigned: Vec<(ColumnShape, &super::statement::Assignment)> = Vec::new();
    for assignment in &statement.assignments {
        let name = &assignment.column;
        let column = shape.column(name).ok_or_else(|| {
            refuse(
                "services.data_change.errors.no_column",
                format!("{} has no column {name}", shape.table),
            )
            .with_arg("table", shape.table.clone())
            .with_arg("column", name.clone())
        })?;
        if shape.key.contains(&column.name) {
            return Err(refuse(
                "services.data_change.errors.key_changed",
                format!("{name} is part of the primary key. A change request cannot change it, because the rows could no longer be followed"),
            )
            .with_arg("column", name.clone()));
        }
        if !column.captured() || (column.identity && db.connection_kind() == ConnectionKind::Tds) {
            return Err(refuse(
                "services.data_change.errors.column_type",
                format!("SQLLY cannot change {name} safely: it is generated by the database or has a type SQLLY cannot record exactly"),
            )
            .with_arg("column", name.clone()));
        }
        if assignment.decided_at_run {
            warnings.push(Warning::DecidedAtRun {
                column: column.name.clone(),
            });
        }
        assigned.push((column.clone(), assignment));
    }
    if update {
        let changed: Vec<String> = assigned.iter().map(|(c, _)| c.name.clone()).collect();
        warnings.extend(automatic_warnings(&shape, &changed));
    }
    if statement.filter_decided_at_run {
        warnings.push(Warning::FilterDecidedAtRun);
    }
    if !update {
        catalog::check_every_column(session, &shape).await?;
        for column in &shape.columns {
            if !column.computed && !column.captured() {
                warnings.push(Warning::NotRecorded {
                    column: column.name.clone(),
                });
            }
        }
    }

    let from = from_sql(statement);
    check_size(session, &from, &columns, &statement.where_sql).await?;

    let quoted = |name: &str| db.quote_identifier(name);
    let mut select: Vec<String> = Vec::new();
    for name in &shape.key {
        let column = shape
            .column(name)
            .expect("key columns were checked on load");
        select.push(dialect::project(db, column, &quoted(name)));
    }
    select.extend(
        columns
            .iter()
            .map(|c| dialect::project(db, c, &quoted(&c.name))),
    );
    select.extend(
        assigned
            .iter()
            .map(|(c, a)| dialect::project_new_value(db, c, &a.expression)),
    );
    let sql = format!(
        "SELECT {} FROM {from}{} WHERE ({}){}",
        select.join(", "),
        if lock { lock_hint(db) } else { "" },
        statement.where_sql,
        if lock { lock_suffix(db) } else { "" },
    );
    let found = session.query(&sql, &[]).await?;
    let (keys, cells) = (shape.key.len(), columns.len());
    let read: Vec<&ColumnShape> = shape
        .key
        .iter()
        .filter_map(|name| shape.column(name))
        .chain(&columns)
        .chain(assigned.iter().map(|(column, _)| column))
        .collect();
    let mut rows = Vec::with_capacity(found.len());
    for row in &found {
        let mut key = read_cells(db, read.iter().copied(), row)?;
        let new_values = key.split_off(keys + cells);
        let before = key.split_off(keys);
        let after = update.then(|| {
            let mut after = before.clone();
            for ((column, _), value) in assigned.iter().zip(new_values) {
                if let Some(at) = columns.iter().position(|c| c.name == column.name) {
                    after[at] = value;
                }
            }
            after
        });
        rows.push(EffectRow {
            key,
            before: Some(before),
            after,
        });
    }
    check_rows(&mut rows)?;

    check_lookup(session, &shape, &rows).await?;

    let changed: Vec<String> = assigned.iter().map(|(c, _)| c.name.clone()).collect();
    let filter = Some((from.as_str(), statement.where_sql.as_str()));
    warnings.extend(cascade_warnings(session, &shape, event, &changed, filter).await?);
    if update && !statement.assignments.iter().any(|a| a.decided_at_run) {
        let still = rows
            .iter()
            .filter(|row| !differs(db, &columns, &changed, row))
            .count() as u64;
        if still > 0 {
            warnings.push(Warning::AlreadySet { rows: still });
        }
    }

    let expected = rows.len() as u64;
    Ok(Plan {
        kind: if update {
            EffectKind::Update
        } else {
            EffectKind::Delete
        },
        changed,
        sources: Some(statement.sources()),
        pinned: assigned
            .iter()
            .filter(|(_, a)| !a.decided_at_run)
            .map(|(c, _)| c.name.clone())
            .collect(),
        shape,
        columns,
        rows,
        warnings,
        steps: vec![Step {
            sql: statement.sql.clone(),
            expected,
        }],
        before: None,
        after: None,
        filter_decided_at_run: statement.filter_decided_at_run,
    })
}

fn from_sql(statement: &ChangeStatement) -> String {
    match &statement.alias_sql {
        Some(alias) => format!("{} AS {alias}", statement.table_sql),
        None => statement.table_sql.clone(),
    }
}

fn lock_hint(db: DatabaseType) -> &'static str {
    match db.connection_kind() {
        ConnectionKind::Tds => " WITH (UPDLOCK, HOLDLOCK)",
        _ => "",
    }
}

fn lock_suffix(db: DatabaseType) -> &'static str {
    match db.connection_kind() {
        ConnectionKind::PostgresWire | ConnectionKind::MySqlWire => " FOR UPDATE",
        _ => "",
    }
}

/// Sorted by key, and no key twice.
fn check_rows(rows: &mut [EffectRow]) -> ChangeResult<()> {
    rows.sort_by(|a, b| a.key.cmp(&b.key));
    if rows.windows(2).any(|pair| pair[0].key == pair[1].key) {
        return Err(refuse(
            "services.data_change.errors.key_not_unique",
            "Two matching rows have the same key, so SQLLY could not tell them apart",
        ));
    }
    Ok(())
}

/// Counts rows and bytes before anything is fetched.
async fn check_size(
    session: &mut dyn ChangeSession,
    from: &str,
    columns: &[ColumnShape],
    filter: &str,
) -> ChangeResult<()> {
    let db = session.database_type();
    let count = match db.connection_kind() {
        ConnectionKind::Tds => "COUNT_BIG(*)",
        _ => "COUNT(*)",
    };
    let bytes: Vec<String> = columns
        .iter()
        .map(|c| {
            let length = dialect::byte_length(db, c, &db.quote_identifier(&c.name));
            format!("COALESCE({length}, 0)")
        })
        .collect();
    let inexact: Vec<(&str, String)> = columns
        .iter()
        .filter_map(|c| {
            let lost = dialect::inexact(db, c, &db.quote_identifier(&c.name))?;
            Some((
                c.name.as_str(),
                format!(", SUM(CASE WHEN {lost} THEN 1 ELSE 0 END)"),
            ))
        })
        .collect();
    let lost: String = inexact.iter().map(|(_, sql)| sql.as_str()).collect();
    let rows = session
        .query(
            &format!(
                "SELECT {count}, SUM({}){lost} FROM {from} WHERE ({filter})",
                if bytes.is_empty() {
                    "0".into()
                } else {
                    bytes.join(" + ")
                }
            ),
            &[],
        )
        .await?;
    let first = rows.first();
    let count = number(first.and_then(|r| r.first())).ok_or_else(|| {
        refuse(
            "services.data_change.errors.no_count",
            "The database did not say how many rows match",
        )
    })?;
    if count > MAX_ROWS as u64 {
        return Err(refuse(
            "services.data_change.errors.too_many_rows",
            format!("{count} rows match. A change request covers at most {MAX_ROWS}; split it into smaller ones"),
        )
        .with_arg("row_count", count.to_string())
        .with_arg("limit", MAX_ROWS.to_string()));
    }
    if number(first.and_then(|r| r.get(1))).unwrap_or(0) > MAX_BYTES {
        return Err(refuse(
            "services.data_change.errors.too_much_data",
            "The matching rows hold more than 64 MB, too much to record for undo. Split the change into smaller ones",
        ));
    }
    for (i, (name, _)) in inexact.iter().enumerate() {
        if number(first.and_then(|r| r.get(2 + i))).unwrap_or(0) > 0 {
            return Err(text_not_exact(name));
        }
    }
    Ok(())
}

/// Reads rows by primary key, inside the current transaction.
pub(super) async fn read_by_key(
    session: &mut dyn ChangeSession,
    shape: &TableShape,
    columns: &[ColumnShape],
    keys: &[Vec<Cell>],
    lock: bool,
) -> ChangeResult<Vec<(Vec<Cell>, Vec<Cell>)>> {
    let db = session.database_type();
    let key_columns: Vec<&ColumnShape> = shape
        .key
        .iter()
        .filter_map(|name| shape.column(name))
        .collect();
    let select: Vec<String> = key_columns
        .iter()
        .copied()
        .chain(columns)
        .map(|c| dialect::project(db, c, &db.quote_identifier(&c.name)))
        .collect();
    let mut found = Vec::with_capacity(keys.len());
    let wanted: HashSet<&Vec<Cell>> = keys.iter().collect();
    for chunk in keys.chunks(100) {
        let filter: Vec<String> = chunk
            .iter()
            .map(|key| key_filter(db, &key_columns, key))
            .collect();
        let sql = format!(
            "SELECT {} FROM {}{} WHERE {}{}",
            select.join(", "),
            shape_table_sql(db, shape),
            if lock { lock_hint(db) } else { "" },
            filter.join(" OR "),
            if lock { lock_suffix(db) } else { "" },
        );
        for row in session.query(&sql, &[]).await? {
            let all = key_columns.iter().copied().chain(columns);
            let cells = read_cells(db, all, &row)?;
            let (key, cells) = cells.split_at(key_columns.len());
            // A collation can match a key that is spelled differently.
            if wanted.contains(&key.to_vec()) {
                found.push((key.to_vec(), cells.to_vec()));
            }
        }
    }
    Ok(found)
}

/// `(k1 = … AND k2 = …)`. SQLite allows NULL in some primary keys.
pub(super) fn key_filter(db: DatabaseType, columns: &[&ColumnShape], key: &[Cell]) -> String {
    let parts: Vec<String> = columns
        .iter()
        .zip(key)
        .map(|(column, cell)| {
            let name = db.quote_identifier(&column.name);
            let null = cell.is_none()
                || (column.class == dialect::ValueClass::Dynamic
                    && cell.as_deref() == Some("NULL"));
            if null {
                format!("{name} IS NULL")
            } else {
                format!("{name} = {}", dialect::literal(db, column, cell))
            }
        })
        .collect();
    format!("({})", parts.join(" AND "))
}
