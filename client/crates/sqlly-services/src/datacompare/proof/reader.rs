//! Running the check's SELECTs: every way a result can be incomplete is an
//! error here, so nothing further up can mistake a cut stream for the data.

use std::borrow::Cow;
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use sqlly_core::{CellValue, ConnectionProfile};
use sqlly_intel::query::safety::check_connection_policy_for;
use tokio_util::sync::CancellationToken;

use super::canon::cell_text;
use super::catalog::{self, Catalog, Hidden, Identity, Rows, Sequence, TableObject, my_text};
use super::plan::LeftOut;
use super::report::Incomplete;
use super::types::{Dialect, TypeClass};
use crate::masking::MaskingRules;
use crate::query::{QueryEvent, QueryExecutor};

const ROW_BUFFER: usize = 1_000;

/// One end of the comparison, ready to be read.
#[derive(Clone)]
pub struct Side {
    pub profile: Arc<ConnectionProfile>,
    pub queries: Arc<dyn QueryExecutor>,
    pub dialect: Dialect,
    /// The app's masking rules; the connection's own are in its profile.
    pub masking: Arc<MaskingRules>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadError {
    Cancelled,
    Incomplete(Incomplete),
    Failed(String),
}

impl std::fmt::Display for ReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cancelled => f.write_str("cancelled"),
            Self::Incomplete(what) => f.write_str(&what.message()),
            Self::Failed(message) => f.write_str(message),
        }
    }
}

impl From<std::io::Error> for ReadError {
    fn from(error: std::io::Error) -> Self {
        Self::Failed(format!("temporary file: {error}"))
    }
}

/// Holds reading to a number of rows per second.
pub struct Throttle {
    per_second: u64,
    started: tokio::time::Instant,
    rows: u64,
}

impl Throttle {
    pub fn new(per_second: u64) -> Self {
        Self {
            per_second,
            started: tokio::time::Instant::now(),
            rows: 0,
        }
    }

    /// Wait until reading `rows` more is within the limit.
    pub async fn took(&mut self, rows: u64) {
        if self.per_second == 0 {
            return;
        }
        self.rows += rows;
        let due = Duration::from_secs_f64(self.rows as f64 / self.per_second as f64);
        tokio::time::sleep_until(self.started + due).await;
    }
}

impl Side {
    /// `None` when the check does not support this engine.
    pub fn new(
        profile: ConnectionProfile,
        queries: Arc<dyn QueryExecutor>,
        masking: MaskingRules,
    ) -> Option<Self> {
        Some(Self {
            dialect: Dialect::for_database(profile.database_type)?,
            profile: Arc::new(profile),
            queries,
            masking: Arc::new(masking),
        })
    }

