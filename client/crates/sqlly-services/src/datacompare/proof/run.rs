//! The run: counts, totals, contents range by range, then structure.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use futures::StreamExt as _;
use sha2::{Digest as _, Sha256};
use sqlly_core::CellValue;
use tokio_util::sync::CancellationToken;

use super::canon::{Canonical, ColumnCodec, Decimal, FixedChar, cell_text, hex};
use super::catalog::{Column, Hidden, Table};
use super::checkpoint::{
    Checkpoint, Earlier, Mark, RangeResult, TableProgress as EarlierTable, TableStart, Writers,
};
use super::digest::{
    Hash, KeyOutcome, MarkStore, RangeChecksum, RowMark, compare, row_digest, text_digest_hex,
};
use super::doubt::{Doubt, DoubtAbout, acceptance};
use super::hints::explain;
use super::plan::{
    Endpoint, LeftOut, MAX_PARALLEL_TABLES, PLAN_VERSION, Plan, TableName, TablePair,
};
use super::reader::{
    ReadError, Side, SideCatalog, Throttle, cell, counter_sql, file_mark, open_writers_sql,
    place_sql, read_catalog, read_columns, stored_rows_sql, unchanged_since_sql,
};
use super::report::{
    Activity, CellDifference, ColumnReport, Example, ExampleKind, NotRun, REPORT_VERSION, Report,
    Shown, SideName, SideReport, StructureStatus, TableReport, Totals, Verdict,
};
use super::rules::{Kind, LargeObjects, PairRule, Tolerances, pair_rule};
use super::sql::{
    self, KeyRange, MAX_HASHED_COLUMNS, bounded_count_sql, can_hash, column_hash, hash_input,
    probe_sql, range_hash_sql, range_predicate, read_expr, split_ranges,
};
use super::structure::{self, NumberPosition, SideStructure};
use super::types::{Dialect, TypeClass};
use super::{catalog, hide, mapping};
use crate::masking::MASKED;
use crate::query::QueryExecutor;

/// Longest value copied into the report.
const SHOWN_CHARS: usize = 200;
/// Longest value kept whole while an explanation is looked for.
const EXPLAINED_BYTES: usize = 64 * 1024;
/// With a limit on rows per second, a server is never asked for a checksum of
/// more rows at once than the limit allows in this many seconds. A range that
/// holds more is read row by row.
const PACED_SECONDS: u64 = 10;
/// Total columns asked for in one statement; four expressions each.
const TOTALS_COLUMNS: usize = 50;

#[derive(Debug, Clone)]
pub enum Progress {
    ReadingCatalogs,
    TableStarted {
        table: usize,
    },
    Counted {
        table: usize,
        source: u64,
        target: u64,
    },
    /// Rows read so far, both sides together.
    Rows {
        table: usize,
        rows: u64,
    },
    /// Rows read so far of a second reading, and how many it will read. The
    /// first of these comes before any row.
    RowsAgain {
        table: usize,
        rows: u64,
        total: u64,
    },
    TableFinished {
        table: usize,
        report: Box<TableReport>,
    },
    CheckingStructure,
}

pub type OnProgress = Arc<dyn Fn(Progress) + Send + Sync>;

/// The current time as the report writes it.
pub fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// The connections a piece of work opened under names of its own. They close
/// when it is over, however it ends: done, failed, cancelled or dropped. The
/// pool would keep them for minutes, and the next check would open more, until
/// the server or this computer allows no further ones.
struct OwnSessions {
    name: String,
    queries: [Arc<dyn QueryExecutor>; 2],
}

impl OwnSessions {
    fn new(source: &Side, target: &Side) -> Self {
        let name = format!("migration-check-{}-", uuid::Uuid::new_v4());
        Self::named(name, source, target)
    }

    /// `name` has to end so that no other one starts with it.
    fn named(name: String, source: &Side, target: &Side) -> Self {
        Self {
            name,
            queries: [source.queries.clone(), target.queries.clone()],
        }
    }
}

impl Drop for OwnSessions {
    fn drop(&mut self) {
        for queries in &self.queries {
            queries.close_sessions(&self.name);
        }
    }
}

/// Read what both databases hold, at the same time.
pub async fn read_both(
    source: (&Side, &[String]),
    target: (&Side, &[String]),
    cancel: &CancellationToken,
) -> Result<(SideCatalog, SideCatalog), ReadError> {
    let own = OwnSessions::new(source.0, target.0);
    let (source_session, target_session) = (format!("{}s", own.name), format!("{}t", own.name));
    let (a, b) = tokio::join!(
        read_catalog(source.0, source.1, &source_session, cancel),
        read_catalog(target.0, target.1, &target_session, cancel),
    );
    Ok((a?, b?))
}

/// Map everything on the source to its partner on the target.
pub fn plan_for(source: (&SideCatalog, Endpoint), target: (&SideCatalog, Endpoint)) -> Plan {
    let mut found = mapping::map_tables(&source.0.catalog, &target.0.catalog);
    found.source_left_out.extend_from_slice(&source.0.unread);
    found.target_left_out.extend_from_slice(&target.0.unread);
    Plan {
        version: PLAN_VERSION,
        name: String::new(),
        source: source.1,
        target: target.1,
        tolerances: Tolerances::default(),
        limits: super::plan::Limits::default(),
        structure: true,
        server_checksums: true,
        values_in_report: true,
        accepted_unknowns: Vec::new(),
        tables: found.tables,
        source_left_out: found.source_left_out,
        target_left_out: found.target_left_out,
    }
}

pub async fn draft_plan(
    source: (&Side, Endpoint),
    target: (&Side, Endpoint),
    cancel: &CancellationToken,
) -> Result<Plan, ReadError> {
    let (a, b) = read_both(
        (source.0, &source.1.schemas),
        (target.0, &target.1.schemas),
        cancel,
    )
    .await?;
    Ok(plan_for((&a, source.1), (&b, target.1)))
}

/// Everything the table workers share.
struct Run {
    plan: Plan,
    source: Side,
    target: Side,
    source_catalog: SideCatalog,
    target_catalog: SideCatalog,
    /// Both connections lead to one database.
    same_database: bool,
    /// What the catalogs left open.
    questions: Vec<Doubt>,
    cancel: CancellationToken,
    checkpoint: Mutex<Checkpoint>,
    progress: OnProgress,
    session: String,
}

/// Run a validated plan. Failures of a single table are part of the report;
/// an error here means nothing could be compared at all.
pub async fn run(
    plan: Plan,
    source: Side,
    target: Side,
    checkpoint: Checkpoint,
    mut earlier: Earlier,
    cancel: CancellationToken,
    progress: OnProgress,
) -> Result<Report, ReadError> {
    let started_at = now();
    // Dropped after the guard below, so the readers are told to stop first.
    let own = OwnSessions::new(&source, &target);
    // Dropping this future (a closed window) stops the readers too.
    let cancel_on_drop = cancel.child_token();
    let _guard = cancel_on_drop.clone().drop_guard();
    let cancel = cancel_on_drop;

    progress(Progress::ReadingCatalogs);
    let (source_catalog, target_catalog) = read_both(
        (&source, &plan.source.schemas),
        (&target, &plan.target.schemas),
        &cancel,
    )
    .await?;
    let same = same_database((&source, &source_catalog), (&target, &target_catalog));
    let questions = open_questions(
        &plan,
        (&source, &source_catalog),
        (&target, &target_catalog),
    );
    let parallel = plan.limits.parallel_tables.clamp(1, MAX_PARALLEL_TABLES);
    let run = Arc::new(Run {
        same_database: same == Some(true),
        questions,
        source_catalog,
        target_catalog,
        plan,
        source,
        target,
        cancel,
        checkpoint: Mutex::new(checkpoint),
        progress,
        session: own.name.clone(),
    });

    let work: Vec<(usize, Option<EarlierTable>)> = (0..run.plan.tables.len())
        .map(|i| (i, earlier.tables.remove(&i)))
        .collect();
    let mut tables: Vec<(usize, TableReport)> = futures::stream::iter(work)
        .map(|(index, before)| {
            let run = run.clone();
            async move {
                let worker = run.clone();
                let report = tokio::spawn(async move { worker.table(index, before).await })
                    .await
                    .unwrap_or_else(|error| {
                        let pair = &run.plan.tables[index];
                        TableReport::not_run(
                            Some(pair.source.clone()),
                            Some(pair.target.clone()),
                            NotRun::Failed {
                                message: error.to_string(),
                            },
                        )
                    });
                (run.progress)(Progress::TableFinished {
                    table: index,
                    report: Box::new(report.clone()),
                });
                (index, report)
            }
        })
        .buffer_unordered(parallel)
        .collect()
        .await;
    tables.sort_by_key(|(index, _)| *index);
    let mut tables: Vec<TableReport> = tables.into_iter().map(|(_, report)| report).collect();
    tables.extend(run.uncovered());

    run.columns_again(&mut tables).await;

    let (structure_status, structure) = if !run.plan.structure {
        (StructureStatus::Off, Vec::new())
    } else if run.cancel.is_cancelled() {
        (StructureStatus::NotChecked, Vec::new())
    } else {
        (run.progress)(Progress::CheckingStructure);
        run.structure().await
    };

    let mut report = Report {
        version: REPORT_VERSION,
        produced_by: "SQLly".to_string(),
        plan_name: run.plan.name.clone(),
        plan_fingerprint: run.plan.fingerprint(),
        source: side_report(&run.source, &run.plan.source, &run.source_catalog),
        target: side_report(&run.target, &run.plan.target, &run.target_catalog),
        started_at,
        finished_at: now(),
        earlier_runs: earlier.started,
        cancelled: run.cancel.is_cancelled(),
        // The others are about tables, and in their reports.
        doubts: run
            .questions
            .iter()
            .filter(|doubt| doubt.about == DoubtAbout::MissingTables)
            .cloned()
            .collect(),
        outcome: super::report::Outcome::NotProven,
        tolerances: run.plan.tolerances.clone(),
        tables,
        structure_status,
        structure,
        values_included: run.plan.values_in_report,
    };
    report.outcome = report.decide();
    Ok(report)
}

