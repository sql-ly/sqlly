//! Sends the rows that passed the checks, chunk by chunk.
//!
//! One chunk is one transaction. Its rows are marked unsure on disk before
//! anything is sent and loaded after the commit, so an interruption leaves a
//! written record. The chunk's own transaction also writes a receipt, which
//! answers after a crash whether an unsure chunk was kept.

use serde::Serialize;
use sqlly_core::{ConnectionKind, DatabaseType, DisplayMessage, SqlParam, StudioError};
use tokio_util::sync::CancellationToken;

use super::stage::{Progress, RowRange, RowState};
use super::target::{
    Bound, bound_columns, create_sql, has_transactions, insert_sql, limit_times, param, qualified,
    receipt_sql, supports,
};
use super::values::{Value, convert};
use super::{Cell, ImportError, Settings, Stage, StagedRow, Totals, say};
use crate::transfer::plan::rows_per_statement;
use crate::transfer::sink::TransferSink;

/// Stop after this many refused rows in a row when none was accepted: the
/// table is wrong, not the rows.
const REFUSALS_AT_START: u32 = 20;
/// The same, once some rows have been accepted.
const REFUSALS_LATER: u32 = 200;
const SHOWN_RANGES: usize = 100;

#[derive(Clone, Copy, Debug)]
pub struct LoadOptions {
    pub chunk_rows: usize,
    /// Keep a small table next to the target while loading, with one row per
    /// chunk. Without it an interrupted chunk may stay uncertain.
    pub receipts: bool,
    /// Whether the target table is there now, from a look just before.
    pub table_exists: bool,
}

#[derive(Clone, Debug)]
pub struct LoadReport {
    pub totals: Totals,
    pub created_table: bool,
    /// Rows of the file that are in the table, as runs of lines.
    pub loaded: Vec<RowRange>,
    pub loaded_runs: u64,
    /// Rows nobody can be sure about.
    pub unsure: Vec<RowRange>,
    /// Why the load ended before its last row. `None` when it did not.
    pub stopped: Option<DisplayMessage>,
    pub warnings: Vec<DisplayMessage>,
    /// The receipt table, when it is still in the database.
    pub receipt_left: Option<String>,
}

/// What is known after a load, as it stands in the staging area.
#[derive(Clone, Debug, Serialize)]
pub struct Whereabouts {
    pub loaded: Vec<RowRange>,
    pub loaded_runs: u64,
    pub unsure: Vec<RowRange>,
}

pub fn whereabouts(stage: &Stage) -> Result<Whereabouts, ImportError> {
    let (loaded, loaded_runs) = stage.ranges(RowState::Loaded, SHOWN_RANGES)?;
    let (unsure, _) = stage.ranges(RowState::Unsure, SHOWN_RANGES)?;
    Ok(Whereabouts {
        loaded,
        loaded_runs,
        unsure,
    })
}

/// Why a load cannot start yet.
pub fn blocked(stage: &Stage) -> Option<DisplayMessage> {
    if !stage.is_checked() {
        return Some(say(
            "workbench.staged_import.problem.unchecked",
            "The check was stopped before the last row. Check the rows again.",
            &[],
        ));
    }
    stage.settings().problem().or_else(|| {
        stage.questions().first().map(|question| {
            super::say_about(
                "workbench.staged_import.problem.open_question",
                "Answer this first: {question}",
                ("question", question.text.clone()),
                &[],
            )
        })
    })
}

/// How a piece of work ended.
enum Sent {
    Kept,
    /// The server said no, and nothing of it is in the table.
    Refused(String),
    /// Nothing of it is in the table, and there is no point in going on.
    Stopped(DisplayMessage),
    /// It may or may not be in the table.
    Unknown(String),
}

struct Loader<'a> {
    stage: &'a mut Stage,
    sink: &'a mut dyn TransferSink,
    db: DatabaseType,
    table: String,
    columns: Vec<Bound>,
    settings: Settings,
    progress: Progress,
    /// Kept in step with the staging area: counting it again for every chunk
    /// would take longer the more rows there are.
    totals: Totals,
    cancel: &'a CancellationToken,
}