    /// The statement in a form the connection's own safety settings let through.
    fn allowed<'a>(&self, sql: &'a str) -> Cow<'a, str> {
        if self.dialect == Dialect::Postgres
            && sql.contains("set_config('")
            && check_connection_policy_for(&self.profile, sql).is_err()
        {
            return super::sql::without_set_config(sql).into();
        }
        sql.into()
    }

    /// Stream one SELECT, handing over every batch of its first result.
    pub async fn stream(
        &self,
        session: &str,
        sql: &str,
        cancel: &CancellationToken,
        throttle: &mut Throttle,
        mut take: impl FnMut(Rows) -> Result<(), ReadError>,
    ) -> Result<(), ReadError> {
        let sql = &*self.allowed(sql);
        let session = &*self.queries.closable_session(session);
        let opened = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(ReadError::Cancelled),
            opened = self
                .queries
                .execute_exact_values(&self.profile, Some(session), sql, ROW_BUFFER) => opened,
        };
        let mut handle = opened.map_err(|error| ReadError::Failed(error.to_string()))?;
        let result = loop {
            let event = tokio::select! {
                biased;
                () = cancel.cancelled() => break Err(ReadError::Cancelled),
                event = handle.events.recv() => event,
            };
            match event {
                Some(QueryEvent::Rows { index: 0, rows }) => {
                    let count = rows.len() as u64;
                    if let Err(error) = take(rows) {
                        break Err(error);
                    }
                    tokio::select! {
                        biased;
                        () = cancel.cancelled() => break Err(ReadError::Cancelled),
                        () = throttle.took(count) => {}
                    }
                }
                Some(QueryEvent::Completed { .. }) => return Ok(()),
                Some(QueryEvent::Error { message }) => return Err(ReadError::Failed(message)),
                Some(QueryEvent::Cancelled) => {
                    return Err(ReadError::Incomplete(Incomplete::Stopped));
                }
                Some(QueryEvent::TruncatedCells { .. }) => {
                    break Err(ReadError::Incomplete(Incomplete::Shortened));
                }
                Some(
                    QueryEvent::SpillManifest { .. }
                    | QueryEvent::SpillWindow { .. }
                    | QueryEvent::RowsProgress { .. },
                ) => {
                    break Err(ReadError::Incomplete(Incomplete::HeldBack));
                }
                None => return Err(ReadError::Incomplete(Incomplete::EndedEarly)),
                Some(_) => {}
            }
        };
        let _ = self.queries.cancel(&handle.task_id).await;
        result
    }

    pub async fn rows(
        &self,
        session: &str,
        sql: &str,
        cancel: &CancellationToken,
    ) -> Result<Rows, ReadError> {
        let mut all = Rows::new();
        self.stream(session, sql, cancel, &mut Throttle::new(0), |rows| {
            all.extend(rows);
            Ok(())
        })
        .await?;
        Ok(all)
    }

    /// The first cell of the first row as text; `None` for NULL or no row.
    pub async fn scalar(
        &self,
        session: &str,
        sql: &str,
        cancel: &CancellationToken,
    ) -> Result<Option<String>, ReadError> {
        let rows = self.rows(session, sql, cancel).await?;
        Ok(rows.first().and_then(|row| cell(row, 0)))
    }
}

pub fn cell(row: &[CellValue], at: usize) -> Option<String> {
    match row.get(at)? {
        CellValue::Null => None,
        value => Some(cell_text(value, &TypeClass::Other).trim().to_string()),
    }
}

/// Everything the catalog says about one side.
#[derive(Debug, Clone, Default)]
pub struct SideCatalog {
    pub catalog: Catalog,
    pub objects: Vec<TableObject>,
    /// `None` when they could not be read, with the reason in `problems`.
    pub sequences: Option<Vec<Sequence>>,
    pub objects_read: bool,
    pub problems: Vec<String>,
    /// What holds rows but cannot be compared.
    pub unread: Vec<LeftOut>,
    /// Which database this is, whatever connection leads to it.
    pub identity: Identity,
    pub hidden: Hidden,
    /// The server would not say whether it hides rows from this login.
    pub row_policies_unknown: bool,
    /// The statements that let this login see whether Oracle redacts values.
    pub redaction_grants: Option<String>,
    /// Tables may exist that the server does not list for this login.
    pub tables_may_be_missing: bool,
    /// Schemas in which no table was found: those asked for by name, and every
    /// other one where tables may be missing.
    pub schemas_unseen: Vec<String>,
}

/// Read a catalog statement, in older words if Oracle does not know a column.
async fn ask(
    side: &Side,
    session: &str,
    sql: &str,
    cancel: &CancellationToken,
) -> Result<Rows, ReadError> {
    match side.rows(session, sql, cancel).await {
        Err(ReadError::Failed(message)) if message.contains("ORA-00904") => {
            match catalog::for_older_oracle(sql) {
                Some(older) => side.rows(session, &older, cancel).await,
                None => Err(ReadError::Failed(message)),
            }
        }
        other => other,
    }
}

/// SQL Server error 208, as the driver writes it down: there is no such table
/// or view.
fn is_unknown_object(message: &str) -> bool {
    message.contains("code: 208,")
}

