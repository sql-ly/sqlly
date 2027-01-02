//! Reading both sides, the dry run, and the run that writes.
//!
//! The target's rows are read before anything is written, so the writing
//! transaction never waits for a reader of its own. With the [`lock`] the
//! transaction begins first, and its lock lets that reader through. The
//! source is read once, in one statement per table. Every way a result can end
//! early is an error.

use std::collections::HashMap;
use std::sync::Arc;

use sqlly_core::{CellValue, DatabaseType, DisplayMessage, ResultColumn, SqlParam};
use sqlly_intel::query::safety::{
    check_connection_policy_for, classify_select_only_for, is_single_statement_for,
};
use tokio_util::sync::CancellationToken;

use super::facts::{self, Facts};
use super::lock;
use super::plan::{Commit, Mode, QUERY_NAME, SyncPlan, SyncTable};
use super::prove::prove;
use super::pull::{Puller, Sessions};
use super::receipt::{RECEIPT_VERSION, Receipt, State, Wrote};
use super::resolve::{Carry, End, How, Resolution, Resolved, bare, query_table, resolve};
use super::say;
use super::statements::{
    deferred, delete_sql, empty_sql, insert_sql, loosen_sql, rows_at_once, target_table,
    update_sql, updated, where_key,
};
use super::values::{Unwritable, masked};
use crate::datacompare::proof::canon::{Canonical, cell_text};
use crate::datacompare::proof::catalog::Table;
use crate::datacompare::proof::digest::{Hash, RangeChecksum, row_digest};
use crate::datacompare::proof::plan::TableName;
use crate::datacompare::proof::reader::{ReadError, Side, SideCatalog};
use crate::datacompare::proof::report::Incomplete;
use crate::datacompare::proof::run as proof;
use crate::datacompare::proof::types::{Dialect, TypeClass};
use crate::masking::{MASKED, mask_error_values_from};
use crate::transfer::sink::TransferSink;

/// Target rows held in memory to compare with, all tables together.
pub(super) const MOST_ROWS: usize = 2_000_000;
/// Target rows per table whose values are kept to show them.
const SHOWN_ROWS: usize = 20_000;
/// Rows shown per table for each kind of change.
const SAMPLES: usize = 20;
/// Rows to be removed are listed further.
const REMOVALS_LISTED: usize = 200;
const SHOWN_CHARS: usize = 80;

#[derive(Clone)]
pub struct Ends {
    pub source: Side,
    pub target: Side,
}

#[derive(Debug, Clone)]
pub enum SyncError {
    Read(ReadError),
    /// Nothing was sent. Every reason, for the person to settle.
    Refused(Vec<DisplayMessage>),
    /// The data itself stops the run.
    Data(DisplayMessage),
    /// The target's own words.
    Write(String),
}

impl From<ReadError> for SyncError {
    fn from(error: ReadError) -> Self {
        Self::Read(error)
    }
}

impl SyncError {
    pub fn is_cancelled(&self) -> bool {
        matches!(self, Self::Read(ReadError::Cancelled))
    }

    pub fn messages(&self) -> Vec<DisplayMessage> {
        match self {
            Self::Read(ReadError::Cancelled) => {
                vec![say(
                    "services.sync.stopped",
                    "Stopped before it was done.",
                    &[],
                )]
            }
            Self::Read(ReadError::Incomplete(what)) => vec![what.message()],
            Self::Read(ReadError::Failed(text)) | Self::Write(text) => {
                vec![DisplayMessage::raw(text.clone())]
            }
            Self::Refused(all) => all.clone(),
            Self::Data(message) => vec![message.clone()],
        }
    }
}

impl std::fmt::Display for SyncError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let all: Vec<String> = self.messages().iter().map(ToString::to_string).collect();
        f.write_str(&all.join("\n"))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// Waiting for the lock on the target.
    Locking,
    Reading,
    Writing,
    Removing,
    Saving,
    Proving,
}

#[derive(Debug, Clone)]
pub struct Step {
    pub phase: Phase,
    pub table: String,
    pub rows: u64,
}

pub type OnStep = Arc<dyn Fn(Step) + Send + Sync>;

/// Both databases as they are now.
#[derive(Debug, Clone)]
pub struct Found {
    pub source: SideCatalog,
    pub target: SideCatalog,
    pub facts: Facts,
    /// Columns of the query, when the source is one.
    pub query: Option<Vec<ResultColumn>>,
}

impl Found {
    pub fn resolve(&self, plan: &SyncPlan, ends: &Ends, fresh: &[TableName]) -> Resolution {
        let source = End {
            side: &ends.source,
            catalog: &self.source,
        };
        let target = End {
            side: &ends.target,
            catalog: &self.target,
        };
        let query = self
            .query
            .as_ref()
            .map(|columns| self.query_as_table(columns, plan, ends));
        resolve(plan, source, target, &self.facts, query.as_ref(), fresh)
    }