/// A side as it was opened, not as the plan names it.
fn side_report(side: &Side, endpoint: &Endpoint, catalog: &SideCatalog) -> SideReport {
    let profile = &side.profile;
    let file = side.dialect == Dialect::Sqlite;
    SideReport {
        connection: profile.name.clone(),
        engine: profile.database_type.display_name().to_string(),
        database: profile.database.clone().unwrap_or_default(),
        server: if file {
            profile.server.clone()
        } else {
            format!("{}:{}", profile.server.trim(), profile.port)
        },
        login: profile
            .authentication
            .username()
            .filter(|_| !file)
            .unwrap_or_default()
            .to_string(),
        indirect: is_indirect(side),
        schemas: endpoint.schemas.clone(),
        schemas_read: schemas_of(&catalog.catalog),
    }
}

fn is_indirect(side: &Side) -> bool {
    let profile = &side.profile;
    profile.route != Default::default()
        || !profile.transport.is_empty()
        || profile.ssh_tunnel.is_some()
        || profile.tunnel_profile.is_some()
}

/// Whether both sides are one database. `None` when that cannot be told.
fn same_database(a: (&Side, &SideCatalog), b: (&Side, &SideCatalog)) -> Option<bool> {
    let dialect = a.0.dialect;
    if dialect != b.0.dialect {
        return Some(false);
    }
    // One address and one database, reached the same way, need no asking.
    let address = |side: &Side| {
        let profile = &side.profile;
        let route = (
            profile.transport.clone(),
            profile.ssh_tunnel.clone(),
            profile.tunnel_profile,
        );
        let place = (
            profile.server.trim().to_lowercase(),
            profile.port,
            profile.database.clone().filter(|name| !name.is_empty()),
        );
        (place, format!("{:?}", profile.route), route)
    };
    let (x, y) = (address(a.0), address(b.0));
    if x == y && (x.0.2.is_some() || dialect == Dialect::Sqlite) {
        return Some(true);
    }
    a.1.identity.is_same(dialect, &b.1.identity)
}

/// What the catalogs leave open about the two sides, with what the plan
/// accepts of it. On SQL Server row policies are not among it: how many rows a
/// table stores can still settle that.
pub fn open_questions(
    plan: &Plan,
    source: (&Side, &SideCatalog),
    target: (&Side, &SideCatalog),
) -> Vec<Doubt> {
    let mut out = Vec::new();
    let mut ask = |about, side, detail: String| {
        let one = acceptance(about, side, &source.0.profile, &target.0.profile);
        out.push(Doubt {
            about,
            side,
            accepted: plan.accepts(&one),
            detail,
        });
    };
    for (name, (side, catalog)) in [(SideName::Source, source), (SideName::Target, target)] {
        if let Some(grants) = &catalog.redaction_grants {
            ask(DoubtAbout::Redaction, Some(name), grants.clone());
        }
        if catalog.row_policies_unknown && side.dialect != Dialect::SqlServer {
            ask(DoubtAbout::RowFilters, Some(name), String::new());
        }
        if catalog.tables_may_be_missing || !catalog.schemas_unseen.is_empty() {
            ask(
                DoubtAbout::MissingTables,
                Some(name),
                catalog.schemas_unseen.join(", "),
            );
        }
    }
    // Tables of different names are different tables even in one database.
    if plan.tables.iter().any(|pair| pair.source == pair.target)
        && same_database(source, target).is_none()
    {
        ask(DoubtAbout::Identity, None, String::new());
    }
    out
}

fn schemas_of(catalog: &catalog::Catalog) -> Vec<String> {
    let mut schemas: Vec<String> = catalog
        .tables
        .iter()
        .map(|t| t.name.schema.clone())
        .filter(|s| !s.is_empty())
        .collect();
    schemas.sort();
    schemas.dedup();
    schemas
}

/// One compared column pair.
struct Compared {
    /// Position in the plan's column list.
    at: usize,
    source: Column,
    target: Column,
    rule: PairRule,
    both_fixed: bool,
    either_fixed: bool,
    is_key: bool,
}

/// What one side needs to read a table.
#[derive(Clone)]
struct Reading {
    side: Side,
    session: String,
    table: String,
    columns: Vec<String>,
    codecs: Vec<ColumnCodec>,
    /// Positions of the key among the compared columns.
    key: Vec<usize>,
    /// Compared columns whose values a masking rule keeps to itself.
    hidden: Vec<bool>,
    range_column: Option<String>,
}

struct EncodedRow {
    mark: RowMark,
    values: Vec<Canonical>,
}

impl Reading {
    /// The same on a connection of its own, for one phase of a table. A
    /// connection may keep a transaction open (`autocommit = 0` in its startup
    /// SQL) and go on showing the table as it was at the first statement. So
    /// the mark is taken before the connection that reads is opened, and
    /// whether something changed since is asked on one opened after.
    fn phase(&self, name: &str) -> Arc<Self> {
        Arc::new(Self {
            session: format!("{}-{name}-", self.session),
            ..self.clone()
        })
    }

    fn select(&self, range: &KeyRange) -> String {
        let columns: Vec<String> = self
            .columns
            .iter()
            .enumerate()
            .map(|(i, expr)| format!("{expr} AS c{i}"))
            .collect();
        format!(
            "SELECT {} FROM {}{}",
            columns.join(", "),
            self.table,
            self.predicate(range)
        )
    }

    fn predicate(&self, range: &KeyRange) -> String {
        self.range_column
            .as_ref()
            .map_or_else(String::new, |column| range_predicate(column, range))
    }

    fn encode(&self, row: &[CellValue], tolerated: &mut [u64]) -> Result<EncodedRow, ReadError> {
        if row.len() != self.codecs.len() {
            return Err(ReadError::Failed(format!(
                "a row came back with {} columns instead of {}",
                row.len(),
                self.codecs.len()
            )));
        }
        let mut values = Vec::with_capacity(row.len());
        for (i, (cell, codec)) in row.iter().zip(&self.codecs).enumerate() {
            let encoded = codec.encode(cell).map_err(|e| {
                let what = if self.hidden[i] { MASKED } else { &e.0 };
                ReadError::Failed(format!("a value could not be read: {what}"))
            })?;
            tolerated[i] += u64::from(encoded.tolerated);
            values.push(encoded.value);
        }
        let row = row_digest(&values);
        let key = if self.key.is_empty() {
            row
        } else {
            row_digest(self.key.iter().map(|i| &values[*i]))
        };
        Ok(EncodedRow {
            mark: RowMark { key, row },
            values,
        })
    }
}

/// Read one range of one side into row marks.
async fn read_marks(
    reading: Arc<Reading>,
    range: KeyRange,
    limit: usize,
    per_second: u64,
    cancel: CancellationToken,
    on_rows: Arc<dyn Fn(u64) + Send + Sync>,
) -> Result<(MarkStore, Vec<u64>), ReadError> {
    let mut store = MarkStore::new(limit);
    let mut tolerated = vec![0; reading.codecs.len()];
    let mut throttle = Throttle::new(per_second);
    reading
        .side
        .stream(
            &reading.session,
            &reading.select(&range),
            &cancel,
            &mut throttle,
            |rows| {
                for row in &rows {
                    store.push(reading.encode(row, &mut tolerated)?.mark)?;
                }
                on_rows(rows.len() as u64);
                Ok(())
            },
        )
        .await?;
    Ok((store, tolerated))
}

/// A value held while a difference is described.
struct Held {
    digest: Option<Hash>,
    whole: Option<Vec<u8>>,
    shown: Shown,
}