/// What the server keeps from this login. Whatever cannot be found out is
/// recorded as unknown, never as absent.
async fn read_hidden(
    side: &Side,
    schemas: &[String],
    session: &str,
    cancel: &CancellationToken,
    out: &mut SideCatalog,
) -> Result<(), ReadError> {
    let dialect = side.dialect;
    for sql in catalog::hidden_sql(dialect, schemas) {
        match ask(side, session, &sql, cancel).await {
            Ok(rows) => out.hidden.add(&rows),
            Err(ReadError::Cancelled) => return Err(ReadError::Cancelled),
            // SQL Server before 2016 has neither masks nor row policies. The
            // words of an error depend on the login's language.
            Err(ReadError::Failed(message))
                if dialect == Dialect::SqlServer && is_unknown_object(&message) => {}
            // Rows only: a server that masks columns lists them or fails.
            Err(error) if sql.starts_with("SELECT 'rows'") => {
                out.problems.push(error.to_string());
                out.row_policies_unknown = true;
            }
            Err(error) => return Err(error),
        }
    }
    let patterns = dialect == Dialect::MySql && no_partial_revokes(side, session, cancel).await?;
    if let Some(sql) = catalog::sight_sql(dialect, schemas, patterns) {
        let sight = match ask(side, session, &sql, cancel).await {
            Err(ReadError::Cancelled) => return Err(ReadError::Cancelled),
            rows => rows.ok().and_then(|rows| rows.first().cloned()),
        };
        let says = |at, what: &str| {
            sight
                .as_ref()
                .and_then(|row| cell(row, at))
                .is_some_and(|text| text == what)
        };
        out.tables_may_be_missing = !says(0, "0");
        if dialect == Dialect::SqlServer {
            out.row_policies_unknown |= !says(1, "1");
        }
    }
    if dialect == Dialect::MySql && !out.tables_may_be_missing {
        // Rights to single schemas may be taken out of the right to all.
        out.tables_may_be_missing = match side.rows(session, catalog::MYSQL_GRANTS, cancel).await {
            Err(ReadError::Cancelled) => return Err(ReadError::Cancelled),
            // A connection for SELECT alone refuses SHOW.
            Err(_) => !patterns,
            Ok(rows) => rows
                .iter()
                .any(|row| cell(row, 0).is_none_or(|line| line.starts_with("REVOKE"))),
        };
    }
    if dialect != Dialect::Oracle {
        return Ok(());
    }
    let never = side
        .scalar(session, catalog::ORACLE_NEVER_REDACTED, cancel)
        .await;
    match never {
        Err(ReadError::Cancelled) => return Err(ReadError::Cancelled),
        Ok(Some(text)) if text == "1" => return Ok(()),
        _ => {}
    }
    match ask(
        side,
        session,
        &catalog::oracle_redaction_sql(schemas),
        cancel,
    )
    .await
    {
        Ok(rows) => out.hidden.add(&rows),
        Err(ReadError::Cancelled) => return Err(ReadError::Cancelled),
        Err(_) => {
            let login = side.scalar(session, catalog::ORACLE_LOGIN, cancel).await?;
            out.redaction_grants = Some(catalog::oracle_redaction_grants(
                login.as_deref().unwrap_or("YOUR_LOGIN"),
            ));
        }
    }
    Ok(())
}

/// Whether this MySQL server cannot take single schemas out of a right to all:
/// the option is off, which it cannot be while such a right exists, or the
/// server is MariaDB or older than the option.
async fn no_partial_revokes(
    side: &Side,
    session: &str,
    cancel: &CancellationToken,
) -> Result<bool, ReadError> {
    match side.scalar(session, catalog::MYSQL_REVOKES, cancel).await {
        Err(ReadError::Cancelled) => return Err(ReadError::Cancelled),
        Ok(answer) => return Ok(answer.as_deref() == Some("0")),
        Err(_) => {}
    }
    match side.scalar(session, catalog::MYSQL_VERSION, cancel).await {
        Err(ReadError::Cancelled) => Err(ReadError::Cancelled),
        Ok(Some(version)) => Ok(version.contains("MariaDB") || version.starts_with("5.")),
        _ => Ok(false),
    }
}

