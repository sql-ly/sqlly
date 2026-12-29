//! Puts recorded values back, as a new change request.
//!
//! All or nothing: if any row changed since the run, nothing is undone and
//! the rows are named, because overwriting someone's later work would be a
//! second accident. Only the columns the change set are restored. Work done
//! by triggers and foreign keys is not reversed.

use std::collections::HashMap;

use sqlly_core::{ConnectionKind, ConnectionProfile, DatabaseType};

use super::catalog::{self, TableShape, shape_table_sql};
use super::dialect::{self, ColumnShape};
use super::preview::{
    Event, Plan, Preview, PreviewOptions, Step, automatic_warnings, cascade_warnings, finish,
    key_filter, key_lookup, read_by_key, session_warnings, target, trigger_warnings,
};
use super::request::{Cell, Change, EffectKind, EffectRow, Warning, address};
use super::session::{ChangeSession, Connector, ProfileConnector, begin_read_sql, rollback_sql};
use super::store::RunImages;
use super::{ChangeError, ChangeResult, StatementKind, refuse};

/// Previews the undo of a run.
pub async fn undo_preview(
    profile: &ConnectionProfile,
    images: &RunImages,
    options: &PreviewOptions,
) -> ChangeResult<Preview> {
    super::check_connection(profile)?;
    let connector = ProfileConnector(profile.clone());
    let mut session = connector.open().await?;
    undo_preview_on(session.as_mut(), &address(profile), images, options).await
}

pub(crate) async fn undo_preview_on(
    session: &mut dyn ChangeSession,
    address: &str,
    images: &RunImages,
    options: &PreviewOptions,
) -> ChangeResult<Preview> {
    let db = session.database_type();
    let undoes = undone_kind(images)?;
    let (database, server_id) = catalog::identity(session).await?;
    session.batch(begin_read_sql(db)).await?;
    let plan = plan_restore(session, images, server_id.as_deref(), false).await;
    let _ = session.batch(rollback_sql(db)).await;
    let plan = plan?;
    let here = target(db, address, database, server_id, &plan.shape);
    // The shape may have changed harmlessly, and a replica may have taken over
    // at the same address: every recorded value is compared, and the request
    // says so. Any other place is refused.
    let mut then = images.target.clone();
    then.server_id = here.server_id.clone();
    then.shape = here.shape.clone();
    then.check_same(&here)?;
    let change = Change::Restore {
        of: images.request,
        run: images.run,
        undoes,
        sources: images.sources.clone(),
    };
    Ok(finish(plan, here, change, options))
}

fn undone_kind(images: &RunImages) -> ChangeResult<StatementKind> {
    match images.kind {
        EffectKind::Update => Ok(StatementKind::Update),
        EffectKind::Delete => Ok(StatementKind::Delete),
        EffectKind::Insert => Err(refuse(
            "services.data_change.errors.undo_insert",
            "Restored rows cannot be removed again with undo. Write a new DELETE request instead",
        )),
    }
}

/// `rows` are the places in the change, from 1, and the keys.
fn conflict(rows: &[(usize, String)]) -> ChangeError {
    let first = || rows.iter().take(10);
    let shown = first()
        .map(|(_, key)| key.clone())
        .collect::<Vec<_>>()
        .join("; ");
    let places = first()
        .map(|(at, _)| at.to_string())
        .collect::<Vec<_>>()
        .join(", ");
    refuse(
        "services.data_change.errors.undo_conflict",
        format!("Nothing was undone: these rows changed after the run: {shown}"),
    )
    .with_arg("rows", shown)
    .with_arg("places", places)
}