fn hold(value: &Canonical, kind: Kind, fixed: bool) -> Held {
    let Some(bytes) = value else {
        return Held {
            digest: None,
            whole: None,
            shown: Shown {
                text: None,
                length: 0,
                shortened: false,
            },
        };
    };
    let digest = Sha256::digest(bytes)[..16].try_into().expect("16 of 32");
    let visible = if fixed && bytes.ends_with(b"|") {
        &bytes[..bytes.len() - 1]
    } else {
        bytes
    };
    let shown = match std::str::from_utf8(visible) {
        Ok(text) if kind != Kind::Binary => {
            let length = text.chars().count();
            Shown {
                text: Some(text.chars().take(SHOWN_CHARS).collect()),
                length: length as u64,
                shortened: length > SHOWN_CHARS,
            }
        }
        _ => Shown {
            text: Some(format!(
                "0x{}",
                hex(&visible[..visible.len().min(SHOWN_CHARS / 2)])
            )),
            length: visible.len() as u64,
            shortened: visible.len() > SHOWN_CHARS / 2,
        },
    };
    Held {
        digest: Some(digest),
        whole: (bytes.len() <= EXPLAINED_BYTES).then(|| bytes.clone()),
        shown,
    }
}

/// Rows of the wanted keys, as found by the second read.
#[derive(Default)]
struct Found {
    /// How often each row digest occurs under the key.
    rows: HashMap<Hash, u64>,
    first: Option<Vec<Held>>,
}

async fn read_wanted(
    reading: Arc<Reading>,
    range: KeyRange,
    wanted: Arc<HashSet<Hash>>,
    kinds: Arc<Vec<(Kind, bool)>>,
    per_second: u64,
    cancel: CancellationToken,
) -> Result<HashMap<Hash, Found>, ReadError> {
    let mut found: HashMap<Hash, Found> = HashMap::new();
    let mut ignored = vec![0; reading.codecs.len()];
    reading
        .side
        .stream(
            &reading.session,
            &reading.select(&range),
            &cancel,
            &mut Throttle::new(per_second),
            |rows| {
                for row in &rows {
                    let row = reading.encode(row, &mut ignored)?;
                    if !wanted.contains(&row.mark.key) {
                        continue;
                    }
                    let entry = found.entry(row.mark.key).or_default();
                    *entry.rows.entry(row.mark.row).or_default() += 1;
                    if entry.first.is_none() {
                        entry.first = Some(
                            row.values
                                .iter()
                                .zip(kinds.iter())
                                .map(|(value, (kind, fixed))| hold(value, *kind, *fixed))
                                .collect(),
                        );
                    }
                }
                Ok(())
            },
        )
        .await?;
    Ok(found)
}

/// Await two spawned readers; if one fails the other is stopped.
async fn both<T: Send + 'static>(
    cancel: &CancellationToken,
    a: impl Future<Output = Result<T, ReadError>> + Send + 'static,
    b: impl Future<Output = Result<T, ReadError>> + Send + 'static,
    stop: CancellationToken,
) -> Result<(T, T), ReadError> {
    let _guard = stop.clone().drop_guard();
    let guarded = |task: tokio::task::JoinHandle<Result<T, ReadError>>| {
        let stop = stop.clone();
        async move {
            let result = task
                .await
                .unwrap_or_else(|error| Err(ReadError::Failed(error.to_string())));
            if result.is_err() {
                stop.cancel();
            }
            result
        }
    };
    let (a, b) = tokio::join!(guarded(tokio::spawn(a)), guarded(tokio::spawn(b)));
    match (a, b) {
        (Ok(a), Ok(b)) => Ok((a, b)),
        // The reader stopped on the other's account is not the cause.
        (Err(ReadError::Cancelled), Err(error)) | (Err(error), _) | (_, Err(error)) => {
            if cancel.is_cancelled() {
                Err(ReadError::Cancelled)
            } else {
                Err(error)
            }
        }
    }
}

/// Server checksums: how far they have proven themselves for this table.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Checksums {
    No,
    /// The probe agreed; the first range decides.
    OnTrial,
    Trusted,
}

struct TableWork {
    index: usize,
    columns: Arc<Vec<Compared>>,
    source: Arc<Reading>,
    target: Arc<Reading>,
}

impl Run {
    /// Tables nobody compared, so that none is forgotten.
    fn uncovered(&self) -> Vec<TableReport> {
        let mut out = Vec::new();
        for (is_source, catalog, left_out) in [
            (true, &self.source_catalog, &self.plan.source_left_out),
            (false, &self.target_catalog, &self.plan.target_left_out),
        ] {
            let in_plan = |name: &TableName| {
                self.plan.tables.iter().any(|pair| {
                    if is_source {
                        pair.source == *name
                    } else {
                        pair.target == *name
                    }
                })
            };
            let report = |table: &TableName, why| {
                let (a, b) = if is_source {
                    (Some(table.clone()), None)
                } else {
                    (None, Some(table.clone()))
                };
                TableReport::not_run(a, b, why)
            };
            out.extend(
                left_out
                    .iter()
                    .filter(|l| !in_plan(&l.table))
                    .map(|l| report(&l.table, NotRun::LeftOut { why: l.reason })),
            );
            let unknown =
                |name: &TableName| !in_plan(name) && !left_out.iter().any(|l| l.table == *name);
            out.extend(
                catalog
                    .catalog
                    .tables
                    .iter()
                    .map(|t| &t.name)
                    .filter(|t| unknown(t))
                    .map(|t| report(t, NotRun::NotInPlan)),
            );
            // Named even when the plan is older than they are.
            out.extend(
                catalog.unread.iter().filter(|l| unknown(&l.table)).map(
                    |LeftOut { table, reason }| report(table, NotRun::LeftOut { why: *reason }),
                ),
            );
        }
        out
    }

    async fn table(&self, index: usize, earlier: Option<EarlierTable>) -> TableReport {
        let pair = &self.plan.tables[index];
        let mut report = TableReport::not_run(
            Some(pair.source.clone()),
            Some(pair.target.clone()),
            NotRun::Cancelled,
        );
        if self.cancel.is_cancelled() {
            return report;
        }
        (self.progress)(Progress::TableStarted { table: index });
        // No table reads through a connection that another one used: it may
        // still show everything as it was back then.
        let own = self.table_sessions(index);
        let (kept, result) = match self.compare_table(index, pair, earlier, &mut report).await {
            Ok(Some(mut finished)) => {
                // The rules may be stricter now than when it was made.
                self.hide(&mut finished);
                return finished;
            }
            Ok(None) => {
                report.not_run = None;
                (true, Ok(()))
            }
            Err(why) => (false, Err(why)),
        };
        if let Err(why) = result {
            report.not_run = Some(why);
        }
        drop(own);
        self.hide(&mut report);
        report.finished_at = Some(now());
        report.conclude();
        if kept
            && let Err(error) = self
                .checkpoint
                .lock()
                .expect("checkpoint lock")
                .done(index, &report)
        {
            tracing::warn!(%error, "migration check resume file");
        }
        report
    }

    /// Whether a mask covers the pair on either side: both hold the same data.
    fn is_hidden(&self, tables: (&TableName, &TableName), columns: (&str, &str)) -> bool {
        let one = |side: &Side, table, column| {
            hide::is_hidden(&side.masking, &side.profile.masking, table, column)
        };
        one(&self.source, tables.0, columns.0) || one(&self.target, tables.1, columns.1)
    }

    fn hide(&self, report: &mut TableReport) {
        let (Some(source), Some(target)) = (&report.source, &report.target) else {
            return;
        };
        let hidden: Vec<bool> = report
            .columns
            .iter()
            .map(|c| self.is_hidden((source, target), (&c.source, &c.target)))
            .collect();
        hide::table(report, &hidden);
    }

    fn table_sessions(&self, index: usize) -> OwnSessions {
        let name = format!("{}{index}-", self.session);
        OwnSessions::named(name, &self.source, &self.target)
    }

