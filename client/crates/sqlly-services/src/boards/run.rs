//! Reading tiles, and how far what they show can be trusted.

use std::sync::Arc;

use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use sqlly_core::{
    CellValue, ConnectionProfile, DatabaseType, DisplayMessage, MaskRule, MaskingOverrides,
    RuleScope,
};
use sqlly_intel::query::safety::classify_select_only_for;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::params::{self, FilterError};
use super::{Board, BoardError, Tile, TileView};
use crate::QueryExecutor;
use crate::analytics::kpi::{Aggregate, AggregateAccumulator};
use crate::analytics::value::finite_number;
use crate::audit_trail::rules::Rules;
use crate::audit_trail::{self, AuditAction, AuditEntry, Trail};
use crate::masking::{
    MASKED, MaskingRules, columns_for_ai_of, hides_whole_result, identifiers, mask_error_values_on,
    should_mask_column_of,
};
use crate::notebook::cells::chart::table_block;
use crate::notebook::output::Completeness;
use crate::notebook::params::ResolvedParams;
use crate::notebook::{Cell, CellKind, NotebookDoc};
use crate::publish::trace::asked_masks;
use crate::report::doc::{Completeness as BlockCompleteness, TableBlock};
use crate::report::format::ColumnKind;
use crate::tool_read::{ReadError, ToolTable, read_table_within};

/// Rows kept from one read. A figure or chart over more says so.
pub const ROW_CAP: usize = 5_000;
/// Text and binary kept from one read. Boards hold their results in memory, so
/// a tile over a table of documents stops here, and says so.
const MAX_TILE_BYTES: usize = 8 * 1024 * 1024;
/// Reads every board of this process has open at once, whatever their number
/// of tiles.
pub const MAX_OPEN_READS: usize = 3;
static OPEN_READS: Semaphore = Semaphore::const_new(MAX_OPEN_READS);

/// Data without an interval of its own is called stale after this many hours.
const STALE_AFTER_HOURS: i64 = 1;

/// What one read of a tile gave, already masked.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TileData {
    pub table: TableBlock,
    /// When the read started: nothing in it is newer.
    pub read_at: DateTime<Utc>,
    /// Which question it answers. See [`tile_key`].
    pub key: String,
    /// Columns whose values a masking rule replaced.
    #[serde(default)]
    pub hidden: Vec<String>,
    /// Columns the person at this computer sees and nobody else may.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub private: Vec<String>,
}

impl TileData {
    /// Whether there is nothing in it but hidden values.
    #[must_use]
    pub fn is_all_hidden(&self) -> bool {
        let columns = &self.table.columns;
        !columns.is_empty() && columns.iter().all(|c| self.hidden.contains(&c.name))
    }

    /// Hide the values of these columns as well, by position.
    pub fn hide(&mut self, columns: &[usize]) {
        let hide: Vec<bool> = (0..self.table.columns.len())
            .map(|at| columns.contains(&at))
            .collect();
        blank_out(&mut self.table.rows, &hide);
        for (column, _) in self.table.columns.iter().zip(&hide).filter(|(_, h)| **h) {
            self.private.retain(|name| *name != column.name);
            if !self.hidden.contains(&column.name) {
                self.hidden.push(column.name.clone());
            }
        }
    }

    /// The same data as it may leave this computer.
    #[must_use]
    pub fn for_others(&self) -> Self {
        let mut data = self.clone();
        let private: Vec<bool> = data
            .table
            .columns
            .iter()
            .map(|c| self.private.contains(&c.name))
            .collect();
        blank_out(&mut data.table.rows, &private);
        data.hidden.append(&mut data.private);
        data
    }
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum TileError {
    #[error("{0}")]
    Filter(FilterError),
    #[error("{0}")]
    Read(ReadError),
    #[error("the connection is no longer saved")]
    NoConnection,
    #[error("the read took longer than allowed")]
    TimedOut,
    /// Not sent: the audit log has to hold it first and could not.
    #[error("not read, the audit log cannot be written: {0}")]
    NotRecorded(String),
}

impl TileError {
    /// What went wrong, for the owner of the board. A viewer gets only that
    /// it failed.
    #[must_use]
    pub fn message(&self) -> DisplayMessage {
        match self {
            Self::Filter(error) => error.message(),
            Self::Read(ReadError::NotARead(reason)) => {
                BoardError::NotARead(reason.clone()).message()
            }
            Self::Read(ReadError::Cancelled) => {
                DisplayMessage::new("workbench.boards.error_cancelled", "The read was cancelled")
            }
            Self::Read(ReadError::EndedEarly) => DisplayMessage::new(
                "workbench.boards.error_ended_early",
                "The result ended before the server said it was complete",
            ),
            Self::Read(ReadError::Failed(detail)) => DisplayMessage::raw(detail.clone()),
            Self::NoConnection => DisplayMessage::new(
                "workbench.boards.error_no_connection",
                "The connection of this board is no longer saved",
            ),
            Self::TimedOut => DisplayMessage::new(
                "workbench.boards.error_timed_out",
                "The read took longer than allowed",
            ),
            Self::NotRecorded(why) => DisplayMessage::new(
                "workbench.boards.error_not_recorded",
                format!("Not read, because the audit log cannot be written: {why}"),
            )
            .with_arg("error", why),
        }
    }
}

/// Who will see the rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reader {
    /// The person at this computer: a column is masked by its name, as in the
    /// results grid.
    Here,
    /// Someone else. A column whose origin cannot be followed is masked too.
    Elsewhere,
}

/// The masking rules a read goes through.
#[derive(Clone, Debug)]
pub struct Masking {
    pub rules: MaskingRules,
    pub reader: Reader,
    /// Rules of someone else that hold as well: a column is hidden when
    /// either side hides it.
    pub also: Option<(MaskingRules, MaskingOverrides)>,
    /// Columns with a Mask format in the app's Settings, as named there, so
    /// also `table.column`.
    pub formats: Vec<String>,
}

