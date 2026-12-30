//! Transfer runner: stream rows from the source query port into the sink.

use std::collections::HashMap;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use sqlly_core::{CellValue, ConnectionProfile, SqlParam};

use crate::query::{QueryEvent, STOPPED_EARLY};
use crate::services::Services;
use crate::transfer::place::{
    Emptying, emptying, maybe_same_table, real_engine, refuse_own_source, takes_rows_back,
};
use crate::transfer::plan::{
    Rollback, TransferMode, TransferPlan, TransferTable, apply_casing, column_type, insert_sql,
    insert_target, no_rollback, ordered_tables, qualified_target, rollback_of, select_sql,
    statements_for, target_schema, truncate_not_undone,
};
use crate::transfer::sink::{InsertError, InsertTarget, TransferSink};
use crate::transfer::times::{Times, Unreadable};
use sqlly_lang::sqlmodel::ConnectionKind;

#[derive(Debug, Clone)]
pub enum TransferProgress {
    TableStarted {
        table: String,
        index: usize,
        total: usize,
    },
    Rows {
        table: String,
        copied: u64,
    },
    TableFinished {
        table: String,
        copied: u64,
    },
    Warning(sqlly_core::DisplayMessage),
    Finished(TransferOutcome),
}

#[derive(Debug, Clone, Default)]
pub struct TransferOutcome {
    pub tables: Vec<(String, u64)>,
    pub warnings: Vec<sqlly_core::DisplayMessage>,
    pub error: Option<sqlly_core::DisplayMessage>,
    pub cancelled: bool,
}

#[derive(Clone, Default)]
pub struct TransferCancel(Arc<AtomicBool>);

impl TransferCancel {
    pub fn request(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    pub fn is_requested(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }

    /// The flag itself, so that a task list can stop the transfer with it.
    pub fn flag(&self) -> Arc<AtomicBool> {
        self.0.clone()
    }
}

pub(super) fn table_label(table: &crate::transfer::plan::TransferTable) -> String {
    match &table.schema {
        Some(schema) if !schema.is_empty() => format!("{schema}.{}", table.name),
        _ => table.name.clone(),
    }
}

fn transfer_error(table: &str, error: impl std::fmt::Display) -> sqlly_core::DisplayMessage {
    sqlly_core::DisplayMessage::new(
        "services.transfer.errors.table_failed",
        format!("{table}: {error}"),
    )
    .with_arg("table_name", table)
    .with_arg("detail", error.to_string())
}

/// The table that is being copied, for when it is not finished.
struct Unfinished<'a> {
    table: &'a str,
    rollback: Rollback,
    /// The transfer has made the table.
    created: bool,
    /// An insert was sent. One that failed can have written some of its rows.
    sent: bool,
    copied: u64,
}

impl Unfinished<'_> {
    /// Takes back what can be taken back, and says what may be left.
    async fn undo(&self, sink: &mut dyn TransferSink, outcome: &mut TransferOutcome) {
        let table = self.table;
        let undone = sink.rollback().await;
        if let Err(error) = &undone {
            outcome.warnings.push(
                sqlly_core::DisplayMessage::new(
                    "services.transfer.warnings.rollback_unknown",
                    format!(
                        "{table}: SQLly could not confirm that its changes to this table were undone. Look at the target before you run the transfer again. {error}"
                    ),
                )
                .with_arg("table_name", table)
                .with_arg("detail", error.to_string()),
            );
        }
        let copied = self.copied;
        let warning = match self.rollback {
            Rollback::Nothing if copied > 0 => sqlly_core::DisplayMessage::new(
                "services.transfer.warnings.rows_left",
                format!(
                    "{table}: rows were already written (at least {copied}) and can still be in the target. Look at it before you run the transfer again."
                ),
            )
            .with_arg("table_name", table)
            .with_arg("row_count", copied.to_string()),
            Rollback::Nothing if self.sent => sqlly_core::DisplayMessage::new(
                "services.transfer.warnings.rows_maybe_left",
                format!(
                    "{table}: some rows may already have been written and can still be in the target. Look at it before you run the transfer again."
                ),
            )
            .with_arg("table_name", table),
            Rollback::Nothing if self.created => sqlly_core::DisplayMessage::new(
                "services.transfer.warnings.new_table_maybe_left",
                format!("{table}: the new table may stay in the target."),
            )
            .with_arg("table_name", table),
            Rollback::NewRows if self.created && undone.is_ok() => {
                sqlly_core::DisplayMessage::new(
                    "services.transfer.warnings.empty_table_left",
                    format!("{table}: the new table stays in the target, without rows."),
                )
                .with_arg("table_name", table)
            }
            _ => return,
        };
        outcome.warnings.push(warning);
    }

    /// As [`Self::undo`], because of Stop.
    async fn stop(&self, sink: &mut dyn TransferSink, outcome: &mut TransferOutcome) {
        self.undo(sink, outcome).await;
        outcome.cancelled = true;
    }
}

