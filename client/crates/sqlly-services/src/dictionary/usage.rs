//! How much tables and columns are used: from this computer's query history,
//! and from the counters the server keeps.

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::path::Path;

use sqlly_core::ConnectionProfile;
use sqlly_lang::sqlmodel::{ConnectionKind, DatabaseType};
use tokio_util::sync::CancellationToken;

use super::DictionaryError;
use super::catalog::{Catalog, Names, ObjectId, read_all, split_name};
use super::page::{GENERATED, code};
use super::references::{self, Shape, Via};
use super::sources;
use crate::Services;
use crate::tool_read::{ReadError, ToolTable, read_table};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ColumnUsage {
    pub name: String,
    /// Runs of statements that name the column.
    pub runs: u64,
    pub last: Option<String>,
    /// Queries the server counted, where it counts per column.
    pub server_reads: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableUsage {
    pub id: ObjectId,
    pub runs: u64,
    pub last: Option<String>,
    pub columns: Vec<ColumnUsage>,
    pub server: Option<ServerUse>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ServerUse {
    pub reads: Option<i64>,
    pub writes: Option<i64>,
    pub last_read: Option<String>,
}

/// What one count of the server means; engines count different things.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unit {
    /// SQL Server: index operations, one per statement and index.
    Operations,
    /// PostgreSQL: scans started, and rows written.
    ScansAndRows,
    /// MySQL: rows fetched and rows written.
    Rows,
    /// ClickHouse: finished queries.
    Queries,
    /// Oracle: rows written since statistics were gathered. No reads.
    RowsSinceStatistics,
}

impl Unit {
    pub fn english(self) -> &'static str {
        match self {
            Self::Operations => "Reads and writes are index operations.",
            Self::ScansAndRows => "Reads are scans, writes are rows.",
            Self::Rows => "Reads and writes are rows.",
            Self::Queries => "Reads and writes are finished queries.",
            Self::RowsSinceStatistics => {
                "Writes are rows since statistics were last gathered. Reads are not counted."
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ServerCounters {
    Read {
        unit: Unit,
        /// When counting began, as the server says it.
        since: Option<String>,
        truncated: bool,
    },
    /// The engine keeps none, or none SQLly knows how to read.
    NotKept,
    Failed(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HistoryState {
    Read {
        /// Different statements.
        statements: usize,
        /// Statements read only in part.
        unclear: usize,
        truncated: bool,
    },
    Failed(String),
}

#[derive(Clone, Debug)]
pub struct UsageReport {
    pub tables: Vec<TableUsage>,
    pub history: HistoryState,
    pub server: ServerCounters,
}

/// Server rows one read keeps. Past it the counts are partial and say so.
const SERVER_ROWS: usize = 200_000;

/// Count uses. A history or server that cannot be read is a state of the
/// report, not zero uses.
pub async fn measure(
    services: &Services,
    profile: &ConnectionProfile,
    catalog: &Catalog,
    data_dir: Option<&Path>,
    cancel: &CancellationToken,
) -> Result<UsageReport, DictionaryError> {
    let database = profile.database.clone().unwrap_or_default();
    let mut tables: Vec<TableUsage> = catalog
        .tables
        .iter()
        .map(|table| TableUsage {
            id: table.id.clone(),
            runs: 0,
            last: None,
            columns: table
                .columns
                .iter()
                .map(|c| ColumnUsage {
                    name: c.name.clone(),
                    ..ColumnUsage::default()
                })
                .collect(),
            server: None,
        })
        .collect();

    let gathered = match data_dir {
        Some(dir) => sources::history(dir, profile),
        None => Err("this computer has no application data folder".to_string()),
    };
    let history = match gathered {
        Ok(gathered) => {
            let shape = Shape::new(catalog, &database);
            let unclear = count_history(&mut tables, &shape, &gathered.sources);
            HistoryState::Read {
                statements: gathered.sources.len(),
                unclear,
                truncated: gathered.truncated,
            }
        }
        Err(why) => HistoryState::Failed(why),
    };

    let names = Names {
        engine: catalog.engine,
        database,
    };
    let server = match counters_sql(catalog.engine) {
        None => ServerCounters::NotKept,
        Some(counters) => {
            match read_counts(services, profile, counters.tables, cancel).await {
                Err(ReadError::Cancelled) => return Err(ReadError::Cancelled.into()),
                Err(e) => ServerCounters::Failed(e.to_string()),
                Ok(rows) => {
                    let mut truncated = rows.truncated;
                    count_server(&mut tables, &rows, &names);
                    // A query log has no row for a table nobody queried.
                    if counters.unit == Unit::Queries && !truncated {
                        for table in &mut tables {
                            table.server.get_or_insert(ServerUse {
                                reads: Some(0),
                                writes: Some(0),
                                last_read: None,
                            });
                        }
                    }
                    if let Some(sql) = counters.columns
                        && let Ok(rows) = read_counts(services, profile, sql, cancel).await
                    {
                        truncated |= rows.truncated;
                        count_server_columns(&mut tables, &rows, &names);
                    }
                    let since = match counters.since {
                        // Often needs more rights than the counts do.
                        Some(sql) => {
                            match read_all(services, profile, sql, "start", cancel).await {
                                Ok(row) => row.text(0, &["since"]),
                                Err(_) => None,
                            }
                        }
                        None => None,
                    };
                    ServerCounters::Read {
                        unit: counters.unit,
                        since,
                        truncated,
                    }
                }
            }
        }
    };
    if cancel.is_cancelled() {
        return Err(ReadError::Cancelled.into());
    }
    Ok(UsageReport {
        tables,
        history,
        server,
    })
}

async fn read_counts(
    services: &Services,
    profile: &ConnectionProfile,
    sql: &str,
    cancel: &CancellationToken,
) -> Result<ToolTable, ReadError> {
    read_table(services.queries.clone(), profile, sql, SERVER_ROWS, cancel).await
}

/// Add every certain use; returns how many statements were read in part.
fn count_history(tables: &mut [TableUsage], shape: &Shape, sources: &[sources::Source]) -> usize {
    let texts: Vec<&str> = sources.iter().map(|s| s.sql.as_str()).collect();
    let later = |last: &mut Option<String>, now: &Option<String>| {
        if *now > *last {
            last.clone_from(now);
        }
    };
    let mut unclear = 0;
    for (source, found) in sources.iter().zip(references::find(shape, &texts)) {
        if !found.whole || !found.possible.is_empty() {
            unclear += 1;
        }
        for used in &found.certain {
            let table = &mut tables[used.table];
            match used.column {
                None => {
                    table.runs += source.runs;
                    later(&mut table.last, &source.last);
                }
                // `SELECT *` says nothing about one column.
                Some(_) if used.via == Via::Star => {}
                Some(at) => {
                    let column = &mut table.columns[at];
                    column.runs += source.runs;
                    later(&mut column.last, &source.last);
                }
            }
        }
    }
    unclear
}

fn places(tables: &[TableUsage]) -> HashMap<ObjectId, usize> {
    tables
        .iter()
        .enumerate()
        .map(|(at, t)| (t.id.clone(), at))
        .collect()
}

fn count_server(tables: &mut [TableUsage], rows: &ToolTable, names: &Names) {
    let places = places(tables);
    for row in 0..rows.rows.len() {
        let schema = rows.text(row, &["schema_name"]).unwrap_or_default();
        let Some(name) = rows.text(row, &["object_name"]) else {
            continue;
        };
        let Some(at) = places.get(&names.id(&schema, &name)) else {
            continue;
        };
        tables[*at].server = Some(ServerUse {
            reads: rows.integer(row, &["read_count"]),
            writes: rows.integer(row, &["write_count"]),
            last_read: rows.text(row, &["last_read"]),
        });
    }
}

/// Rows of `database.table.column` and a count.
fn count_server_columns(tables: &mut [TableUsage], rows: &ToolTable, names: &Names) {
    let places = places(tables);
    if !rows.truncated {
        for column in tables.iter_mut().flat_map(|t| &mut t.columns) {
            column.server_reads = Some(0);
        }
    }
    for row in 0..rows.rows.len() {
        let parts = split_name(&rows.text(row, &["column_path"]).unwrap_or_default());
        let [schema, table, column] = parts.as_slice() else {
            continue;
        };
        if let Some(at) = places.get(&names.id(schema, table))
            && let Some(found) = tables[*at].columns.iter_mut().find(|c| c.name == *column)
        {
            found.server_reads = rows.integer(row, &["read_count"]);
        }
    }
}

struct Counters {
    unit: Unit,
    tables: &'static str,
    columns: Option<&'static str>,
    since: Option<&'static str>,
}

fn counters_sql(engine: DatabaseType) -> Option<Counters> {
    let counters = match engine.connection_kind() {
        ConnectionKind::Tds => Counters {
            unit: Unit::Operations,
            tables: "SELECT s.name AS schema_name, o.name AS object_name, COALESCE(SUM(u.user_seeks + u.user_scans + u.user_lookups), 0) AS read_count, COALESCE(MAX(u.user_updates), 0) AS write_count, CONVERT(nvarchar(30), MAX(r.at), 126) AS last_read FROM sys.objects o JOIN sys.schemas s ON s.schema_id = o.schema_id LEFT JOIN sys.dm_db_index_usage_stats u ON u.object_id = o.object_id AND u.database_id = DB_ID() OUTER APPLY (SELECT MAX(v.at) AS at FROM (VALUES (u.last_user_seek), (u.last_user_scan), (u.last_user_lookup)) AS v(at)) AS r WHERE o.type = 'U' AND o.is_ms_shipped = 0 GROUP BY s.name, o.name",
            columns: None,
            since: Some(
                "SELECT CONVERT(nvarchar(30), sqlserver_start_time, 126) AS since FROM sys.dm_os_sys_info",
            ),
        },
        // A partitioned table has no counts of its own; its parts do.
        ConnectionKind::PostgresWire if engine != DatabaseType::CockroachDb => Counters {
            unit: Unit::ScansAndRows,
            tables: "SELECT s.schemaname AS schema_name, s.relname AS object_name, COALESCE(s.seq_scan, 0) + COALESCE(s.idx_scan, 0) AS read_count, s.n_tup_ins + s.n_tup_upd + s.n_tup_del AS write_count, GREATEST(to_jsonb(s) ->> 'last_seq_scan', to_jsonb(s) ->> 'last_idx_scan') AS last_read FROM pg_catalog.pg_stat_user_tables s JOIN pg_catalog.pg_class c ON c.oid = s.relid WHERE c.relkind <> 'p'",
            columns: None,
            since: Some(
                "SELECT stats_reset::text AS since FROM pg_catalog.pg_stat_database WHERE datname = current_database()",
            ),
        },
        ConnectionKind::MySqlWire => Counters {
            unit: Unit::Rows,
            tables: "SELECT OBJECT_SCHEMA AS schema_name, OBJECT_NAME AS object_name, COUNT_READ AS read_count, COUNT_WRITE AS write_count FROM performance_schema.table_io_waits_summary_by_table WHERE OBJECT_SCHEMA = DATABASE() AND OBJECT_TYPE = 'TABLE'",
            columns: None,
            since: None,
        },
        ConnectionKind::ClickHouseHttp => Counters {
            unit: Unit::Queries,
            tables: "SELECT currentDatabase() AS schema_name, substring(replaceAll(full_name, '`', ''), length(currentDatabase()) + 2) AS object_name, countIf(query_kind = 'Select') AS read_count, countIf(query_kind LIKE '%Insert%') AS write_count, if(countIf(query_kind = 'Select') = 0, NULL, toString(maxIf(event_time, query_kind = 'Select'))) AS last_read FROM system.query_log ARRAY JOIN tables AS full_name WHERE type = 'QueryFinish' AND is_initial_query = 1 AND startsWith(replaceAll(full_name, '`', ''), concat(currentDatabase(), '.')) GROUP BY full_name",
            columns: Some(
                "SELECT full_name AS column_path, count() AS read_count FROM system.query_log ARRAY JOIN columns AS full_name WHERE type = 'QueryFinish' AND is_initial_query = 1 AND query_kind = 'Select' AND startsWith(replaceAll(full_name, '`', ''), concat(currentDatabase(), '.')) GROUP BY full_name",
            ),
            since: Some(
                "SELECT if(count() = 0, NULL, toString(min(event_time))) AS since FROM system.query_log",
            ),
        },
        ConnectionKind::OracleNet => Counters {
            unit: Unit::RowsSinceStatistics,
            tables: "SELECT table_owner AS schema_name, table_name AS object_name, SUM(inserts + updates + deletes) AS write_count FROM all_tab_modifications WHERE partition_name IS NULL GROUP BY table_owner, table_name",
            columns: None,
            since: None,
        },
        _ => return None,
    };
    Some(counters)
}

/// A count rounded so far that a file seldom changes and names no habit.
fn bucket(count: u64) -> &'static str {
    match count {
        0 => "none counted",
        1..=9 => "under 10",
        10..=99 => "10 to 99",
        100..=999 => "100 to 999",
        _ => "1,000 or more",
    }
}

fn server_bucket(count: Option<i64>) -> &'static str {
    count.map_or("not counted", |n| bucket(u64::try_from(n).unwrap_or(0)))
}

/// The opt-in page. Rounded counts only: no SQL, values, people or times.
pub fn render(report: &UsageReport) -> String {
    let mut out = format!(
        "{GENERATED}\n# Usage\n\nRounded counts. Query runs come from the SQLly history of the computer that wrote this page, so they do not show what applications do.\n"
    );
    match &report.history {
        HistoryState::Failed(_) => out.push_str("\nThe query history could not be read.\n"),
        HistoryState::Read {
            truncated: true, ..
        } => out.push_str("\nOnly the newest part of the query history was counted.\n"),
        HistoryState::Read { .. } => {}
    }
    match &report.server {
        ServerCounters::Read {
            unit, truncated, ..
        } => {
            let _ = writeln!(out, "\n{}", unit.english());
            if *unit != Unit::RowsSinceStatistics {
                out.push_str("\nThe server's counters start again when it restarts or its statistics are cleared, so none counted does not mean never used.\n");
            }
            if *truncated {
                out.push_str("\nOnly part of the server's counters was read.\n");
            }
        }
        ServerCounters::NotKept => {
            out.push_str("\nThis server keeps no counters that SQLly reads.\n");
        }
        ServerCounters::Failed(_) => out.push_str("\nThe server's counters could not be read.\n"),
    }
    out.push_str("\n| Name | Query runs | Columns named in queries | Server reads | Server writes |\n| --- | --- | --- | --- | --- |\n");
    let history = matches!(report.history, HistoryState::Read { .. });
    for table in &report.tables {
        let named = table.columns.iter().filter(|c| c.runs > 0).count();
        let (runs, columns) = if history {
            (
                bucket(table.runs),
                format!("{named} of {}", table.columns.len()),
            )
        } else {
            ("not counted", "not counted".to_string())
        };
        let _ = writeln!(
            out,
            "| {} | {runs} | {columns} | {} | {} |",
            code(&table.id.label()),
            server_bucket(table.server.as_ref().and_then(|s| s.reads)),
            server_bucket(table.server.as_ref().and_then(|s| s.writes)),
        );
    }
    out
}

/// Tables with no use anywhere that was counted. Where the server has
/// counters, a table it did not count reads of is not called unused.
pub fn unused(report: &UsageReport) -> Vec<&ObjectId> {
    let counted = matches!(report.history, HistoryState::Read { .. })
        && !matches!(report.server, ServerCounters::Failed(_));
    let kept = matches!(report.server, ServerCounters::Read { .. });
    report
        .tables
        .iter()
        .filter(|t| {
            let idle = |s: &ServerUse| s.reads == Some(0) && s.writes.unwrap_or(0) == 0;
            counted && t.runs == 0 && (!kept || t.server.as_ref().is_some_and(idle))
        })
        .map(|t| &t.id)
        .collect()
}

/// Uses by table for sorting in a list: the most used first.
pub fn ranked(report: &UsageReport) -> Vec<&TableUsage> {
    let mut by: BTreeMap<_, &TableUsage> = BTreeMap::new();
    for table in &report.tables {
        let reads = table.server.as_ref().and_then(|s| s.reads).unwrap_or(0);
        by.insert(
            (
                std::cmp::Reverse(table.runs),
                std::cmp::Reverse(reads),
                &table.id,
            ),
            table,
        );
    }
    by.into_values().collect()
}

#[cfg(test)]
mod tests {
    use super::super::catalog::tests::{answer, s, shop};
    use super::super::sources::{Source, SourceKind};
    use super::*;
    use sqlly_core::CellValue;

    fn empty(catalog: &Catalog) -> Vec<TableUsage> {
        catalog
            .tables
            .iter()
            .map(|t| TableUsage {
                id: t.id.clone(),
                runs: 0,
                last: None,
                columns: t
                    .columns
                    .iter()
                    .map(|c| ColumnUsage {
                        name: c.name.clone(),
                        ..ColumnUsage::default()
                    })
                    .collect(),
                server: None,
            })
            .collect()
    }

    fn ran(sql: &str, runs: u64, last: &str) -> Source {
        Source {
            kind: SourceKind::History,
            label: String::new(),
            sql: sql.to_string(),
            runs,
            last: Some(last.to_string()),
        }
    }

    fn report() -> UsageReport {
        let catalog = shop();
        let mut tables = empty(&catalog);
        let unclear = count_history(
            &mut tables,
            &Shape::new(&catalog, "db"),
            &[
                ran(
                    "SELECT name FROM customers WHERE name = 'Ann Secret'",
                    12,
                    "2026-02-01",
                ),
                ran("SELECT name FROM customers", 3, "2026-01-01"),
                ran("SELECT * FROM customers", 1, "2026-01-01"),
                ran("SELECT id FROM customers, orders", 1, "2026-01-01"),
            ],
        );
        assert_eq!(unclear, 1);
        UsageReport {
            tables,
            history: HistoryState::Read {
                statements: 4,
                unclear,
                truncated: false,
            },
            server: ServerCounters::NotKept,
        }
    }

    #[test]
    fn runs_reach_named_columns_only() {
        let report = report();
        let customers = &report.tables[0];
        assert_eq!(customers.runs, 17);
        assert_eq!(customers.last.as_deref(), Some("2026-02-01"));
        assert_eq!(customers.columns[1].runs, 15);
        // `*` and an unclear `id` are not counted for the column.
        assert_eq!(customers.columns[0].runs, 0);
        assert_eq!(ranked(&report)[0].id.name, "customers");
        assert!(unused(&report).is_empty());
    }

    #[test]
    fn the_page_has_rounded_counts_and_nothing_personal() {
        let page = render(&report());
        assert!(page.contains("10 to 99"), "{page}");
        for hidden in ["Ann", "2026", "17", "SELECT"] {
            assert!(!page.contains(hidden), "{hidden}: {page}");
        }
    }

    #[test]
    fn a_failed_read_is_not_zero_uses() {
        let mut report = report();
        report.tables = empty(&shop());
        report.history = HistoryState::Failed("locked".to_string());
        report.server = ServerCounters::Failed("denied".to_string());
        let page = render(&report);
        assert!(page.contains("could not be read"));
        assert!(!page.contains("none counted"), "{page}");
        assert!(unused(&report).is_empty());
    }

    #[test]
    fn a_table_the_server_did_not_count_is_not_called_unused() {
        let mut report = report();
        report.tables = empty(&shop());
        assert_eq!(unused(&report).len(), 2);
        report.server = ServerCounters::Read {
            unit: Unit::ScansAndRows,
            since: None,
            truncated: false,
        };
        assert!(unused(&report).is_empty());
        let mut counts = ServerUse {
            reads: Some(0),
            writes: None,
            last_read: None,
        };
        report.tables[0].server = Some(counts.clone());
        assert_eq!(unused(&report).len(), 1);
        counts.reads = None;
        report.tables[0].server = Some(counts);
        assert!(unused(&report).is_empty());
        // A count of zero covers only the time since the counters began.
        let page = render(&report);
        assert!(
            page.contains("none counted does not mean never used"),
            "{page}"
        );
    }

    #[test]
    fn server_counts_find_their_table() {
        let catalog = shop();
        let mut tables = empty(&catalog);
        let names = Names {
            engine: DatabaseType::Postgres,
            database: "db".to_string(),
        };
        // No `last_read` column, as on older servers.
        let rows = answer(
            &["schema_name", "object_name", "read_count", "write_count"],
            vec![
                vec![s("public"), s("orders"), CellValue::I64(5), CellValue::Null],
                vec![
                    s("public"),
                    s("unknown"),
                    CellValue::I64(9),
                    CellValue::I64(9),
                ],
            ],
        );
        count_server(&mut tables, &rows, &names);
        assert_eq!(tables[0].server, None);
        assert_eq!(
            tables[1].server,
            Some(ServerUse {
                reads: Some(5),
                writes: None,
                last_read: None
            })
        );
    }

    #[test]
    fn every_counter_read_is_judged_a_read() {
        for engine in [
            DatabaseType::SqlServer,
            DatabaseType::Postgres,
            DatabaseType::MySql,
            DatabaseType::ClickHouse,
            DatabaseType::Oracle,
        ] {
            let counters = counters_sql(engine).unwrap();
            for sql in [Some(counters.tables), counters.columns, counters.since]
                .into_iter()
                .flatten()
            {
                let verdict = sqlly_intel::query::safety::classify_select_only_for(engine, sql);
                assert!(verdict.select_only, "{engine:?}: {:?}", verdict.reason);
            }
        }
        assert!(counters_sql(DatabaseType::Sqlite).is_none());
    }
}
