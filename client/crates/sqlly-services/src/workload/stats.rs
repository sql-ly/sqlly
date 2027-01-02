//! Statement statistics as the server keeps them, read into one shape.
//!
//! SQL Server's Query Store and ClickHouse's query log know when each run
//! happened, so they answer for a period. The other sources only keep running
//! totals; [`super::snapshot`] turns two readings of those into a period.

use chrono::{DateTime, Duration, Utc};
use sqlly_intel::plans::IndexDdlDialect;
use tokio_util::sync::CancellationToken;

use super::{Engine, Target, literal};
use crate::tool_read::{ReadError, ToolTable};

/// Statements read from the server: the ones with the most total time.
pub const STATEMENT_CAP: usize = 1_000;

/// Finds SQLly's own statistics reads again, to leave them out.
const MARKER: &str = "sqlly:insights";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    QueryStore,
    PlanCache,
    PgStatStatements,
    Digests,
    QueryLog,
    SqlArea,
}

impl Source {
    /// Stable id, used in saved snapshots.
    pub fn id(self) -> &'static str {
        match self {
            Self::QueryStore => "query_store",
            Self::PlanCache => "plan_cache",
            Self::PgStatStatements => "pg_stat_statements",
            Self::Digests => "digests",
            Self::QueryLog => "query_log",
            Self::SqlArea => "sql_area",
        }
    }

    /// The name the vendor's documentation uses. Never translated.
    pub fn name(self) -> &'static str {
        match self {
            Self::QueryStore => "Query Store",
            Self::PlanCache => "sys.dm_exec_query_stats",
            Self::PgStatStatements => "pg_stat_statements",
            Self::Digests => "performance_schema",
            Self::QueryLog => "system.query_log",
            Self::SqlArea => "V$SQLAREA",
        }
    }
}

/// Totals over some period. A figure the engine does not keep is `None`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Counters {
    pub calls: f64,
    pub total_ms: f64,
    pub rows: Option<f64>,
    /// Blocks found in memory.
    pub hits: Option<f64>,
    /// Blocks read from disk.
    pub reads: Option<f64>,
}

impl Counters {
    pub fn mean_ms(&self) -> Option<f64> {
        (self.calls > 0.0).then(|| self.total_ms / self.calls)
    }

    /// Share of blocks found in memory, when any were touched.
    pub fn cache_hit(&self) -> Option<f64> {
        let (hits, reads) = (self.hits?, self.reads?);
        (hits + reads > 0.0).then(|| hits / (hits + reads))
    }

    pub fn rows_per_call(&self) -> Option<f64> {
        self.rows
            .filter(|_| self.calls > 0.0)
            .map(|rows| rows / self.calls)
    }

    pub fn add(&mut self, other: &Self) {
        fn sum(a: Option<f64>, b: Option<f64>) -> Option<f64> {
            match (a, b) {
                (Some(a), Some(b)) => Some(a + b),
                (a, b) => a.or(b),
            }
        }
        self.calls += other.calls;
        self.total_ms += other.total_ms;
        self.rows = sum(self.rows, other.rows);
        self.hits = sum(self.hits, other.hits);
        self.reads = sum(self.reads, other.reads);
    }
}