    /// The table named for a query's rows, in the target's own spelling if it
    /// is there.
    pub fn query_target(&self, dialect: Dialect, name: &str) -> SyncTable {
        let tables = &self.target.catalog.tables;
        let there = tables
            .iter()
            .find(|t| t.name.to_string() == name)
            .or_else(|| tables.iter().find(|t| t.name.table == name));
        let target = match (there, name.split_once('.')) {
            (Some(table), _) => table.name.clone(),
            (None, Some((schema, table))) if dialect != Dialect::Sqlite => TableName {
                schema: schema.to_string(),
                table: table.to_string(),
            },
            _ => TableName {
                schema: tables
                    .first()
                    .map(|t| t.name.schema.clone())
                    .unwrap_or_default(),
                table: name.to_string(),
            },
        };
        SyncTable {
            source: query_name(),
            target,
            mode: Mode::Merge,
            create: there.is_none(),
            masks: Vec::new(),
            leave_out: Vec::new(),
        }
    }

    fn query_as_table(&self, columns: &[ResultColumn], plan: &SyncPlan, ends: &Ends) -> Table {
        let partner = plan.tables.first().and_then(|table| {
            let tables = &self.target.catalog.tables;
            tables.iter().find(|t| t.name == table.target)
        });
        query_table(ends.source.dialect, &query_name(), columns, |name| {
            let columns = &partner?.columns;
            let found = columns.iter().find(|c| c.name.eq_ignore_ascii_case(name));
            found.map(|c| c.ty.clone())
        })
    }
}

/// What a query goes by in a plan.
pub fn query_name() -> TableName {
    TableName {
        schema: String::new(),
        table: QUERY_NAME.to_string(),
    }
}

/// Read both catalogs, and the columns of the query if there is one.
pub async fn look(
    ends: &Ends,
    schemas: (&[String], &[String]),
    query: Option<&str>,
    cancel: &CancellationToken,
) -> Result<Found, SyncError> {
    if let Some(sql) = query {
        allowed_query(ends.source.profile.database_type, sql)?;
    }
    let sessions = Sessions::new(ends);
    let (source, target) =
        proof::read_both((&ends.source, schemas.0), (&ends.target, schemas.1), cancel).await?;
    let facts = facts::read(&ends.target, &sessions.target(), cancel).await?;
    let query = match query {
        None => None,
        Some(sql) => {
            let sql = format!("SELECT * FROM ({}\n) sqlly_query WHERE 1 = 0", bare(sql));
            let mut puller = Puller::open(&ends.source, &sessions.source(), &sql, cancel).await?;
            while puller.next(cancel).await?.is_some() {}
            Some(puller.columns)
        }
    };
    Ok(Found {
        source,
        target,
        facts,
        query,
    })
}

/// The query is put inside brackets, so it has to be one SELECT and no more.
fn allowed_query(db: DatabaseType, sql: &str) -> Result<(), SyncError> {
    let refused = |reason: &str| {
        SyncError::Refused(vec![say(
            "services.sync.query_refused",
            "The source has to be one SELECT statement. {reason}",
            &[("reason", reason)],
        )])
    };
    let verdict = classify_select_only_for(db, sql);
    if !verdict.select_only {
        return Err(refused(verdict.reason.as_deref().unwrap_or("")));
    }
    if !is_single_statement_for(db, sql) {
        return Err(refused(""));
    }
    Ok(())
}

// ---------------------------------------------------------------- one row

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Add,
    Change,
    Remove,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub column: String,
    /// `None` when the row is new, or when the table is too large to keep
    /// what it held.
    pub before: Option<String>,
    pub after: Option<String>,
}

/// One row as the dry run shows it. Masked values are never in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sample {
    pub action: Action,
    pub key: Vec<String>,
    pub cells: Vec<Change>,
}

#[derive(Debug, Clone, Default)]
pub struct TablePreview {
    pub source: String,
    pub target: String,
    pub creates: bool,
    pub counts: Wrote,
    pub samples: Vec<Sample>,
}

#[derive(Debug, Clone, Default)]
pub struct Preview {
    pub tables: Vec<TablePreview>,
}

impl Preview {
    pub fn removals(&self) -> u64 {
        self.tables.iter().map(|t| t.counts.removed).sum()
    }
}

/// A target row before the run.
struct Known {
    row: Hash,
    seen: bool,
    key: Vec<SqlParam>,
    /// Per column that decides: a digest and the text to show.
    shown: Option<Vec<(Hash, String)>>,
}

type KnownRows = HashMap<Hash, Known>;

fn show(cell: &CellValue, carry: &Carry) -> String {
    if matches!(cell, CellValue::Null) {
        return "NULL".to_string();
    }
    if carry.hidden || matches!(carry.how, How::Masked(_)) {
        return MASKED.to_string();
    }
    let text = cell_text(cell, &TypeClass::Other);
    let mut out: String = text.chars().take(SHOWN_CHARS).collect();
    if out.len() < text.len() {
        out.push('…');
    }
    out
}

fn fault(table: &TableName, column: &str, why: Unwritable) -> SyncError {
    let reason = why.message();
    SyncError::Data(
        DisplayMessage::new(
            "services.sync.value_fault",
            format!("{table}.{column}: {reason}"),
        )
        .with_arg("table_name", table.to_string())
        .with_arg("column_name", column)
        .with_message_arg("reason", reason),
    )
}

pub(super) fn bad_key(table: &TableName) -> SyncError {
    SyncError::Data(say(
        "services.sync.key_not_unique",
        "{table_name} has rows whose key is empty or not unique, so rows cannot be matched.",
        &[("table_name", &table.to_string())],
    ))
}

pub(super) fn too_large(table: &TableName) -> SyncError {
    SyncError::Data(say(
        "services.sync.too_large",
        "{table_name} has more rows than can be compared at once. Use Replace, or a source query for part of it.",
        &[("table_name", &table.to_string())],
    ))
}