type RuleSet = (MaskingRules, MaskingOverrides);

impl Masking {
    /// Every set of rules that holds for `sql`. A column is hidden when one of
    /// them hides it.
    fn every<'a>(
        &'a self,
        overrides: &'a MaskingOverrides,
        own: Option<&'a RuleSet>,
    ) -> Vec<(&'a MaskingRules, &'a MaskingOverrides)> {
        let mut all = vec![(&self.rules, overrides)];
        all.extend(
            self.also
                .iter()
                .chain(own)
                .map(|(rules, overrides)| (rules, overrides)),
        );
        all
    }

    /// The rules for columns with a Mask format, from Settings or from a
    /// `mask=` line of `sql`. They hold with masking switched off, and no
    /// exemption lifts them.
    fn format_rules(&self, reader: Reader, sql: &str) -> Option<RuleSet> {
        let mut include = Vec::new();
        for name in self.formats.iter().cloned().chain(asked_in(sql)) {
            // On screen the app decides which table a column is of.
            if reader == Reader::Elsewhere
                && let Some((table, column)) = name.rsplit_once('.')
            {
                let table = table.rsplit('.').next().unwrap_or(table);
                include.push(MaskRule {
                    pattern: format!("{table}.{column}"),
                    scope: RuleScope::TableDotColumn,
                });
            }
            include.push(MaskRule {
                pattern: name,
                scope: RuleScope::ColumnName,
            });
        }
        if include.is_empty() {
            return None;
        }
        let rules = MaskingRules {
            enabled: true,
            patterns: Vec::new(),
        };
        let overrides = MaskingOverrides {
            include,
            exclude: Vec::new(),
        };
        Some((rules, overrides))
    }

    fn error_text(
        &self,
        engine: DatabaseType,
        overrides: &MaskingOverrides,
        sql: &str,
        text: &str,
    ) -> String {
        let own = self.format_rules(Reader::Elsewhere, sql);
        self.every(overrides, own.as_ref())
            .into_iter()
            .fold(text.to_string(), |text, (rules, overrides)| {
                mask_error_values_on(engine, rules, overrides, sql, &text)
            })
    }

    /// Which of the columns `names` of `sql`, run on `engine`, are hidden from
    /// `reader`.
    fn hides(
        &self,
        reader: Reader,
        engine: DatabaseType,
        overrides: &MaskingOverrides,
        sql: &str,
        names: &[String],
    ) -> Vec<bool> {
        let own = self.format_rules(reader, sql);
        let mut hide = vec![false; names.len()];
        for (rules, overrides) in self.every(overrides, own.as_ref()) {
            let these: Vec<bool> = match reader {
                Reader::Here if hides_whole_result(Some(engine), rules, overrides, Some(sql)) => {
                    vec![true; names.len()]
                }
                Reader::Here => {
                    let words = identifiers(sql);
                    names
                        .iter()
                        .map(|n| {
                            let words = Some(words.as_slice());
                            should_mask_column_of(Some(engine), rules, overrides, n, None, words)
                        })
                        .collect()
                }
                Reader::Elsewhere => {
                    columns_for_ai_of(Some(engine), rules, overrides, sql, names).hide(true)
                }
            };
            for (hide, this) in hide.iter_mut().zip(these) {
                *hide |= this;
            }
        }
        hide
    }

    /// Hide in `data`, which an earlier read of `sql` on `profile` gave, what
    /// these rules hide now. They may be stricter than they were then.
    pub fn hide_in(&self, data: &mut TileData, sql: &str, profile: &ConnectionProfile) {
        let (engine, overrides) = (profile.database_type, &profile.masking);
        let names: Vec<String> = data.table.columns.iter().map(|c| c.name.clone()).collect();
        let hide = self.hides(self.reader, engine, overrides, sql, &names);
        let columns: Vec<usize> = (0..names.len()).filter(|at| hide[*at]).collect();
        data.hide(&columns);
    }
}

/// The columns a `-- sqlly format: column=...; mask=...` line of `sql` masks,
/// found as in a published notebook.
pub(super) fn asked_in(sql: &str) -> Vec<String> {
    if !sql.contains("mask=") {
        return Vec::new();
    }
    let mut cell = Cell::new("tile", CellKind::Sql, Default::default());
    cell.source = sql.to_string();
    let mut doc = NotebookDoc::empty("tile", "");
    doc.cells.push(cell);
    asked_masks(&doc)
}

/// The Production rules of this computer, for reads a person here starts.
#[derive(Clone, Debug)]
pub struct Production {
    trail: Trail,
    record: bool,
    row_limit: Option<usize>,
}

impl Production {
    /// The rules in force for a connection that is, or is not, production.
    #[must_use]
    pub fn of(production: bool) -> Self {
        Self::when(audit_trail::is_on(), production)
    }

    /// While the audit trail is held back nothing is recorded or limited.
    fn when(trail_is_on: bool, production: bool) -> Self {
        let trail = Trail::default_location();
        if trail_is_on {
            return Self::from_trail(trail, production);
        }
        Self {
            trail,
            record: false,
            row_limit: None,
        }
    }

    fn from_trail(trail: Trail, production: bool) -> Self {
        let rules = Rules::load_from(&trail);
        Self {
            record: rules.records_statements(production),
            row_limit: rules
                .row_limit_for(production)
                .map(|rows| usize::try_from(rows).unwrap_or(usize::MAX)),
            trail,
        }
    }

    async fn admit(&self, target: &ConnectionProfile, sql: &str) -> Result<(), TileError> {
        if !self.record {
            return Ok(());
        }
        let entry = AuditEntry::new(AuditAction::Query)
            .on(target)
            .sql(sql, target.database_type)
            .subject("read by a board");
        let trail = self.trail.clone();
        tokio::task::spawn_blocking(move || trail.append(entry).map(|_| ()))
            .await
            .map_err(|e| TileError::NotRecorded(e.to_string()))?
            .map_err(|e| TileError::NotRecorded(e.to_string()))
    }
}