/// Which database a side leads to, as far as the server says.
async fn read_identity(
    side: &Side,
    session: &str,
    cancel: &CancellationToken,
) -> Result<Identity, ReadError> {
    if side.dialect == Dialect::Sqlite {
        return Ok(Identity {
            instance: file_identity(&side.profile),
            ..Identity::default()
        });
    }
    let mut found = Identity::default();
    for sql in catalog::identity_sql(side.dialect) {
        match side.rows(session, sql, cancel).await {
            Err(ReadError::Cancelled) => return Err(ReadError::Cancelled),
            Ok(rows) => {
                let Some(row) = rows.first() else { continue };
                found = Identity {
                    names: cell(row, 0),
                    instance: cell(row, 1),
                    same_as: cell(row, 2),
                };
                if found.names.is_some() {
                    break;
                }
            }
            Err(_) => {}
        }
    }
    Ok(found)
}

/// The file itself: links and spellings of its path lead to the same one.
fn file_identity(profile: &ConnectionProfile) -> Option<String> {
    if profile.route != Default::default() || profile.transport != Default::default() {
        return None;
    }
    let path = std::fs::canonicalize(&profile.server).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        let about = std::fs::metadata(&path).ok()?;
        Some(format!("{}|{}", about.dev(), about.ino()))
    }
    #[cfg(not(unix))]
    Some(path.to_string_lossy().to_lowercase())
}

/// The tables and their columns alone, as they are now.
pub async fn read_columns(
    side: &Side,
    schemas: &[String],
    session: &str,
    cancel: &CancellationToken,
) -> Result<Catalog, ReadError> {
    let sql = catalog::columns_sql(side.dialect, schemas);
    let rows = ask(side, session, &sql, cancel).await?;
    Ok(catalog::parse_catalog(side.dialect, &rows, &[]))
}

pub async fn read_catalog(
    side: &Side,
    schemas: &[String],
    session: &str,
    cancel: &CancellationToken,
) -> Result<SideCatalog, ReadError> {
    let dialect = side.dialect;
    let columns = ask(
        side,
        session,
        &catalog::columns_sql(dialect, schemas),
        cancel,
    )
    .await?;
    let mut out = SideCatalog {
        objects_read: true,
        ..SideCatalog::default()
    };
    let mut rows = Rows::new();
    for sql in catalog::objects_sql(dialect, schemas) {
        match ask(side, session, &sql, cancel).await {
            Ok(found) => rows.extend(found),
            Err(ReadError::Cancelled) => return Err(ReadError::Cancelled),
            // MySQL before 8.0.16 and some compatible servers lack a view.
            Err(error) => {
                out.objects_read = false;
                out.problems.push(error.to_string());
            }
        }
    }
    out.objects = catalog::parse_objects(&rows);
    out.catalog = catalog::parse_catalog(dialect, &columns, &out.objects);
    out.sequences = match catalog::sequences_sql(dialect, schemas) {
        None => Some(Vec::new()),
        Some(sql) => match ask(side, session, &sql, cancel).await {
            Ok(rows) => Some(catalog::parse_sequences(&rows)),
            Err(ReadError::Cancelled) => return Err(ReadError::Cancelled),
            Err(error) => {
                out.problems.push(error.to_string());
                None
            }
        },
    };
    read_hidden(side, schemas, session, cancel, &mut out).await?;
    if let Some(sql) = catalog::unread_sql(dialect, schemas) {
        match ask(side, session, &sql, cancel).await {
            Ok(rows) => out.unread = catalog::parse_unread(&rows),
            Err(ReadError::Cancelled) => return Err(ReadError::Cancelled),
            Err(error) => {
                out.problems.push(error.to_string());
                out.tables_may_be_missing = true;
            }
        }
    }
    let mut asked = schemas.to_vec();
    if out.tables_may_be_missing
        && let Some(sql) = catalog::schemas_sql(dialect, schemas)
    {
        for row in ask(side, session, &sql, cancel).await? {
            asked.extend(cell(&row, 0).filter(|name| !asked.contains(name)));
        }
    }
    let seen: HashSet<&str> = out
        .catalog
        .tables
        .iter()
        .map(|t| &t.name)
        .chain(out.unread.iter().map(|l| &l.table))
        .map(|name| name.schema.as_str())
        .collect();
    asked.retain(|name| !seen.contains(name.as_str()));
    out.schemas_unseen = asked;
    out.identity = read_identity(side, session, cancel).await?;
    Ok(out)
}