/// How to fetch the plan the server itself holds for a statement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlanRef {
    QueryStore {
        query_id: i64,
    },
    /// A cached plan and the statement's place in its batch.
    PlanCache {
        handle: String,
        start: i64,
        end: i64,
    },
    Cursor {
        sql_id: String,
    },
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Statement {
    /// One counter row on the server.
    pub key: String,
    /// The statement, across users and cached copies.
    pub id: String,
    /// Changes when the server starts this row over.
    pub token: Option<String>,
    /// Normalised text, or the text itself where the engine keeps that.
    /// `None` when this login may not see it.
    pub text: Option<String>,
    /// One recorded run with its real values.
    pub sample: Option<String>,
    pub database: Option<String>,
    pub user: Option<String>,
    pub plan: Option<PlanRef>,
    /// Distinct plans the server recorded in the period.
    pub plan_count: Option<i64>,
    pub counters: Counters,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Reading {
    pub source: Source,
    /// The server that answered. One address can lead to several, each with
    /// its own totals: replicas behind an endpoint, instances of a cluster.
    pub server: Option<String>,
    pub taken_at: DateTime<Utc>,
    /// Set when the server answered for a period; `None` for running totals.
    pub period: Option<(DateTime<Utc>, DateTime<Utc>)>,
    /// When running totals started, if the server says.
    pub since: Option<DateTime<Utc>>,
    pub statements: Vec<Statement>,
    /// More statements exist than were read.
    pub truncated: bool,
    /// Statements whose text this login may not see.
    pub hidden: usize,
    /// Statements the server dropped because its table was full.
    pub evicted: Option<i64>,
    /// Time of statements the server lumped together for lack of room.
    pub unnamed_ms: Option<f64>,
}

/// Hours before now, `from` the older end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Hours {
    pub from: u32,
    pub to: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum StatsError {
    #[error("the pg_stat_statements extension is not installed in this database")]
    ExtensionMissing,
    #[error("performance_schema is turned off on this server")]
    PerformanceSchemaOff,
    #[error(transparent)]
    Read(#[from] ReadError),
}

/// What a PostgreSQL server offers this module.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PgFacts {
    /// `server_version_num`, such as 160004.
    pub version: i64,
    pub stats_schema: Option<String>,
    /// Extension version as (major, minor).
    pub stats_version: (u32, u32),
    pub hypopg_schema: Option<String>,
}

const PG_FACTS_SQL: &str = "SELECT current_setting('server_version_num') AS version_num, \
     (SELECT n.nspname FROM pg_extension e JOIN pg_namespace n ON n.oid = e.extnamespace \
     WHERE e.extname = 'pg_stat_statements') AS stats_schema, \
     (SELECT e.extversion FROM pg_extension e WHERE e.extname = 'pg_stat_statements') \
     AS stats_version, \
     (SELECT n.nspname FROM pg_extension e JOIN pg_namespace n ON n.oid = e.extnamespace \
     WHERE e.extname = 'hypopg') AS hypopg_schema";

pub async fn pg_facts(target: &Target, cancel: &CancellationToken) -> Result<PgFacts, ReadError> {
    Ok(parse_pg_facts(&target.read(PG_FACTS_SQL, cancel).await?))
}

fn parse_pg_facts(table: &ToolTable) -> PgFacts {
    let version = table.text(0, &["stats_version"]).unwrap_or_default();
    let mut parts = version.split('.').map(|part| part.parse().unwrap_or(0));
    PgFacts {
        version: table.integer(0, &["version_num"]).unwrap_or(0),
        stats_schema: table.text(0, &["stats_schema"]),
        stats_version: (parts.next().unwrap_or(0), parts.next().unwrap_or(0)),
        hypopg_schema: table.text(0, &["hypopg_schema"]),
    }
}

/// Read the statistics. `hours` applies where the server knows the period and
/// is ignored where it only keeps running totals.
pub async fn read_statements(
    target: &Target,
    hours: Hours,
    cancel: &CancellationToken,
) -> Result<Reading, StatsError> {
    let now = Utc::now();
    match target.engine {
        Engine::Postgres => read_postgres(target, now, cancel).await,
        Engine::SqlServer => {
            let state = target
                .read(
                    "SELECT actual_state FROM sys.database_query_store_options",
                    cancel,
                )
                .await;
            // Only 2 (READ_WRITE) still records. In READ_ONLY it is full, or
            // this is a replica showing what the primary ran; the plan cache
            // answers in both cases, and without the right to look.
            let on = state.ok().and_then(|t| t.integer(0, &["actual_state"])) == Some(2);
            if on {
                let table = target.read(&query_store_sql(hours), cancel).await?;
                Ok(windowed(Source::QueryStore, now, hours, &table))
            } else {
                let table = target.read(&plan_cache_sql(), cancel).await?;
                Ok(cumulative(Source::PlanCache, now, &table))
            }
        }
        Engine::MySql | Engine::MariaDb => {
            let on = target
                .read("SELECT @@performance_schema AS enabled", cancel)
                .await?;
            if !super::flag(&on, 0, "enabled") {
                return Err(StatsError::PerformanceSchemaOff);
            }
            let table = target.read(&digest_sql(), cancel).await?;
            Ok(cumulative(Source::Digests, now, &table))
        }
        Engine::ClickHouse => {
            let table = target.read(&query_log_sql(hours), cancel).await?;
            Ok(windowed(Source::QueryLog, now, hours, &table))
        }
        Engine::Oracle => {
            let table = target.read(&sql_area_sql(), cancel).await?;
            Ok(cumulative(Source::SqlArea, now, &table))
        }
    }
}

async fn read_postgres(
    target: &Target,
    now: DateTime<Utc>,
    cancel: &CancellationToken,
) -> Result<Reading, StatsError> {
    let facts = pg_facts(target, cancel).await?;
    let Some(schema) = facts.stats_schema.as_deref() else {
        return Err(StatsError::ExtensionMissing);
    };
    let schema = IndexDdlDialect::Postgres.quote(schema);
    let table = target
        .read(&pg_statements_sql(&schema, facts.stats_version), cancel)
        .await?;
    let mut reading = cumulative(Source::PgStatStatements, now, &table);
    if facts.stats_version >= (1, 9)
        && let Ok(info) = target
            .read(
                &format!(
                    "SELECT dealloc, EXTRACT(EPOCH FROM stats_reset)::bigint AS reset_epoch \
                     FROM {schema}.pg_stat_statements_info"
                ),
                cancel,
            )
            .await
    {
        reading.evicted = info.integer(0, &["dealloc"]);
        reading.since = info
            .integer(0, &["reset_epoch"])
            .and_then(|epoch| DateTime::from_timestamp(epoch, 0));
    }
    Ok(reading)
}

/// `schema` is already quoted.
fn pg_statements_sql(schema: &str, version: (u32, u32)) -> String {
    let time = if version >= (1, 8) {
        "total_exec_time"
    } else {
        "total_time"
    };
    // A time is written in the session's time zone, so the same moment reads
    // differently after a clock change. Seconds do not.
    let since = if version >= (1, 11) {
        ", EXTRACT(EPOCH FROM s.stats_since)::text AS since_token"
    } else {
        ""
    };
    format!(
        "SELECT s.*, r.rolname AS user_name{since}, \
         inet_server_addr()::text AS server_name FROM {schema}.pg_stat_statements s \
         LEFT JOIN pg_catalog.pg_roles r ON r.oid = s.userid \
         WHERE s.dbid = (SELECT d.oid FROM pg_catalog.pg_database d \
         WHERE d.datname = current_database()) \
         ORDER BY s.{time} DESC LIMIT {STATEMENT_CAP}"
    )
}

fn query_store_sql(hours: Hours) -> String {
    let until = if hours.to == 0 {
        String::new()
    } else {
        format!(
            " AND i.end_time <= DATEADD(HOUR, -{}, SYSDATETIMEOFFSET())",
            hours.to
        )
    };
    format!(
        "WITH runs AS (SELECT p.query_id, \
         SUM(CAST(rs.count_executions AS float)) AS calls, \
         SUM(rs.avg_duration * rs.count_executions) / 1000.0 AS total_ms, \
         SUM(rs.avg_rowcount * rs.count_executions) AS row_total, \
         SUM(rs.avg_logical_io_reads * rs.count_executions) AS logical_reads, \
         SUM(rs.avg_physical_io_reads * rs.count_executions) AS physical_reads, \
         COUNT(DISTINCT p.plan_id) AS plan_count, \
         MIN(DATEDIFF_BIG(SECOND, '1970-01-01T00:00:00+00:00', i.start_time)) AS from_epoch \
         FROM sys.query_store_runtime_stats rs \
         JOIN sys.query_store_plan p ON p.plan_id = rs.plan_id \
         JOIN sys.query_store_runtime_stats_interval i \
         ON i.runtime_stats_interval_id = rs.runtime_stats_interval_id \
         WHERE i.end_time > DATEADD(HOUR, -{from}, SYSDATETIMEOFFSET()){until} \
         GROUP BY p.query_id) \
         SELECT TOP ({STATEMENT_CAP}) r.*, t.query_sql_text AS statement_text, \
         DB_NAME() AS database_name \
         FROM runs r JOIN sys.query_store_query q ON q.query_id = r.query_id \
         JOIN sys.query_store_query_text t ON t.query_text_id = q.query_text_id \
         WHERE q.is_internal_query = 0 AND t.query_sql_text NOT LIKE '%query_store_runtime_stats%' \
         ORDER BY r.total_ms DESC",
        from = hours.from,
    )
}

fn plan_cache_sql() -> String {
    // The text of an ad hoc statement does not say which database it ran in;
    // its plan does.
    format!(
        "SELECT TOP ({STATEMENT_CAP}) @@SERVERNAME AS server_name, \
         CONVERT(varchar(20), qs.query_hash, 1) AS query_hash, \
         CONVERT(varchar(130), qs.sql_handle, 1) AS sql_handle, \
         CONVERT(varchar(130), qs.plan_handle, 1) AS plan_handle, \
         qs.statement_start_offset AS start_offset, qs.statement_end_offset AS end_offset, \
         CONVERT(varchar(33), qs.creation_time, 126) AS token, \
         qs.execution_count AS calls, qs.total_elapsed_time / 1000.0 AS total_ms, \
         qs.total_rows AS row_total, qs.total_logical_reads AS logical_reads, \
         qs.total_physical_reads AS physical_reads, DB_NAME(d.dbid) AS database_name, \
         SUBSTRING(st.text, qs.statement_start_offset / 2 + 1, \
         (CASE qs.statement_end_offset WHEN -1 THEN DATALENGTH(st.text) \
         ELSE qs.statement_end_offset END - qs.statement_start_offset) / 2 + 1) AS statement_text \
         FROM sys.dm_exec_query_stats qs \
         CROSS APPLY sys.dm_exec_sql_text(qs.sql_handle) st \
         CROSS APPLY (SELECT CONVERT(int, a.value) AS dbid \
         FROM sys.dm_exec_plan_attributes(qs.plan_handle) a WHERE a.attribute = 'dbid') d \
         WHERE d.dbid = DB_ID() \
         AND st.text NOT LIKE '%dm_exec_query_stats%' \
         ORDER BY qs.total_elapsed_time DESC"
    )
}

fn digest_sql() -> String {
    format!(
        "SELECT d.*, UNIX_TIMESTAMP(d.FIRST_SEEN) AS since_token, @@hostname AS server_name \
         FROM performance_schema.events_statements_summary_by_digest d \
         ORDER BY d.SUM_TIMER_WAIT DESC LIMIT {STATEMENT_CAP}"
    )
}

fn query_log_sql(hours: Hours) -> String {
    let Hours { from, to } = hours;
    // Both row counts hold what an INSERT wrote, so they are not added.
    format!(
        "SELECT toString(normalized_query_hash) AS statement_id, count() AS calls, \
         sum(query_duration_ms) AS total_ms, sum(greatest(result_rows, written_rows)) AS row_total, \
         normalizeQuery(any(query)) AS statement_text, argMax(query, event_time) AS sample_text, \
         argMax(current_database, event_time) AS database_name, if(uniqExact(user) = 1, toString(any(user)), '') AS user_name \
         FROM system.query_log \
         WHERE type = 'QueryFinish' AND is_initial_query \
         AND event_date >= toDate(now() - INTERVAL {from} HOUR) \
         AND event_time >= now() - INTERVAL {from} HOUR \
         AND event_time < now() - INTERVAL {to} HOUR \
         AND query NOT LIKE '%{MARKER}%' \
         GROUP BY normalized_query_hash ORDER BY total_ms DESC LIMIT {STATEMENT_CAP} /* {MARKER} */"
    )
}

fn sql_area_sql() -> String {
    format!(
        "SELECT * FROM (SELECT a.sql_id, a.sql_fulltext AS statement_text, a.executions AS calls, \
         a.elapsed_time / 1000 AS total_ms, a.rows_processed AS row_total, \
         a.buffer_gets AS logical_reads, a.disk_reads AS physical_reads, \
         a.first_load_time AS token, \
         SYS_CONTEXT('USERENV', 'INSTANCE') AS server_name, a.parsing_schema_name AS database_name, \
         a.parsing_schema_name AS user_name \
         FROM v$sqlarea a WHERE a.parsing_schema_name NOT IN ('SYS', 'SYSTEM') \
         ORDER BY a.elapsed_time DESC) WHERE ROWNUM <= {STATEMENT_CAP}"
    )
}

fn windowed(source: Source, now: DateTime<Utc>, hours: Hours, table: &ToolTable) -> Reading {
    let mut reading = cumulative(source, now, table);
    let asked = now - Duration::hours(i64::from(hours.from));
    // Query Store keeps whole intervals, so the period starts where the
    // first interval did.
    let from = (0..table.rows.len())
        .filter_map(|row| table.integer(row, &["from_epoch"]))
        .min()
        .and_then(|epoch| DateTime::from_timestamp(epoch, 0))
        .unwrap_or(asked);
    reading.period = Some((from, now - Duration::hours(i64::from(hours.to))));
    reading
}

fn cumulative(source: Source, now: DateTime<Utc>, table: &ToolTable) -> Reading {
    let mut reading = Reading {
        source,
        server: table.text(0, &["server_name"]),
        taken_at: now,
        period: None,
        since: None,
        statements: Vec::with_capacity(table.rows.len()),
        truncated: table.truncated || table.rows.len() >= STATEMENT_CAP,
        hidden: 0,
        evicted: None,
        unnamed_ms: None,
    };
    for row in 0..table.rows.len() {
        let Some(statement) = parse_statement(source, table, row) else {
            // MySQL's row for everything that no longer fitted.
            if source == Source::Digests
                && let Some(ps) = table.number(row, &["SUM_TIMER_WAIT"])
            {
                *reading.unnamed_ms.get_or_insert(0.0) += ps / 1e9;
            }
            continue;
        };
        if statement.text.is_none() {
            reading.hidden += 1;
        }
        // Statements whose id is hidden share one key per user, and a key
        // stands for one set of totals.
        if statement.token.is_none()
            && let Some(known) = reading
                .statements
                .iter_mut()
                .find(|known| known.key == statement.key)
        {
            known.counters.add(&statement.counters);
            continue;
        }
        reading.statements.push(statement);
    }
    reading
}

fn parse_statement(source: Source, table: &ToolTable, row: usize) -> Option<Statement> {
    let text = |names: &[&str]| table.text(row, names);
    let number = |names: &[&str]| table.number(row, names);
    // Logical reads count every page touched; the ones that also went to
    // disk are the misses.
    let paged = || {
        let logical = number(&["logical_reads"]);
        let physical = number(&["physical_reads"]);
        (
            logical
                .zip(physical)
                .map(|(all, disk)| (all - disk).max(0.0)),
            physical,
        )
    };
    let common = |hits, reads| Counters {
        calls: number(&["calls"]).unwrap_or(0.0),
        total_ms: number(&["total_ms"]).unwrap_or(0.0),
        rows: number(&["row_total"]),
        hits,
        reads,
    };
    match source {
        Source::PgStatStatements => {
            let query = text(&["query"]).filter(|query| query != "<insufficient privilege>");
            let queryid = text(&["queryid"]);
            // Hidden rows are added up, and a sum has no one start.
            let token = queryid
                .as_ref()
                .and_then(|_| text(&["since_token", "stats_since"]));
            let id = queryid
                .unwrap_or_else(|| format!("hidden-{}", text(&["userid"]).unwrap_or_default()));
            Some(Statement {
                key: format!(
                    "{}:{id}:{}",
                    text(&["userid"]).unwrap_or_default(),
                    text(&["toplevel"]).unwrap_or_default()
                ),
                id,
                token,
                text: query,
                user: text(&["user_name"]),
                counters: Counters {
                    calls: number(&["calls"]).unwrap_or(0.0),
                    total_ms: number(&["total_exec_time", "total_time"]).unwrap_or(0.0),
                    rows: number(&["rows"]),
                    hits: number(&["shared_blks_hit"]),
                    reads: number(&["shared_blks_read"]),
                },
                ..Statement::default()
            })
        }
        Source::QueryStore => {
            let query_id = table.integer(row, &["query_id"])?;
            let (hits, reads) = paged();
            Some(Statement {
                key: query_id.to_string(),
                id: query_id.to_string(),
                text: text(&["statement_text"]),
                database: text(&["database_name"]),
                plan: Some(PlanRef::QueryStore { query_id }),
                plan_count: table.integer(row, &["plan_count"]),
                counters: common(hits, reads),
                ..Statement::default()
            })
        }
        Source::PlanCache => {
            let handle = text(&["plan_handle"])?;
            let start = table.integer(row, &["start_offset"]).unwrap_or(0);
            let end = table.integer(row, &["end_offset"]).unwrap_or(-1);
            let (hits, reads) = paged();
            Some(Statement {
                key: format!("{handle}:{start}"),
                id: text(&["query_hash"])?,
                token: text(&["token"]),
                text: text(&["statement_text"]),
                database: text(&["database_name"]),
                plan: Some(PlanRef::PlanCache { handle, start, end }),
                counters: common(hits, reads),
                ..Statement::default()
            })
        }
        Source::Digests => {
            let digest = text(&["DIGEST"])?;
            let schema = text(&["SCHEMA_NAME"]);
            let id = match &schema {
                Some(schema) => format!("{digest}@{schema}"),
                None => digest,
            };
            let sent = number(&["SUM_ROWS_SENT"]);
            let changed = number(&["SUM_ROWS_AFFECTED"]);
            Some(Statement {
                key: id.clone(),
                id,
                token: text(&["since_token", "FIRST_SEEN"]),
                text: text(&["DIGEST_TEXT"]),
                sample: text(&["QUERY_SAMPLE_TEXT"]),
                database: schema,
                counters: Counters {
                    calls: number(&["COUNT_STAR"]).unwrap_or(0.0),
                    // Picoseconds.
                    total_ms: number(&["SUM_TIMER_WAIT"]).unwrap_or(0.0) / 1e9,
                    rows: sent.map(|sent| sent + changed.unwrap_or(0.0)),
                    hits: None,
                    reads: None,
                },
                ..Statement::default()
            })
        }
        Source::QueryLog => {
            let id = text(&["statement_id"])?;
            Some(Statement {
                key: id.clone(),
                id,
                text: text(&["statement_text"]),
                sample: text(&["sample_text"]),
                database: text(&["database_name"]),
                user: text(&["user_name"]),
                counters: common(None, None),
                ..Statement::default()
            })
        }
        Source::SqlArea => {
            let sql_id = text(&["sql_id"])?;
            let (hits, reads) = paged();
            Some(Statement {
                key: sql_id.clone(),
                id: sql_id.clone(),
                token: text(&["token"]),
                text: text(&["statement_text"]),
                database: text(&["database_name"]),
                user: text(&["user_name"]),
                plan: Some(PlanRef::Cursor { sql_id }),
                counters: common(hits, reads),
                ..Statement::default()
            })
        }
    }
}

/// SQL that returns the plans the server holds for `plan`, newest first.
pub(crate) fn stored_plan_sql(plan: &PlanRef) -> Option<String> {
    match plan {
        PlanRef::QueryStore { query_id } => Some(format!(
            "SELECT TOP (10) p.plan_id, CONVERT(varchar(20), p.query_plan_hash, 1) AS plan_hash, \
             CONVERT(varchar(33), p.last_execution_time, 126) AS last_used, \
             CONVERT(nvarchar(max), p.query_plan) AS plan_document \
             FROM sys.query_store_plan p WHERE p.query_id = {query_id} \
             ORDER BY p.last_execution_time DESC"
        )),
        PlanRef::PlanCache { handle, start, end } => {
            // The handle goes in unquoted, so nothing but a hex number may.
            let digits = handle.strip_prefix("0x")?;
            if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
                return None;
            }
            Some(format!(
                "SELECT CONVERT(nvarchar(max), qp.query_plan) AS plan_document \
                 FROM sys.dm_exec_text_query_plan(0x{digits}, {start}, {end}) qp"
            ))
        }
        PlanRef::Cursor { sql_id } => {
            let id = literal(Engine::Oracle, sql_id);
            let line = sqlly_intel::plans::oracle_plan_rows_sql();
            // The same columns the plan reader expects, from the cursor
            // cache in place of PLAN_TABLE.
            let columns = line.split(" FROM PLAN_TABLE").next()?.to_string();
            Some(format!(
                "{columns} FROM v$sql_plan p WHERE p.sql_id = {id} \
                 AND p.child_number = (SELECT MAX(c.child_number) \
                 KEEP (DENSE_RANK LAST ORDER BY c.last_active_time) \
                 FROM v$sql c WHERE c.sql_id = {id}) ORDER BY p.id"
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::testing::table;
    use super::*;

    #[test]
    fn hidden_statements_are_counted_and_never_shown_as_text() {
        let t = table(
            &[
                "userid",
                "queryid",
                "query",
                "calls",
                "total_exec_time",
                "rows",
            ],
            &[
                &["10", "", "<insufficient privilege>", "3", "9.5", "1"],
                &["11", "77", "SELECT $1", "4", "8", "4"],
            ],
        );
        let reading = cumulative(Source::PgStatStatements, Utc::now(), &t);
        assert_eq!(reading.hidden, 1);
        assert_eq!(reading.statements[0].text, None);
        assert_eq!(reading.statements[1].id, "77");
        assert_eq!(reading.statements[1].counters.mean_ms(), Some(2.0));
        // Columns this version does not have are unknown, not zero.
        assert_eq!(reading.statements[1].counters.cache_hit(), None);
    }

    #[test]
    fn hidden_statements_of_one_user_become_one_total() {
        let columns = ["userid", "queryid", "query", "calls", "total_exec_time"];
        let hidden = "<insufficient privilege>";
        let t = table(
            &columns,
            &[
                &["10", "", hidden, "3", "9.5"],
                &["10", "", hidden, "4", "0.5"],
                &["11", "", hidden, "1", "1"],
            ],
        );
        let reading = cumulative(Source::PgStatStatements, Utc::now(), &t);
        assert_eq!(reading.hidden, 3);
        assert_eq!(reading.statements.len(), 2);
        assert_eq!(reading.statements[0].counters.calls, 7.0);
        assert_eq!(reading.statements[0].counters.total_ms, 10.0);
    }

    #[test]
    fn mysql_time_is_picoseconds_and_the_overflow_row_is_kept_apart() {
        let t = table(
            &[
                "SCHEMA_NAME",
                "DIGEST",
                "DIGEST_TEXT",
                "COUNT_STAR",
                "SUM_TIMER_WAIT",
                "SUM_ROWS_SENT",
            ],
            &[
                &["shop", "ab", "SELECT ?", "2", "4000000000", "6"],
                &["", "", "", "9", "7000000000", "0"],
            ],
        );
        let reading = cumulative(Source::Digests, Utc::now(), &t);
        assert_eq!(reading.statements.len(), 1);
        assert_eq!(reading.statements[0].counters.total_ms, 4.0);
        assert_eq!(reading.unnamed_ms, Some(7.0));
    }

    #[test]
    fn cache_hit_counts_disk_pages_as_misses() {
        let t = table(
            &[
                "query_id",
                "calls",
                "total_ms",
                "logical_reads",
                "physical_reads",
            ],
            &[&["5", "1", "2", "100", "25"]],
        );
        let reading = cumulative(Source::QueryStore, Utc::now(), &t);
        assert_eq!(reading.statements[0].counters.cache_hit(), Some(0.75));
    }

    #[test]
    fn older_pg_stat_statements_uses_its_own_column_name() {
        assert!(pg_statements_sql("\"public\"", (1, 7)).contains("s.total_time DESC"));
        assert!(pg_statements_sql("\"public\"", (1, 10)).contains("s.total_exec_time DESC"));
    }

    #[test]
    fn start_times_do_not_depend_on_the_time_zone() {
        assert!(!pg_statements_sql("\"public\"", (1, 10)).contains("stats_since"));
        let pg = pg_statements_sql("\"public\"", (1, 11));
        assert!(pg.contains("EXTRACT(EPOCH FROM s.stats_since)"));
        assert!(digest_sql().contains("UNIX_TIMESTAMP(d.FIRST_SEEN)"));
    }

    #[test]
    fn statements_of_other_databases_stay_out_of_the_plan_cache_read() {
        let sql = plan_cache_sql();
        assert!(sql.contains("WHERE d.dbid = DB_ID()"));
        assert!(!sql.contains("IS NULL"));
    }

    #[test]
    fn a_plan_handle_that_is_not_hex_is_never_sent() {
        let plan = |handle: &str| PlanRef::PlanCache {
            handle: handle.into(),
            start: 0,
            end: -1,
        };
        assert!(stored_plan_sql(&plan("0x06AB")).is_some());
        assert_eq!(stored_plan_sql(&plan("0x06, 0, 0); DROP TABLE t --")), None);
        assert_eq!(stored_plan_sql(&plan("0x")), None);
    }

    #[test]
    fn the_cursor_plan_keeps_the_columns_the_reader_expects() {
        let sql = stored_plan_sql(&PlanRef::Cursor {
            sql_id: "a'b".into(),
        })
        .unwrap();
        assert!(sql.contains("AS plan_line FROM v$sql_plan p"));
        assert!(sql.contains("'a''b'"));
        assert!(!sql.contains("PLAN_TABLE"));
    }

    #[test]
    fn every_statistics_read_passes_the_read_only_check() {
        use sqlly_core::DatabaseType as D;
        let hours = Hours { from: 24, to: 0 };
        let cursor = stored_plan_sql(&PlanRef::Cursor { sql_id: "a".into() }).unwrap();
        let stored = stored_plan_sql(&PlanRef::QueryStore { query_id: 4 }).unwrap();
        for (db, sql) in [
            (D::Postgres, PG_FACTS_SQL.to_string()),
            (D::Postgres, pg_statements_sql("\"public\"", (1, 11))),
            (D::SqlServer, query_store_sql(hours)),
            (D::SqlServer, plan_cache_sql()),
            (D::SqlServer, stored),
            (D::MySql, digest_sql()),
            (D::ClickHouse, query_log_sql(hours)),
            (D::Oracle, sql_area_sql()),
            (D::Oracle, cursor),
        ] {
            let verdict = sqlly_intel::query::safety::classify_select_only_for(db, &sql);
            assert!(verdict.select_only, "{db:?}: {:?}", verdict.reason);
        }
    }
}