/// Identifies what a tile asks: engine text with values in place, and the
/// server and database as the connection is saved now. Data with another key
/// answers another question.
pub fn tile_key(
    tile: &Tile,
    profile: &ConnectionProfile,
    board: &Board,
    values: &ResolvedParams,
) -> Result<String, FilterError> {
    bound(tile, profile, board, values).map(|(_, key)| key)
}

fn bound(
    tile: &Tile,
    profile: &ConnectionProfile,
    board: &Board,
    values: &ResolvedParams,
) -> Result<(String, String), FilterError> {
    let sql = params::bind(profile.database_type, &tile.sql, &board.parameters, values)?;
    let mut hash = Sha256::new();
    hash.update(tile.target(profile).pool_identity().as_bytes());
    hash.update([0]);
    hash.update(sql.as_bytes());
    let key = hash
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    Ok((sql, key))
}

/// One round of reads for a board. Cheap to clone, so each tile can be read on
/// its own and shown as soon as it is there.
#[derive(Clone)]
pub struct Reading {
    pub executor: Arc<dyn QueryExecutor>,
    pub profile: ConnectionProfile,
    pub board: Arc<Board>,
    pub values: ResolvedParams,
    pub masking: Masking,
    pub row_cap: usize,
    /// `None` where no person of this computer reads: a team server keeps a
    /// log of its own.
    pub production: Option<Production>,
    pub cancel: CancellationToken,
}

impl Reading {
    /// Read one tile. The statement is judged again with its values in place,
    /// and the read waits its turn, so no number of tiles opens more than
    /// [`MAX_OPEN_READS`] connections.
    pub async fn tile(&self, tile: &Tile) -> Result<TileData, TileError> {
        let (sql, key) =
            bound(tile, &self.profile, &self.board, &self.values).map_err(TileError::Filter)?;
        let target = tile.target(&self.profile);
        let _turn = tokio::select! {
            biased;
            () = self.cancel.cancelled() => return Err(TileError::Read(ReadError::Cancelled)),
            turn = OPEN_READS.acquire() => turn,
        };
        let mut row_cap = self.row_cap;
        if let Some(production) = &self.production {
            // A statement that is not a read is refused below, unsent, so the
            // log must not say that it was read.
            if classify_select_only_for(target.database_type, &sql).select_only {
                production.admit(&target, &sql).await?;
            }
            row_cap = row_cap.min(production.row_limit.unwrap_or(usize::MAX));
        }
        let read_at = Utc::now();
        let executor = Arc::clone(&self.executor);
        let table = read_table_within(
            executor,
            &target,
            &sql,
            row_cap,
            MAX_TILE_BYTES,
            &self.cancel,
        )
        .await
        .map_err(|error| {
            TileError::Read(match error {
                // Servers quote values in their errors.
                ReadError::Failed(text) => {
                    let (engine, own) = (target.database_type, &target.masking);
                    ReadError::Failed(self.masking.error_text(engine, own, &sql, &text))
                }
                other => other,
            })
        })?;
        let (table, hidden, private) = mask(table, &sql, &target, &self.masking);
        let completeness = completeness(&table);
        let rows = table.rows.len() as u64;
        Ok(TileData {
            table: table_block(&table.columns, table.rows, completeness, rows),
            read_at,
            key,
            hidden,
            private,
        })
    }

    /// Read every tile of the board, a few at a time, in the board's order.
    pub async fn all(&self) -> Vec<(Uuid, Result<TileData, TileError>)> {
        let reads: Vec<_> = self
            .board
            .tiles
            .iter()
            .map(|tile| self.tile(tile))
            .collect();
        let results = futures::future::join_all(reads).await;
        self.board
            .tiles
            .iter()
            .map(|tile| tile.id)
            .zip(results)
            .collect()
    }
}

fn completeness(table: &ToolTable) -> Completeness {
    if table.truncated {
        Completeness::Truncated {
            cap: table.rows.len() as u64,
        }
    } else {
        Completeness::Complete
    }
}

/// `table` with the values of its hidden columns replaced, the names of those,
/// and the names of the columns only the person here may see.
fn mask(
    mut table: ToolTable,
    sql: &str,
    target: &ConnectionProfile,
    masking: &Masking,
) -> (ToolTable, Vec<String>, Vec<String>) {
    let names: Vec<String> = table.columns.iter().map(|c| c.name.clone()).collect();
    let (engine, overrides) = (target.database_type, &target.masking);
    let hide = masking.hides(masking.reader, engine, overrides, sql, &names);
    let private = match masking.reader {
        Reader::Here => masking.hides(Reader::Elsewhere, engine, overrides, sql, &names),
        Reader::Elsewhere => Vec::new(),
    };
    blank_out(&mut table.rows, &hide);
    let named = |wanted: &dyn Fn(usize) -> bool| {
        (0..names.len())
            .filter(|at| wanted(*at))
            .map(|at| names[at].clone())
            .collect::<Vec<_>>()
    };
    let hidden = named(&|at| hide[at]);
    let private = named(&|at| !hide[at] && private.get(at) == Some(&true));
    (table, hidden, private)
}

/// Replace every value of the columns marked in `hide`.
fn blank_out(rows: &mut [Vec<CellValue>], hide: &[bool]) {
    for row in rows {
        for (cell, hide) in row.iter_mut().zip(hide) {
            if *hide && !matches!(cell, CellValue::Null) {
                *cell = CellValue::String(MASKED.to_string());
            }
        }
    }
}

/// A tile as it stands: the last good data and what happened since.
#[derive(Clone, Debug, Default)]
pub struct TileState {
    pub data: Option<Arc<TileData>>,
    pub failure: Option<(TileError, DateTime<Utc>)>,
    pub loading: bool,
    /// When the person last stopped a read of it.
    pub stopped: Option<DateTime<Utc>>,
}