/// Whether a table still is as it was at `mark`: gives the mark back, or
/// another text. `None` where marks are simply compared.
pub fn unchanged_since_sql(
    dialect: Dialect,
    schema: &str,
    table: &str,
    mark: &str,
) -> Option<String> {
    // The mark may come from a progress file.
    let plain = |s: &str, also: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_digit() || also.contains(char::from(b)))
    };
    match dialect {
        Dialect::Postgres => {
            let (start, rest) = mark.split_once('@')?;
            let (started, layout) = start.split_once('.')?;
            let (snapshot, count) = rest.split_once('/')?;
            if !plain(started, "")
                || !plain(layout, "")
                || !plain(count, "")
                || !plain(snapshot, ":,")
            {
                return None;
            }
            // Inserts and updates leave rows with a newer transaction id; a
            // delete changes the count. Anything from the oldest transaction
            // still open at the mark counts as newer: a snapshot does not list
            // the savepoints of open transactions. xmin has 32 bits: it is the last such
            // id before now. Ids mean nothing on another or restored server,
            // which the start time tells apart.
            Some(format!(
                "SELECT CASE WHEN {PG_STARTED} = '{started}' AND {} = '{layout}' AND COUNT(*) = {count} AND COUNT(*) FILTER (WHERE n.now - ((n.now - t.xmin::text::bigint) & 4294967295) >= txid_snapshot_xmin('{snapshot}'::txid_snapshot)) = 0 THEN '{mark}' ELSE 'changed' END FROM {name} t CROSS JOIN (SELECT txid_snapshot_xmax(txid_current_snapshot()) AS now) n",
                pg_layout(schema, table),
                name = dialect.table(schema, table)
            ))
        }
        Dialect::MySql => {
            let (started, writes) = mark.split_once('|')?;
            if !plain(started, "") || !plain(writes, ".") {
                return None;
            }
            // The start is worked out from whole seconds, so it can be off.
            Some(format!(
                "SELECT CASE WHEN m.mark IS NULL THEN NULL WHEN ABS(CAST(SUBSTRING_INDEX(m.mark, '|', 1) AS SIGNED) - {started}) <= 5 AND SUBSTRING_INDEX(m.mark, '|', -1) = '{writes}' THEN '{mark}' ELSE 'changed' END FROM ({}) m",
                counter_sql(dialect, schema, table)?
            ))
        }
        _ => None,
    }
}

/// Digits that change when the table, or a partition or child of it, is made
/// again or swapped. NULL with a foreign table among them: its rows change
/// without this server knowing.
fn pg_layout(schema: &str, table: &str) -> String {
    let name = Dialect::Postgres.table(schema, table).replace('\'', "''");
    format!(
        "(WITH RECURSIVE tree AS (SELECT '{name}'::regclass::oid AS oid UNION SELECT i.inhrelid FROM pg_catalog.pg_inherits i JOIN tree ON i.inhparent = tree.oid) SELECT CASE WHEN NOT bool_or(c.relkind = 'f') THEN ('x' || substr(md5(string_agg(c.oid::text || ':' || COALESCE(pg_relation_filenode(c.oid)::text, '-'), ',' ORDER BY c.oid)), 1, 15))::bit(60)::bigint::text END FROM tree JOIN pg_catalog.pg_class c ON c.oid = tree.oid)"
    )
}

const PG_STARTED: &str = "(EXTRACT(EPOCH FROM pg_postmaster_start_time()) * 1000000)::bigint::text";