    /// Fill `report`. `Some` is a finished report kept from an earlier run.
    async fn compare_table(
        &self,
        index: usize,
        pair: &TablePair,
        earlier: Option<EarlierTable>,
        report: &mut TableReport,
    ) -> Result<Option<TableReport>, NotRun> {
        let missing = |side| NotRun::TableMissing { side };
        let source_table = mapping::find_table(&self.source_catalog.catalog, &pair.source)
            .ok_or_else(|| missing(SideName::Source))?;
        let target_table = mapping::find_table(&self.target_catalog.catalog, &pair.target)
            .ok_or_else(|| missing(SideName::Target))?;
        if self.same_database && source_table.name == target_table.name {
            return Err(NotRun::SameTable);
        }
        for (side, side_name, catalog, table) in [
            (
                &self.source,
                SideName::Source,
                &self.source_catalog,
                source_table,
            ),
            (
                &self.target,
                SideName::Target,
                &self.target_catalog,
                target_table,
            ),
        ] {
            // SQL Server can say how many rows there are; see `hides_rows`.
            if side.dialect == Dialect::SqlServer {
                continue;
            }
            if catalog.hidden.rows.contains(&table.name) {
                return Err(NotRun::RowsHidden { side: side_name });
            }
        }
        report.doubts = self
            .questions
            .iter()
            .filter(|doubt| match doubt.about {
                DoubtAbout::MissingTables => false,
                DoubtAbout::Identity => source_table.name == target_table.name,
                _ => true,
            })
            .cloned()
            .collect();
        let tolerances = self.plan.tolerances_for(pair);
        report.tolerances = tolerances.clone();
        let columns = resolve_columns(
            pair,
            (source_table, target_table),
            (self.source.dialect, self.target.dialect),
            (&self.source_catalog.hidden, &self.target_catalog.hidden),
            tolerances,
            report,
        )?;
        let layout = layout(report);
        let work = self.work(index, pair, columns, tolerances, report);

        let before = (work.source.phase("before"), work.target.phase("before"));
        let marks = tokio::join!(
            self.mark(&before.0, &pair.source),
            self.mark(&before.1, &pair.target)
        );
        let marks = (marks.0.map_err(not_run)?, marks.1.map_err(not_run)?);
        let counts = self.counts(&work, &marks).await.map_err(not_run)?;
        report.source_rows = Some(counts.0);
        report.target_rows = Some(counts.1);
        (self.progress)(Progress::Counted {
            table: index,
            source: counts.0,
            target: counts.1,
        });
        for (reading, table, side, seen) in [
            (&work.source, source_table, SideName::Source, counts.0),
            (&work.target, target_table, SideName::Target, counts.1),
        ] {
            let doubt = self.hides_rows(reading, table, side, seen).await?;
            report.doubts.extend(doubt);
        }

        let mut earlier = earlier.unwrap_or_default();
        let same_data = match &earlier.start {
            // Only what is known to be untouched is kept. Where a server
            // cannot tell, the table is read again.
            Some(start)
                if start.layout == layout && (start.source_rows, start.target_rows) == counts =>
            {
                let (a, b) = tokio::join!(
                    self.still_holds(&before.0, &pair.source, &start.source_mark, &marks.0),
                    self.still_holds(&before.1, &pair.target, &start.target_mark, &marks.1)
                );
                a.map_err(not_run)? && b.map_err(not_run)?
            }
            _ => false,
        };
        for reading in [&before.0, &before.1] {
            reading.side.queries.close_sessions(&reading.session);
        }
        if !same_data {
            earlier = EarlierTable::default();
        }
        if let Some(mut done) = earlier.done.take() {
            done.from_earlier_run = true;
            // Found out anew just now.
            done.doubts
                .retain(|doubt| doubt.about == DoubtAbout::Changes);
            done.doubts.append(&mut report.doubts);
            done.conclude();
            return Ok(Some(done));
        }

        if work.columns.is_empty() {
            // Nothing but the count can be compared; it has been.
            report.ranges = 1;
            report.ranges_done = 1;
            return Ok(None);
        }

        let start = match earlier.start.take() {
            Some(start) => start,
            None => {
                let start = self
                    .start(&work, layout, counts, marks)
                    .await
                    .map_err(not_run)?;
                self.save(|c| c.start(index, &start))?;
                start
            }
        };
        report.ranges = start.ranges.len() as u64;
        for (column, (a, b)) in work.columns.iter().zip(&start.totals) {
            report.columns[column.at].source_totals.clone_from(a);
            report.columns[column.at].target_totals.clone_from(b);
        }

        let mut checksums = if start.ranges.len() > 1 && self.plan.server_checksums {
            self.probe(&work, tolerances).await.map_err(not_run)?
        } else {
            Checksums::No
        };
        let mut read = 0;
        let mut sums = Vec::with_capacity(start.ranges.len());
        for (at, range) in start.ranges.iter().enumerate() {
            let result = match earlier.ranges.remove(&at) {
                Some(result) => result,
                None => {
                    let budget = self
                        .plan
                        .limits
                        .examples
                        .saturating_sub(report.examples.len());
                    let result = self
                        .range(&work, range, budget, &mut checksums, read)
                        .await
                        .map_err(not_run)?;
                    self.save(|c| c.range(index, at, &result))?;
                    result
                }
            };
            read += 2 * result.counts.equal + result.counts.differences();
            sums.push((result.source_sum, result.target_sum));
            add_range(report, &work, result);
            (self.progress)(Progress::Rows {
                table: index,
                rows: read,
            });
        }

        let after = (work.source.phase("after"), work.target.phase("after"));
        let (a, b) = tokio::join!(
            self.activity_since(&after.0, &pair.source, &start.source_mark),
            self.activity_since(&after.1, &pair.target, &start.target_mark)
        );
        (report.source_activity, report.target_activity) =
            (a.map_err(not_run)?, b.map_err(not_run)?);
        self.settle_changes(
            index,
            report,
            &work,
            &after,
            &start.ranges,
            &sums,
            checksums,
        )
        .await?;
        Ok(None)
    }

    /// Where nobody could watch for changes, read what looks like a match a
    /// second time. The first reading is complete by now, so a change that
    /// stayed shows. One made and undone in between does not, which is why the
    /// report says what was done and not that nothing changed.
    #[allow(clippy::too_many_arguments)]
    async fn settle_changes(
        &self,
        index: usize,
        report: &mut TableReport,
        work: &TableWork,
        after: &(Arc<Reading>, Arc<Reading>),
        ranges: &[KeyRange],
        sums: &[(RangeChecksum, RangeChecksum)],
        checksums: Checksums,
    ) -> Result<(), NotRun> {
        let seen = (report.source_activity, report.target_activity);
        let unseen = |activity| activity == Activity::Unknown;
        for (side, unseen) in [
            (SideName::Source, unseen(seen.0)),
            (SideName::Target, unseen(seen.1)),
        ] {
            let one = acceptance(
                DoubtAbout::Changes,
                Some(side),
                &self.source.profile,
                &self.target.profile,
            );
            if unseen && self.plan.accepts(&one) {
                report.doubts.push(Doubt {
                    about: DoubtAbout::Changes,
                    side: Some(side),
                    accepted: true,
                    detail: String::new(),
                });
            }
        }
        // Anything else than a match does not get better by reading it again.
        let again = |activity, side| {
            unseen(activity)
                && !report
                    .doubts
                    .iter()
                    .any(|d| d.about == DoubtAbout::Changes && d.side == Some(side))
        };
        let (source, target) = (
            again(seen.0, SideName::Source),
            again(seen.1, SideName::Target),
        );
        let mut if_quiet = report.clone();
        if_quiet.not_run = None;
        if source {
            if_quiet.source_activity = Activity::Quiet;
        }
        if target {
            if_quiet.target_activity = Activity::Quiet;
        }
        if !(source || target) || if_quiet.decide() != Verdict::Matched {
            return Ok(());
        }
        let (first, second): (Vec<_>, Vec<_>) = sums.iter().copied().unzip();
        let rows_in = |wanted: bool, sums: &[RangeChecksum]| {
            if wanted {
                sums.iter().map(|sum| sum.rows).sum()
            } else {
                0
            }
        };
        let total: u64 = rows_in(source, &first) + rows_in(target, &second);
        let on_rows: Arc<dyn Fn(u64) + Send + Sync> = {
            let (read, progress) = (std::sync::atomic::AtomicU64::new(0), self.progress.clone());
            Arc::new(move |more| {
                progress(Progress::RowsAgain {
                    table: index,
                    rows: read.fetch_add(more, std::sync::atomic::Ordering::Relaxed) + more,
                    total,
                });
            })
        };
        on_rows(0);
        let look = async |wanted: bool,
                          reading: &Arc<Reading>,
                          is_source: bool,
                          sums: Vec<RangeChecksum>| {
            if !wanted {
                return Ok(None);
            }
            self.same_again(work, reading, is_source, ranges, &sums, checksums, &on_rows)
                .await
                .map(Some)
        };
        let (a, b) = tokio::join!(
            look(source, &after.0, true, first),
            look(target, &after.1, false, second)
        );
        let settled = |same| {
            if same {
                Activity::SameTwice
            } else {
                Activity::Changed
            }
        };
        if let Some(same) = a.map_err(not_run)? {
            report.source_activity = settled(same);
        }
        if let Some(same) = b.map_err(not_run)? {
            report.target_activity = settled(same);
        }
        Ok(())
    }