/// Load every waiting row. What the database does is in the report. `Err`
/// means the load could not start, or the staging area itself failed; then
/// the rows that were on their way stay marked unsure.
pub async fn load(
    stage: &mut Stage,
    sink: &mut dyn TransferSink,
    options: LoadOptions,
    cancel: &CancellationToken,
    on_progress: &mut (dyn FnMut(Totals) + Send),
) -> Result<LoadReport, ImportError> {
    if let Some(problem) = blocked(stage) {
        return Err(ImportError(problem));
    }
    let db = sink.database_type();
    if !supports(db) {
        return Err(ImportError(say(
            "workbench.staged_import.error.unsupported",
            "Staged import cannot load into {database} yet.",
            &[("database", &db.display_name())],
        )));
    }
    let mut limited = stage.settings().clone();
    if limit_times(&mut limited, db) {
        stage.apply(limited, cancel)?;
    }
    let settings = stage.settings().clone();
    let progress = stage.progress()?;
    let mut loader = Loader {
        table: qualified(db, &settings.target.schema, &settings.target.table),
        columns: bound_columns(&settings, db),
        settings,
        progress,
        totals: Totals::default(),
        stage,
        sink,
        db,
        cancel,
    };
    let mut warnings = Vec::new();
    loader.prepare_session(&mut warnings).await?;
    let created_table = loader.create_table(options.table_exists).await?;
    loader.settle_unsure().await?;
    if options.receipts && has_transactions(db) {
        loader.create_receipts().await?;
    }
    loader.totals = loader.stage.totals()?;

    let chunk_rows = if has_transactions(db) {
        options.chunk_rows.clamp(1, 100_000)
    } else {
        // Without transactions a chunk must be a single statement.
        options
            .chunk_rows
            .clamp(1, rows_per_statement(db, loader.columns.len()))
    };
    let stopped = loader.run(chunk_rows, on_progress).await?;

    let totals = loader.stage.totals()?;
    if totals.unsure == 0 {
        loader.drop_receipts(&mut warnings).await?;
    }
    let receipt_left = loader.progress.receipt.clone();
    let places = whereabouts(loader.stage)?;
    Ok(LoadReport {
        totals,
        created_table,
        loaded: places.loaded,
        loaded_runs: places.loaded_runs,
        unsure: places.unsure,
        stopped,
        warnings,
        receipt_left,
    })
}