/// A text that moves when the table is written to, where the server keeps one
/// this login can read. NULL where the server's counter would miss writes.
pub fn counter_sql(dialect: Dialect, schema: &str, table: &str) -> Option<String> {
    let text = |s: &str| s.replace('\'', "''");
    match dialect {
        // The statistics counters arrive up to a minute late, so this is a
        // snapshot and a row count for `unchanged_since_sql` to test against.
        Dialect::Postgres => Some(format!(
            "SELECT {PG_STARTED} || '.' || {} || '@' || txid_current_snapshot()::text || '/' || COUNT(*)::text FROM {}",
            pg_layout(schema, table),
            dialect.table(schema, table)
        )),
        // The counter starts at zero with the server, and with a database that
        // closes itself. It does not see memory-optimized tables, nor what
        // reaches a read-only replica. A table made again, emptied at once or
        // given another partition shows in the rest.
        Dialect::SqlServer => {
            let name = text(&dialect.table(schema, table));
            Some(format!(
                "SELECT CASE WHEN COALESCE(OBJECTPROPERTY(OBJECT_ID(N'{name}'), 'TableIsMemoryOptimized'), 0) = 1 OR COALESCE(CONVERT(int, DATABASEPROPERTYEX(DB_NAME(), 'IsAutoClose')), 1) = 1 OR CONVERT(varchar(20), DATABASEPROPERTYEX(DB_NAME(), 'Updateability')) <> 'READ_WRITE' THEN NULL ELSE CONVERT(varchar(30), s.sqlserver_start_time, 126) + '|' + CONVERT(varchar(40), COALESCE((SELECT SUM(u.user_updates) FROM sys.dm_db_index_usage_stats u WHERE u.database_id = DB_ID() AND u.object_id = OBJECT_ID(N'{name}')), 0)) + '|' + (SELECT CONVERT(varchar(12), t.object_id) + '.' + CONVERT(varchar(30), t.create_date, 126) + '.' + CONVERT(varchar(30), t.modify_date, 126) FROM sys.tables t WHERE t.object_id = OBJECT_ID(N'{name}')) + '|' + (SELECT CONVERT(varchar(40), SUM(CONVERT(decimal(38,0), p.hobt_id))) + '.' + CONVERT(varchar(40), MAX(p.hobt_id)) + '.' + CONVERT(varchar(12), COUNT(*)) + '.' + CONVERT(varchar(40), SUM(p.rows)) FROM sys.partitions p WHERE p.object_id = OBJECT_ID(N'{name}') AND p.index_id IN (0, 1)) END FROM sys.dm_os_sys_info s"
            ))
        }
        // Counts only while the instrument is on, and from the server's start.
        // What a foreign key does to a child is not counted, nor a partition
        // swapped for another. A table made again has another time.
        Dialect::MySql => Some(format!(
            "SELECT CASE WHEN @@performance_schema = 1 AND EXISTS (SELECT 1 FROM performance_schema.setup_instruments WHERE NAME = 'wait/io/table/sql/handler' AND ENABLED = 'YES') AND EXISTS (SELECT 1 FROM performance_schema.setup_consumers WHERE NAME = 'global_instrumentation' AND ENABLED = 'YES') AND NOT EXISTS (SELECT 1 FROM information_schema.partitions p WHERE p.table_schema = {schema} AND p.table_name = {table} AND p.partition_name IS NOT NULL) AND NOT EXISTS (SELECT 1 FROM information_schema.referential_constraints r WHERE r.constraint_schema = {schema} AND r.table_name = {table} AND (r.delete_rule IN ('CASCADE', 'SET NULL', 'SET DEFAULT') OR r.update_rule IN ('CASCADE', 'SET NULL', 'SET DEFAULT'))) THEN (SELECT CONCAT(UNIX_TIMESTAMP() - (SELECT CAST(VARIABLE_VALUE AS SIGNED) FROM performance_schema.global_status WHERE VARIABLE_NAME = 'Uptime'), '|', SUM(count_write), '.', COALESCE((SELECT DATE_FORMAT(t.create_time, '%Y%m%d%H%i%s') FROM information_schema.tables t WHERE t.table_schema = {schema} AND t.table_name = {table}), '0')) FROM performance_schema.table_io_waits_summary_by_table WHERE object_schema = {schema} AND object_name = {table}) END AS mark",
            schema = my_schema(schema),
            table = my_text(table)
        )),
        // A block emptied by a delete has no row left to show its number.
        // The data object numbers move when a partition is exchanged.
        Dialect::Oracle => Some(format!(
            "SELECT CASE WHEN o.n > 0 THEN TO_CHAR(t.scn) || '-' || o.layout || '/' || TO_CHAR(t.n) END FROM (SELECT MAX(ORA_ROWSCN) AS scn, COUNT(*) AS n FROM {}) t CROSS JOIN (SELECT COUNT(*) AS n, TO_CHAR(SUM(object_id)) || '.' || TO_CHAR(SUM(NVL(data_object_id, 0))) || '.' || TO_CHAR(MAX(last_ddl_time), 'YYYYMMDDHH24MISS') AS layout FROM all_objects WHERE owner = '{}' AND object_name = '{}' AND object_type LIKE 'TABLE%') o",
            dialect.table(schema, table),
            text(schema),
            text(table)
        )),
        Dialect::Sqlite => None,
    }
}