/// Canonical values of the columns that decide, from one side's cells.
pub(super) fn canonical(
    table: &Resolved,
    cells: &[CellValue],
    from_source: bool,
) -> Result<Vec<Canonical>, SyncError> {
    canonical_counting(table, cells, from_source, |_| {})
}

/// The same, naming every column (by its place among those that decide) whose
/// value a tolerance changed.
pub(super) fn canonical_counting(
    table: &Resolved,
    cells: &[CellValue],
    from_source: bool,
    mut tolerated: impl FnMut(usize),
) -> Result<Vec<Canonical>, SyncError> {
    let mut out = Vec::new();
    // The source row has every carry; the target row only those that decide.
    let mut next = 0;
    for (at, carry) in table.carries.iter().enumerate() {
        let (true, Some(comparison)) = (carry.decides(), carry.comparison()) else {
            continue;
        };
        let (codec, at) = if from_source {
            (&comparison.source, at)
        } else {
            next += 1;
            (&comparison.target, next - 1)
        };
        let cell = cells.get(at).unwrap_or(&CellValue::Null);
        let encoded = codec.encode(cell).map_err(|_| {
            fault(
                &table.table.source,
                &carry.source.name,
                Unwritable::NotExact,
            )
        })?;
        if encoded.tolerated {
            tolerated(out.len());
        }
        out.push(encoded.value);
    }
    Ok(out)
}

/// Where each key column stands among the columns that decide.
pub(super) fn key_places(table: &Resolved) -> Vec<usize> {
    let decides: Vec<usize> = table
        .carries
        .iter()
        .enumerate()
        .filter(|(_, carry)| carry.decides())
        .map(|(at, _)| at)
        .collect();
    table
        .key
        .iter()
        .filter_map(|key| decides.iter().position(|at| at == key))
        .collect()
}

/// Digest of the key; of the whole row where there is none.
pub(super) fn key_digest(places: &[usize], values: &[Canonical], row: Hash) -> Option<Hash> {
    if places.is_empty() {
        return Some(row);
    }
    let key: Vec<&Canonical> = places.iter().map(|at| &values[*at]).collect();
    key.iter()
        .all(|value| value.is_some())
        .then(|| row_digest(key))
}

// ----------------------------------------------------------------- passes

/// A circular foreign key to fill in once every row is there.
struct Fill {
    table: usize,
    params: Vec<SqlParam>,
}

struct Writing<'a> {
    sink: &'a mut dyn TransferSink,
    fills: Vec<Fill>,
}

struct Job<'a> {
    ends: &'a Ends,
    sessions: &'a Sessions,
    salt: [u8; 16],
    cancel: &'a CancellationToken,
    on: &'a OnStep,
}