/// The TRUNCATE for a MySQL table whose DELETE could reach further than the
/// table.
async fn choose_emptying(
    sink: &mut dyn TransferSink,
    plan: &TransferPlan,
    table: &TransferTable,
) -> Result<Option<String>, sqlly_core::DisplayMessage> {
    let label = table_label(table);
    let schema = target_schema(plan, table);
    let name = apply_casing(&table.name, plan.casing);
    let way = emptying(sink, schema.as_deref(), &name).await;
    match way.map_err(|error| transfer_error(&label, error))? {
        Emptying::Delete => Ok(None),
        Emptying::Truncate => Ok(Some(format!(
            "TRUNCATE TABLE {}",
            qualified_target(plan, table)
        ))),
        Emptying::Changes(child) => Err(sqlly_core::DisplayMessage::new(
            "services.transfer.errors.delete_changes_child",
            format!(
                "{label}: emptying the target table would also delete or change rows in {child}, because a foreign key there follows it. Nothing was changed. Use the upsert mode, or change the foreign key first."
            ),
        )
        .with_arg("table_name", label)
        .with_arg("child_table", child)),
    }
}

/// A moment has to be written in UTC, and a plain time in the zone of the
/// session. One session can't do both for `TIMESTAMP` columns.
async fn refuse_mixed_timestamps(
    sink: &mut dyn TransferSink,
    plan: &TransferPlan,
    table: &TransferTable,
) -> Result<(), sqlly_core::DisplayMessage> {
    let times = Times::new(plan, table);
    if !times.stored_as_utc() || times.local().next().is_none() {
        return Ok(());
    }
    let label = table_label(table);
    let literal = |text: &str| plan.target.string_literal(text);
    let schema = target_schema(plan, table).map_or("DATABASE()".into(), |name| literal(&name));
    let name = literal(&apply_casing(&table.name, plan.casing));
    let sql = format!(
        "SELECT COLUMN_NAME FROM information_schema.COLUMNS \
         WHERE TABLE_SCHEMA = {schema} AND TABLE_NAME = {name} AND DATA_TYPE = 'timestamp'"
    );
    let rows = sink.query(&sql).await;
    let rows = rows.map_err(|error| transfer_error(&label, error))?;
    let zoned = |name: &String| {
        rows.iter().any(|row| match row.first() {
            Some(CellValue::String(found)) => found.eq_ignore_ascii_case(name),
            _ => false,
        })
    };
    let columns = insert_target(plan, table).columns;
    let mut local = times.local().filter_map(|at| columns.get(at));
    let Some(column) = local.find(|name| zoned(name)) else {
        return Ok(());
    };
    Err(sqlly_core::DisplayMessage::new(
        "services.transfer.errors.mixed_timestamps",
        format!(
            "{label}, column {column}: the target column is a TIMESTAMP, and the source column has no time zone. Next to a column with a time zone, its times would be shifted. Nothing was changed. Make the target column a DATETIME, or transfer into a new table."
        ),
    )
    .with_arg("table_name", label)
    .with_arg("column_name", column.clone()))
}