fn key_text(columns: &[&ColumnShape], key: &[Cell]) -> String {
    columns
        .iter()
        .zip(key)
        .map(|(c, cell)| format!("{} = {}", c.name, dialect::display_cell(c.class, cell)))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The recorded columns must still be there, unchanged in type.
fn check_shape(shape: &TableShape, images: &RunImages) -> ChangeResult<()> {
    let same =
        shape.key == images.key_columns && images.columns.iter().all(|c| shape.columns.contains(c));
    if same {
        Ok(())
    } else {
        Err(refuse(
            "services.data_change.errors.undo_shape",
            "The table's columns or key changed since the run, so the recorded values no longer fit",
        ))
    }
}

/// Works out the undo against the rows as they are now.
pub(super) async fn plan_restore(
    session: &mut dyn ChangeSession,
    images: &RunImages,
    server_id: Option<&str>,
    lock: bool,
) -> ChangeResult<Plan> {
    let db = session.database_type();
    undone_kind(images)?;
    let shape = catalog::load(
        session,
        &[images.target.schema.clone(), images.target.table.clone()],
    )
    .await?;
    check_shape(&shape, images)?;
    let keys: Vec<Vec<Cell>> = images.rows.iter().map(|r| r.key.clone()).collect();
    let now: HashMap<Vec<Cell>, Vec<Cell>> =
        read_by_key(session, &shape, &images.columns, &keys, lock)
            .await?
            .into_iter()
            .collect();
    let key_columns: Vec<&ColumnShape> = shape
        .key
        .iter()
        .filter_map(|name| shape.column(name))
        .collect();

    let update = images.kind == EffectKind::Update;
    let mut conflicts = Vec::new();
    let mut rows = Vec::with_capacity(images.rows.len());
    for (at, image) in images.rows.iter().enumerate() {
        let current = now.get(&image.key);
        let restored = match (update, current, &image.before, &image.after) {
            (true, Some(current), Some(before), Some(after)) => {
                let mut cells = current.clone();
                let mut fits = true;
                for (i, column) in images.columns.iter().enumerate() {
                    if images.changed.contains(&column.name) {
                        // Exact: `after` was read back from the table itself.
                        fits &= current[i] == after[i];
                        cells[i] = before[i].clone();
                    }
                }
                fits.then_some(cells)
            }
            (false, None, Some(before), _) => Some(before.clone()),
            _ => None,
        };
        match restored {
            Some(after) => rows.push(EffectRow {
                key: image.key.clone(),
                before: current.cloned(),
                after: Some(after),
            }),
            None => conflicts.push((at + 1, key_text(&key_columns, &image.key))),
        }
    }
    if !conflicts.is_empty() {
        return Err(conflict(&conflicts));
    }

    let event = if update { Event::Update } else { Event::Insert };
    let mut warnings = trigger_warnings(&shape.triggers, event)?;
    if shape.hidden_triggers {
        warnings.push(Warning::HiddenTriggers);
    }
    warnings.extend(session_warnings(&shape));
    if images.target.server_id.as_deref() != server_id {
        warnings.push(Warning::ServerChanged);
    }
    if update {
        warnings.extend(automatic_warnings(&shape, &images.changed));
        let more = cascade_warnings(session, &shape, event, &images.changed, None).await?;
        warnings.extend(more);
    } else {
        check_literals(session, &key_columns, &keys).await?;
    }
    if !update {
        warnings.extend(
            shape
                .columns
                .iter()
                .filter(|c| !c.computed && !c.captured())
                .map(|c| Warning::NotRecorded {
                    column: c.name.clone(),
                }),
        );
    }
    let changed: Vec<String> = if update {
        images.changed.clone()
    } else {
        images.columns.iter().map(|c| c.name.clone()).collect()
    };
    let steps = steps(db, &shape, images);
    let (before, after) = if update {
        (None, None)
    } else {
        around_insert(db, &shape)
    };
    Ok(Plan {
        kind: if update {
            EffectKind::Update
        } else {
            EffectKind::Insert
        },
        columns: images.columns.clone(),
        pinned: changed.clone(),
        changed,
        rows,
        warnings,
        steps,
        before,
        after,
        shape,
        sources: images.sources.clone(),
        filter_decided_at_run: false,
    })
}

/// Rows that are not there yet cannot be looked up, so the keys themselves are
/// sent and must come back as they were.
async fn check_literals(
    session: &mut dyn ChangeSession,
    columns: &[&ColumnShape],
    keys: &[Vec<Cell>],
) -> ChangeResult<()> {
    let db = session.database_type();
    let mut wrong = 0;
    for chunk in keys.chunks(100) {
        let sql: Vec<String> = chunk
            .iter()
            .flat_map(|key| columns.iter().zip(key))
            .map(|(column, cell)| {
                dialect::project(
                    db,
                    column,
                    &format!("({})", dialect::literal(db, column, cell)),
                )
            })
            .collect();
        let rows = session
            .query(&format!("SELECT {}", sql.join(", ")), &[])
            .await?;
        let row = rows.first().cloned().unwrap_or_default();
        for (i, key) in chunk.iter().enumerate() {
            let same = columns.iter().zip(key).enumerate().all(|(j, (c, cell))| {
                dialect::captured(db, row.get(i * columns.len() + j))
                    .is_ok_and(|found| dialect::equivalent(c.class, cell, &found))
            });
            wrong += usize::from(!same);
        }
    }
    if wrong == 0 {
        Ok(())
    } else {
        Err(key_lookup(wrong))
    }
}

/// SQL Server only takes explicit identity values when asked to.
fn around_insert(db: DatabaseType, shape: &TableShape) -> (Option<String>, Option<String>) {
    let identity = shape.columns.iter().any(|c| c.identity);
    if db.connection_kind() == ConnectionKind::Tds && identity {
        let table = shape_table_sql(db, shape);
        (
            Some(format!("SET IDENTITY_INSERT {table} ON")),
            Some(format!("SET IDENTITY_INSERT {table} OFF")),
        )
    } else {
        (None, None)
    }
}

/// One statement per row. The caller has locked and compared the rows.
fn steps(db: DatabaseType, shape: &TableShape, images: &RunImages) -> Vec<Step> {
    let table = shape_table_sql(db, shape);
    let key_columns: Vec<&ColumnShape> = shape
        .key
        .iter()
        .filter_map(|name| shape.column(name))
        .collect();
    let quoted = |c: &ColumnShape| db.quote_identifier(&c.name);
    let update = images.kind == EffectKind::Update;
    images
        .rows
        .iter()
        .filter_map(|row| {
            let before = row.before.as_ref()?;
            let sql = if update {
                let sets: Vec<String> = images
                    .columns
                    .iter()
                    .zip(before)
                    .filter(|(c, _)| images.changed.contains(&c.name))
                    .map(|(c, cell)| format!("{} = {}", quoted(c), dialect::literal(db, c, cell)))
                    .collect();
                format!(
                    "UPDATE {table} SET {} WHERE {}",
                    sets.join(", "),
                    key_filter(db, &key_columns, &row.key)
                )
            } else {
                let names: Vec<String> = images.columns.iter().map(quoted).collect();
                let values: Vec<String> = images
                    .columns
                    .iter()
                    .zip(before)
                    .map(|(c, cell)| dialect::literal(db, c, cell))
                    .collect();
                let overriding = if db.connection_kind() == ConnectionKind::PostgresWire
                    && shape.columns.iter().any(|c| c.identity)
                {
                    " OVERRIDING SYSTEM VALUE"
                } else {
                    ""
                };
                format!(
                    "INSERT INTO {table} ({}){overriding} VALUES ({})",
                    names.join(", "),
                    values.join(", ")
                )
            };
            Some(Step { sql, expected: 1 })
        })
        .collect()
}

/// The undo as a script to read or run elsewhere. It does not check for later
/// changes to the rows and says so; the in-app undo does.
pub fn undo_script(images: &RunImages) -> ChangeResult<String> {
    undone_kind(images)?;
    let db = images.target.engine;
    let shape = TableShape {
        schema: images.target.schema.clone(),
        table: images.target.table.clone(),
        columns: images.columns.clone(),
        key: images.key_columns.clone(),
        triggers: Vec::new(),
        cascades: Vec::new(),
        auto_updated: Vec::new(),
        hidden_triggers: false,
        hidden_foreign_keys: None,
        row_policy: Default::default(),
        key_checks_were_off: false,
        replica_role: false,
    };
    let (before, after) = if images.kind == EffectKind::Update {
        (None, None)
    } else {
        around_insert(db, &shape)
    };
    let mut lines = vec![
        "-- Puts back the values recorded before a SQLLY change request.".to_string(),
        format!(
            "-- Rows: {}. Check them before running: this script does not notice later changes.",
            images.rows.len()
        ),
        "-- It ends with ROLLBACK. Replace that with COMMIT once the result is right.".to_string(),
        format!("{};", super::session::begin_write_sql(db)),
    ];
    lines.extend(before.map(|s| s + ";"));
    lines.extend(steps(db, &shape, images).into_iter().map(|s| s.sql + ";"));
    lines.extend(after.map(|s| s + ";"));
    lines.push("ROLLBACK;".into());
    Ok(lines.join("\n") + "\n")
}