/// Why data that is there may not be what the board asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stale {
    /// It answers other filter values or an earlier text of the query.
    OtherQuestion,
    /// It is older than the tile's interval allows.
    Old,
}

/// What a tile must say next to its figure.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Standing {
    pub read_at: Option<DateTime<Utc>>,
    pub loading: bool,
    /// The last read failed; `read_at` is that of the data still shown.
    pub failed: bool,
    pub stale: Option<Stale>,
    /// Rows kept, when there were more.
    pub truncated_at: Option<u64>,
}

impl TileState {
    /// Take in the result of a read. A failure keeps the old data.
    pub fn take(&mut self, result: Result<TileData, TileError>, now: DateTime<Utc>) {
        self.loading = false;
        match result {
            Ok(data) => {
                self.data = Some(Arc::new(data));
                self.failure = None;
            }
            // Stopped by the person: what is shown is as good as before.
            Err(TileError::Read(ReadError::Cancelled)) => self.stop(now),
            Err(error) => self.failure = Some((error, now)),
        }
    }

    /// The person stopped the read. The next one by itself is an interval away.
    pub fn stop(&mut self, now: DateTime<Utc>) {
        self.loading = false;
        self.stopped = Some(now);
    }

    /// `key` is what the board asks now, `None` when its filters have no
    /// valid value.
    #[must_use]
    pub fn standing(
        &self,
        key: Option<&str>,
        refresh_secs: Option<u64>,
        now: DateTime<Utc>,
    ) -> Standing {
        let mut standing = Standing {
            loading: self.loading,
            failed: self.failure.is_some(),
            ..Standing::default()
        };
        if let Some(data) = &self.data {
            standing.read_at = Some(data.read_at);
            standing.stale = if key != Some(data.key.as_str()) {
                Some(Stale::OtherQuestion)
            } else if now - data.read_at > stale_after(refresh_secs) {
                Some(Stale::Old)
            } else {
                None
            };
            standing.truncated_at = match data.table.completeness {
                BlockCompleteness::Truncated { cap } => Some(cap),
                _ => None,
            };
        }
        standing
    }

    /// Whether the tile should start a read by itself now. Counts from the
    /// last try, so a failing server is not asked more often and a stopped
    /// read does not start again at once.
    #[must_use]
    pub fn is_due(&self, refresh_secs: Option<u64>, now: DateTime<Utc>) -> bool {
        let Some(secs) = refresh_secs else {
            return false;
        };
        if self.loading {
            return false;
        }
        let read = self.data.as_ref().map(|d| d.read_at);
        let failed = self.failure.as_ref().map(|(_, at)| *at);
        let secs = i64::try_from(secs.max(super::MIN_REFRESH_SECS)).unwrap_or(i64::MAX / 1_000);
        read.max(failed)
            .max(self.stopped)
            .is_none_or(|last| (now - last).num_seconds() >= secs)
    }
}

/// Two missed intervals, so a tile is not called stale while its next read is
/// on its way.
fn stale_after(refresh_secs: Option<u64>) -> TimeDelta {
    refresh_secs
        .and_then(|secs| i64::try_from(secs).ok())
        .and_then(|secs| TimeDelta::try_seconds(secs.saturating_mul(2)))
        .unwrap_or_else(|| TimeDelta::hours(STALE_AFTER_HOURS))
}

/// The number a figure tile shows.
#[derive(Clone, Debug, PartialEq)]
pub enum FigureValue {
    Number(f64),
    /// A masking rule covers its column.
    Masked,
    /// No row, no number where one is read, or other text among the numbers.
    Nothing,
    /// The result no longer has this column.
    NoColumn(String),
}

/// Work out a figure from the rows a tile kept.
#[must_use]
pub fn figure(data: &TileData, column: Option<&str>, aggregate: Aggregate) -> FigureValue {
    let Some(name) = column else {
        return FigureValue::Number(data.table.rows.len() as f64);
    };
    let Some(at) = data.table.column_index(name) else {
        return FigureValue::NoColumn(name.to_string());
    };
    if data
        .hidden
        .iter()
        .any(|h| *h == data.table.columns[at].name)
        && aggregate != Aggregate::Count
        && aggregate != Aggregate::CountNonNull
    {
        return FigureValue::Masked;
    }
    let rows = &data.table.rows;
    let number = |row: Option<&Vec<CellValue>>| row?.get(at).and_then(finite_number);
    let value = match aggregate {
        Aggregate::First => number(rows.first()),
        Aggregate::Last => number(rows.last()),
        _ => {
            let mut all = AggregateAccumulator::new(aggregate);
            let mut numbers = 0;
            for cell in rows.iter().filter_map(|row| row.get(at)) {
                if finite_number(cell).is_some() {
                    numbers += 1;
                } else if !aggregate.is_count() && !matches!(cell, CellValue::Null) {
                    // The aggregate would leave it out and still give a number.
                    return FigureValue::Nothing;
                }
                all.push(cell);
            }
            // A sum over no numbers is unknown here, not 0.
            if !aggregate.is_count() && numbers == 0 {
                return FigureValue::Nothing;
            }
            all.finish()
        }
    };
    value
        .filter(|n| n.is_finite())
        .map_or(FigureValue::Nothing, FigureValue::Number)
}

/// The view a result suggests: a figure for one number, else the best chart,
/// else a table.
#[must_use]
pub fn suggest_view(table: &ToolTable) -> TileView {
    if let ([column], [row]) = (table.columns.as_slice(), table.rows.as_slice())
        && let Some(cell) = row.first()
        && (matches!(cell, CellValue::I64(_) | CellValue::F64(_))
            || ColumnKind::infer(&column.data_type).is_numeric())
    {
        return TileView::Figure {
            column: Some(column.name.clone()),
            aggregate: Aggregate::First,
            format: Default::default(),
        };
    }
    suggest_charts(table, 1).into_iter().next().map_or(
        TileView::Table {
            rows: super::DEFAULT_TABLE_ROWS,
        },
        |chart| TileView::Chart {
            chart,
            grid_directive: None,
        },
    )
}