/// Tells the table and its database apart from any put in their place later,
/// whose counter could happen to stand the same. Needed only to keep results
/// for another run. Several statements where servers differ; none where the
/// counter itself holds it.
pub fn place_sql(dialect: Dialect, schema: &str, table: &str) -> Vec<String> {
    match dialect {
        // A database restored over itself keeps its name and dates; only the
        // fork of its log differs. Azure restores to a new database, and has
        // no such view.
        Dialect::SqlServer => vec![
            "SELECT (SELECT CONVERT(varchar(30), d.create_date, 126) FROM sys.databases d WHERE d.name = DB_NAME()) + '|' + (SELECT CONVERT(varchar(36), r.recovery_fork_guid) FROM sys.database_recovery_status r WHERE r.database_id = DB_ID())".to_string(),
            "SELECT CONVERT(varchar(30), d.create_date, 126) FROM sys.databases d WHERE d.name = DB_NAME() AND CONVERT(int, SERVERPROPERTY('EngineEdition')) = 5".to_string(),
        ],
        // The second name is that of MySQL 5.7.
        Dialect::MySql => ["INNODB_TABLES", "INNODB_SYS_TABLES"]
            .iter()
            .map(|view| {
                format!(
                    "SELECT CAST(i.TABLE_ID AS CHAR) FROM information_schema.{view} i WHERE i.NAME = CONCAT({}, '/', {})",
                    my_schema(schema),
                    my_text(table)
                )
            })
            .collect(),
        Dialect::Postgres | Dialect::Oracle | Dialect::Sqlite => Vec::new(),
    }
}

fn my_schema(schema: &str) -> String {
    if schema.is_empty() {
        "DATABASE()".to_string()
    } else {
        my_text(schema)
    }
}