impl Job<'_> {
    fn db(&self) -> DatabaseType {
        self.ends.target.profile.database_type
    }

    fn dialect(&self) -> Dialect {
        self.ends.target.dialect
    }

    fn step(&self, phase: Phase, table: &Resolved, rows: u64) {
        (self.on)(Step {
            phase,
            table: table.table.target.to_string(),
            rows,
        });
    }

    fn stopped(&self) -> Result<(), SyncError> {
        if self.cancel.is_cancelled() {
            Err(ReadError::Cancelled.into())
        } else {
            Ok(())
        }
    }

    /// The target's rows, by key.
    async fn known(&self, table: &Resolved, room: &mut usize) -> Result<KnownRows, SyncError> {
        let mut rows = KnownRows::new();
        let places = key_places(table);
        let decides: Vec<&Carry> = table.carries.iter().filter(|c| c.decides()).collect();
        let mut puller = Puller::open(
            &self.ends.target,
            &self.sessions.target(),
            &table.read_target,
            self.cancel,
        )
        .await?;
        while let Some(batch) = puller.next(self.cancel).await? {
            for cells in &batch {
                let found = self.known_row(table, &places, &decides, cells, rows.len());
                let kept = match found {
                    Ok(_) if *room == 0 => Err(too_large(&table.table.target)),
                    Ok((key, _)) if rows.contains_key(&key) => Err(bad_key(&table.table.target)),
                    other => other,
                };
                match kept {
                    Ok((key, known)) => {
                        *room -= 1;
                        rows.insert(key, known);
                    }
                    Err(error) => {
                        puller.stop().await;
                        return Err(error);
                    }
                }
            }
            self.step(Phase::Reading, table, rows.len() as u64);
        }
        Ok(rows)
    }

    fn known_row(
        &self,
        table: &Resolved,
        places: &[usize],
        decides: &[&Carry],
        cells: &[CellValue],
        so_far: usize,
    ) -> Result<(Hash, Known), SyncError> {
        let values = canonical(table, cells, false)?;
        let row = row_digest(&values);
        let key = key_digest(places, &values, row).ok_or_else(|| bad_key(&table.table.target))?;
        let mut params = Vec::with_capacity(places.len());
        for at in places {
            let carry = decides[*at];
            let comparison = carry
                .comparison()
                .ok_or_else(|| bad_key(&table.table.target))?;
            params.push(
                comparison
                    .again
                    .param(&cells[*at])
                    .map_err(|why| fault(&table.table.target, &carry.target.name, why))?,
            );
        }
        let shown = (so_far < SHOWN_ROWS).then(|| {
            decides
                .iter()
                .zip(cells)
                .zip(&values)
                .map(|((carry, cell), value)| (row_digest([value]), show(cell, carry)))
                .collect()
        });
        Ok((
            key,
            Known {
                row,
                seen: false,
                key: params,
                shown,
            },
        ))
    }

    /// Read the source, decide on every row, and write it if there is a sink.
    /// `known` is `None` where every row is new.
    async fn pass(
        &self,
        table: &Resolved,
        place: usize,
        known: Option<&mut KnownRows>,
        writing: Option<&mut Writing<'_>>,
        samples: &mut Vec<Sample>,
    ) -> Result<Wrote, SyncError> {
        let mut puller = Puller::open(
            &self.ends.source,
            &self.sessions.source(),
            &table.read_source,
            self.cancel,
        )
        .await?;
        let result = self
            .rows(&mut puller, table, place, known, writing, samples)
            .await;
        if result.is_err() {
            puller.stop().await;
        }
        result
    }

    async fn rows(
        &self,
        puller: &mut Puller,
        table: &Resolved,
        place: usize,
        mut known: Option<&mut KnownRows>,
        mut writing: Option<&mut Writing<'_>>,
        samples: &mut Vec<Sample>,
    ) -> Result<Wrote, SyncError> {
        let (db, dialect) = (self.db(), self.dialect());
        let places = key_places(table);
        let set = updated(table);
        let waits = deferred(table);
        let update = update_sql(db, dialect, table, &set);
        let most = rows_at_once(db, dialect, table);
        let full = insert_sql(db, dialect, table, most);
        let mut waiting: Vec<SqlParam> = Vec::new();
        let mut waiting_rows = 0;
        let mut wrote = Wrote {
            source: table.table.source.to_string(),
            target: table.table.target.to_string(),
            ..Wrote::default()
        };
        let mut checksum = RangeChecksum::default();
        let mut shown = [0usize; 2];
        while let Some(batch) = puller.next(self.cancel).await? {
            for cells in &batch {
                wrote.read += 1;
                let values = canonical(table, cells, true)?;
                let digest = row_digest(&values);
                checksum.add(&digest);
                let before = match known.as_deref_mut() {
                    None => None,
                    Some(rows) => {
                        let key = key_digest(&places, &values, digest)
                            .ok_or_else(|| bad_key(&table.table.source))?;
                        rows.get_mut(&key)
                    }
                };
                let mut params = self.params(table, cells)?;
                if let Some(before) = before {
                    if before.seen {
                        return Err(bad_key(&table.table.source));
                    }
                    before.seen = true;
                    if before.row == digest {
                        wrote.unchanged += 1;
                        continue;
                    }
                    wrote.changed += 1;
                    if shown[1] < SAMPLES {
                        shown[1] += 1;
                        samples.push(changed_sample(table, cells, &values, before));
                    }
                    let Some(writing) = writing.as_deref_mut() else {
                        continue;
                    };
                    // The target's own spelling: the source may write the same
                    // key with other padding or, if tolerated, in another case.
                    let key = before.key.clone();
                    if !set.is_empty() {
                        let mut all: Vec<SqlParam> =
                            set.iter().map(|at| params[*at].clone()).collect();
                        all.extend_from_slice(&key);
                        let done = self.execute(writing.sink, &update, &all).await?;
                        self.exactly(table, done, 1)?;
                    }
                    if !waits.is_empty() {
                        let mut all: Vec<SqlParam> =
                            waits.iter().map(|at| params[*at].clone()).collect();
                        all.extend(key);
                        writing.fills.push(Fill {
                            table: place,
                            params: all,
                        });
                    }
                    continue;
                }
                wrote.added += 1;
                if shown[0] < SAMPLES {
                    shown[0] += 1;
                    samples.push(added_sample(table, cells));
                }
                let Some(writing) = writing.as_deref_mut() else {
                    continue;
                };
                if waits.iter().any(|at| params[*at] != SqlParam::Null) {
                    let mut all: Vec<SqlParam> = waits
                        .iter()
                        .map(|at| std::mem::replace(&mut params[*at], SqlParam::Null))
                        .collect();
                    all.extend(table.key.iter().map(|at| params[*at].clone()));
                    writing.fills.push(Fill {
                        table: place,
                        params: all,
                    });
                }
                waiting.append(&mut params);
                waiting_rows += 1;
                if waiting_rows == most {
                    let done = self.execute(writing.sink, &full, &waiting).await?;
                    self.exactly(table, done, waiting_rows)?;
                    waiting.clear();
                    waiting_rows = 0;
                }
            }
            let phase = if writing.is_some() {
                Phase::Writing
            } else {
                Phase::Reading
            };
            self.step(phase, table, wrote.read);
        }
        if let (Some(writing), true) = (writing, waiting_rows > 0) {
            let rest = insert_sql(db, dialect, table, waiting_rows);
            let done = self.execute(writing.sink, &rest, &waiting).await?;
            self.exactly(table, done, waiting_rows)?;
        }
        wrote.source_checksum = Some(checksum);
        Ok(wrote)
    }

    fn params(&self, table: &Resolved, cells: &[CellValue]) -> Result<Vec<SqlParam>, SyncError> {
        table
            .carries
            .iter()
            .enumerate()
            .map(|(at, carry)| {
                let cell = cells.get(at).unwrap_or(&CellValue::Null);
                let made = match &carry.how {
                    How::Compared(c) => c.writer.param(cell),
                    How::Copied(writer) => writer.param(cell),
                    How::Masked(mask) => Ok(masked(mask, &carry.target.ty, &self.salt, cell)),
                };
                made.map_err(|why| fault(&table.table.source, &carry.source.name, why))
            })
            .collect()
    }

    async fn execute(
        &self,
        sink: &mut dyn TransferSink,
        sql: &str,
        params: &[SqlParam],
    ) -> Result<u64, SyncError> {
        sink.execute(sql, params)
            .await
            .map_err(|error| SyncError::Write(self.clean(sql, &error.to_string())))
    }

    /// A server's error on a write without the stored values it may quote.
    /// PostgreSQL quotes the whole row that broke a rule, also the columns the
    /// statement does not name, so every write counts as one that reads `*`.
    fn clean(&self, sql: &str, message: &str) -> String {
        [&self.ends.source, &self.ends.target]
            .iter()
            .fold(message.to_string(), |text, side| {
                mask_error_values_from(
                    Some(side.profile.database_type),
                    &side.masking,
                    &side.profile.masking,
                    "*",
                    sql,
                    &text,
                )
            })
    }

    fn exactly(&self, table: &Resolved, done: u64, rows: usize) -> Result<(), SyncError> {
        // SQL Server adds what a trigger writes to the count. The others count
        // the statement's own rows, and fewer means a trigger dropped some.
        let sent = rows as u64;
        let adds = table.has_triggers && self.dialect() == Dialect::SqlServer;
        if done == sent || adds && done > sent {
            return Ok(());
        }
        Err(SyncError::Data(say(
            "services.sync.target_moved",
            "{table_name}: the number of rows written is not the number sent. The target may have changed during the run.",
            &[("table_name", &table.table.target.to_string())],
        )))
    }

    /// Rows a Replace would remove.
    async fn count(&self, table: &Resolved) -> Result<u64, SyncError> {
        let sql = format!(
            "SELECT {} FROM {}",
            if self.dialect() == Dialect::SqlServer {
                "COUNT_BIG(*)"
            } else {
                "COUNT(*)"
            },
            target_table(table, self.dialect())
        );
        let count = self
            .ends
            .target
            .scalar(&self.sessions.target(), &sql, self.cancel)
            .await?;
        count
            .and_then(|n| n.parse().ok())
            .ok_or(SyncError::Read(ReadError::Incomplete(
                Incomplete::EndedEarly,
            )))
    }

    /// Everything on the target that the writing depends on, before it.
    async fn before(
        &self,
        tables: &[Resolved],
    ) -> Result<(Vec<Option<KnownRows>>, Vec<u64>), SyncError> {
        let mut room = MOST_ROWS;
        let mut known = Vec::new();
        let mut replaced = Vec::new();
        for table in tables {
            let replaces = table.table.mode == Mode::Replace;
            replaced.push(if replaces && !table.empty {
                self.count(table).await?
            } else {
                0
            });
            known.push(if replaces || table.empty {
                None
            } else {
                Some(self.known(table, &mut room).await?)
            });
        }
        Ok((known, replaced))
    }
}