fn insert_error(table: &str, error: InsertError) -> sqlly_core::DisplayMessage {
    match error {
        InsertError::WouldChange {
            column,
            value,
            data_type,
        } => sqlly_core::DisplayMessage::new(
            "services.transfer.errors.value_would_change",
            format!(
                "{table}, column {column}: {value} cannot be stored as {data_type} without changing it"
            ),
        )
        .with_arg("table_name", table)
        .with_arg("column_name", column)
        .with_arg("value", value)
        .with_arg("data_type", data_type),
        InsertError::Column { column, error } => sqlly_core::DisplayMessage::new(
            "services.transfer.errors.column_failed",
            format!("{table}, column {column}: {error}"),
        )
        .with_arg("table_name", table)
        .with_arg("column_name", column)
        .with_arg("detail", error.to_string()),
        InsertError::Failed(error) => transfer_error(table, error),
    }
}

const UTC_SESSION: &str =
    "SET @sqlly_time_zone = @@SESSION.time_zone, SESSION time_zone = '+00:00'";
const OWN_SESSION_ZONE: &str = "SET SESSION time_zone = @sqlly_time_zone";

/// Rows on their way into one table.
struct Batch<'a> {
    plan: &'a TransferPlan,
    table: &'a TransferTable,
    label: &'a str,
    target: &'a InsertTarget,
    times: &'a Times,
}

impl Batch<'_> {
    async fn insert(
        &self,
        sink: &mut dyn TransferSink,
        rows: &[Vec<CellValue>],
        warnings: &mut Vec<sqlly_core::DisplayMessage>,
        non_finite_warned: &mut bool,
        sent: &mut bool,
    ) -> Result<(), sqlly_core::DisplayMessage> {
        let mut params = Vec::with_capacity(rows.len() * self.table.columns.len());
        let mut rounded = std::collections::BTreeSet::new();
        for row in rows {
            for (at, value) in row.iter().enumerate() {
                let column = || self.table.columns.get(at);
                // SQL Server gives the rows of a statement one type, and a
                // whole number would make that `bigint` for all of them.
                if let CellValue::I64(number) = value
                    && self.plan.target.connection_kind() == ConnectionKind::Tds
                    && self.times.is_decimal(at)
                {
                    params.push(SqlParam::String(number.to_string()));
                    continue;
                }
                match self.times.convert(at, value) {
                    Ok(None) => params.push(cell_to_param(value, warnings, non_finite_warned)),
                    Ok(Some((text, was_rounded))) => {
                        if was_rounded {
                            rounded.extend(self.target.columns.get(at).cloned());
                        }
                        params.push(SqlParam::String(text));
                    }
                    Err(Unreadable) => {
                        let error = InsertError::WouldChange {
                            column: self.target.columns.get(at).cloned().unwrap_or_default(),
                            value: match value {
                                CellValue::String(text) => text.clone(),
                                _ => String::new(),
                            },
                            data_type: column()
                                .map(|c| column_type(self.plan, c).target_ddl)
                                .unwrap_or_default(),
                        };
                        return Err(insert_error(self.label, error));
                    }
                }
            }
        }
        let sql = insert_sql(self.plan, self.table, rows.len());
        *sent = true;
        let done = sink.insert(&sql, &params, self.target).await;
        rounded.extend(
            done.map_err(|error| insert_error(self.label, error))?
                .rounded,
        );
        for column in rounded {
            let table = self.label;
            let warning = sqlly_core::DisplayMessage::new(
                "services.transfer.warnings.time_rounded",
                format!(
                    "{table}.{column}: times were rounded to microseconds, the finest the target stores"
                ),
            )
            .with_arg("table_name", table)
            .with_arg("column_name", column);
            if !warnings.contains(&warning) {
                warnings.push(warning);
            }
        }
        Ok(())
    }
}

fn cell_to_param(
    value: &CellValue,
    warnings: &mut Vec<sqlly_core::DisplayMessage>,
    warned: &mut bool,
) -> SqlParam {
    match value {
        CellValue::F64(v) if !v.is_finite() => {
            if !*warned {
                warnings.push(sqlly_core::DisplayMessage::new(
                    "services.transfer.warnings.non_finite_null",
                    "non-finite floating-point values were sent as NULL",
                ));
                *warned = true;
            }
            SqlParam::Null
        }
        other => SqlParam::from(other),
    }
}