/// The best charts for a result, best first; empty when none fits.
#[must_use]
pub fn suggest_charts(table: &ToolTable, count: usize) -> Vec<crate::report::ChartSpec> {
    use crate::notebook::cells::chart::{from_suggestion, suggestions};
    let completeness = completeness(table);
    let block = table_block(
        &table.columns,
        Vec::new(),
        completeness,
        table.rows.len() as u64,
    );
    suggestions(&table.columns, &table.rows, completeness, count)
        .iter()
        .map(from_suggestion)
        .filter(|chart| chart.validate(&block.columns).is_ok())
        .collect()
}

#[cfg(test)]
pub(super) mod tests {
    use std::collections::BTreeMap;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use async_trait::async_trait;
    use sqlly_core::{ResultColumn, SecretProvider, SecretRef, StudioResult};
    use tokio::sync::mpsc;

    use super::*;
    use crate::notebook::params::SystemClock;
    use crate::query::QueryHandle;
    use crate::report::format::ValueFormat;
    use crate::{QueryEvent, boards::params::resolve};

    /// Answers every read with the same rows, or an error for a statement
    /// that names `broken`, and counts how many are open.
    pub(in crate::boards) struct Fake {
        pub columns: Vec<&'static str>,
        pub rows: Vec<Vec<CellValue>>,
        pub sent: Mutex<Vec<String>>,
        open: Arc<AtomicUsize>,
        pub most_open: Arc<AtomicUsize>,
    }

    impl Fake {
        pub fn new(columns: &[&'static str], rows: Vec<Vec<CellValue>>) -> Arc<Self> {
            Arc::new(Self {
                columns: columns.to_vec(),
                rows,
                sent: Mutex::default(),
                open: Arc::default(),
                most_open: Arc::default(),
            })
        }
    }

    #[async_trait]
    impl QueryExecutor for Fake {
        async fn execute(
            &self,
            _: &ConnectionProfile,
            sql: &str,
            _: usize,
        ) -> StudioResult<QueryHandle> {
            self.sent.lock().unwrap().push(sql.to_string());
            let (tx, events) = mpsc::channel(8);
            let columns: Vec<ResultColumn> = self
                .columns
                .iter()
                .map(|name| ResultColumn {
                    name: (*name).to_string(),
                    data_type: "numeric".into(),
                    nullable: true,
                })
                .collect();
            let rows = self.rows.clone();
            let broken = sql.contains("broken");
            let (open, most) = (Arc::clone(&self.open), Arc::clone(&self.most_open));
            tokio::spawn(async move {
                most.fetch_max(open.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                open.fetch_sub(1, Ordering::SeqCst);
                if broken {
                    let message = "relation \"broken\" does not exist".to_string();
                    let _ = tx.send(QueryEvent::Error { message }).await;
                    return;
                }
                let _ = tx.send(QueryEvent::ResultSet { index: 0, columns }).await;
                let _ = tx.send(QueryEvent::Rows { index: 0, rows }).await;
                let _ = tx.send(QueryEvent::Completed { elapsed_ms: 1 }).await;
            });
            Ok(QueryHandle {
                task_id: "board".into(),
                events,
            })
        }

        async fn cancel(&self, _: &str) -> StudioResult<()> {
            Ok(())
        }
    }

    pub(in crate::boards) fn profile() -> ConnectionProfile {
        let secret = SecretRef {
            provider: SecretProvider::InMemory,
            key: "k".into(),
        };
        let mut profile = ConnectionProfile::sql_login("c", "localhost", "u", secret);
        profile.database_type = DatabaseType::Postgres;
        profile
    }

    pub(in crate::boards) fn board(statements: &[&str]) -> Board {
        let mut board = Board::new("Sales", None, "c");
        for sql in statements {
            let view = TileView::Figure {
                column: Some("total".into()),
                aggregate: Aggregate::Sum,
                format: ValueFormat::default(),
            };
            let tile = Tile::new("Total", sql, DatabaseType::Postgres, view).unwrap();
            board.pin(tile, DatabaseType::Postgres).unwrap();
        }
        board
    }

    pub(in crate::boards) fn masking(reader: Reader) -> Masking {
        Masking {
            rules: MaskingRules::default(),
            reader,
            also: None,
            formats: Vec::new(),
        }
    }

    async fn read(
        fake: &Arc<Fake>,
        board: &Board,
        reader: Reader,
    ) -> Vec<Result<TileData, TileError>> {
        let values = resolve(&board.parameters, &BTreeMap::new(), &SystemClock);
        Reading {
            executor: Arc::clone(fake) as Arc<dyn QueryExecutor>,
            profile: profile(),
            board: Arc::new(board.clone()),
            values,
            masking: masking(reader),
            row_cap: ROW_CAP,
            production: None,
            cancel: CancellationToken::new(),
        }
        .all()
        .await
        .into_iter()
        .map(|(_, r)| r)
        .collect()
    }

    #[tokio::test]
    async fn many_tiles_never_open_many_connections() {
        let fake = Fake::new(&["total"], vec![vec![CellValue::I64(7)]]);
        let one = board(&["select total from t"; 12]);
        let two = board(&["select total from u"; 12]);
        let (a, b) = tokio::join!(
            read(&fake, &one, Reader::Here),
            read(&fake, &two, Reader::Here)
        );
        assert_eq!(a.iter().chain(&b).filter(|r| r.is_ok()).count(), 24);
        // The fake counts a statement until just before its answer ends, so
        // a turn given back is never counted twice.
        assert!(fake.most_open.load(Ordering::SeqCst) <= MAX_OPEN_READS);
    }