impl Loader<'_> {
    async fn prepare_session(
        &mut self,
        warnings: &mut Vec<DisplayMessage>,
    ) -> Result<(), ImportError> {
        match self.db.connection_kind() {
            ConnectionKind::MySqlWire => {
                // Without strict mode MySQL cuts long text and turns bad
                // values into zeros.
                let strict =
                    "SET SESSION sql_mode = CONCAT(@@SESSION.sql_mode, ',STRICT_ALL_TABLES')";
                if let Err(error) = self.sink.execute(strict, &[]).await {
                    warnings.push(say(
                        "workbench.staged_import.warning.not_strict",
                        "Strict mode could not be turned on, so the server may shorten values that do not fit: {detail}",
                        &[("detail", &error)],
                    ));
                }
                // A server whose default is MyISAM would make a new table that
                // keeps half of a failed chunk. Forks without the setting have
                // no such engine.
                let _ = self
                    .sink
                    .execute("SET SESSION default_storage_engine = InnoDB", &[])
                    .await;
                self.sink
                    .execute("SET SESSION time_zone = '+00:00'", &[])
                    .await
                    .map_err(server_error)?;
            }
            ConnectionKind::OracleNet => {
                self.sink
                    .execute("ALTER SESSION SET NLS_NUMERIC_CHARACTERS = '.,'", &[])
                    .await
                    .map_err(server_error)?;
            }
            _ => {}
        }
        Ok(())
    }

    /// Create the target if asked to. True when this import created it, now
    /// or before an interruption.
    async fn create_table(&mut self, exists: bool) -> Result<bool, ImportError> {
        let label = self.settings.target.label();
        if self.progress.table_created || (exists && self.progress.table_create_sent) {
            if !exists {
                return Err(ImportError(say(
                    "workbench.staged_import.error.table_gone",
                    "{table} was created by this import and is not there any more.",
                    &[("table", &label)],
                )));
            }
            self.progress.table_created = true;
            self.stage.set_progress(&self.progress)?;
            return Ok(true);
        }
        match (self.settings.target.create, exists) {
            (false, true) => return Ok(false),
            (false, false) => {
                return Err(ImportError(say(
                    "workbench.staged_import.error.no_such_table",
                    "There is no table {table}. Choose to create it, or pick another.",
                    &[("table", &label)],
                )));
            }
            (true, true) => {
                return Err(ImportError(say(
                    "workbench.staged_import.error.table_exists",
                    "{table} already exists. Load into it, or enter another name.",
                    &[("table", &label)],
                )));
            }
            (true, false) => {}
        }
        self.progress.table_create_sent = true;
        self.stage.set_progress(&self.progress)?;
        let ddl = create_sql(&self.settings, self.db);
        if let Err(error) = self.sink.execute(&ddl, &[]).await {
            // The server is still there, so its no is final.
            if self.alive().await {
                self.progress.table_create_sent = false;
                self.stage.set_progress(&self.progress)?;
            }
            return Err(ImportError(say(
                "workbench.staged_import.error.create_table",
                "{table} could not be created: {detail}",
                &[("table", &label), ("detail", &error)],
            )));
        }
        self.progress.table_created = true;
        self.stage.set_progress(&self.progress)?;
        Ok(true)
    }

    fn receipt_name(&self) -> String {
        format!("sqlly_import_{}", self.stage.id())
    }

    fn receipt_table(&self, name: &str) -> String {
        qualified(self.db, &self.settings.target.schema, name)
    }

    async fn create_receipts(&mut self) -> Result<(), ImportError> {
        if self.progress.receipt.is_some() {
            return Ok(());
        }
        let name = self.receipt_name();
        let ddl = receipt_sql(self.db, &self.settings.target.schema, &name);
        if let Err(error) = self.sink.execute(&ddl, &[]).await {
            // Left from a run that stopped right after creating it.
            let (chunk_no, rows_loaded) = self.receipt_columns();
            let probe = format!(
                "UPDATE {} SET {rows_loaded} = {rows_loaded} WHERE {chunk_no} = -1",
                self.receipt_table(&name)
            );
            if self.sink.execute(&probe, &[]).await.is_err() {
                return Err(ImportError(say(
                    "workbench.staged_import.error.receipts",
                    "The receipt table {table} could not be created: {detail}. Turn receipts off to load without it.",
                    &[("table", &name), ("detail", &error)],
                )));
            }
        }
        self.progress.receipt = Some(name);
        // Chunks sent before this have no receipt, whatever became of them.
        self.progress.receipts_after = self.progress.next_chunk;
        self.stage.set_progress(&self.progress)
    }

    async fn drop_receipts(
        &mut self,
        warnings: &mut Vec<DisplayMessage>,
    ) -> Result<(), ImportError> {
        let Some(name) = self.progress.receipt.clone() else {
            return Ok(());
        };
        let sql = format!("DROP TABLE {}", self.receipt_table(&name));
        match self.sink.execute(&sql, &[]).await {
            Ok(_) => {
                self.progress.receipt = None;
                self.stage.set_progress(&self.progress)
            }
            Err(error) => {
                warnings.push(say(
                    "workbench.staged_import.warning.receipt_left",
                    "The receipt table {table} is still in the database. You can drop it: {detail}",
                    &[("table", &name), ("detail", &error)],
                ));
                Ok(())
            }
        }
    }

    /// Ask the receipts about chunks an earlier run left open.
    async fn settle_unsure(&mut self) -> Result<(), ImportError> {
        if self.progress.receipt.is_none() {
            return Ok(());
        }
        for (chunk, _) in self.stage.unsure_chunks()? {
            if chunk <= self.progress.receipts_after {
                continue;
            }
            let kept = self.chunk_was_kept(chunk).await?;
            self.stage.settle(chunk, kept)?;
        }
        Ok(())
    }

    /// Whether the transaction of `chunk` was committed.
    ///
    /// A receipt means yes. No receipt could also mean that the old session
    /// is still at work, so an empty receipt with the same key is written:
    /// it waits for that session and fails if the session commits after all.
    async fn chunk_was_kept(&mut self, chunk: u64) -> Result<bool, ImportError> {
        if self.has_receipt(chunk).await? {
            return Ok(true);
        }
        let claim = self.receipt_insert(chunk, 0);
        let claimed = match self.sink.begin().await {
            Ok(()) => match self.sink.execute(&claim, &[]).await {
                Ok(_) => self.sink.commit().await,
                Err(error) => {
                    let _ = self.sink.rollback().await;
                    Err(error)
                }
            },
            Err(error) => Err(error),
        };
        match claimed {
            Ok(()) => Ok(false),
            Err(error) => {
                if self.has_receipt(chunk).await? {
                    Ok(true)
                } else if self.find_receipt(chunk, "<= 0").await? {
                    // Claimed by a run that stopped before it noted the answer.
                    Ok(false)
                } else {
                    Err(server_error(error))
                }
            }
        }
    }

    async fn has_receipt(&mut self, chunk: u64) -> Result<bool, ImportError> {
        self.find_receipt(chunk, "> 0").await
    }

    async fn find_receipt(&mut self, chunk: u64, rows: &str) -> Result<bool, ImportError> {
        let name = self.progress.receipt.clone().unwrap_or_default();
        let (chunk_no, rows_loaded) = self.receipt_columns();
        let probe = format!(
            "UPDATE {} SET {rows_loaded} = {rows_loaded} WHERE {chunk_no} = {chunk} AND {rows_loaded} {rows}",
            self.receipt_table(&name)
        );
        self.sink.begin().await.map_err(server_error)?;
        let found = self.sink.execute(&probe, &[]).await;
        let ended = self.sink.commit().await;
        let found = found.map_err(server_error)?;
        ended.map_err(server_error)?;
        Ok(found > 0)
    }

    fn receipt_columns(&self) -> (String, String) {
        (
            self.db.quote_identifier("chunk_no"),
            self.db.quote_identifier("rows_loaded"),
        )
    }

    fn receipt_insert(&self, chunk: u64, rows: usize) -> String {
        let name = self.progress.receipt.clone().unwrap_or_default();
        let (chunk_no, rows_loaded) = self.receipt_columns();
        format!(
            "INSERT INTO {} ({chunk_no}, {rows_loaded}) VALUES ({chunk}, {rows})",
            self.receipt_table(&name)
        )
    }

    /// Whether the server still answers on this session.
    async fn alive(&mut self) -> bool {
        if self.sink.begin().await.is_err() {
            // A transaction may still be open. Close it and ask again.
            let _ = self.sink.rollback().await;
            if self.sink.begin().await.is_err() {
                return false;
            }
        }
        self.sink.rollback().await.is_ok()
    }

    async fn run(
        &mut self,
        chunk_rows: usize,
        on_progress: &mut (dyn FnMut(Totals) + Send),
    ) -> Result<Option<DisplayMessage>, ImportError> {
        let mut accepted_any = false;
        let mut refusals = 0u32;
        loop {
            on_progress(self.totals);
            if self.cancel.is_cancelled() {
                return Ok(Some(ImportError::cancelled().0));
            }
            let batch = self.stage.next_batch(chunk_rows)?;
            if batch.is_empty() {
                return Ok(None);
            }
            // Pieces still to send, the next one last.
            let mut pieces = vec![batch];
            while let Some(piece) = pieces.pop() {
                let rows = piece.len() as u64;
                match self.send_chunk(&piece).await? {
                    Sent::Kept => {
                        self.totals.waiting -= rows;
                        self.totals.loaded += rows;
                        accepted_any = true;
                        refusals = 0;
                    }
                    Sent::Refused(message) if piece.len() == 1 => {
                        self.stage.refuse(piece[0].n, &message)?;
                        self.totals.waiting -= rows;
                        self.totals.quarantined += rows;
                        refusals += 1;
                        let limit = if accepted_any {
                            REFUSALS_LATER
                        } else {
                            REFUSALS_AT_START
                        };
                        if refusals >= limit {
                            on_progress(self.totals);
                            return Ok(Some(say(
                                "workbench.staged_import.stopped.refusals",
                                "Stopped: the database refused {count} rows one after another. The last reason: {detail}",
                                &[("count", &refusals), ("detail", &message)],
                            )));
                        }
                    }
                    // Halve it until the row at fault stands alone.
                    Sent::Refused(_) => {
                        let mut first = piece;
                        let second = first.split_off(first.len() / 2);
                        pieces.push(second);
                        pieces.push(first);
                    }
                    Sent::Stopped(why) => return Ok(Some(why)),
                    Sent::Unknown(detail) => {
                        self.totals.waiting -= rows;
                        self.totals.unsure += rows;
                        on_progress(self.totals);
                        return Ok(Some(say(
                            "workbench.staged_import.stopped.unknown",
                            "The connection was lost while {count} rows were being saved, so they are marked as not certain: {detail}",
                            &[("count", &piece.len()), ("detail", &detail)],
                        )));
                    }
                }
                if self.cancel.is_cancelled() {
                    on_progress(self.totals);
                    return Ok(Some(ImportError::cancelled().0));
                }
            }
        }
    }

    /// Send some rows as one transaction and record what became of them.
    async fn send_chunk(&mut self, rows: &[StagedRow]) -> Result<Sent, ImportError> {
        let numbers: Vec<u64> = rows.iter().map(|row| row.n).collect();
        let mut values = Vec::with_capacity(rows.len());
        for row in rows {
            values.push(self.bind_row(row)?);
        }
        let chunk = self.progress.next_chunk + 1;
        self.progress.next_chunk = chunk;
        self.stage.set_progress(&self.progress)?;
        self.stage.mark(&numbers, RowState::Unsure, chunk)?;
        let sent = self.send(chunk, values).await;
        let state = match &sent {
            Sent::Kept => RowState::Loaded,
            Sent::Refused(_) | Sent::Stopped(_) => RowState::Waiting,
            Sent::Unknown(_) => return self.look_up(chunk, sent).await,
        };
        self.stage.mark(&numbers, state, chunk)?;
        Ok(sent)
    }

    /// The commit failed. If the session still works, the receipt knows.
    async fn look_up(&mut self, chunk: u64, sent: Sent) -> Result<Sent, ImportError> {
        let Sent::Unknown(detail) = sent else {
            return Ok(sent);
        };
        if self.progress.receipt.is_none() || !self.alive().await {
            return Ok(Sent::Unknown(detail));
        }
        match self.chunk_was_kept(chunk).await {
            Ok(kept) => {
                self.stage.settle(chunk, kept)?;
                Ok(if kept {
                    Sent::Kept
                } else {
                    // A check that runs at commit, such as a deferred key.
                    Sent::Refused(detail)
                })
            }
            Err(_) => Ok(Sent::Unknown(detail)),
        }
    }

    fn bind_row(&self, row: &StagedRow) -> Result<Vec<SqlParam>, ImportError> {
        self.columns
            .iter()
            .map(|column| {
                let plan = &self.settings.columns[column.source];
                let cell = row.cells.get(column.source).unwrap_or(&Cell::Absent);
                // It passed the same check when it was staged.
                let value: Value = convert(cell, plan, &self.settings.rules)
                    .map_err(|reason| ImportError(reason.message()))?;
                Ok(param(value, &column.native, self.db))
            })
            .collect()
    }

    async fn send(&mut self, chunk: u64, values: Vec<Vec<SqlParam>>) -> Sent {
        if let Err(error) = self.sink.begin().await {
            return Sent::Stopped(connection_lost(&error));
        }
        let count = values.len();
        let per_statement = rows_per_statement(self.db, self.columns.len());
        let mut failure = None;
        let mut sql = String::new();
        let mut sql_rows = 0;
        // Never the same for two chunks, so equal rows are not taken for a
        // repeated insert.
        let token = format!("{}-{chunk}", self.stage.id());
        let mut values = values.into_iter();
        loop {
            let params: Vec<Vec<SqlParam>> = values.by_ref().take(per_statement).collect();
            if params.is_empty() {
                break;
            }
            if params.len() != sql_rows {
                sql_rows = params.len();
                sql = insert_sql(self.db, &self.table, &self.columns, sql_rows, &token);
            }
            let params: Vec<SqlParam> = params.into_iter().flatten().collect();
            match self.sink.execute(&sql, &params).await {
                Ok(kept) if counts_inserts(self.db) && kept < sql_rows as u64 => {
                    failure = Some(StudioError::QueryExecution(format!(
                        "the database reported {kept} of {sql_rows} rows as inserted; a trigger may have dropped or moved the rest"
                    )));
                    break;
                }
                Ok(_) => {}
                Err(error) => {
                    failure = Some(error);
                    break;
                }
            }
            if self.cancel.is_cancelled() && has_transactions(self.db) {
                let _ = self.sink.rollback().await;
                return Sent::Stopped(ImportError::cancelled().0);
            }
        }
        if failure.is_none() && self.progress.receipt.is_some() {
            let receipt = self.receipt_insert(chunk, count);
            failure = self.sink.execute(&receipt, &[]).await.err();
        }
        let Some(error) = failure else {
            return match self.sink.commit().await {
                Ok(()) => Sent::Kept,
                Err(error) => Sent::Unknown(error.to_string()),
            };
        };
        if !has_transactions(self.db) {
            // One statement: the server read it and said no, or it is gone.
            return if refused_before_writing(&error.to_string()) {
                Sent::Refused(error.to_string())
            } else {
                Sent::Unknown(error.to_string())
            };
        }
        // No commit was sent, so the rows are not in the table whether the
        // rollback arrives or the session is gone. Some servers have already
        // rolled back and refuse the rollback itself.
        let rolled_back = self.sink.rollback().await.is_ok();
        if rolled_back || self.alive().await {
            Sent::Refused(error.to_string())
        } else {
            Sent::Stopped(connection_lost(&error))
        }
    }
}