fn added_sample(table: &Resolved, cells: &[CellValue]) -> Sample {
    let shown = |at: usize| {
        show(
            cells.get(at).unwrap_or(&CellValue::Null),
            &table.carries[at],
        )
    };
    Sample {
        action: Action::Add,
        key: table.key.iter().map(|at| shown(*at)).collect(),
        cells: table
            .carries
            .iter()
            .enumerate()
            .map(|(at, carry)| Change {
                column: carry.target.name.clone(),
                before: None,
                after: Some(shown(at)),
            })
            .collect(),
    }
}

/// The columns that differ; none are named where the old values were not kept.
fn changed_sample(
    table: &Resolved,
    cells: &[CellValue],
    values: &[Canonical],
    before: &Known,
) -> Sample {
    let decides = table
        .carries
        .iter()
        .enumerate()
        .filter(|(_, c)| c.decides());
    let mut changes = Vec::new();
    let old = before.shown.iter().flatten();
    for (((at, carry), value), (digest, text)) in decides.zip(values).zip(old) {
        if *digest != row_digest([value]) {
            changes.push(Change {
                column: carry.target.name.clone(),
                before: Some(text.clone()),
                after: Some(show(cells.get(at).unwrap_or(&CellValue::Null), carry)),
            });
        }
    }
    let mut sample = added_sample(table, cells);
    sample.action = Action::Change;
    sample.cells = changes;
    sample
}

fn removed_sample(table: &Resolved, known: &Known) -> Sample {
    let decides: Vec<&Carry> = table.carries.iter().filter(|c| c.decides()).collect();
    let key = table
        .key
        .iter()
        .zip(&known.key)
        .map(|(at, param)| {
            let cell = match param {
                SqlParam::Null => CellValue::Null,
                SqlParam::Bool(v) => CellValue::Bool(*v),
                SqlParam::I64(v) => CellValue::I64(*v),
                SqlParam::F64(v) => CellValue::F64(*v),
                SqlParam::String(v) => CellValue::String(v.clone()),
                SqlParam::Bytes(v) => CellValue::Bytes(v.clone()),
            };
            show(&cell, &table.carries[*at])
        })
        .collect();
    Sample {
        action: Action::Remove,
        key,
        cells: decides
            .iter()
            .zip(known.shown.iter().flatten())
            .map(|(carry, (_, text))| Change {
                column: carry.target.name.clone(),
                before: Some(text.clone()),
                after: None,
            })
            .collect(),
    }
}