pub async fn run_transfer(
    source: &Services,
    source_profile: &ConnectionProfile,
    sink: &mut dyn TransferSink,
    plan: &TransferPlan,
    progress: tokio::sync::mpsc::Sender<TransferProgress>,
    cancel: TransferCancel,
) -> TransferOutcome {
    let mut outcome = TransferOutcome::default();
    let (tables, order_warnings) = ordered_tables(plan);
    outcome.warnings.extend(order_warnings);
    let total = tables.len();

    // Everything that can be refused is, before the first table is written.
    let mysql = plan.target.connection_kind() == ConnectionKind::MySqlWire;
    let checked = async {
        let in_step = refuse_own_source(source, source_profile, sink, plan).await?;
        let mut truncates = HashMap::new();
        if mysql && plan.mode != TransferMode::CreateTable {
            for table in &tables {
                refuse_mixed_timestamps(sink, plan, table).await?;
            }
        }
        if mysql && plan.mode == TransferMode::TruncateThenInsert {
            for (index, table) in tables.iter().enumerate() {
                if let Some(found) = choose_emptying(sink, plan, table).await? {
                    // On a replica the source would lose its rows at once.
                    if in_step.contains(table) {
                        return Err(maybe_same_table(table));
                    }
                    truncates.insert(index, found);
                }
            }
        }
        Ok(truncates)
    };
    let mut truncates = match checked.await {
        Ok(found) => found,
        Err(reason) => {
            outcome.error = Some(reason);
            let _ = progress
                .send(TransferProgress::Finished(outcome.clone()))
                .await;
            return outcome;
        }
    };
    for index in 0..total {
        let Some(table) = tables.get(index).filter(|_| truncates.contains_key(&index)) else {
            continue;
        };
        let label = table_label(table);
        let warning = truncate_not_undone(&label);
        outcome.warnings.push(warning.clone());
        let _ = progress.send(TransferProgress::Warning(warning)).await;
    }

    let engine = real_engine(sink, plan).await;
    for (index, table) in tables.into_iter().enumerate() {
        if cancel.is_requested() {
            outcome.cancelled = true;
            break;
        }
        let label = table_label(table);
        let _ = progress
            .send(TransferProgress::TableStarted {
                table: label.clone(),
                index,
                total,
            })
            .await;

        let mut stmts = match statements_for(plan, table) {
            Ok(stmts) => stmts,
            Err(message) => {
                outcome.warnings.push(message.clone());
                let _ = progress.send(TransferProgress::Warning(message)).await;
                continue;
            }
        };
        outcome.warnings.extend(stmts.warnings.clone());
        let truncate = truncates.remove(&index);
        if mysql && plan.mode == TransferMode::TruncateThenInsert {
            if let Some(truncate) = truncate {
                stmts.pre = vec![truncate];
            }
            // The server only looks for foreign keys while this is on, and
            // startup SQL may have turned it off.
            stmts.pre.splice(
                0..0,
                [
                    "SET @sqlly_foreign_keys = @@SESSION.foreign_key_checks".into(),
                    "SET SESSION foreign_key_checks = 1".into(),
                ],
            );
            let restore = "SET SESSION foreign_key_checks = @sqlly_foreign_keys";
            stmts.pre.push(restore.into());
        }
        let rollback = rollback_of(engine, plan.mode, &stmts.pre);
        // The server turned out to be another one than its connection says.
        if engine != plan.target && rollback == Rollback::Nothing {
            let truncates = plan.mode == TransferMode::TruncateThenInsert;
            let emptied = truncates.then(|| truncate_not_undone(&label));
            for warning in emptied.into_iter().chain([no_rollback(&label)]) {
                outcome.warnings.push(warning.clone());
                let _ = progress.send(TransferProgress::Warning(warning)).await;
            }
        }
        let mut current = Unfinished {
            table: &label,
            rollback,
            created: false,
            sent: false,
            copied: 0,
        };

        if let Err(err) = sink.begin().await {
            outcome.error = Some(transfer_error(&label, err));
            let _ = progress
                .send(TransferProgress::Finished(outcome.clone()))
                .await;
            return outcome;
        }

        // The last moment before the old rows go.
        if cancel.is_requested() {
            current.stop(sink, &mut outcome).await;
            break;
        }
        for sql in &stmts.pre {
            if let Err(err) = sink.execute(sql, &[]).await {
                current.undo(sink, &mut outcome).await;
                outcome.error = Some(transfer_error(&label, err));
                let _ = progress
                    .send(TransferProgress::Finished(outcome.clone()))
                    .await;
                return outcome;
            }
        }

        current.created = plan.mode == TransferMode::CreateTable;

        // CREATE and TRUNCATE ended the transaction there, and the rows still
        // have to arrive together or not at all.
        if rollback == Rollback::NewRows
            && let Err(err) = sink.begin().await
        {
            outcome.error = Some(transfer_error(&label, err));
            let _ = progress
                .send(TransferProgress::Finished(outcome.clone()))
                .await;
            return outcome;
        }

        if mysql {
            let schema = target_schema(plan, table);
            let name = apply_casing(&table.name, plan.casing);
            if !takes_rows_back(sink, schema.as_deref(), &name).await {
                current.rollback = Rollback::Nothing;
                let warning = no_rollback(&label);
                outcome.warnings.push(warning.clone());
                let _ = progress.send(TransferProgress::Warning(warning)).await;
            }
        }

        let times = Times::new(plan, table);
        if times.stored_as_utc() {
            let warning = sqlly_core::DisplayMessage::new(
                "services.transfer.warnings.stored_as_utc",
                format!("{label}: times with a time zone are stored in UTC, because the target keeps no time zone"),
            )
            .with_arg("table_name", &label);
            outcome.warnings.push(warning.clone());
            let _ = progress.send(TransferProgress::Warning(warning)).await;
        }
        // An existing TIMESTAMP column reads times in the zone of the session.
        let utc_session = mysql && times.stored_as_utc();
        if utc_session && let Err(err) = sink.execute(UTC_SESSION, &[]).await {
            current.undo(sink, &mut outcome).await;
            outcome.error = Some(transfer_error(&label, err));
            let _ = progress
                .send(TransferProgress::Finished(outcome.clone()))
                .await;
            return outcome;
        }
        if utc_session {
            stmts.post.push(OWN_SESSION_ZONE.into());
        }
        let select = select_sql(plan, table);
        let target = insert_target(plan, table);
        // Full values: the target must receive every value whole, never the
        // 8 KiB preview a grid paints.
        let handle = match source
            .queries
            .execute_full_values(source_profile, None, &select, 256)
            .await
        {
            Ok(handle) => handle,
            Err(err) => {
                current.undo(sink, &mut outcome).await;
                outcome.error = Some(transfer_error(&label, err));
                let _ = progress
                    .send(TransferProgress::Finished(outcome.clone()))
                    .await;
                return outcome;
            }
        };

        let mut buffer: Vec<Vec<CellValue>> = Vec::new();
        let batch_size = stmts.rows_per_statement;
        let mut non_finite_warned = false;
        let mut events = handle.events;

        loop {
            let event = events.recv().await;
            match event.unwrap_or(QueryEvent::Cancelled) {
                QueryEvent::Rows { rows, .. } => {
                    if cancel.is_requested() {
                        let _ = source.queries.cancel(&handle.task_id).await;
                        current.stop(sink, &mut outcome).await;
                        let _ = progress
                            .send(TransferProgress::Finished(outcome.clone()))
                            .await;
                        return outcome;
                    }
                    buffer.extend(rows);
                    while buffer.len() >= batch_size {
                        if cancel.is_requested() {
                            let _ = source.queries.cancel(&handle.task_id).await;
                            current.stop(sink, &mut outcome).await;
                            let _ = progress
                                .send(TransferProgress::Finished(outcome.clone()))
                                .await;
                            return outcome;
                        }
                        let chunk: Vec<_> = buffer.drain(..batch_size).collect();
                        let batch = Batch {
                            plan,
                            table,
                            label: &label,
                            target: &target,
                            times: &times,
                        };
                        let written = batch
                            .insert(
                                sink,
                                &chunk,
                                &mut outcome.warnings,
                                &mut non_finite_warned,
                                &mut current.sent,
                            )
                            .await;
                        if let Err(err) = written {
                            current.undo(sink, &mut outcome).await;
                            outcome.error = Some(err);
                            let _ = progress
                                .send(TransferProgress::Finished(outcome.clone()))
                                .await;
                            return outcome;
                        }
                        current.copied += chunk.len() as u64;
                        let _ = progress
                            .send(TransferProgress::Rows {
                                table: label.clone(),
                                copied: current.copied,
                            })
                            .await;
                    }
                }
                QueryEvent::Error { message } => {
                    let _ = source.queries.cancel(&handle.task_id).await;
                    current.undo(sink, &mut outcome).await;
                    outcome.error = Some(transfer_error(&label, message));
                    let _ = progress
                        .send(TransferProgress::Finished(outcome.clone()))
                        .await;
                    return outcome;
                }
                QueryEvent::Completed { .. } => break,
                QueryEvent::Cancelled => {
                    if cancel.is_requested() {
                        current.stop(sink, &mut outcome).await;
                    } else {
                        current.undo(sink, &mut outcome).await;
                        outcome.error = Some(transfer_error(&label, STOPPED_EARLY));
                    }
                    let _ = progress
                        .send(TransferProgress::Finished(outcome.clone()))
                        .await;
                    return outcome;
                }
                _ => {}
            }
        }

        if !buffer.is_empty() {
            if cancel.is_requested() {
                let _ = source.queries.cancel(&handle.task_id).await;
                current.stop(sink, &mut outcome).await;
                let _ = progress
                    .send(TransferProgress::Finished(outcome.clone()))
                    .await;
                return outcome;
            }
            let batch = Batch {
                plan,
                table,
                label: &label,
                target: &target,
                times: &times,
            };
            let written = batch
                .insert(
                    sink,
                    &buffer,
                    &mut outcome.warnings,
                    &mut non_finite_warned,
                    &mut current.sent,
                )
                .await;
            if let Err(err) = written {
                current.undo(sink, &mut outcome).await;
                outcome.error = Some(err);
                let _ = progress
                    .send(TransferProgress::Finished(outcome.clone()))
                    .await;
                return outcome;
            }
            current.copied += buffer.len() as u64;
            let _ = progress
                .send(TransferProgress::Rows {
                    table: label.clone(),
                    copied: current.copied,
                })
                .await;
        }

        for sql in &stmts.post {
            if let Err(err) = sink.execute(sql, &[]).await {
                current.undo(sink, &mut outcome).await;
                outcome.error = Some(transfer_error(&label, err));
                let _ = progress
                    .send(TransferProgress::Finished(outcome.clone()))
                    .await;
                return outcome;
            }
        }

        // Stop may have come since the last row, and an empty source has none.
        // After `post`, so that the session's settings are back either way.
        // Where the old rows are gone for good, all the new ones are worth
        // more than none, and Stop counts before the next table.
        let stopped = cancel.is_requested();
        if stopped && current.rollback == Rollback::Whole {
            current.stop(sink, &mut outcome).await;
            break;
        }
        if let Err(err) = sink.commit().await {
            #[cfg(not(target_arch = "wasm32"))]
            let not_saved = crate::own_tds::is_not_saved(&err);
            #[cfg(target_arch = "wasm32")]
            let not_saved = false;
            // Otherwise the connection may have gone after the server had
            // saved them.
            outcome.error = Some(if not_saved {
                transfer_error(&label, err)
            } else {
                sqlly_core::DisplayMessage::new(
                    "services.transfer.errors.commit_unknown",
                    format!(
                        "{label}: the rows may have been saved or not, because saving them ended with an error. Look at the target table before you run the transfer again. {err}"
                    ),
                )
                .with_arg("table_name", label)
                .with_arg("detail", err.to_string())
            });
            let _ = progress
                .send(TransferProgress::Finished(outcome.clone()))
                .await;
            return outcome;
        }

        if stopped {
            outcome.warnings.push(
                sqlly_core::DisplayMessage::new(
                    "services.transfer.warnings.finished_after_stop",
                    format!(
                        "{label}: Stop came when SQLly could not be sure of putting this table back as it was, so it finished the table."
                    ),
                )
                .with_arg("table_name", &label),
            );
        }
        let copied = current.copied;
        outcome.tables.push((label.clone(), copied));
        let _ = progress
            .send(TransferProgress::TableFinished {
                table: label,
                copied,
            })
            .await;
    }

    let _ = progress
        .send(TransferProgress::Finished(outcome.clone()))
        .await;
    outcome
}