    /// Whether one side holds what it held when `sums` were taken. Reads at the
    /// plan's pace, like the first time.
    #[allow(clippy::too_many_arguments)]
    async fn same_again(
        &self,
        work: &TableWork,
        reading: &Arc<Reading>,
        is_source: bool,
        ranges: &[KeyRange],
        sums: &[RangeChecksum],
        checksums: Checksums,
        on_rows: &Arc<dyn Fn(u64) + Send + Sync>,
    ) -> Result<bool, ReadError> {
        let limits = &self.plan.limits;
        for (range, before) in ranges.iter().zip(sums) {
            let throttle = Throttle::new(limits.rows_per_second);
            if checksums == Checksums::Trusted
                && self.may_checksum(reading, range).await?
                && let Some(now) = self
                    .server_checksum(reading, work, is_source, range)
                    .await?
            {
                self.pace(throttle, now.rows).await?;
                if now == *before {
                    on_rows(now.rows);
                    continue;
                }
            }
            let (now, _) = read_marks(
                reading.clone(),
                range.clone(),
                limits.rows_in_memory,
                limits.rows_per_second,
                self.cancel.child_token(),
                on_rows.clone(),
            )
            .await?;
            if now.checksum != *before {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Wait until so many rows may have been read since `throttle` was made.
    async fn pace(&self, mut throttle: Throttle, rows: u64) -> Result<(), ReadError> {
        tokio::select! {
            biased;
            () = self.cancel.cancelled() => Err(ReadError::Cancelled),
            () = throttle.took(rows) => Ok(()),
        }
    }

    /// Whether a range is small enough for one checksum under the limit on
    /// rows per second. Keys may lie so unevenly that one range holds nearly
    /// all rows, and a resumed run may have a lower limit than the one its
    /// ranges were made for. The rows counted to find out keep to the limit too.
    async fn may_checksum(&self, reading: &Reading, range: &KeyRange) -> Result<bool, ReadError> {
        let per_second = self.plan.limits.rows_per_second;
        if per_second == 0 {
            return Ok(true);
        }
        let most = per_second.saturating_mul(PACED_SECONDS);
        let throttle = Throttle::new(per_second);
        let sql = bounded_count_sql(
            reading.side.dialect,
            &reading.table,
            &reading.predicate(range),
            most.saturating_add(1).min(i64::MAX as u64),
        );
        let rows = match reading
            .side
            .scalar(&reading.session, &sql, &self.cancel)
            .await
        {
            Err(ReadError::Cancelled) => return Err(ReadError::Cancelled),
            rows => rows.ok().flatten().and_then(|n| n.parse::<u64>().ok()),
        };
        self.pace(throttle, rows.unwrap_or(0)).await?;
        Ok(rows.is_some_and(|rows| rows <= most))
    }

    /// SQL Server: whether a row policy keeps rows from this login. Even its
    /// administrators are filtered, so the rows seen are held against the
    /// number the server stores.
    async fn hides_rows(
        &self,
        reading: &Reading,
        table: &Table,
        side: SideName,
        seen: u64,
    ) -> Result<Option<Doubt>, NotRun> {
        let catalog = match side {
            SideName::Source => &self.source_catalog,
            SideName::Target => &self.target_catalog,
        };
        let policy = catalog.hidden.rows.contains(&table.name);
        if reading.side.dialect != Dialect::SqlServer || !(policy || catalog.row_policies_unknown) {
            return Ok(None);
        }
        let sql = stored_rows_sql(&table.name.schema, &table.name.table);
        let stored = match reading
            .side
            .scalar(&reading.session, &sql, &self.cancel)
            .await
        {
            Err(ReadError::Cancelled) => return Err(NotRun::Cancelled),
            answer => answer.ok().flatten().and_then(|n| n.parse::<u64>().ok()),
        };
        if stored.is_some_and(|stored| stored <= seen) {
            return Ok(None);
        }
        if policy {
            return Err(NotRun::RowsHidden { side });
        }
        let about = DoubtAbout::RowFilters;
        let one = acceptance(
            about,
            Some(side),
            &self.source.profile,
            &self.target.profile,
        );
        Ok(Some(Doubt {
            about,
            side: Some(side),
            accepted: self.plan.accepts(&one),
            detail: String::new(),
        }))
    }

    fn save(
        &self,
        write: impl FnOnce(&mut Checkpoint) -> std::io::Result<()>,
    ) -> Result<(), NotRun> {
        write(&mut self.checkpoint.lock().expect("checkpoint lock")).map_err(|error| {
            NotRun::Failed {
                message: format!("resume file: {error}"),
            }
        })
    }

    fn work(
        &self,
        index: usize,
        pair: &TablePair,
        columns: Vec<Compared>,
        tolerances: &Tolerances,
        report: &mut TableReport,
    ) -> TableWork {
        // A key is only used if all of it is compared.
        let key: Option<Vec<usize>> = pair
            .key
            .iter()
            .map(|k| columns.iter().position(|c| c.source.name == *k))
            .collect();
        let key = key.unwrap_or_default();
        report.key = if key.is_empty() {
            Vec::new()
        } else {
            pair.key.clone()
        };
        let zone = tolerances
            .assume_time_zone
            .as_ref()
            .and_then(|z| z.parse().ok());
        let range_column = key.first().map(|k| &columns[*k]).filter(|c| {
            c.rule.kind == Kind::Number
                && matches!(c.source.ty.class, TypeClass::Exact { .. })
                && matches!(c.target.ty.class, TypeClass::Exact { .. })
                && !tolerances.touches(c.rule.kind, false, true)
        });
        let hidden: Vec<bool> = columns
            .iter()
            .map(|c| {
                self.is_hidden(
                    (&pair.source, &pair.target),
                    (&c.source.name, &c.target.name),
                )
            })
            .collect();
        let reading = |side: &Side, name: &TableName, is_source: bool| {
            let column = |c: &Compared| {
                if is_source {
                    c.source.clone()
                } else {
                    c.target.clone()
                }
            };
            Arc::new(Reading {
                side: side.clone(),
                session: format!(
                    "{}{index}-{}",
                    self.session,
                    if is_source { "s" } else { "t" }
                ),
                table: side.dialect.table(&name.schema, &name.table),
                columns: columns
                    .iter()
                    .map(|c| {
                        let col = column(c);
                        read_expr(
                            side.dialect,
                            &col.ty,
                            c.rule.kind,
                            &side.dialect.quote(&col.name),
                        )
                    })
                    .collect(),
                codecs: columns
                    .iter()
                    .map(|c| ColumnCodec {
                        dialect: side.dialect,
                        class: column(c).ty.class,
                        kind: c.rule.kind,
                        fixed_char: match (c.both_fixed, c.either_fixed) {
                            (true, _) => FixedChar::Both,
                            (_, true) => FixedChar::One,
                            _ => FixedChar::Neither,
                        },
                        is_key: c.is_key,
                        tolerances: tolerances.clone(),
                        zone,
                    })
                    .collect(),
                key: key.clone(),
                hidden: hidden.clone(),
                range_column: range_column.map(|c| side.dialect.quote(&column(c).name)),
            })
        };
        TableWork {
            index,
            source: reading(&self.source, &pair.source, true),
            target: reading(&self.target, &pair.target, false),
            columns: Arc::new(columns),
        }
    }

    /// Whether a table was written to since `mark`.
    async fn activity_since(
        &self,
        reading: &Reading,
        name: &TableName,
        mark: &Mark,
    ) -> Result<Activity, ReadError> {
        if mark.counter.is_none() {
            return Ok(Activity::Unknown);
        }
        let now = self.counter(reading, name, mark.counter.as_deref()).await?;
        Ok(mark.activity(now.as_deref()))
    }

    /// Whether what an earlier run read of a table is still what it holds.
    /// `now` is the mark this run took.
    async fn still_holds(
        &self,
        reading: &Reading,
        name: &TableName,
        before: &Mark,
        now: &Mark,
    ) -> Result<bool, ReadError> {
        if before.counter.is_none() || before.place.is_none() {
            return Ok(false);
        }
        let counter = self
            .counter(reading, name, before.counter.as_deref())
            .await?;
        Ok(before.still_holds(counter.as_deref(), now.place.as_deref()))
    }

    /// The table's change counter; with `since`, that very text if nothing
    /// changed after it. `None` when it cannot be had, which is normal for an
    /// ordinary login.
    async fn counter(
        &self,
        reading: &Reading,
        name: &TableName,
        since: Option<&str>,
    ) -> Result<Option<String>, ReadError> {
        let dialect = reading.side.dialect;
        if dialect == Dialect::Sqlite {
            return Ok(file_mark(&reading.side.profile));
        }
        let sql = since
            .and_then(|mark| unchanged_since_sql(dialect, &name.schema, &name.table, mark))
            .or_else(|| counter_sql(dialect, &name.schema, &name.table));
        match sql {
            Some(sql) => self.ask(reading, &sql).await,
            None => Ok(None),
        }
    }

    /// One value, or `None` where the server refuses to give it.
    async fn ask(&self, reading: &Reading, sql: &str) -> Result<Option<String>, ReadError> {
        match reading
            .side
            .scalar(&reading.session, sql, &self.cancel)
            .await
        {
            Err(ReadError::Cancelled) => Err(ReadError::Cancelled),
            answer => Ok(answer.ok().flatten()),
        }
    }

    async fn mark(&self, reading: &Reading, name: &TableName) -> Result<Mark, ReadError> {
        let dialect = reading.side.dialect;
        if dialect == Dialect::MySql {
            // Its counter only lists tables opened since the server started.
            let sql = format!("SELECT 1 FROM {} LIMIT 1", reading.table);
            self.ask(reading, &sql).await?;
        }
        let counter = self.counter(reading, name, None).await?;
        if counter.is_none() {
            return Ok(Mark::default());
        }
        // Asked after the counter: a transaction that ended in between is
        // read as it ended, and one that starts later moves the counter.
        let writers = match open_writers_sql(dialect, &name.schema, &name.table) {
            None => Writers::None,
            Some(sql) => match self.ask(reading, &sql).await?.as_deref() {
                Some("0") => Writers::None,
                Some("1") => Writers::Some,
                _ => Writers::Unknown,
            },
        };
        let statements = place_sql(dialect, &name.schema, &name.table);
        let mut place = statements.is_empty().then(String::new);
        for sql in statements {
            if place.is_none() {
                place = self.ask(reading, &sql).await?;
            }
        }
        Ok(Mark {
            counter,
            place,
            writers,
        })
    }

    async fn counts(
        &self,
        work: &TableWork,
        marks: &(Mark, Mark),
    ) -> Result<(u64, u64), ReadError> {
        let one = async |reading: &Reading, mark: &Mark| {
            // One scan and one moment for both, where the counter has it.
            let counted = mark
                .counter
                .as_deref()
                .and_then(|m| m.split_once('/')?.1.parse().ok());
            if let Some(count) = counted {
                return Ok::<u64, ReadError>(count);
            }
            let sql = sql::count_sql(reading.side.dialect, &reading.table);
            reading
                .side
                .scalar(&reading.session, &sql, &self.cancel)
                .await?
                .and_then(|text| text.parse::<u64>().ok())
                .ok_or_else(|| ReadError::Failed("the row count could not be read".into()))
        };
        let (a, b) = tokio::join!(one(&work.source, &marks.0), one(&work.target, &marks.1));
        Ok((a?, b?))
    }

    async fn start(
        &self,
        work: &TableWork,
        layout: String,
        counts: (u64, u64),
        marks: (Mark, Mark),
    ) -> Result<TableStart, ReadError> {
        let (a, b) = tokio::join!(
            self.totals(&work.source, work, true),
            self.totals(&work.target, work, false)
        );
        let (a, b) = (a?, b?);
        let mut ranges = vec![KeyRange {
            from: None,
            to: None,
        }];
        if work.source.range_column.is_some() {
            let first = work.source.key[0];
            let edge = |text: &Option<String>| {
                text.as_deref()
                    .and_then(Decimal::parse)
                    .and_then(|d| d.floor())
            };
            let edges = |f: fn(&Totals) -> &Option<String>| {
                [&a[first], &b[first]]
                    .into_iter()
                    .flatten()
                    .filter_map(|t| edge(f(t)))
                    .collect::<Vec<_>>()
            };
            let low = edges(|t| &t.minimum).into_iter().min();
            let high = edges(|t| &t.maximum).into_iter().max();
            if let (Some(low), Some(high)) = (low, high) {
                let mut per_range = self.plan.limits.rows_per_range.max(1);
                let per_second = self.plan.limits.rows_per_second;
                if per_second > 0 {
                    per_range = per_range.min(per_second.saturating_mul(PACED_SECONDS));
                }
                let count = counts.0.max(counts.1).div_ceil(per_range);
                ranges = split_ranges(low, high, usize::try_from(count).unwrap_or(1).min(100_000));
            }
        }
        Ok(TableStart {
            ranges,
            layout,
            source_rows: counts.0,
            target_rows: counts.1,
            source_mark: marks.0,
            target_mark: marks.1,
            totals: a
                .into_iter()
                .zip(b)
                .zip(&work.source.hidden)
                .map(|((mut a, mut b), hidden)| {
                    if *hidden {
                        hide::totals(&mut a, &mut b);
                    }
                    (a, b)
                })
                .collect(),
        })
    }

    /// Totals per compared column. They explain; they never prove, so a
    /// column the server cannot total is simply left without.
    async fn totals(
        &self,
        reading: &Reading,
        work: &TableWork,
        is_source: bool,
    ) -> Result<Vec<Option<Totals>>, ReadError> {
        let mut out = vec![None; work.columns.len()];
        let mut queue: Vec<Vec<usize>> = (0..work.columns.len())
            .collect::<Vec<_>>()
            .chunks(TOTALS_COLUMNS)
            .map(<[usize]>::to_vec)
            .collect();
        while let Some(chunk) = queue.pop() {
            let mut exprs = Vec::new();
            for at in &chunk {
                let column = &work.columns[*at];
                let side = if is_source {
                    &column.source
                } else {
                    &column.target
                };
                exprs.extend(sql::totals_exprs(
                    reading.side.dialect,
                    &side.ty,
                    column.rule.kind,
                    &reading.side.dialect.quote(&side.name),
                ));
            }
            let select: Vec<String> = exprs
                .iter()
                .enumerate()
                .map(|(i, e)| format!("{e} AS t{i}"))
                .collect();
            let sql = format!("SELECT {} FROM {}", select.join(", "), reading.table);
            match reading
                .side
                .rows(&reading.session, &sql, &self.cancel)
                .await
            {
                Ok(rows) => {
                    let Some(row) = rows.first() else { continue };
                    for (i, at) in chunk.iter().enumerate() {
                        out[*at] = Some(totals(&reading.codecs[*at], &row[i * 4..]));
                    }
                }
                Err(ReadError::Cancelled) => return Err(ReadError::Cancelled),
                // One column the server refuses must not cost the others.
                Err(_) if chunk.len() > 1 => {
                    queue.extend(chunk.into_iter().map(|at| vec![at]));
                }
                Err(error) => {
                    tracing::debug!(%error, "migration check totals");
                }
            }
        }
        Ok(out)
    }

    /// Ask both servers to hash known values, for every type in the table.
    async fn probe(
        &self,
        work: &TableWork,
        tolerances: &Tolerances,
    ) -> Result<Checksums, ReadError> {
        if work.columns.len() > MAX_HASHED_COLUMNS {
            return Ok(Checksums::No);
        }
        for (reading, is_source) in [(&work.source, true), (&work.target, false)] {
            let mut asked = HashSet::new();
            for column in work.columns.iter() {
                let ty = if is_source {
                    &column.source.ty
                } else {
                    &column.target.ty
                };
                let dialect = reading.side.dialect;
                if dialect == Dialect::Sqlite
                    || !can_hash(
                        dialect,
                        ty,
                        &column.rule,
                        column.both_fixed,
                        tolerances,
                        column.either_fixed,
                        column.is_key,
                    )
                {
                    return Ok(Checksums::No);
                }
                let Some((sql, canonical)) =
                    probe_sql(dialect, ty, column.rule.kind, column.both_fixed)
                else {
                    return Ok(Checksums::No);
                };
                if !asked.insert(sql.clone()) {
                    continue;
                }
                let agrees = match reading
                    .side
                    .rows(&reading.session, &sql, &self.cancel)
                    .await
                {
                    Err(ReadError::Cancelled) => return Err(ReadError::Cancelled),
                    Err(_) => false,
                    Ok(rows) => rows.first().is_some_and(|row| {
                        row.len() == canonical.len()
                            && canonical.iter().enumerate().all(|(i, text)| {
                                let suffix = if column.both_fixed { "|" } else { "" };
                                cell(row, i) == Some(text_digest_hex(&format!("{text}{suffix}")))
                            })
                    }),
                };
                if !agrees {
                    tracing::info!(sql, "server checksum probe refused; reading rows instead");
                    return Ok(Checksums::No);
                }
            }
        }
        Ok(Checksums::OnTrial)
    }

    async fn server_checksum(
        &self,
        reading: &Reading,
        work: &TableWork,
        is_source: bool,
        range: &KeyRange,
    ) -> Result<Option<RangeChecksum>, ReadError> {
        let dialect = reading.side.dialect;
        let hashes: Option<Vec<String>> = work
            .columns
            .iter()
            .map(|c| {
                let column = if is_source { &c.source } else { &c.target };
                let operand = dialect.quote(&column.name);
                hash_input(dialect, &column.ty, c.rule.kind, c.both_fixed, &operand)
                    .map(|input| column_hash(dialect, &operand, &input))
            })
            .collect();
        let Some(hashes) = hashes else {
            return Ok(None);
        };
        let sql = range_hash_sql(dialect, &reading.table, &hashes, &reading.predicate(range));
        match reading
            .side
            .rows(&reading.session, &sql, &self.cancel)
            .await
        {
            Err(ReadError::Cancelled) => Err(ReadError::Cancelled),
            Err(error) => {
                tracing::info!(%error, "server checksum failed; reading rows instead");
                Ok(None)
            }
            Ok(rows) => Ok(rows.first().and_then(|row| {
                let number = |at| cell(row, at)?.parse::<u64>().ok();
                Some(RangeChecksum {
                    rows: number(0)?,
                    words: [number(1)?, number(2)?, number(3)?, number(4)?],
                })
            })),
        }
    }

    async fn range(
        &self,
        work: &TableWork,
        range: &KeyRange,
        budget: usize,
        checksums: &mut Checksums,
        already_read: u64,
    ) -> Result<RangeResult, ReadError> {
        let mut result = RangeResult {
            tolerated: vec![0; work.columns.len()],
            in_examples: vec![0; work.columns.len()],
            ..RangeResult::default()
        };
        let mut pushed = (None, None);
        let ask_servers = *checksums != Checksums::No && {
            let (a, b) = tokio::join!(
                self.may_checksum(&work.source, range),
                self.may_checksum(&work.target, range)
            );
            a? && b?
        };
        if ask_servers {
            let throttle = Throttle::new(self.plan.limits.rows_per_second);
            let (a, b) = tokio::join!(
                self.server_checksum(&work.source, work, true, range),
                self.server_checksum(&work.target, work, false, range)
            );
            pushed = (a?, b?);
            // The servers read these rows, whether or not they sent them.
            let read = [pushed.0, pushed.1]
                .iter()
                .flatten()
                .map(|c| c.rows)
                .max()
                .unwrap_or(0);
            self.pace(throttle, read).await?;
            if *checksums == Checksums::Trusted
                && let (Some(a), Some(b)) = pushed
                && a == b
            {
                result.counts.equal = a.rows;
                result.by_checksum = true;
                (result.source_sum, result.target_sum) = (a, b);
                return Ok(result);
            }
        }

        let stop = self.cancel.child_token();
        let limits = &self.plan.limits;
        let rows = Arc::new(std::sync::atomic::AtomicU64::new(already_read));
        let on_rows: Arc<dyn Fn(u64) + Send + Sync> = {
            let (progress, table) = (self.progress.clone(), work.index);
            Arc::new(move |n| {
                let rows = rows.fetch_add(n, std::sync::atomic::Ordering::Relaxed) + n;
                progress(Progress::Rows { table, rows });
            })
        };
        let read = |reading: &Arc<Reading>| {
            read_marks(
                reading.clone(),
                range.clone(),
                limits.rows_in_memory,
                limits.rows_per_second,
                stop.clone(),
                on_rows.clone(),
            )
        };
        let ((a, tolerated_a), (b, tolerated_b)) = both(
            &self.cancel,
            read(&work.source),
            read(&work.target),
            stop.clone(),
        )
        .await?;
        for (sum, (x, y)) in result
            .tolerated
            .iter_mut()
            .zip(tolerated_a.iter().zip(&tolerated_b))
        {
            *sum = x + y;
        }
        (result.source_sum, result.target_sum) = (a.checksum, b.checksum);
        if ask_servers {
            // An empty range proves nothing about how values are rendered.
            *checksums = if pushed == (Some(a.checksum), Some(b.checksum)) {
                if *checksums == Checksums::Trusted || a.checksum.rows.min(b.checksum.rows) > 0 {
                    Checksums::Trusted
                } else {
                    Checksums::OnTrial
                }
            } else {
                Checksums::No
            };
        }

        let (counts, wanted) = tokio::task::spawn_blocking(move || {
            let mut wanted: Vec<(Hash, KeyOutcome)> = Vec::new();
            compare(a, b, |key, outcome| {
                if wanted.len() < budget {
                    wanted.push((key, outcome));
                }
            })
            .map(|counts| (counts, wanted))
        })
        .await
        .map_err(|error| ReadError::Failed(error.to_string()))??;
        result.counts = counts;
        if !wanted.is_empty() {
            self.describe(work, range, wanted, &mut result).await?;
        }
        Ok(result)
    }

    /// Read the differing rows again, to show them and to see whether they
    /// were only caught mid-change.
    async fn describe(
        &self,
        work: &TableWork,
        range: &KeyRange,
        wanted: Vec<(Hash, KeyOutcome)>,
        result: &mut RangeResult,
    ) -> Result<(), ReadError> {
        let keys: Arc<HashSet<Hash>> = Arc::new(wanted.iter().map(|(key, _)| *key).collect());
        let kinds: Arc<Vec<(Kind, bool)>> = Arc::new(
            work.columns
                .iter()
                .map(|c| (c.rule.kind, c.both_fixed))
                .collect(),
        );
        let stop = self.cancel.child_token();
        let read = |reading: &Arc<Reading>| {
            read_wanted(
                reading.clone(),
                range.clone(),
                keys.clone(),
                kinds.clone(),
                self.plan.limits.rows_per_second,
                stop.clone(),
            )
        };
        let (mut a, mut b) = both(
            &self.cancel,
            read(&work.source),
            read(&work.target),
            stop.clone(),
        )
        .await?;
        for (key, outcome) in wanted {
            let (a, b) = (
                a.remove(&key).unwrap_or_default(),
                b.remove(&key).unwrap_or_default(),
            );
            let rows = match outcome {
                KeyOutcome::Changed => 1,
                KeyOutcome::Missing(n) | KeyOutcome::Extra(n) => n,
                KeyOutcome::Repeated { missing, extra } => missing + extra,
            };
            result.reread += rows;
            if a.rows == b.rows {
                result.resolved += rows;
                continue;
            }
            let example = self.example(work, &a, &b, &mut result.in_examples);
            result.examples.push(example);
        }
        Ok(())
    }

    fn example(&self, work: &TableWork, a: &Found, b: &Found, seen: &mut [u64]) -> Example {
        let copies = |f: &Found| f.rows.values().sum::<u64>();
        let kind = match (copies(a), copies(b)) {
            (_, 0) => ExampleKind::Missing,
            (0, _) => ExampleKind::Extra,
            (1, 1) => ExampleKind::Changed,
            _ => ExampleKind::RepeatedKey,
        };
        let values = self.plan.values_in_report;
        let row = a.first.as_ref().or(b.first.as_ref());
        let key_columns: Vec<usize> = if work.source.key.is_empty() {
            (0..work.columns.len()).collect()
        } else {
            work.source.key.clone()
        };
        let show = |i: usize, held: &Held| {
            let mut shown = held.shown.clone();
            if work.source.hidden[i] {
                hide::shown(&mut shown);
            }
            shown
        };
        let mut example = Example {
            kind,
            key: match row {
                Some(row) if values => key_columns.iter().map(|i| show(*i, &row[*i])).collect(),
                _ => Vec::new(),
            },
            cells: Vec::new(),
        };
        if kind == ExampleKind::Changed
            && let (Some(left), Some(right)) = (&a.first, &b.first)
        {
            for (i, (x, y)) in left.iter().zip(right).enumerate() {
                if x.digest == y.digest {
                    continue;
                }
                seen[i] += 1;
                let readable = |h: &Held| h.digest.is_none() || h.whole.is_some();
                let hint = (readable(x) && readable(y))
                    .then(|| {
                        explain(
                            work.columns[i].rule.kind,
                            x.whole.as_deref(),
                            y.whole.as_deref(),
                        )
                    })
                    .flatten();
                example.cells.push(CellDifference {
                    column: work.columns[i].source.name.clone(),
                    source: values.then(|| show(i, x)),
                    target: values.then(|| show(i, y)),
                    hint,
                });
            }
        }
        example
    }

    /// A column added after the catalogs were read has been compared by nobody,
    /// and not every counter moves for it. So the columns are read once more,
    /// and a table that has others by now counts as changed. A table that is new
    /// since then is listed, as nobody compared it either. A stopped run is no
    /// proof as it is, and a resumed one looks again.
    async fn columns_again(&self, tables: &mut Vec<TableReport>) {
        if self.cancel.is_cancelled() {
            return;
        }
        let session = |side| format!("{}columns-{side}", self.session);
        let (source, target) = (session("s"), session("t"));
        let (a, b) = tokio::join!(
            read_columns(
                &self.source,
                &self.plan.source.schemas,
                &source,
                &self.cancel
            ),
            read_columns(
                &self.target,
                &self.plan.target.schemas,
                &target,
                &self.cancel
            )
        );
        let same = |now: &catalog::Catalog, before: &catalog::Catalog, name: &TableName| {
            let columns = |c| mapping::find_table(c, name).map(|t| &t.columns);
            columns(now) == columns(before)
        };
        for report in tables.iter_mut().filter(|t| t.not_run.is_none()) {
            let (Some(source), Some(target)) = (&report.source, &report.target) else {
                continue;
            };
            match (&a, &b) {
                (Ok(a), Ok(b)) => {
                    if !same(a, &self.source_catalog.catalog, source) {
                        report.source_activity = Activity::Changed;
                    }
                    if !same(b, &self.target_catalog.catalog, target) {
                        report.target_activity = Activity::Changed;
                    }
                }
                (Err(ReadError::Cancelled), _) | (_, Err(ReadError::Cancelled)) => return,
                // Differences stay what they are.
                (Err(error), _) | (_, Err(error)) => {
                    if report.verdict == Verdict::Matched {
                        report.not_run = Some(not_run(error.clone()));
                    }
                }
            }
            report.conclude();
        }
        for (is_source, now) in [(true, a), (false, b)] {
            let of = |report: &TableReport| {
                if is_source {
                    report.source.clone()
                } else {
                    report.target.clone()
                }
            };
            let known: HashSet<TableName> = tables.iter().filter_map(of).collect();
            tables.extend(
                now.into_iter()
                    .flat_map(|catalog| catalog.tables)
                    .map(|table| table.name)
                    .filter(|name| !known.contains(name))
                    .map(|name| {
                        let (source, target) = if is_source {
                            (Some(name), None)
                        } else {
                            (None, Some(name))
                        };
                        TableReport::not_run(source, target, NotRun::NotInPlan)
                    }),
            );
        }
    }

    async fn structure(&self) -> (StructureStatus, Vec<structure::Finding>) {
        let (Some(a), Some(b)) = (
            self.source_catalog.sequences.as_ref(),
            self.target_catalog.sequences.as_ref(),
        ) else {
            return (StructureStatus::NotChecked, Vec::new());
        };
        if !self.source_catalog.objects_read || !self.target_catalog.objects_read {
            return (StructureStatus::NotChecked, Vec::new());
        }
        let source_numbers: Vec<NumberPosition> = a
            .iter()
            .map(|sequence| NumberPosition {
                sequence: sequence.clone(),
                highest: None,
            })
            .collect();
        let mut target_numbers = Vec::new();
        for sequence in b
            .iter()
            .filter(|s| self.plan.tables.iter().any(|p| p.target == s.table))
        {
            target_numbers.push(self.position(sequence.clone()).await);
        }
        if self.cancel.is_cancelled() {
            return (StructureStatus::NotChecked, Vec::new());
        }
        let mut findings = structure::compare(
            &self.plan,
            &SideStructure {
                catalog: &self.source_catalog.catalog,
                objects: &self.source_catalog.objects,
                numbers: &source_numbers,
            },
            &SideStructure {
                catalog: &self.target_catalog.catalog,
                objects: &self.target_catalog.objects,
                numbers: &target_numbers,
            },
        );
        hide::numbers(&mut findings, |table, column| {
            let pair = self.plan.tables.iter().find(|p| p.target == *table);
            let source = pair.and_then(|pair| {
                let columns = pair.columns.iter().find(|c| c.target == *column)?;
                Some((&pair.source, columns.source.as_str()))
            });
            // Without a column on the source, the target's own rules decide.
            let (source, name) = source.unwrap_or((table, column));
            self.is_hidden((source, table), (name, column))
        });
        (StructureStatus::Checked, findings)
    }

    async fn position(&self, mut sequence: catalog::Sequence) -> NumberPosition {
        let side = &self.target;
        let session = format!("{}numbers", self.session);
        if let Some(sql) = catalog::sequence_position_sql(side.dialect, &sequence) {
            sequence.next = side
                .rows(&session, &sql, &self.cancel)
                .await
                .ok()
                .and_then(|rows| {
                    catalog::sequence_next(side.dialect, sequence.increment, rows.first()?)
                });
        }
        let column = side.dialect.quote(&sequence.column);
        let sql = format!(
            "SELECT MAX({column}) FROM {}",
            side.dialect
                .table(&sequence.table.schema, &sequence.table.table)
        );
        let highest = match side.scalar(&session, &sql, &self.cancel).await {
            Ok(None) => Some(None),
            Ok(Some(text)) => Decimal::parse(&text).and_then(|d| d.floor()).map(Some),
            Err(_) => None,
        };
        NumberPosition { sequence, highest }
    }
}

fn not_run(error: ReadError) -> NotRun {
    match error {
        ReadError::Cancelled => NotRun::Cancelled,
        ReadError::Incomplete(what) => NotRun::Incomplete { what },
        ReadError::Failed(message) => NotRun::Failed { message },
    }
}

/// What a table's results depend on besides its rows.
fn layout(report: &TableReport) -> String {
    let parts = (
        &report.columns,
        &report.skipped_source_columns,
        &report.skipped_target_columns,
    );
    hex(&Sha256::digest(
        serde_json::to_vec(&parts).unwrap_or_default(),
    ))
}

fn is_large(class: &TypeClass) -> bool {
    matches!(
        class,
        TypeClass::Text { large: true } | TypeClass::Binary { large: true }
    )
}

/// Resolve the plan's column pairs against the live tables, recording every
/// column on both sides in the report whether or not it can be compared.
fn resolve_columns(
    pair: &TablePair,
    (source, target): (&Table, &Table),
    dialects: (Dialect, Dialect),
    hidden: (&Hidden, &Hidden),
    tolerances: &Tolerances,
    report: &mut TableReport,
) -> Result<Vec<Compared>, NotRun> {
    let missing = |side, column: &str| NotRun::ColumnMissing {
        side,
        column: column.to_string(),
    };
    let mut compared = Vec::new();
    for (at, columns) in pair.columns.iter().enumerate() {
        let a = source
            .column(&columns.source)
            .ok_or_else(|| missing(SideName::Source, &columns.source))?;
        let b = target
            .column(&columns.target)
            .ok_or_else(|| missing(SideName::Target, &columns.target))?;
        let rule = pair_rule(
            (dialects.0, &a.ty),
            (dialects.1, &b.ty),
            columns.compare_as,
            tolerances,
        );
        let skipped = tolerances.large_objects == LargeObjects::Skip
            && (is_large(&a.ty.class) || is_large(&b.ty.class));
        let masked = hidden
            .0
            .columns
            .contains(&(source.name.clone(), a.name.clone()))
            || hidden
                .1
                .columns
                .contains(&(target.name.clone(), b.name.clone()));
        report.columns.push(ColumnReport {
            source: a.name.clone(),
            target: b.name.clone(),
            source_type: a.ty.declared.clone(),
            target_type: b.ty.declared.clone(),
            kind: rule.as_ref().ok().map(|r| r.kind),
            conversions: rule
                .as_ref()
                .map(|r| r.conversions.clone())
                .unwrap_or_default(),
            incomparable: rule.as_ref().err().copied(),
            skipped,
            masked,
            tolerated: 0,
            in_examples: 0,
            source_totals: None,
            target_totals: None,
        });
        if let (Ok(rule), false) = (rule, skipped || masked) {
            let fixed = |c: &Column| matches!(c.ty.class, TypeClass::Char { .. });
            compared.push(Compared {
                at,
                both_fixed: rule.kind == Kind::Text && fixed(a) && fixed(b),
                either_fixed: fixed(a) || fixed(b),
                is_key: pair.key.contains(&a.name),
                source: a.clone(),
                target: b.clone(),
                rule,
            });
        }
    }
    // Columns the plan does not mention, such as ones added since it was
    // written, count as left out.
    let unmentioned = |table: &Table, named: &dyn Fn(&str) -> bool| {
        table
            .columns
            .iter()
            .map(|c| c.name.clone())
            .filter(|c| !named(c))
            .collect::<Vec<_>>()
    };
    report.skipped_source_columns =
        unmentioned(source, &|c| pair.columns.iter().any(|p| p.source == c));
    report.skipped_target_columns =
        unmentioned(target, &|c| pair.columns.iter().any(|p| p.target == c));
    Ok(compared)
}

fn totals(codec: &ColumnCodec, row: &[CellValue]) -> Totals {
    // Totals are taken by the server, before any tolerance.
    let strict = ColumnCodec {
        tolerances: Tolerances::default(),
        ..codec.clone()
    };
    let edge = |cell: &CellValue| {
        strict
            .encode(cell)
            .ok()
            .and_then(|e| e.value)
            .and_then(|v| String::from_utf8(v).ok())
            .filter(|v| !v.starts_with('!'))
    };
    Totals {
        values: cell(row, 0).and_then(|t| t.parse().ok()),
        minimum: edge(&row[1]),
        maximum: edge(&row[2]),
        sum: match &row[3] {
            CellValue::Null => None,
            value => Decimal::parse(&cell_text(value, &TypeClass::Other))
                .map(|d| d.to_string())
                // Past this many digits a server may round its sum.
                .filter(|t| t.chars().filter(char::is_ascii_digit).count() <= 34),
        },
    }
}

fn add_range(report: &mut TableReport, work: &TableWork, mut result: RangeResult) {
    // Found in hash order; shorter first puts whole numbers in order.
    result.examples.sort_by_cached_key(|example| {
        let part = |shown: &Shown| (shown.length, shown.text.clone());
        example.key.iter().map(part).collect::<Vec<_>>()
    });
    report.counts.add(&result.counts);
    report.ranges_done += 1;
    report.ranges_by_checksum += u64::from(result.by_checksum);
    report.examples.extend(result.examples);
    report.reread += result.reread;
    report.resolved_on_reread += result.resolved;
    for (i, column) in work.columns.iter().enumerate() {
        let target = &mut report.columns[column.at];
        target.tolerated += result.tolerated.get(i).copied().unwrap_or(0);
        target.in_examples += result.in_examples.get(i).copied().unwrap_or(0);
    }
}