fn unseen(rows: &KnownRows) -> impl Iterator<Item = &Known> {
    rows.values().filter(|row| !row.seen)
}

/// The dry run: every row is read and judged, and nothing is written.
pub async fn preview(
    found: &Found,
    plan: &SyncPlan,
    ends: &Ends,
    cancel: &CancellationToken,
    on: &OnStep,
) -> Result<Preview, SyncError> {
    let resolution = found.resolve(plan, ends, &[]);
    if !resolution.blockers.is_empty() {
        return Err(SyncError::Refused(resolution.blockers));
    }
    let sessions = Sessions::new(ends);
    let job = Job {
        ends,
        sessions: &sessions,
        salt: *uuid::Uuid::new_v4().as_bytes(),
        cancel,
        on,
    };
    let (mut known, replaced) = job.before(&resolution.tables).await?;
    let mut out = Preview::default();
    for (at, table) in resolution.tables.iter().enumerate() {
        let mut samples = Vec::new();
        let mut counts = job
            .pass(table, at, known[at].as_mut(), None, &mut samples)
            .await?;
        counts.removed = replaced[at];
        if let Some(rows) = &known[at] {
            let extra = unseen(rows).count() as u64;
            if table.table.mode == Mode::Mirror {
                counts.removed = extra;
                samples.extend(
                    unseen(rows)
                        .take(REMOVALS_LISTED)
                        .map(|row| removed_sample(table, row)),
                );
            } else {
                counts.kept = extra;
            }
        }
        out.tables.push(TablePreview {
            source: table.table.source.to_string(),
            target: table.table.target.to_string(),
            creates: table.create.is_some(),
            counts,
            samples,
        });
    }
    Ok(out)
}

// --------------------------------------------------------------- the run

/// Write what the plan says and prove it. `removals` is how many rows the
/// person agreed to lose; one more and everything is rolled back. The caller
/// has checked [`super::guard`].
///
/// An error means nothing was sent to the target. Once something was, the
/// answer is a receipt that says how far it came.
pub async fn apply(
    plan: &SyncPlan,
    ends: &Ends,
    sink: &mut dyn TransferSink,
    removals: u64,
    cancel: &CancellationToken,
    on: &OnStep,
) -> Result<Receipt, SyncError> {
    let schemas = (&plan.source.schemas[..], &plan.target.schemas[..]);
    let query = plan.query.as_deref();
    let mut found = look(ends, schemas, query, cancel).await?;
    let mut resolution = found.resolve(plan, ends, &[]);
    if !resolution.blockers.is_empty() {
        return Err(SyncError::Refused(resolution.blockers));
    }
    let sessions = Sessions::new(ends);
    let job = Job {
        ends,
        sessions: &sessions,
        salt: *uuid::Uuid::new_v4().as_bytes(),
        cancel,
        on,
    };
    job.allowed(&resolution, plan.lock_target)?;
    let mut receipt = Receipt {
        version: RECEIPT_VERSION,
        produced_by: String::new(),
        seal: String::new(),
        plan: plan.clone(),
        started_at: proof::now(),
        finished_at: String::new(),
        state: State::Nothing,
        error: None,
        cancelled: false,
        locked: false,
        made: Vec::new(),
        tables: Vec::new(),
        notes: Vec::new(),
        proof: None,
        query_proof: None,
        proof_error: None,
    };
    let mut fresh = Vec::new();
    for table in &resolution.tables {
        let Some(create) = &table.create else {
            continue;
        };
        if let Err(error) = job.execute(sink, create, &[]).await {
            receipt.stop(&error);
            return Ok(receipt);
        }
        fresh.push(table.table.target.clone());
        receipt.made.push(table.table.target.to_string());
    }
    if !fresh.is_empty() {
        // The real columns of the new tables, in place of the expected ones.
        found = match look(ends, schemas, query, cancel).await {
            Ok(found) => found,
            Err(error) => {
                receipt.stop(&error);
                return Ok(receipt);
            }
        };
        resolution = found.resolve(plan, ends, &fresh);
        if !resolution.blockers.is_empty() {
            receipt.stop(&SyncError::Refused(resolution.blockers));
            return Ok(receipt);
        }
    }
    if let Err(error) = job
        .write(&resolution.tables, plan, sink, removals, &mut receipt)
        .await
    {
        receipt.stop(&error);
        return Ok(receipt);
    }
    receipt.notes = job.move_numbers(&resolution.tables, sink, &receipt).await;
    prove(&mut receipt, &found, &resolution, ends, cancel, on).await;
    receipt.finished_at = proof::now();
    Ok(receipt)
}