/// Whether the count an INSERT reports is the rows it stored. PostgreSQL and
/// SQLite triggers can drop a row without an error, and the count is the only
/// sign. SQL Server's count follows NOCOUNT and its triggers instead.
fn counts_inserts(db: DatabaseType) -> bool {
    matches!(
        db.connection_kind(),
        ConnectionKind::PostgresWire | ConnectionKind::SqliteFile | ConnectionKind::HranaHttp
    )
}

/// Whether a ClickHouse error came before the first row was written. An insert
/// that spans partitions is not atomic, so after any other error some of the
/// rows may be in the table.
fn refused_before_writing(error: &str) -> bool {
    const EARLY: [&str; 11] = [
        "SYNTAX_ERROR",
        "TYPE_MISMATCH",
        "CANNOT_PARSE_",
        "CANNOT_INSERT_NULL_IN_ORDINARY_COLUMN",
        "ARGUMENT_OUT_OF_BOUND",
        "VIOLATED_CONSTRAINT",
        "NO_SUCH_COLUMN_IN_TABLE",
        "UNKNOWN_IDENTIFIER",
        "UNKNOWN_TABLE",
        "ACCESS_DENIED",
        "READONLY",
    ];
    // The table has its rows by the time a view on it fails.
    if error.contains("while pushing to view") {
        return false;
    }
    // The name stands in brackets at the end; the text before it may quote
    // values from the file.
    let name = error.rfind("DB::Exception").and_then(|start| {
        let text = &error[start..];
        text.split('(')
            .filter_map(|part| part.split(')').next())
            .rfind(|part| {
                part.contains('_') && part.chars().all(|c| c.is_ascii_uppercase() || c == '_')
                    || *part == "READONLY"
            })
    });
    name.is_some_and(|name| EARLY.iter().any(|early| name.starts_with(early)))
}