/// Asks for open transactions that may already have written to the table: 0
/// for none, 1, or NULL when that cannot be told. Their writes are in the
/// counter before anyone else can see them, so a counter read now would not
/// move when they appear. `None` where the counter itself covers them.
pub fn open_writers_sql(dialect: Dialect, schema: &str, table: &str) -> Option<String> {
    let text = |s: &str| s.replace('\'', "''");
    match dialect {
        // A database with optimized locking may keep only the lock on the
        // transaction itself, which does not say what it wrote to.
        Dialect::SqlServer => Some(format!(
            "SELECT CASE WHEN COUNT(CASE WHEN l.resource_type = 'OBJECT' THEN 1 END) > 0 THEN '1' WHEN COUNT(*) = 0 THEN '0' END FROM sys.dm_tran_locks l WHERE l.resource_database_id = DB_ID() AND l.request_session_id <> @@SPID AND ((l.resource_type = 'OBJECT' AND l.resource_associated_entity_id = OBJECT_ID(N'{}') AND l.request_mode IN ('IX', 'SIX', 'UIX', 'X', 'BU', 'Sch-M')) OR (l.resource_type = 'XACT' AND l.request_mode = 'X'))",
            text(&dialect.table(schema, table))
        )),
        Dialect::MySql => Some(format!(
            "SELECT CASE WHEN EXISTS (SELECT 1 FROM performance_schema.setup_instruments WHERE NAME = 'wait/lock/metadata/sql/mdl' AND ENABLED = 'YES') THEN (SELECT CASE COUNT(*) WHEN 0 THEN '0' ELSE '1' END FROM performance_schema.metadata_locks WHERE OBJECT_TYPE = 'TABLE' AND OBJECT_SCHEMA = {} AND OBJECT_NAME = {} AND LOCK_TYPE NOT IN ('SHARED', 'SHARED_HIGH_PRIO', 'SHARED_READ', 'SHARED_READ_ONLY')) END",
            my_schema(schema),
            my_text(table)
        )),
        _ => None,
    }
}

/// The rows a SQL Server table holds, whether or not this login sees them.
pub fn stored_rows_sql(schema: &str, table: &str) -> String {
    format!(
        "SELECT CONVERT(varchar(40), SUM(p.rows)) FROM sys.partitions p WHERE p.object_id = OBJECT_ID(N'{}') AND p.index_id IN (0, 1)",
        Dialect::SqlServer.table(schema, table).replace('\'', "''")
    )
}

/// SQLite has no counter to ask, but every write moves the file. `None` for a
/// file on another machine, or one whose writes may sit in a log beside it.
pub fn file_mark(profile: &ConnectionProfile) -> Option<String> {
    use std::io::Read as _;
    if profile.route != Default::default() || profile.transport != Default::default() {
        return None;
    }
    let mut file = std::fs::File::open(&profile.server).ok()?;
    let mut head = [0; 20];
    file.read_exact(&mut head).ok()?;
    // Bytes 18 and 19 are 2 for a database that writes to a log first.
    if !head.starts_with(b"SQLite format 3\0") || head[18] != 1 || head[19] != 1 {
        return None;
    }
    let about = file.metadata().ok()?;
    let moved = about
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?;
    Some(format!("{}|{}", moved.as_nanos(), about.len()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_view_is_known_by_its_number_in_any_language() {
        assert!(is_unknown_object(
            "Token error: 'Ungültiger Objektname \"sys.masked_columns\".' on server A executing  on line 1 (code: 208, state: 1, class: 16)"
        ));
        assert!(!is_unknown_object(
            "Login failed (code: 18456, state: 1, class: 14)"
        ));
        assert!(!is_unknown_object(
            "Invalid object name (code: 2084, state: 1)"
        ));
    }

    #[test]
    fn a_mark_from_a_file_cannot_carry_sql() {
        let sql = |mark| unchanged_since_sql(Dialect::Postgres, "s", "t", mark);
        let good = sql("99.5@10:20:12,15/7").unwrap();
        assert!(good.contains("'10:20:12,15'::txid_snapshot") && good.contains("COUNT(*) = 7"));
        for bad in [
            "",
            "7",
            "1:2:/7",
            "9@1:2:/7",
            "9.1@1:2:/",
            "9.1@1:2:'/7",
            "9.1@1:2:/7; DROP",
            "9.1@1:2:/7/8",
            "x.1@1:2:/7",
            "9.x@1:2:/7",
        ] {
            assert_eq!(sql(bad), None, "{bad}");
        }
        let sql = |mark| unchanged_since_sql(Dialect::MySql, "s", "t", mark);
        assert!(sql("99|7").unwrap().contains("THEN '99|7'"));
        for bad in ["", "7", "|7", "9|", "9|7'", "9|7|8"] {
            assert_eq!(sql(bad), None, "{bad}");
        }
        assert_eq!(unchanged_since_sql(Dialect::Oracle, "s", "t", "1/7"), None);
    }
}