impl Job<'_> {
    /// The connection's own policy on every kind of statement to be sent.
    fn allowed(&self, resolution: &Resolution, locks: bool) -> Result<(), SyncError> {
        let (db, dialect) = (self.db(), self.dialect());
        for table in &resolution.tables {
            let mut all = vec![insert_sql(db, dialect, table, 1)];
            all.extend(table.create.clone());
            if locks {
                all.extend(lock::statements(dialect, &[target_table(table, dialect)]));
            }
            if !table.key.is_empty() {
                all.push(delete_sql(db, dialect, table));
            }
            for sql in all {
                check_connection_policy_for(&self.ends.target.profile, &sql).map_err(|error| {
                    SyncError::Refused(vec![DisplayMessage::raw(error.to_string())])
                })?;
            }
        }
        Ok(())
    }

    async fn write(
        &self,
        tables: &[Resolved],
        plan: &SyncPlan,
        sink: &mut dyn TransferSink,
        removals: u64,
        receipt: &mut Receipt,
    ) -> Result<(), SyncError> {
        let settings: &[&str] = match self.dialect() {
            Dialect::MySql => &[
                "SET SESSION sql_mode = CONCAT(@@SESSION.sql_mode, ',STRICT_ALL_TABLES,NO_AUTO_VALUE_ON_ZERO')",
                "SET SESSION time_zone = '+00:00'",
            ],
            Dialect::Oracle => &["ALTER SESSION SET NLS_NUMERIC_CHARACTERS = '.,'"],
            _ => &[],
        };
        for sql in settings {
            self.execute(sink, sql, &[]).await?;
        }
        if plan.lock_target {
            self.lock(tables, sink).await?;
            receipt.locked = true;
        }
        let read = self.before(tables).await.and_then(|read| {
            too_many(read.1.iter().sum(), removals)?;
            Ok(read)
        });
        let (mut known, replaced) = match read {
            Ok(read) => read,
            Err(error) => {
                if plan.lock_target {
                    // Nothing was written, whatever becomes of this.
                    let _ = sink.rollback().await;
                }
                return Err(error);
            }
        };
        if plan.commit == Commit::PerTable {
            for (at, table) in tables.iter().enumerate() {
                self.begin(sink).await?;
                let result = {
                    let mut writing = Writing {
                        sink: &mut *sink,
                        fills: Vec::new(),
                    };
                    self.pass(
                        table,
                        at,
                        known[at].as_mut(),
                        Some(&mut writing),
                        &mut Vec::new(),
                    )
                    .await
                };
                match result {
                    Ok(mut wrote) => {
                        wrote.kept = known[at].as_ref().map_or(0, |r| unseen(r).count() as u64);
                        self.save(sink, receipt).await?;
                        wrote.saved = true;
                        receipt.tables.push(wrote);
                        receipt.state = State::Part;
                    }
                    Err(error) => {
                        let back = sink.rollback().await.is_ok();
                        if !back {
                            receipt.state = State::Unknown;
                        } else if table.no_rollback {
                            receipt.state = State::Part;
                        } else if receipt.tables.is_empty() {
                            receipt.state = State::RolledBack;
                        }
                        return Err(error);
                    }
                }
            }
            receipt.state = State::Saved;
            return Ok(());
        }
        if !plan.lock_target {
            self.begin(sink).await?;
        }
        let mut done = Vec::new();
        let result = self
            .write_all(tables, &mut known, (&replaced, removals), sink, &mut done)
            .await;
        receipt.tables = done;
        if let Err(error) = result {
            receipt.state = if sink.rollback().await.is_err() {
                State::Unknown
            } else if tables.iter().any(|t| t.no_rollback) {
                State::Part
            } else {
                State::RolledBack
            };
            return Err(error);
        }
        self.save(sink, receipt).await?;
        for table in &mut receipt.tables {
            table.saved = true;
        }
        receipt.state = State::Saved;
        Ok(())
    }

    /// Begin the transaction and lock every target table in it. An error
    /// means that no lock is held and nothing was changed.
    async fn lock(
        &self,
        tables: &[Resolved],
        sink: &mut dyn TransferSink,
    ) -> Result<(), SyncError> {
        let dialect = self.dialect();
        let refused = |error: SyncError| {
            if error.is_cancelled() {
                return error;
            }
            SyncError::Data(lock::not_taken(&error.to_string()))
        };
        (self.on)(Step {
            phase: Phase::Locking,
            table: String::new(),
            rows: 0,
        });
        if matches!(dialect, Dialect::Postgres | Dialect::MySql) {
            let target = &self.ends.target;
            let version = target
                .scalar(&self.sessions.target(), "SELECT version()", self.cancel)
                .await?
                .unwrap_or_default();
            if lock::other_server(&version) {
                return Err(SyncError::Data(lock::no_way_on(&version)));
            }
        }
        for sql in lock::settings(dialect) {
            self.execute(sink, &sql, &[]).await.map_err(refused)?;
        }
        self.begin(sink).await.map_err(refused)?;
        let names: Vec<String> = tables.iter().map(|t| target_table(t, dialect)).collect();
        let mut result = Ok(());
        for sql in lock::statements(dialect, &names) {
            result = self.execute(sink, &sql, &[]).await.and(self.stopped());
            if result.is_err() {
                break;
            }
        }
        if let Err(error) = result {
            let _ = sink.rollback().await;
            return Err(refused(error));
        }
        Ok(())
    }

    async fn begin(&self, sink: &mut dyn TransferSink) -> Result<(), SyncError> {
        self.stopped()?;
        sink.begin()
            .await
            .map_err(|error| SyncError::Write(error.to_string()))
    }

    /// A commit whose answer is lost may or may not have happened.
    async fn save(
        &self,
        sink: &mut dyn TransferSink,
        receipt: &mut Receipt,
    ) -> Result<(), SyncError> {
        (self.on)(Step {
            phase: Phase::Saving,
            table: String::new(),
            rows: 0,
        });
        sink.commit().await.map_err(|error| {
            receipt.state = State::Unknown;
            SyncError::Write(self.clean("", &error.to_string()))
        })
    }

    async fn write_all(
        &self,
        tables: &[Resolved],
        known: &mut [Option<KnownRows>],
        (counted, removals): (&[u64], u64),
        sink: &mut dyn TransferSink,
        done: &mut Vec<Wrote>,
    ) -> Result<(), SyncError> {
        let (db, dialect) = (self.db(), self.dialect());
        let mut removed = vec![0u64; tables.len()];
        let replaced = |t: &Resolved| t.table.mode == Mode::Replace && !t.empty;
        // Lists, not iterators: a filter held across an await is not `Send`.
        let emptied: Vec<_> = tables
            .iter()
            .enumerate()
            .filter(|(_, t)| replaced(t))
            .collect();
        for (_, table) in &emptied {
            if let Some(sql) = loosen_sql(dialect, table) {
                self.execute(sink, &sql, &[]).await?;
            }
        }
        // Children first.
        for (at, table) in emptied.into_iter().rev() {
            self.step(Phase::Removing, table, 0);
            let sql = empty_sql(dialect, &target_table(table, dialect), counted[at]);
            let count = self.execute(sink, &sql, &[]).await?;
            // SQL Server gives no count here; its statement checked the number.
            removed[at] = if dialect == Dialect::SqlServer {
                counted[at]
            } else {
                count
            };
            too_many(removed.iter().sum(), removals)?;
        }
        let mut writing = Writing {
            sink: &mut *sink,
            fills: Vec::new(),
        };
        for (at, table) in tables.iter().enumerate() {
            let mut wrote = self
                .pass(
                    table,
                    at,
                    known[at].as_mut(),
                    Some(&mut writing),
                    &mut Vec::new(),
                )
                .await?;
            wrote.removed = removed[at];
            done.push(wrote);
        }
        let fills = writing.fills;
        for fill in &fills {
            self.stopped()?;
            let table = &tables[fill.table];
            let sql = update_sql(db, dialect, table, &deferred(table));
            let count = self.execute(sink, &sql, &fill.params).await?;
            self.exactly(table, count, 1)?;
        }
        for (at, table) in tables.iter().enumerate() {
            if let Some(rows) = &known[at] {
                let extra = unseen(rows).count() as u64;
                if table.table.mode == Mode::Mirror {
                    removed[at] = extra;
                } else {
                    done[at].kept = extra;
                }
            }
        }
        too_many(removed.iter().sum(), removals)?;
        let mirrored = |t: &Resolved| t.table.mode == Mode::Mirror;
        let mirrors: Vec<_> = tables
            .iter()
            .enumerate()
            .filter(|(_, t)| mirrored(t))
            .collect();
        for &(at, table) in &mirrors {
            let (Some(rows), Some(loosen)) = (&known[at], loosen_sql(dialect, table)) else {
                continue;
            };
            let sql = format!("{loosen} WHERE {}", where_key(db, dialect, table, 1));
            for row in unseen(rows) {
                self.stopped()?;
                self.execute(sink, &sql, &row.key).await?;
            }
        }
        for (at, table) in mirrors.into_iter().rev() {
            let Some(rows) = &known[at] else { continue };
            let sql = delete_sql(db, dialect, table);
            for row in unseen(rows) {
                self.stopped()?;
                let count = self.execute(sink, &sql, &row.key).await?;
                self.exactly(table, count, 1)?;
                done[at].removed += 1;
            }
            self.step(Phase::Removing, table, done[at].removed);
        }
        Ok(())
    }

    /// PostgreSQL hands out numbers from a sequence that a copy does not
    /// touch. Not part of any transaction, so it comes after the commit.
    async fn move_numbers(
        &self,
        tables: &[Resolved],
        sink: &mut dyn TransferSink,
        receipt: &Receipt,
    ) -> Vec<String> {
        let dialect = self.dialect();
        let mut notes = Vec::new();
        let sequences: Vec<_> = tables
            .iter()
            .flat_map(|t| t.sequences.iter().map(move |s| (t, s)))
            .collect();
        for (table, sequence) in sequences {
            let added = receipt
                .tables
                .iter()
                .any(|w| w.target == table.table.target.to_string() && w.added > 0);
            let (true, Some(name)) = (added && sequence.increment > 0, &sequence.sequence) else {
                continue;
            };
            let name = dialect.table(&name.schema, &name.table);
            let sql = format!(
                "SELECT setval('{}'::regclass, GREATEST((SELECT MAX({})::bigint FROM {}), (SELECT last_value FROM {name})))",
                name.replace('\'', "''"),
                dialect.quote(&sequence.column),
                target_table(table, dialect),
            );
            if let Err(error) = self.execute(sink, &sql, &[]).await {
                notes.push(format!(
                    "{}.{}: {error}",
                    table.table.target, sequence.column
                ));
            }
        }
        notes
    }
}

fn too_many(found: u64, allowed: u64) -> Result<(), SyncError> {
    if found <= allowed {
        return Ok(());
    }
    Err(SyncError::Data(say(
        "services.sync.too_many_removals",
        "This would remove {found_count} rows, and {allowed_count} were confirmed. Preview it again.",
        &[
            ("found_count", &found.to_string()),
            ("allowed_count", &allowed.to_string()),
        ],
    )))
}