fn server_error(error: StudioError) -> ImportError {
    ImportError::raw(error.to_string())
}

fn connection_lost(error: &StudioError) -> DisplayMessage {
    say(
        "workbench.staged_import.stopped.connection",
        "The connection was lost. No row of the last chunk is in the table: {detail}",
        &[("detail", error)],
    )
}

#[cfg(test)]
mod tests {
    use super::super::stage::tests::staged;
    use super::*;
    use async_trait::async_trait;
    use sqlly_core::StudioResult;

    /// A SQLite database in memory behind the sink trait, with faults.
    struct Fake {
        db: rusqlite::Connection,
        commits: u32,
        /// Fail this commit (from 1): after keeping the rows, or before.
        fail_commit: Option<(u32, bool)>,
        dead: bool,
    }

    impl Fake {
        fn new(setup: &str) -> Self {
            let db = rusqlite::Connection::open_in_memory().unwrap();
            db.execute_batch(setup).unwrap();
            Self {
                db,
                commits: 0,
                fail_commit: None,
                dead: false,
            }
        }

        fn run(&self, sql: &str, params: &[SqlParam]) -> StudioResult<u64> {
            if self.dead {
                return Err(StudioError::Connection("gone".into()));
            }
            let values = params.iter().map(|p| match p {
                SqlParam::I64(n) => rusqlite::types::Value::Integer(*n),
                SqlParam::F64(n) => rusqlite::types::Value::Real(*n),
                SqlParam::String(s) => rusqlite::types::Value::Text(s.clone()),
                _ => rusqlite::types::Value::Null,
            });
            self.db
                .execute(sql, rusqlite::params_from_iter(values))
                .map(|n| n as u64)
                .map_err(|e| StudioError::QueryExecution(e.to_string()))
        }