    #[tokio::test]
    async fn a_statement_changed_on_disk_into_a_write_is_never_sent() {
        let fake = Fake::new(&["total"], vec![]);
        let mut board = board(&["select total from t"]);
        board.tiles[0].sql = "delete from t".into();
        let results = read(&fake, &board, Reader::Here).await;
        assert!(matches!(
            results[0],
            Err(TileError::Read(ReadError::NotARead(_)))
        ));
        assert!(fake.sent.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_failed_read_keeps_the_old_figure_and_marks_it() {
        let fake = Fake::new(&["total"], vec![vec![CellValue::I64(7)]]);
        let mut board = board(&["select total from t"]);
        let mut state = TileState::default();
        let now = Utc::now();
        state.take(read(&fake, &board, Reader::Here).await.remove(0), now);
        let old = state.data.clone().unwrap();
        assert!(!state.standing(Some(&old.key), None, now).failed);

        board.tiles[0].sql = "select total from broken".into();
        state.take(read(&fake, &board, Reader::Here).await.remove(0), now);
        let standing = state.standing(Some("another"), None, now);
        assert!(standing.failed);
        assert_eq!(standing.read_at, Some(old.read_at));
        assert_eq!(standing.stale, Some(Stale::OtherQuestion));
        assert_eq!(
            figure(state.data.as_ref().unwrap(), Some("total"), Aggregate::Sum),
            FigureValue::Number(7.0)
        );
    }

    #[test]
    fn age_and_retries_follow_the_interval() {
        let start = Utc::now();
        let mut state = TileState::default();
        assert!(state.is_due(Some(60), start));
        assert!(
            !state.is_due(None, start),
            "nothing reads by itself unasked"
        );
        state.take(
            Ok(TileData {
                table: TableBlock::default(),
                read_at: start,
                key: "k".into(),
                hidden: Vec::new(),
                private: Vec::new(),
            }),
            start,
        );
        let after = |secs| start + TimeDelta::seconds(secs);
        assert_eq!(state.standing(Some("k"), Some(60), after(119)).stale, None);
        assert_eq!(
            state.standing(Some("k"), Some(60), after(121)).stale,
            Some(Stale::Old)
        );
        assert_eq!(
            state.standing(Some("k"), None, after(3_700)).stale,
            Some(Stale::Old)
        );
        state.take(Err(TileError::TimedOut), after(60));
        assert!(!state.is_due(Some(60), after(100)));
        assert!(state.is_due(Some(60), after(120)));
        state.take(Err(TileError::Read(ReadError::Cancelled)), after(130));
        assert!(!state.is_due(Some(60), after(189)), "stopped by the person");
        assert!(state.is_due(Some(60), after(190)));
    }

    #[tokio::test]
    async fn production_reads_are_recorded_first_and_held_to_the_row_limit() {
        let fake = Fake::new(&["total"], vec![vec![CellValue::I64(1)]; 3]);
        let board = board(&["select total from t"]);
        let read = |production| {
            let reading = Reading {
                executor: Arc::clone(&fake) as Arc<dyn QueryExecutor>,
                profile: profile(),
                board: Arc::new(board.clone()),
                values: ResolvedParams::default(),
                masking: masking(Reader::Here),
                row_cap: ROW_CAP,
                production: Some(production),
                cancel: CancellationToken::new(),
            };
            let tile = board.tiles[0].clone();
            async move { reading.tile(&tile).await }
        };
        let dir = tempfile::tempdir().unwrap();
        let trail = Trail::new(dir.path());
        let filter = crate::audit_trail::export::Filter::default();
        // Nobody saved rules: recorded, but not cut.
        let data = read(Production::from_trail(trail.clone(), true))
            .await
            .unwrap();
        assert_eq!(data.table.rows.len(), 3);
        let page = crate::audit_trail::export::newest(&trail, &filter, 5).unwrap();
        assert_eq!(page.entries[0].entry.action, AuditAction::Query);

        let limit = Rules {
            row_limit: Some(2),
            ..Rules::default()
        };
        limit.save_to(&trail, "test").unwrap();
        let data = read(Production::from_trail(trail.clone(), true))
            .await
            .unwrap();
        assert_eq!(data.table.rows.len(), 2);
        let page = crate::audit_trail::export::newest(&trail, &filter, 5).unwrap();
        assert_eq!(page.entries[0].entry.action, AuditAction::Query);

        // What is refused is not sent, and was not read.
        let mut board = self::board(&["select 1"]);
        board.tiles[0].sql = "delete from t".into();
        let sent = fake.sent.lock().unwrap().len();
        let reading = Reading {
            executor: Arc::clone(&fake) as Arc<dyn QueryExecutor>,
            profile: profile(),
            board: Arc::new(board.clone()),
            values: ResolvedParams::default(),
            masking: masking(Reader::Here),
            row_cap: ROW_CAP,
            production: Some(Production::from_trail(trail.clone(), true)),
            cancel: CancellationToken::new(),
        };
        let refused = reading.tile(&board.tiles[0]).await;
        assert!(matches!(
            refused,
            Err(TileError::Read(ReadError::NotARead(_)))
        ));
        assert_eq!(fake.sent.lock().unwrap().len(), sent);
        let after = crate::audit_trail::export::newest(&trail, &filter, 5).unwrap();
        assert_eq!(after.entries.len(), page.entries.len());

        // No log, no read.
        let file = dir.path().join("file");
        std::fs::write(&file, "x").unwrap();
        let sent = fake.sent.lock().unwrap().len();
        let refused = read(Production::from_trail(Trail::new(&file), true)).await;
        assert!(matches!(refused, Err(TileError::NotRecorded(_))));
        assert_eq!(fake.sent.lock().unwrap().len(), sent);
    }

    #[tokio::test]
    async fn a_result_of_large_texts_is_cut_and_says_so() {
        let half = CellValue::String("x".repeat(MAX_TILE_BYTES / 2));
        let fake = Fake::new(&["note"], vec![vec![half]; 3]);
        let board = board(&["select note from t"]);
        let data = read(&fake, &board, Reader::Here).await.remove(0).unwrap();
        assert_eq!(data.table.rows.len(), 2);
        assert!(matches!(
            data.table.completeness,
            BlockCompleteness::Truncated { cap: 2 }
        ));
    }

    #[test]
    fn a_connection_that_points_elsewhere_asks_another_question() {
        let board = board(&["select 1"]);
        let values = resolve(&board.parameters, &BTreeMap::new(), &SystemClock);
        let key = |profile: &ConnectionProfile| {
            tile_key(&board.tiles[0], profile, &board, &values).unwrap()
        };
        let staging = profile();
        let mut production = staging.clone();
        production.server = "production.example.com".into();
        assert_eq!(key(&staging), key(&staging.clone()));
        assert_ne!(key(&staging), key(&production));
    }

    #[test]
    fn a_trail_that_is_held_back_records_and_limits_nothing() {
        let held = Production::when(false, true);
        assert!(!held.record);
        assert_eq!(held.row_limit, None);
    }

    #[tokio::test]
    async fn data_read_here_leaves_without_what_others_may_not_see() {
        let fake = Fake::new(&["p"], vec![vec![CellValue::String("hunter2".into())]]);
        let board = board(&["select password as p from users"]);
        let here = read(&fake, &board, Reader::Here).await.remove(0).unwrap();
        let out = here.for_others();
        assert_eq!(out.table.rows[0][0], CellValue::String(MASKED.into()));
        assert_eq!(out.hidden, ["p"]);
        assert!(out.private.is_empty());
    }

    #[test]
    fn a_rule_for_a_field_hides_what_is_in_it_on_a_document_store_only() {
        let masking = masking(Reader::Here);
        let rule = |pattern: &str| MaskingOverrides {
            include: vec![MaskRule {
                pattern: pattern.into(),
                scope: RuleScope::ColumnName,
            }],
            exclude: Vec::new(),
        };
        let shown = |engine, own: &str, sql: &str, column: &str| {
            let mut target = profile();
            target.database_type = engine;
            target.masking = rule(own);
            let table = ToolTable {
                columns: vec![ResultColumn {
                    name: column.into(),
                    data_type: "text".into(),
                    nullable: true,
                }],
                rows: vec![vec![CellValue::String("v".into())]],
                truncated: false,
            };
            mask(table, sql, &target, &masking).0.rows[0][0].clone()
        };
        let find = "db.people.find({})";
        let mongo = shown(DatabaseType::MongoDb, "holder", find, "holder.number");
        assert_eq!(mongo, CellValue::String(MASKED.into()));
        // What comes back under another name takes the whole result with it.
        let renamed = "db.people.aggregate([{$group: {_id: '$holder'}}])";
        let mongo = shown(DatabaseType::MongoDb, "holder", renamed, "_id");
        assert_eq!(mongo, CellValue::String(MASKED.into()));
        let postgres = "select holder as x from people";
        let postgres = shown(DatabaseType::Postgres, "holder", postgres, "x");
        assert_eq!(postgres, CellValue::String("v".into()));
        let sql = "select id as \"customers.id\" from customers";
        let postgres = shown(DatabaseType::Postgres, "customers", sql, "customers.id");
        assert_eq!(postgres, CellValue::String("v".into()));
        // An error quotes no value of a document, whoever reads it.
        let error = "Cannot compare to 'v1'";
        let of = |engine, sql| masking.error_text(engine, &rule("holder"), sql, error);
        assert!(!of(DatabaseType::MongoDb, find).contains("v1"));
        assert!(of(DatabaseType::Postgres, "select id from t").contains("v1"));
    }

    #[test]
    fn mask_formats_and_mask_lines_hide_with_the_rules_off() {
        let mut masking = masking(Reader::Here);
        masking.rules.enabled = false;
        masking.formats = vec!["Card".into(), "people.phone".into()];
        let own = MaskingOverrides::default();
        let hides = |reader, sql: &str, name: &str| {
            masking.hides(
                reader,
                DatabaseType::Postgres,
                &own,
                sql,
                &[name.to_string()],
            )[0]
        };
        assert!(hides(Reader::Here, "select card from t", "card"));
        assert!(!hides(Reader::Here, "select card as c from t", "c"));
        assert!(hides(Reader::Elsewhere, "select card as c from t", "c"));
        assert!(hides(
            Reader::Elsewhere,
            "select phone from people",
            "phone"
        ));
        let line = "-- sqlly format: column=iban; mask=0/4\nselect iban, n from t";
        assert!(hides(Reader::Here, line, "iban"));
        assert!(!hides(Reader::Here, line, "n"));
    }

    #[tokio::test]
    async fn a_cut_result_says_so() {
        let rows = vec![vec![CellValue::I64(1)]; ROW_CAP + 1];
        let fake = Fake::new(&["total"], rows);
        let board = board(&["select total from t"]);
        let mut state = TileState::default();
        state.take(
            read(&fake, &board, Reader::Here).await.remove(0),
            Utc::now(),
        );
        assert_eq!(
            state.standing(None, None, Utc::now()).truncated_at,
            Some(ROW_CAP as u64)
        );
    }

    #[tokio::test]
    async fn others_never_get_a_masked_column_under_another_name() {
        let secret = CellValue::String("hunter2".into());
        let fake = Fake::new(&["total"], vec![vec![secret.clone()]]);
        let board = board(&["select password as total from users"]);
        let outside = read(&fake, &board, Reader::Elsewhere)
            .await
            .remove(0)
            .unwrap();
        assert_eq!(outside.table.rows[0][0], CellValue::String(MASKED.into()));
        assert_eq!(outside.hidden, ["total"]);
        assert_eq!(
            figure(&outside, Some("total"), Aggregate::Max),
            FigureValue::Masked
        );
        assert!(!serde_json::to_string(&outside).unwrap().contains("hunter2"));
    }

    #[tokio::test]
    async fn an_error_of_a_tile_quotes_no_masked_value() {
        let error = "invalid input syntax for type integer: \"hunter2\"";
        let read = async |sql: &str| {
            let board = board(&[sql]);
            let reading = Reading {
                executor: crate::tool_read::test_support::Failing::new(Vec::new(), error),
                profile: profile(),
                values: resolve(&board.parameters, &BTreeMap::new(), &SystemClock),
                board: Arc::new(board),
                masking: masking(Reader::Elsewhere),
                row_cap: ROW_CAP,
                production: None,
                cancel: CancellationToken::new(),
            };
            let result = reading.all().await.remove(0).1;
            format!("{:?}", result.unwrap_err())
        };
        for sql in [
            "select password::int as total from users",
            "select u as total from users u",
        ] {
            let said = read(sql).await;
            assert!(said.contains("invalid input syntax"), "{said}");
            assert!(!said.contains("hunter2"), "{said}");
        }
        let said = read("select city::int as total from users").await;
        assert!(said.contains("hunter2"), "nothing masked is read: {said}");
    }

    #[test]
    fn a_figure_without_numbers_is_not_zero() {
        let data = |rows| TileData {
            table: table_block(
                &[ResultColumn {
                    name: "total".into(),
                    data_type: "numeric".into(),
                    nullable: true,
                }],
                rows,
                Completeness::Complete,
                0,
            ),
            read_at: Utc::now(),
            key: String::new(),
            hidden: Vec::new(),
            private: Vec::new(),
        };
        let sum = |rows, column| figure(&data(rows), Some(column), Aggregate::Sum);
        assert_eq!(sum(vec![], "total"), FigureValue::Nothing);
        assert_eq!(
            sum(vec![vec![CellValue::Null]], "total"),
            FigureValue::Nothing
        );
        assert_eq!(
            sum(vec![vec![CellValue::I64(1)]], "gone"),
            FigureValue::NoColumn("gone".into())
        );
        assert_eq!(
            sum(
                vec![vec![CellValue::I64(2)], vec![CellValue::I64(3)]],
                "TOTAL"
            ),
            FigureValue::Number(5.0)
        );
    }

    /// The figure over a column `total` that holds `cells`, top to bottom.
    fn figure_of(cells: &[CellValue], aggregate: Aggregate) -> FigureValue {
        let data = TileData {
            table: table_block(
                &[ResultColumn {
                    name: "total".into(),
                    data_type: "numeric".into(),
                    nullable: true,
                }],
                cells.iter().map(|cell| vec![cell.clone()]).collect(),
                Completeness::Complete,
                cells.len() as u64,
            ),
            read_at: Utc::now(),
            key: String::new(),
            hidden: Vec::new(),
            private: Vec::new(),
        };
        figure(&data, Some("total"), aggregate)
    }

    fn words(text: &str) -> CellValue {
        CellValue::String(text.into())
    }

    const OVER_NUMBERS: [Aggregate; 5] = [
        Aggregate::Sum,
        Aggregate::Avg,
        Aggregate::Min,
        Aggregate::Max,
        Aggregate::Median,
    ];

    #[test]
    fn first_and_last_show_their_own_row_or_no_value() {
        let (one, two) = (CellValue::I64(1), CellValue::I64(2));
        for empty in [
            CellValue::Null,
            words("n/a"),
            words("1,234.50"),
            CellValue::F64(f64::NAN),
        ] {
            let top = [empty.clone(), one.clone(), two.clone()];
            let end = [one.clone(), two.clone(), empty.clone()];
            assert_eq!(
                figure_of(&top, Aggregate::First),
                FigureValue::Nothing,
                "{empty:?}"
            );
            assert_eq!(
                figure_of(&end, Aggregate::Last),
                FigureValue::Nothing,
                "{empty:?}"
            );
            // The other end has a number, whatever stands elsewhere.
            assert_eq!(figure_of(&top, Aggregate::Last), FigureValue::Number(2.0));
            assert_eq!(figure_of(&end, Aggregate::First), FigureValue::Number(1.0));
        }
    }

    #[test]
    fn a_figure_over_numbers_and_other_text_has_no_value() {
        for other in [
            words("1,234.50"),
            words("$5"),
            words(""),
            CellValue::F64(f64::NAN),
        ] {
            let cells = [CellValue::I64(1), other.clone(), CellValue::I64(3)];
            for aggregate in OVER_NUMBERS {
                assert_eq!(
                    figure_of(&cells, aggregate),
                    FigureValue::Nothing,
                    "{aggregate:?} {other:?}"
                );
            }
            assert_eq!(
                figure_of(&cells, Aggregate::Count),
                FigureValue::Number(3.0)
            );
            assert_eq!(
                figure_of(&cells, Aggregate::CountNonNull),
                FigureValue::Number(3.0)
            );
            assert_eq!(
                figure_of(&cells, Aggregate::CountDistinct),
                FigureValue::Number(3.0)
            );
        }
    }

    #[test]
    fn numbers_a_driver_gives_as_text_still_count_and_nulls_are_skipped() {
        let cells = [
            words("1.50"),
            CellValue::Null,
            words("-2"),
            words("1234.50"),
        ];
        for (aggregate, expected) in [
            (Aggregate::First, 1.5),
            (Aggregate::Last, 1234.5),
            (Aggregate::Sum, 1234.0),
            (Aggregate::Avg, 1234.0 / 3.0),
            (Aggregate::Min, -2.0),
            (Aggregate::Max, 1234.5),
            (Aggregate::Median, 1.5),
        ] {
            assert_eq!(
                figure_of(&cells, aggregate),
                FigureValue::Number(expected),
                "{aggregate:?}"
            );
        }
    }
}