        fn ids(&self) -> Vec<i64> {
            let mut query = self.db.prepare("SELECT id FROM t ORDER BY id").unwrap();
            let ids = query.query_map([], |r| r.get(0)).unwrap();
            ids.map(Result::unwrap).collect()
        }

        fn tables(&self) -> i64 {
            self.db
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table'",
                    [],
                    |r| r.get(0),
                )
                .unwrap()
        }
    }

    // `rusqlite::Connection` is not `Sync`; the trait only asks for `Send`,
    // so no reference to it may live across an await. None does.
    #[async_trait]
    impl TransferSink for Fake {
        fn database_type(&self) -> DatabaseType {
            DatabaseType::Sqlite
        }

        async fn execute(&mut self, sql: &str, params: &[SqlParam]) -> StudioResult<u64> {
            self.run(sql, params)
        }

        async fn query(&mut self, sql: &str) -> StudioResult<Vec<Vec<sqlly_core::CellValue>>> {
            panic!("a load reads through `execute`: {sql}")
        }

        async fn begin(&mut self) -> StudioResult<()> {
            self.run("BEGIN", &[]).map(|_| ())
        }

        async fn commit(&mut self) -> StudioResult<()> {
            self.commits += 1;
            match self.fail_commit {
                Some((n, keeps)) if n == self.commits => {
                    self.run(if keeps { "COMMIT" } else { "ROLLBACK" }, &[])?;
                    self.dead = true;
                    Err(StudioError::Connection("reset by peer".into()))
                }
                _ => self.run("COMMIT", &[]).map(|_| ()),
            }
        }

        async fn rollback(&mut self) -> StudioResult<()> {
            self.run("ROLLBACK", &[]).map(|_| ())
        }
    }

    fn options(chunk_rows: usize, table_exists: bool) -> LoadOptions {
        LoadOptions {
            chunk_rows,
            receipts: true,
            table_exists,
        }
    }

    const TABLE: &str = "CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT)";

    async fn go(stage: &mut Stage, sink: &mut Fake, options: LoadOptions) -> LoadReport {
        load(
            stage,
            sink,
            options,
            &CancellationToken::new(),
            &mut |totals| assert!(totals.adds_up()),
        )
        .await
        .unwrap()
    }

    #[test]
    fn only_an_early_clickhouse_refusal_says_that_no_row_was_written() {
        let error = |name: &str| {
            format!(
                "Code: 1. DB::Exception: value 'TYPE_MISMATCH' is bad. ({name}) (version 26.3 (official build))"
            )
        };
        assert!(refused_before_writing(&error("TYPE_MISMATCH")));
        assert!(refused_before_writing(&error("CANNOT_PARSE_DATE")));
        assert!(!refused_before_writing(&error("TOO_MANY_PARTS")));
        assert!(!refused_before_writing("connection reset by peer"));
        assert!(!refused_before_writing(
            "Code: 53. DB::Exception: bad: while pushing to view d.v. (TYPE_MISMATCH) (version 26.3)"
        ));
    }

    #[tokio::test]
    async fn receipts_turned_on_later_do_not_answer_for_earlier_chunks() {
        let (_dir, mut stage) = staged(&[("1", "a"), ("2", "b"), ("3", "c")]);
        // No key, so a second copy of a row would be accepted.
        let mut sink = Fake::new("CREATE TABLE t (id INTEGER, name TEXT)");
        sink.fail_commit = Some((1, true));
        let without = LoadOptions {
            receipts: false,
            ..options(2, true)
        };
        go(&mut stage, &mut sink, without).await;
        sink.dead = false;
        for _ in 0..2 {
            let report = go(&mut stage, &mut sink, options(2, true)).await;
            assert_eq!((report.totals.loaded, report.totals.unsure), (1, 2));
            assert_eq!(sink.ids(), [1, 2, 3], "not sent a second time");
        }
        assert!(stage.needs_a_person().unwrap());
        stage.settle_by_hand(true).unwrap();
        let report = go(&mut stage, &mut sink, options(2, true)).await;
        assert_eq!(report.totals.loaded, 3);
        assert_eq!(sink.ids(), [1, 2, 3]);
        assert_eq!(sink.tables(), 1);
    }

    #[tokio::test]
    async fn a_claim_that_was_written_before_a_crash_does_not_block_the_next_load() {
        let (_dir, mut stage) = staged(&[("1", "a"), ("2", "b")]);
        let mut sink = Fake::new(TABLE);
        sink.fail_commit = Some((1, false));
        let report = go(&mut stage, &mut sink, options(2, true)).await;
        let receipts = report.receipt_left.unwrap();
        sink.dead = false;
        sink.run(&format!("INSERT INTO \"{receipts}\" VALUES (1, 0)"), &[])
            .unwrap();
        let report = go(&mut stage, &mut sink, options(2, true)).await;
        assert_eq!(report.totals.loaded, 2);
        assert_eq!(sink.ids(), [1, 2]);
    }

    #[tokio::test]
    async fn a_row_that_a_trigger_drops_is_not_reported_as_loaded() {
        let (_dir, mut stage) = staged(&[("1", "a"), ("2", "drop"), ("3", "c")]);
        let mut sink = Fake::new(
            "CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT);
             CREATE TRIGGER quiet BEFORE INSERT ON t WHEN NEW.name = 'drop'
             BEGIN SELECT RAISE(IGNORE); END;",
        );
        let report = go(&mut stage, &mut sink, options(10, true)).await;
        assert_eq!(sink.ids(), [1, 3]);
        assert_eq!((report.totals.loaded, report.totals.quarantined), (2, 1));
        assert!(!stage.row(2).unwrap().unwrap().reasons.is_empty());
    }

    #[tokio::test]
    async fn a_refused_row_is_set_aside_and_the_rest_is_loaded() {
        let (_dir, mut stage) = staged(&[
            ("1", "a"),
            ("2", "b"),
            ("2", "again"),
            ("x", "c"),
            ("5", "d"),
        ]);
        let mut sink = Fake::new(TABLE);
        let report = go(&mut stage, &mut sink, options(10, true)).await;
        assert_eq!(sink.ids(), [1, 2, 5]);
        assert!(report.stopped.is_none());
        let totals = report.totals;
        assert_eq!((totals.loaded, totals.quarantined), (3, 2));
        assert!(totals.adds_up() && totals.settled());
        let lines: Vec<_> = report
            .loaded
            .iter()
            .map(|r| (r.first_line, r.last_line))
            .collect();
        assert_eq!(lines, [(2, 3), (6, 6)]);
        assert_eq!(sink.tables(), 1, "the receipts are gone");
        let refused = stage.row(3).unwrap().unwrap();
        assert!(matches!(
            refused.reasons[0].1,
            super::super::Reason::Refused { .. }
        ));
    }

    #[tokio::test]
    async fn an_interrupted_commit_is_settled_by_its_receipt() {
        for keeps in [true, false] {
            let (dir, mut stage) = staged(&[("1", "a"), ("2", "b"), ("3", "c"), ("4", "d")]);
            let mut sink = Fake::new(TABLE);
            sink.fail_commit = Some((2, keeps));
            let report = go(&mut stage, &mut sink, options(2, true)).await;
            assert!(report.stopped.is_some());
            assert_eq!((report.totals.loaded, report.totals.unsure), (2, 2));
            assert_eq!(report.unsure[0].first_line, 4);
            assert!(report.receipt_left.is_some());

            // The app starts again later.
            let id = stage.id().to_string();
            drop(stage);
            let mut stage = Stage::open(dir.path(), &id).unwrap();
            sink.dead = false;
            sink.fail_commit = None;
            let report = go(&mut stage, &mut sink, options(2, true)).await;
            assert_eq!(sink.ids(), [1, 2, 3, 4], "each row once, keeps={keeps}");
            assert_eq!(report.totals.loaded, 4);
            assert!(report.stopped.is_none());
            assert_eq!(sink.tables(), 1);
        }
    }

    #[tokio::test]
    async fn without_receipts_an_interrupted_chunk_stays_uncertain() {
        let (_dir, mut stage) = staged(&[("1", "a"), ("2", "b")]);
        let mut sink = Fake::new(TABLE);
        sink.fail_commit = Some((1, true));
        let no_receipts = LoadOptions {
            receipts: false,
            ..options(10, true)
        };
        go(&mut stage, &mut sink, no_receipts).await;
        sink.dead = false;
        let report = go(&mut stage, &mut sink, no_receipts).await;
        assert_eq!(report.totals.unsure, 2, "not sent a second time");
        assert_eq!(sink.ids(), [1, 2]);
    }

    #[tokio::test]
    async fn a_missing_table_is_created_and_an_existing_one_is_not_replaced() {
        let (_dir, mut stage) = staged(&[("1", "a")]);
        let mut settings = stage.settings().clone();
        settings.target.create = true;
        stage.apply(settings, &CancellationToken::new()).unwrap();
        let mut sink = Fake::new("");
        let cancel = CancellationToken::new();
        assert!(
            load(
                &mut stage,
                &mut sink,
                options(10, true),
                &cancel,
                &mut |_| {}
            )
            .await
            .is_err()
        );
        let report = go(&mut stage, &mut sink, options(10, false)).await;
        assert!(report.created_table);
        assert_eq!(sink.ids(), [1]);
    }

    #[tokio::test]
    async fn a_table_that_refuses_everything_stops_the_load_early() {
        let rows: Vec<(String, String)> = (0..100).map(|i| (i.to_string(), "a".into())).collect();
        let rows: Vec<(&str, &str)> = rows.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
        let (_dir, mut stage) = staged(&rows);
        let mut sink = Fake::new("CREATE TABLE t (id INTEGER, name TEXT CHECK (name = 'z'))");
        let report = go(&mut stage, &mut sink, options(50, true)).await;
        assert!(report.stopped.is_some());
        assert_eq!(report.totals.quarantined, u64::from(REFUSALS_AT_START));
        assert_eq!(report.totals.waiting, 80);
        assert!(report.totals.adds_up());
        assert!(sink.ids().is_empty());
    }

    #[tokio::test]
    async fn a_cancelled_load_sends_nothing_more() {
        let (_dir, mut stage) = staged(&[("1", "a"), ("2", "b"), ("3", "c")]);
        let mut sink = Fake::new(TABLE);
        let cancel = CancellationToken::new();
        let stop = cancel.clone();
        let report = load(
            &mut stage,
            &mut sink,
            options(1, true),
            &cancel,
            &mut |totals| {
                if totals.loaded == 1 {
                    stop.cancel();
                }
            },
        )
        .await
        .unwrap();
        assert!(report.stopped.is_some());
        assert_eq!(sink.ids(), [1]);
        assert_eq!(report.totals.waiting, 2);
        assert!(report.totals.adds_up());
    }
}
