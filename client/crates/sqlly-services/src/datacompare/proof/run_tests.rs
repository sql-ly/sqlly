//! End-to-end runs over real SQLite files, through an executor that can also
//! cut, shorten, withhold, stop and change things on request.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use proptest::prelude::*;
use sqlly_core::{CellValue, ConnectionProfile, DatabaseType, ResultColumn, StudioResult};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::checkpoint::{Checkpoint, Earlier, Existing, Header};
use super::doubt::{DoubtAbout, acceptances, pair_key};
use super::plan::{Endpoint, LeftOut, LeftOutReason, Plan};
use super::reader::Side;
use super::report::{
    Activity, ExampleKind, NotRun, Outcome, Report, SideName, TableReport, Verdict,
};
use super::run::{Progress, draft_plan, run};
use super::structure::{Finding, FindingKind};
use crate::masking::{MaskRule, MaskingRules, RuleScope};
use crate::query::{QueryEvent, QueryExecutor, QueryHandle, SpillManifestData};
use crate::tds_pool::WarmPool;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Fault {
    None,
    /// The channel closes without a terminal event.
    CutShort,
    Shortened,
    HeldBack,
    ServerCancelled,
    Error,
    /// One row is lost and the query still completes.
    LosesARow,
}

struct Files {
    path: PathBuf,
    fault: Fault,
    /// Statements that read table contents, as opposed to counts and catalog.
    reads: AtomicUsize,
    /// Runs before the n-th content read.
    before_read: Mutex<Option<(usize, String)>>,
    cancelled: AtomicUsize,
    sessions: Mutex<std::collections::BTreeSet<String>>,
    asked: AtomicUsize,
    /// The n-th statement and so many after it get no connection.
    refused: Mutex<std::ops::Range<usize>>,
    /// Runs before the first statement that names this.
    before_naming: Mutex<Option<(String, String)>>,
    /// A file that changes with every change, for a database whose own file
    /// does not.
    counter: Option<PathBuf>,
    /// Connections that stay in the transaction of their first statement.
    kept: Option<Mutex<std::collections::HashMap<String, Arc<Mutex<rusqlite::Connection>>>>>,
    /// The app's own pool of idle connections, and how many are open.
    pool: Option<(WarmPool<Counted>, Arc<AtomicUsize>)>,
    most_open: AtomicUsize,
}

/// Stands for an open connection.
struct Counted(Arc<AtomicUsize>);

impl Counted {
    fn open(open: &Arc<AtomicUsize>) -> Self {
        open.fetch_add(1, Ordering::SeqCst);
        Self(open.clone())
    }
}

impl Drop for Counted {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// What Oracle's client says when the process may open no more files.
const NO_FILES: &str = "ORA-12549: TNS:operating system resource quota exceeded";

impl Files {
    fn new(path: &Path, fault: Fault) -> Arc<Self> {
        Arc::new(Self {
            path: path.to_path_buf(),
            fault,
            reads: AtomicUsize::new(0),
            before_read: Mutex::new(None),
            before_naming: Mutex::default(),
            counter: None,
            cancelled: AtomicUsize::new(0),
            sessions: Mutex::default(),
            asked: AtomicUsize::new(0),
            refused: Mutex::new(0..0),
            kept: None,
            pool: None,
            most_open: AtomicUsize::new(0),
        })
    }

    fn change(&self, sql: &str) {
        let write = |path: &Path, sql: &str| {
            rusqlite::Connection::open(path)
                .unwrap()
                .execute_batch(sql)
                .unwrap();
        };
        write(&self.path, sql);
        if let Some(counter) = &self.counter {
            write(counter, "INSERT INTO changes SELECT randomblob(9000)");
        }
    }
}

#[async_trait]
impl QueryExecutor for Files {
    async fn execute(
        &self,
        profile: &ConnectionProfile,
        sql: &str,
        row_buffer: usize,
    ) -> StudioResult<QueryHandle> {
        self.execute_in_session(profile, None, sql, row_buffer)
            .await
    }

    async fn execute_in_session(
        &self,
        _: &ConnectionProfile,
        session: Option<&str>,
        sql: &str,
        _: usize,
    ) -> StudioResult<QueryHandle> {
        let session = session.unwrap_or_default().to_string();
        self.sessions.lock().unwrap().insert(session.clone());
        let nth = self.asked.fetch_add(1, Ordering::SeqCst);
        if self.refused.lock().unwrap().contains(&nth) {
            return Err(sqlly_core::StudioError::Connection(NO_FILES.into()));
        }
        let content = sql.contains(" AS c0");
        let mut fault = Fault::None;
        if content {
            fault = self.fault;
            let nth = self.reads.fetch_add(1, Ordering::SeqCst);
            let change = self
                .before_read
                .lock()
                .unwrap()
                .take_if(|(at, _)| *at == nth);
            if let Some((_, change)) = change {
                self.change(&change);
            }
        }
        let change = self
            .before_naming
            .lock()
            .unwrap()
            .take_if(|(name, _)| sql.contains(name.as_str()));
        if let Some((_, change)) = change {
            self.change(&change);
        }
        let pooled = self.pool.as_ref().map(|(pool, open)| {
            let client = pool.checkout(&session);
            let client = client.unwrap_or_else(|| Counted::open(open));
            self.most_open
                .fetch_max(open.load(Ordering::SeqCst), Ordering::SeqCst);
            (pool.clone(), session.clone(), client)
        });
        let db = rusqlite::Connection::open(&self.path).unwrap();
        let db = match &self.kept {
            None => Arc::new(Mutex::new(db)),
            Some(kept) => kept
                .lock()
                .unwrap()
                .entry(session)
                .or_insert_with(|| {
                    db.execute_batch("BEGIN").unwrap();
                    Arc::new(Mutex::new(db))
                })
                .clone(),
        };
        let sql = sql.to_string();
        let (tx, events) = mpsc::channel(4);
        tokio::task::spawn_blocking(move || {
            let send = |event| tx.blocking_send(event).is_ok();
            let db = db.lock().unwrap();
            let mut statement = match db.prepare(&sql) {
                Ok(statement) => statement,
                Err(error) => {
                    send(QueryEvent::Error {
                        message: error.to_string(),
                    });
                    return;
                }
            };
            let width = statement.column_count();
            send(QueryEvent::Started);
            send(QueryEvent::ResultSet {
                index: 0,
                columns: Vec::<ResultColumn>::new(),
            });
            let mut rows = statement.query([]).unwrap();
            let mut batch = Vec::new();
            let mut lost = false;
            while let Some(row) = rows.next().unwrap() {
                if fault == Fault::LosesARow && !lost {
                    lost = true;
                    continue;
                }
                batch.push(
                    (0..width)
                        .map(|i| match row.get_ref(i).unwrap() {
                            rusqlite::types::ValueRef::Null => CellValue::Null,
                            rusqlite::types::ValueRef::Integer(v) => CellValue::I64(v),
                            rusqlite::types::ValueRef::Real(v) => CellValue::F64(v),
                            rusqlite::types::ValueRef::Text(v) => {
                                CellValue::String(String::from_utf8(v.to_vec()).unwrap())
                            }
                            rusqlite::types::ValueRef::Blob(v) => CellValue::Bytes(v.to_vec()),
                        })
                        .collect(),
                );
                if batch.len() == 7 {
                    let rows = std::mem::take(&mut batch);
                    if !send(QueryEvent::Rows { index: 0, rows }) {
                        return;
                    }
                }
            }
            send(QueryEvent::Rows {
                index: 0,
                rows: batch,
            });
            match fault {
                Fault::CutShort => return,
                Fault::ServerCancelled => {
                    send(QueryEvent::Cancelled);
                    return;
                }
                Fault::Error => {
                    send(QueryEvent::Error {
                        message: "connection reset".into(),
                    });
                    return;
                }
                Fault::Shortened => {
                    send(QueryEvent::TruncatedCells {
                        index: 0,
                        cells: Vec::new(),
                    });
                }
                Fault::HeldBack => {
                    send(QueryEvent::SpillManifest {
                        manifest: SpillManifestData {
                            result_sets: Vec::new(),
                            messages: Vec::new(),
                            error: None,
                            elapsed_ms: None,
                        },
                    });
                }
                Fault::None | Fault::LosesARow => {}
            }
            if send(QueryEvent::Completed { elapsed_ms: 0 })
                && let Some((pool, session, client)) = pooled
            {
                // After the reader heard that the statement is done.
                pool.checkin(session, client);
            }
        });
        Ok(QueryHandle {
            task_id: "t".into(),
            events,
        })
    }

    fn close_sessions(&self, prefix: &str) {
        if let Some((pool, _)) = &self.pool {
            pool.close_lanes(prefix);
        }
        if let Some(kept) = &self.kept {
            kept.lock()
                .unwrap()
                .retain(|name, _| !name.starts_with(prefix));
        }
    }

    async fn cancel(&self, _: &str) -> StudioResult<()> {
        self.cancelled.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

struct Pair {
    dir: tempfile::TempDir,
    source: Arc<Files>,
    target: Arc<Files>,
}

fn endpoint(name: &str) -> Endpoint {
    Endpoint {
        connection: name.into(),
        database: None,
        schemas: vec![],
    }
}

fn side(files: &Arc<Files>, name: &str) -> Side {
    let mut profile = ConnectionProfile::sql_login(
        "id",
        files
            .counter
            .as_ref()
            .unwrap_or(&files.path)
            .to_str()
            .unwrap(),
        "nobody",
        sqlly_core::SecretRef {
            provider: sqlly_core::SecretProvider::InMemory,
            key: "k".into(),
        },
    );
    // A saved connection keeps its id from one run to the next.
    let id = name.bytes().fold(1, |id, byte| id * 256 + u128::from(byte));
    profile.id = sqlly_core::ConnectionId(uuid::Uuid::from_u128(id));
    profile.name = name.into();
    profile.database_type = DatabaseType::Sqlite;
    Side::new(profile, files.clone(), MaskingRules::default()).unwrap()
}

impl Pair {
    fn new(source: &str, target: &str) -> Self {
        Self::with_fault(source, target, Fault::None)
    }

    fn with_fault(source: &str, target: &str, fault: Fault) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let make = |name: &str, sql: &str| {
            let path = dir.path().join(name);
            let db = rusqlite::Connection::open(&path).unwrap();
            db.execute_batch(&format!("BEGIN; {sql}; COMMIT;")).unwrap();
            path
        };
        let (a, b) = (make("a.db", source), make("b.db", target));
        Self {
            source: Files::new(&a, Fault::None),
            target: Files::new(&b, fault),
            dir,
        }
    }

    fn sides(&self) -> (Side, Side) {
        (side(&self.source, "old"), side(&self.target, "new"))
    }

    async fn plan(&self) -> Plan {
        let (a, b) = self.sides();
        draft_plan(
            (&a, endpoint("old")),
            (&b, endpoint("new")),
            &CancellationToken::new(),
        )
        .await
        .unwrap()
    }

    async fn run(&self, plan: Plan) -> Report {
        self.run_with(plan, Checkpoint::none(), Earlier::default())
            .await
    }

    async fn run_with(&self, plan: Plan, checkpoint: Checkpoint, earlier: Earlier) -> Report {
        self.run_watched(plan, checkpoint, earlier, Arc::new(|_| {}))
            .await
    }

    async fn run_watched(
        &self,
        plan: Plan,
        checkpoint: Checkpoint,
        earlier: Earlier,
        progress: super::run::OnProgress,
    ) -> Report {
        plan.validate().unwrap();
        let (a, b) = self.sides();
        run(
            plan,
            a,
            b,
            checkpoint,
            earlier,
            CancellationToken::new(),
            progress,
        )
        .await
        .unwrap()
    }

    async fn check(&self) -> Report {
        self.run(self.plan().await).await
    }
}

const NUMBERS: &str =
    "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 500)";

fn orders(table: &str, id: &str, total: &str, note: &str) -> String {
    format!(
        "CREATE TABLE {table} ({id} INTEGER PRIMARY KEY, {total} DECIMAL(12,2) NOT NULL, {note} TEXT); \
         INSERT INTO {table} {NUMBERS} SELECT i, i * 1.25, CASE WHEN i % 7 = 0 THEN NULL ELSE 'note ' || i END FROM n"
    )
}

#[tokio::test]
async fn renamed_tables_and_columns_match() {
    let pair = Pair::new(
        &orders("ORDER_LINES", "ORDER_ID", "TOTAL_DUE", "NOTE"),
        &orders("OrderLines", "orderId", "totalDue", "note"),
    );
    let mut plan = pair.plan().await;
    plan.limits.rows_per_range = 100;
    let report = pair.run(plan).await;
    let table = &report.tables[0];
    assert_eq!(table.verdict, Verdict::Matched, "{table:#?}");
    assert_eq!((table.ranges, table.counts.equal), (5, 500));
    assert_eq!(table.key, ["ORDER_ID"]);
    assert_eq!(report.outcome, Outcome::Matched, "{:?}", report.structure);
}

/// Every table gets connections of its own, so they have to be closed when it
/// is done: the number open at one time must not grow with the tables.
#[tokio::test]
async fn many_tables_keep_few_connections_open() {
    let tables: String = (0..40)
        .map(|i| {
            format!("CREATE TABLE t{i} (id INTEGER PRIMARY KEY); INSERT INTO t{i} VALUES (1);")
        })
        .collect();
    let mut pair = Pair::new(&tables, &tables);
    for side in [&mut pair.source, &mut pair.target] {
        Arc::get_mut(side).unwrap().pool = Some((WarmPool::new(), Arc::default()));
    }
    let mut plan = pair.plan().await;
    plan.limits.parallel_tables = 3;
    let report = pair.run(plan).await;
    assert_eq!(report.outcome, Outcome::Matched);
    assert_eq!(report.tables.len(), 40);
    for side in [&pair.source, &pair.target] {
        // Three phases of three tables at the most, and one for the catalog.
        let most = side.most_open.load(Ordering::SeqCst);
        assert!((2..=10).contains(&most), "{most} connections");
        let (_, open) = side.pool.as_ref().unwrap();
        // The last connection comes back just after its reader is done.
        for _ in 0..500 {
            if open.load(Ordering::SeqCst) == 0 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(open.load(Ordering::SeqCst), 0);
    }
}

/// Two connections to one file, one of them through a link.
#[cfg(unix)]
#[tokio::test]
async fn a_database_compared_with_itself_proves_nothing() {
    let mut pair = Pair::new(
        &orders("t", "id", "total", "note"),
        "CREATE TABLE x (i INT)",
    );
    let link = pair.dir.path().join("link.db");
    std::os::unix::fs::symlink(&pair.source.path, &link).unwrap();
    pair.target = Files::new(&link, Fault::None);
    let report = pair.check().await;
    assert_eq!(report.tables[0].not_run, Some(NotRun::SameTable));
    assert_eq!(report.outcome, Outcome::NotProven);
}

#[tokio::test]
async fn every_kind_of_difference_is_counted_and_shown() {
    let pair = Pair::new(
        &orders("t", "id", "total", "note"),
        &format!(
            "{}; DELETE FROM t WHERE id = 10; UPDATE t SET total = total + 0.01 WHERE id = 200; \
             UPDATE t SET note = '' WHERE id = 7; INSERT INTO t VALUES (900, 1, 'new')",
            orders("t", "id", "total", "note")
        ),
    );
    let mut plan = pair.plan().await;
    plan.limits.rows_per_range = 60;
    let table = pair.run(plan).await.tables.remove(0);
    assert_eq!(table.verdict, Verdict::Different);
    let c = table.counts;
    assert_eq!((c.missing, c.extra, c.changed, c.equal), (1, 1, 2, 497));
    let kinds: Vec<_> = table.examples.iter().map(|e| e.kind).collect();
    for kind in [
        ExampleKind::Missing,
        ExampleKind::Extra,
        ExampleKind::Changed,
    ] {
        assert!(kinds.contains(&kind), "{kinds:?}");
    }
    let empty = table
        .examples
        .iter()
        .find(|e| e.key[0].text.as_deref() == Some("7"))
        .unwrap();
    assert_eq!(empty.cells[0].column, "note");
    assert_eq!(empty.cells[0].hint, Some(super::hints::Hint::EmptyAndNull));
}

#[tokio::test]
async fn no_incomplete_read_is_ever_a_match() {
    for fault in [
        Fault::CutShort,
        Fault::Shortened,
        Fault::HeldBack,
        Fault::ServerCancelled,
        Fault::Error,
    ] {
        let sql = orders("t", "id", "total", "note");
        let pair = Pair::with_fault(&sql, &sql, fault);
        let report = pair.check().await;
        let table = &report.tables[0];
        assert_eq!(table.verdict, Verdict::NotChecked, "{fault:?}");
        assert!(
            matches!(
                table.not_run,
                Some(NotRun::Failed { .. } | NotRun::Incomplete { .. })
            ),
            "{fault:?}"
        );
        assert_eq!(report.outcome, Outcome::NotProven, "{fault:?}");
    }
    let sql = orders("t", "id", "total", "note");
    let pair = Pair::with_fault(&sql, &sql, Fault::LosesARow);
    assert_ne!(pair.check().await.tables[0].verdict, Verdict::Matched);
}

/// A connection refused in the middle of a check, wherever it falls: a server
/// or a computer that allows no more of them. Seen as a deleted row that was
/// "not found" in a table whose last range had not been read.
#[tokio::test]
async fn a_refused_connection_is_never_a_match_and_is_reported() {
    let parent = orders("parent", "id", "total", "note");
    let child = format!(
        "CREATE TABLE child (parent INTEGER NOT NULL, line INTEGER NOT NULL, PRIMARY KEY (parent, line)); \
         INSERT INTO child {NUMBERS} SELECT i, 1 FROM n"
    );
    let base = format!("{parent}; {child}");
    // The first in the last range alone, the second in the first one too.
    let deleted = "DELETE FROM child WHERE parent = 497";
    let both = format!("{deleted}; INSERT INTO child VALUES (5, 2)");
    for (edit, extra) in [("SELECT 1", 0), (deleted, 0), (both.as_str(), 1)] {
        let planted = edit != "SELECT 1";
        // Without a counter there is a second reading to refuse as well.
        for setup in ["SELECT 1", "PRAGMA journal_mode = WAL"] {
            let edits = if planted { edit } else { "" };
            let pair = Pair::new(&base, &format!("{base}; {edits}"));
            for files in [&pair.source, &pair.target] {
                let db = rusqlite::Connection::open(&files.path).unwrap();
                db.query_row(setup, [], |_| Ok(())).unwrap();
            }
            let mut plan = pair.plan().await;
            plan.limits.rows_per_range = 100;
            plan.limits.parallel_tables = 1;
            let (mut cut, mut whole, mut minimum) = (0, 0, 0);
            for files in [&pair.source, &pair.target] {
                for (at, more) in (0..).flat_map(|at| [(at, 1), (at, usize::MAX / 2)]) {
                    files.asked.store(0, Ordering::SeqCst);
                    *files.refused.lock().unwrap() = at..at + more;
                    let (a, b) = pair.sides();
                    let report = run(
                        plan.clone(),
                        a,
                        b,
                        Checkpoint::none(),
                        Earlier::default(),
                        CancellationToken::new(),
                        Arc::new(|_| {}),
                    )
                    .await;
                    *files.refused.lock().unwrap() = 0..0;
                    if files.asked.load(Ordering::SeqCst) <= at {
                        break;
                    }
                    let context = format!("{edit}, {setup}, statement {at} and {more}");
                    // Without a catalog there is no report at all.
                    let Ok(report) = report else { continue };
                    let table = report
                        .tables
                        .iter()
                        .find(|t| t.source.as_ref().is_some_and(|name| name.table == "child"));
                    let Some(table) = table else {
                        assert_ne!(report.outcome, Outcome::Matched, "{context}");
                        continue;
                    };
                    if planted {
                        assert_ne!(table.verdict, Verdict::Matched, "{context}: {table:#?}");
                        assert_ne!(report.outcome, Outcome::Matched, "{context}");
                    }
                    if table.not_run.is_none() {
                        whole += 1;
                        // Every row was read, so nothing may be missing here.
                        assert_eq!(table.ranges_done, table.ranges, "{context}");
                        assert_eq!(
                            (table.counts.missing, table.counts.extra),
                            (u64::from(planted), extra),
                            "{context}: {table:#?}"
                        );
                        continue;
                    }
                    cut += 1;
                    let Some(NotRun::Failed { message }) = &table.not_run else {
                        panic!("{context}: {:?}", table.not_run);
                    };
                    assert!(message.contains(NO_FILES), "{context}: {message}");
                    let verdict = if table.counts.differences() > 0 {
                        Verdict::Different
                    } else {
                        Verdict::NotChecked
                    };
                    assert_eq!(table.verdict, verdict, "{context}");
                    assert_ne!(report.outcome, Outcome::Matched, "{context}");
                    // The reader learns that the table was not read to the end,
                    // next to whatever was found before.
                    let text = super::render::text(&report);
                    assert!(text.contains(NO_FILES), "{context}: {text}");
                    assert_eq!(table.counts_are_minimum, table.cut_short(), "{context}");
                    if verdict == Verdict::Different && table.cut_short() {
                        minimum += 1;
                        assert!(text.contains("at least 1 "), "{context}: {text}");
                        assert!(super::render::csv(&report).contains(",at least,"));
                    }
                }
            }
            assert!(cut > 10 && whole > 0, "{edit}, {setup}: {cut} and {whole}");
            // The extra row is in the first range, the missing one in the last.
            assert_eq!(minimum > 0, extra > 0, "{edit}, {setup}: {minimum}");
        }
    }
}

/// However a check ends, the connections it opened close with it. Those of a
/// query tab on the same server stay.
#[tokio::test(flavor = "multi_thread")]
async fn many_checks_leave_no_connection_behind() {
    let tables: String = (0..6)
        .map(|i| orders(&format!("t{i}"), "id", "total", "note") + ";")
        .collect();
    let mut pair = Pair::new(&tables, &tables);
    let open = Arc::new(AtomicUsize::new(0));
    for files in [&mut pair.source, &mut pair.target] {
        let mut pooled = Files::new(&files.path, Fault::None);
        let pool = WarmPool::new();
        pool.checkin("tab-1".into(), Counted::open(&open));
        Arc::get_mut(&mut pooled).unwrap().pool = Some((pool, open.clone()));
        *files = pooled;
    }
    let settled = async |context: &str| {
        for _ in 0..500 {
            if open.load(Ordering::SeqCst) == 2 {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("{context}: {} open", open.load(Ordering::SeqCst));
    };
    let mut plan = pair.plan().await;
    settled("the plan").await;
    plan.limits.rows_per_range = 100;
    plan.limits.parallel_tables = 3;
    for round in 0..40 {
        let how = ["finished", "refused", "cancelled", "dropped"][round % 4];
        let context = format!("{how}, round {round}");
        pair.target.asked.store(0, Ordering::SeqCst);
        if how == "refused" {
            *pair.target.refused.lock().unwrap() = 5 + round..usize::MAX;
        }
        let (a, b) = pair.sides();
        let cancel = CancellationToken::new();
        let reading = Arc::new(tokio::sync::Notify::new());
        let most = Arc::new(AtomicUsize::new(0));
        let on_progress = {
            let (reading, most, open) = (reading.clone(), most.clone(), open.clone());
            let (cancel, stop) = (cancel.clone(), how == "cancelled");
            Arc::new(move |p| {
                if let Progress::Rows { rows, .. } = p {
                    most.fetch_max(open.load(Ordering::SeqCst), Ordering::SeqCst);
                    if rows > 200 {
                        reading.notify_one();
                        if stop {
                            cancel.cancel();
                        }
                    }
                }
            })
        };
        let check = run(
            plan.clone(),
            a,
            b,
            Checkpoint::none(),
            Earlier::default(),
            cancel,
            on_progress,
        );
        let report = tokio::select! {
            report = check => Some(report),
            () = reading.notified(), if how == "dropped" => None,
        };
        *pair.target.refused.lock().unwrap() = 0..0;
        settled(&context).await;
        match how {
            "finished" => {
                assert_eq!(report.unwrap().unwrap().outcome, Outcome::Matched);
                // It did keep them open while it needed them.
                assert!(most.load(Ordering::SeqCst) > 4, "{context}");
            }
            "dropped" => assert!(report.is_none(), "{context}"),
            // Without a catalog there is no report at all.
            _ => {
                if let Ok(report) = report.unwrap() {
                    assert_ne!(report.outcome, Outcome::Matched, "{context}");
                }
            }
        }
        for files in [&pair.source, &pair.target] {
            let pool = &files.pool.as_ref().unwrap().0;
            assert_eq!(pool.idle_len(), 1, "{context}");
            let tab = pool.checkout("tab-1").expect("the tab's connection");
            pool.checkin("tab-1".into(), tab);
        }
    }
}

/// A connection whose startup SQL turns autocommit off shows the table as it
/// was at its first statement for as long as it is open.
#[tokio::test]
async fn a_connection_that_keeps_its_snapshot_cannot_hide_a_change() {
    let sql = orders("t", "id", "total", "note");
    let mut pair = Pair::new(&sql, &sql);
    let db = rusqlite::Connection::open(&pair.target.path).unwrap();
    db.query_row("PRAGMA journal_mode = WAL", [], |_| Ok(()))
        .unwrap();
    let mut plan = pair.plan().await;
    plan.limits.rows_per_range = 100;
    let mut files = Files::new(&pair.target.path, Fault::None);
    Arc::get_mut(&mut files).unwrap().kept = Some(Mutex::default());
    pair.target = files;
    assert_eq!(pair.run(plan.clone()).await.outcome, Outcome::Matched);

    pair.target.kept.as_ref().unwrap().lock().unwrap().clear();
    pair.target.reads.store(0, Ordering::SeqCst);
    *pair.target.before_read.lock().unwrap() = Some((3, "DELETE FROM t WHERE id = 497".into()));
    let report = pair.run(plan).await;
    assert!(pair.target.before_read.lock().unwrap().is_none());
    let table = &report.tables[0];
    // The first reading did not see it; the second one has to.
    assert_eq!(table.counts.differences(), 0);
    assert_eq!(table.target_activity, Activity::Changed);
    assert_eq!(table.verdict, Verdict::NotChecked);
}

/// Two tables, one after the other, on connections that keep their snapshot.
/// The second table must not be read as it was when the first one was.
#[derive(Clone, Copy, Debug)]
enum Moment {
    /// The first table is done, the second one not begun.
    BeforeTheMark,
    AfterTheMark,
}

async fn change_in_the_second_table(counter: bool, moment: Moment) -> TableReport {
    let sql = format!(
        "{}; {}",
        orders("t1", "id", "total", "note"),
        orders("t2", "id", "total", "note")
    );
    let mut pair = Pair::new(&sql, &sql);
    rusqlite::Connection::open(&pair.target.path)
        .unwrap()
        .query_row("PRAGMA journal_mode = WAL", [], |_| Ok(()))
        .unwrap();
    let mut files = Files::new(&pair.target.path, Fault::None);
    let own = Arc::get_mut(&mut files).unwrap();
    own.kept = Some(Mutex::default());
    if counter {
        let path = pair.dir.path().join("counter.db");
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute_batch("CREATE TABLE changes (x)")
            .unwrap();
        own.counter = Some(path);
    }
    pair.target = files;
    let mut plan = pair.plan().await;
    plan.limits.parallel_tables = 1;
    assert_eq!(plan.tables[1].target.table, "t2");
    let undisturbed = pair.run(plan.clone()).await;
    assert_eq!(undisturbed.outcome, Outcome::Matched);
    let activity = if counter {
        Activity::Quiet
    } else {
        Activity::SameTwice
    };
    assert_eq!(undisturbed.tables[1].target_activity, activity);

    let change = "DELETE FROM t2 WHERE id = 497";
    let target = pair.target.clone();
    let progress: super::run::OnProgress = Arc::new(move |event| {
        if matches!(event, Progress::TableStarted { table: 1 }) {
            match moment {
                Moment::BeforeTheMark => target.change(change),
                Moment::AfterTheMark => {
                    *target.before_naming.lock().unwrap() = Some(("t2".into(), change.into()));
                }
            }
        }
    });
    let report = pair
        .run_watched(plan, Checkpoint::none(), Earlier::default(), progress)
        .await;
    assert!(pair.target.before_naming.lock().unwrap().is_none());
    assert_eq!(report.tables[0].verdict, Verdict::Matched);
    assert_ne!(report.outcome, Outcome::Matched, "{counter} {moment:?}");
    report.tables[1].clone()
}

#[tokio::test]
async fn an_old_snapshot_does_not_reach_the_next_table_without_a_counter() {
    for moment in [Moment::BeforeTheMark, Moment::AfterTheMark] {
        let table = change_in_the_second_table(false, moment).await;
        assert_eq!(table.verdict, Verdict::Different, "{moment:?}");
        assert_eq!(table.counts.missing, 1, "{moment:?}");
    }
}

#[tokio::test]
async fn an_old_snapshot_does_not_reach_the_next_table_with_a_counter() {
    for moment in [Moment::BeforeTheMark, Moment::AfterTheMark] {
        let table = change_in_the_second_table(true, moment).await;
        assert_ne!(table.verdict, Verdict::Matched, "{moment:?}");
        assert_eq!(table.counts.missing, 1, "{moment:?}");
    }
}

/// A column added during the check was compared by nobody.
#[tokio::test]
async fn a_column_added_during_the_check_is_no_match() {
    let sql = orders("t", "id", "total", "note");
    let pair = Pair::new(&sql, &sql);
    let plan = pair.plan().await;
    let target = pair.target.clone();
    let progress: super::run::OnProgress = Arc::new(move |event| {
        if matches!(event, Progress::TableFinished { .. }) {
            target.change("ALTER TABLE t ADD COLUMN extra TEXT");
        }
    });
    let report = pair
        .run_watched(plan, Checkpoint::none(), Earlier::default(), progress)
        .await;
    assert_eq!(report.tables[0].target_activity, Activity::Changed);
    assert_eq!(report.outcome, Outcome::NotProven);
}

/// Nor was a table made during the check.
#[tokio::test]
async fn a_table_made_during_the_check_is_listed() {
    let sql = orders("t", "id", "total", "note");
    let pair = Pair::new(&sql, &sql);
    let plan = pair.plan().await;
    let source = pair.source.clone();
    let progress: super::run::OnProgress = Arc::new(move |event| {
        if matches!(event, Progress::TableFinished { .. }) {
            source
                .change("CREATE TABLE late (id INTEGER PRIMARY KEY); INSERT INTO late VALUES (1)");
        }
    });
    let report = pair
        .run_watched(plan, Checkpoint::none(), Earlier::default(), progress)
        .await;
    assert_eq!(report.tables[0].verdict, Verdict::Matched);
    assert_eq!(report.tables.len(), 2, "{:#?}", report.tables);
    let late = &report.tables[1];
    assert_eq!(late.source.as_ref().unwrap().table, "late");
    assert_eq!(late.not_run, Some(NotRun::NotInPlan));
    assert_eq!(report.outcome, Outcome::NotProven);
}

/// With partial revokes on, `app_db` is that one schema and not `app1db`.
#[test]
fn rights_are_patterns_only_where_the_server_says_so() {
    use super::catalog::sight_sql;
    use super::types::Dialect;
    let schemas = ["app1db".to_string()];
    let patterns = sight_sql(Dialect::MySql, &schemas, true).unwrap();
    let fold = |name: &str| format!("IF(@@lower_case_table_names = 0, {name}, LOWER({name}))");
    let granted = fold("p.table_schema");
    let named = fold("'app1db'");
    assert!(patterns.contains(&format!(
        "CAST({named} AS BINARY) LIKE CAST({granted} AS BINARY)"
    )));
    let exact = sight_sql(Dialect::MySql, &schemas, false).unwrap();
    assert!(
        !exact.contains("LIKE")
            && exact.contains("AS BINARY) = CAST(IF(@@lower_case_table_names = 0, REPLACE(")
    );
    // Each right that fits has to include it.
    assert!(patterns.contains("NOT EXISTS (SELECT 1 FROM information_schema.schema_privileges q"));
}

/// `'anna@corp.com'@'%'` is one login name: only the last `@` ends it.
#[test]
fn a_mysql_login_may_have_an_at_sign_in_its_name() {
    use super::catalog::sight_sql;
    use super::types::Dialect;
    let sql = sight_sql(Dialect::MySql, &[], true).unwrap();
    assert!(!sql.contains("'@', 1)"), "{sql}");
    assert!(sql.contains("LEFT(CURRENT_USER(), "), "{sql}");
}

/// "Only SELECT" may be switched on for a connection, and a server's own words
/// may be among the names. A statement the gate refuses could not be told from
/// one the server refused.
#[test]
fn every_statement_passes_the_select_only_gate() {
    use super::plan::TableName;
    use super::types::{ColumnType, Dialect};
    use super::{catalog, reader, rules, sql};
    use sqlly_intel::query::safety::classify_select_only_for;

    const NAMES: [&str; 9] = [
        "plain",
        "kill",
        "update",
        "nextval",
        "Waitfor (delay)",
        "it's; DROP TABLE t --",
        "a]b\"c`d",
        "back\\slash",
        "/* x",
    ];
    let engines: [(DatabaseType, &[&str]); 6] = [
        (
            DatabaseType::SqlServer,
            &[
                "int",
                "decimal",
                "money",
                "float",
                "real",
                "bit",
                "nvarchar",
                "varchar",
                "nchar",
                "text",
                "date",
                "time",
                "datetime",
                "datetime2",
                "datetimeoffset",
                "uniqueidentifier",
                "varbinary",
                "image",
                "xml",
                "sql_variant",
                "geography",
                "hierarchyid",
            ],
        ),
        (
            DatabaseType::Postgres,
            &[
                "int4",
                "numeric",
                "float4",
                "float8",
                "bool",
                "text",
                "varchar",
                "bpchar",
                "date",
                "time",
                "timetz",
                "timestamp",
                "timestamptz",
                "interval",
                "uuid",
                "bytea",
                "json",
                "jsonb",
                "xml",
                "inet",
                "money",
                "point",
                "_float8",
                "enum",
                "bit",
            ],
        ),
        (
            DatabaseType::MySql,
            &[
                "int",
                "bigint",
                "decimal",
                "float",
                "double",
                "tinyint",
                "char",
                "varchar",
                "longtext",
                "date",
                "time",
                "datetime",
                "timestamp",
                "year",
                "json",
                "blob",
                "varbinary",
                "bit",
                "enum",
                "set",
                "point",
            ],
        ),
        (
            DatabaseType::MariaDb,
            &["int", "decimal", "varchar", "longtext", "timestamp", "uuid"],
        ),
        (
            DatabaseType::Oracle,
            &[
                "number",
                "binary_float",
                "binary_double",
                "varchar2",
                "nvarchar2",
                "char",
                "clob",
                "nclob",
                "date",
                "timestamp",
                "timestamp with time zone",
                "timestamp with local time zone",
                "raw",
                "blob",
                "long",
                "xmltype",
                "json",
                "interval day to second",
                "boolean",
            ],
        ),
        (
            DatabaseType::Sqlite,
            &["integer", "text", "real", "blob", "decimal"],
        ),
    ];
    let mut refused = Vec::new();
    for (engine, types) in engines {
        let dialect = Dialect::for_database(engine).unwrap();
        let mut all: Vec<String> = Vec::new();
        for schemas in [vec![], NAMES.map(String::from).to_vec()] {
            all.push(catalog::columns_sql(dialect, &schemas));
            all.extend(catalog::objects_sql(dialect, &schemas));
            all.extend(catalog::hidden_sql(dialect, &schemas));
            all.extend(catalog::sequences_sql(dialect, &schemas));
            all.extend(catalog::sight_sql(dialect, &schemas, true));
            all.extend(catalog::sight_sql(dialect, &schemas, false));
            all.extend(catalog::unread_sql(dialect, &schemas));
            all.extend(catalog::schemas_sql(dialect, &schemas));
            if dialect == Dialect::Oracle {
                all.push(catalog::oracle_redaction_sql(&schemas));
            }
        }
        match dialect {
            Dialect::Oracle => {
                let older: Vec<_> = all
                    .iter()
                    .filter_map(|sql| catalog::for_older_oracle(sql))
                    .collect();
                assert!(!older.is_empty());
                all.extend(older);
                all.push(catalog::ORACLE_NEVER_REDACTED.into());
                all.push(catalog::ORACLE_LOGIN.into());
            }
            Dialect::MySql => {
                all.push(catalog::MYSQL_REVOKES.into());
                all.push(catalog::MYSQL_VERSION.into());
            }
            _ => {}
        }
        all.extend(catalog::identity_sql(dialect).iter().map(|s| s.to_string()));
        for name in NAMES {
            all.extend(reader::counter_sql(dialect, name, name));
            all.extend(reader::place_sql(dialect, name, name));
            all.extend(reader::open_writers_sql(dialect, name, name));
            let marks = [
                "99.5@10:20:12,15/7",
                "1766670000|4.20251225070000",
                "123-1.2.3/7",
            ];
            all.extend(
                marks
                    .iter()
                    .filter_map(|mark| reader::unchanged_since_sql(dialect, name, name, mark)),
            );
            if dialect == Dialect::SqlServer {
                all.push(reader::stored_rows_sql(name, name));
            }
            let at = TableName {
                schema: name.into(),
                table: name.into(),
            };
            all.extend(catalog::sequence_position_sql(
                dialect,
                &catalog::Sequence {
                    table: at.clone(),
                    column: name.into(),
                    next: None,
                    increment: 1,
                    sequence: Some(at),
                },
            ));

            let (table, column) = (dialect.table(name, name), dialect.quote(name));
            let range = sql::KeyRange {
                from: Some(-5),
                to: Some(70),
            };
            let predicate = sql::range_predicate(&column, &range);
            all.push(sql::count_sql(dialect, &table));
            all.push(sql::bounded_count_sql(dialect, &table, &predicate, 60));
            for base in types {
                let ty = ColumnType::new(dialect, base, Some(20), Some(12), Some(2));
                let same = (dialect, &ty);
                let Ok(rule) = rules::pair_rule(same, same, None, &Default::default()) else {
                    continue;
                };
                let read = sql::read_expr(dialect, &ty, rule.kind, &column);
                all.push(format!("SELECT {read} AS c0 FROM {table}{predicate}"));
                let totals = sql::totals_exprs(dialect, &ty, rule.kind, &column).join(", ");
                all.push(format!("SELECT {totals} FROM {table}"));
                for fixed in [false, true] {
                    if dialect == Dialect::Sqlite {
                        continue;
                    }
                    if let Some(input) = sql::hash_input(dialect, &ty, rule.kind, fixed, &column) {
                        let hash = sql::column_hash(dialect, &column, &input);
                        all.push(sql::range_hash_sql(dialect, &table, &[hash], &predicate));
                    }
                    all.extend(sql::probe_sql(dialect, &ty, rule.kind, fixed).map(|(sql, _)| sql));
                }
            }
        }
        assert!(all.len() > 40, "{engine:?}: {}", all.len());
        for sql in all {
            // Without it the next automatic number is not known, and the
            // report says so.
            if sql.starts_with("SHOW CREATE TABLE ") {
                continue;
            }
            let sql = match dialect {
                Dialect::Postgres => sql::without_set_config(&sql),
                _ => sql,
            };
            let answer = classify_select_only_for(engine, &sql);
            // A table or column with this name cannot be read on such an
            // Oracle connection. It is not checked, with the reason.
            let word = dialect == Dialect::Oracle && sql.contains("\"nextval\"");
            if word {
                assert!(!answer.select_only, "no exception needed: {sql}");
            } else if !answer.select_only {
                refused.push(format!("{engine:?}: {:?}\n  {sql}", answer.reason));
            }
        }
    }
    assert!(refused.is_empty(), "{}", refused.join("\n"));
}

#[tokio::test]
async fn a_row_lost_on_both_sides_is_noticed_by_the_count() {
    let sql = orders("t", "id", "total", "note");
    let mut pair = Pair::with_fault(&sql, &sql, Fault::LosesARow);
    pair.source = Files::new(&pair.source.path, Fault::LosesARow);
    let table = pair.check().await.tables.remove(0);
    assert_eq!(table.counts.differences(), 0);
    assert_eq!(table.verdict, Verdict::NotChecked);
}

#[tokio::test]
async fn tables_without_a_key_are_compared_as_whole_rows() {
    let rows = "CREATE TABLE t (a INTEGER, b TEXT); INSERT INTO t VALUES (1,'x'),(1,'x'),(2,'y'),(NULL,NULL)";
    let same = Pair::new(rows, rows);
    let table = same.check().await.tables.remove(0);
    assert!(table.key.is_empty());
    assert_eq!(table.verdict, Verdict::Matched);
    // Same count, same distinct rows, another one doubled.
    let other = Pair::new(
        rows,
        "CREATE TABLE t (a INTEGER, b TEXT); INSERT INTO t VALUES (1,'x'),(2,'y'),(2,'y'),(NULL,NULL)",
    );
    let table = other.check().await.tables.remove(0);
    assert_eq!(table.verdict, Verdict::Different);
    assert_eq!((table.counts.missing, table.counts.extra), (1, 1));
}

#[tokio::test]
async fn unmapped_columns_and_tables_are_not_called_matched() {
    let pair = Pair::new(
        "CREATE TABLE t (id INTEGER PRIMARY KEY, a TEXT, gone TEXT); INSERT INTO t VALUES (1,'x','y'); CREATE TABLE only_old (x TEXT)",
        "CREATE TABLE t (id INTEGER PRIMARY KEY, a TEXT); INSERT INTO t VALUES (1,'x'); CREATE TABLE only_new (x TEXT)",
    );
    let mut plan = pair.plan().await;
    let report = pair.run(plan.clone()).await;
    assert_eq!(report.tables[0].skipped_source_columns, ["gone"]);
    assert!(
        report
            .tables
            .iter()
            .all(|t| t.verdict == Verdict::NotChecked)
    );
    assert_eq!(report.tables.len(), 3);
    assert_eq!(report.outcome, Outcome::NotProven);

    // Deleting the lines from the plan does not make them disappear.
    plan.source_left_out.clear();
    plan.target_left_out.clear();
    let report = pair.run(plan.clone()).await;
    assert_eq!(report.tables.len(), 3);
    assert_eq!(report.tables[1].not_run, Some(NotRun::NotInPlan));
    // Leaving a table out on purpose stays visible.
    plan.source_left_out = vec![LeftOut {
        table: report.tables[1].source.clone().unwrap(),
        reason: LeftOutReason::Excluded,
    }];
    assert_eq!(pair.run(plan).await.count(Verdict::NotChecked), 3);
}

#[tokio::test]
async fn a_change_that_settles_is_not_called_lost_data() {
    let sql = orders("t", "id", "total", "note");
    let pair = Pair::new(&sql, &sql);
    // Between the target's first and second read the copy catches up.
    rusqlite::Connection::open(&pair.target.path)
        .unwrap()
        .execute_batch("UPDATE t SET note = 'late' WHERE id = 5")
        .unwrap();
    *pair.target.before_read.lock().unwrap() =
        Some((1, "UPDATE t SET note = 'note 5' WHERE id = 5".into()));
    let table = pair.check().await.tables.remove(0);
    assert_eq!((table.reread, table.resolved_on_reread), (1, 1));
    assert_eq!(table.verdict, Verdict::NotChecked);
    assert!(table.examples.is_empty());
}

fn header(plan: &Plan) -> Header {
    Header::new(plan.fingerprint(), "a".into(), "b".into())
}

#[tokio::test]
async fn an_interrupted_run_continues_where_it_stopped() {
    let sql = orders("t", "id", "total", "note");
    let changed = format!("{sql}; UPDATE t SET note = 'x' WHERE id IN (3, 450)");
    let pair = Pair::new(&sql, &changed);
    let mut plan = pair.plan().await;
    plan.limits.rows_per_range = 50;
    let planning = pair.source.reads.load(Ordering::SeqCst);
    let whole = pair.run(plan.clone()).await;
    let whole_reads = pair.source.reads.load(Ordering::SeqCst) - planning;
    let path = pair.dir.path().join("run.jsonl");

    let cancel = CancellationToken::new();
    let stop = cancel.clone();
    let (a, b) = pair.sides();
    let (checkpoint, earlier) =
        Checkpoint::open(&path, &header(&plan), "first", Existing::Refuse).unwrap();
    let interrupted = run(
        plan.clone(),
        a,
        b,
        checkpoint,
        earlier,
        cancel,
        Arc::new(move |p| {
            if matches!(p, Progress::Rows { rows, .. } if rows > 400) {
                stop.cancel();
            }
        }),
    )
    .await
    .unwrap();
    assert!(interrupted.cancelled);
    assert_eq!(interrupted.tables[0].not_run, Some(NotRun::Cancelled));
    let done = interrupted.tables[0].ranges_done;
    assert!(done > 0 && done < 10, "{done}");

    let before = pair.source.reads.load(Ordering::SeqCst);
    let (checkpoint, earlier) =
        Checkpoint::open(&path, &header(&plan), "second", Existing::Resume).unwrap();
    let resumed = pair.run_with(plan, checkpoint, earlier).await;
    let reads = pair.source.reads.load(Ordering::SeqCst) - before;
    // Everything but the finished ranges: catalogs, counts and the rest.
    assert!(
        reads as u64 + done <= whole_reads as u64,
        "read finished ranges again: {reads} reads, {done} were done, {whole_reads} for all"
    );
    assert_eq!(resumed.tables[0].counts, whole.tables[0].counts);
    assert_eq!(resumed.tables[0].examples, whole.tables[0].examples);
    assert_eq!(resumed.earlier_runs, ["first"]);
}

#[tokio::test]
async fn resuming_after_the_rows_changed_starts_the_table_again() {
    let sql = orders("t", "id", "total", "note");
    let pair = Pair::new(&sql, &sql);
    let plan = pair.plan().await;
    let path = pair.dir.path().join("run.jsonl");
    let open = |how| Checkpoint::open(&path, &header(&plan), "t", how).unwrap();
    let (checkpoint, earlier) = open(Existing::Refuse);
    let first = pair.run_with(plan.clone(), checkpoint, earlier).await;
    assert_eq!(first.tables[0].verdict, Verdict::Matched);
    rusqlite::Connection::open(&pair.target.path)
        .unwrap()
        .execute_batch("DELETE FROM t WHERE id = 1")
        .unwrap();
    let (checkpoint, earlier) = open(Existing::Resume);
    let second = pair.run_with(plan.clone(), checkpoint, earlier).await;
    assert_eq!(second.tables[0].verdict, Verdict::Different);
    assert!(!second.tables[0].from_earlier_run);
}

fn alter(files: &Files, sql: &str) {
    rusqlite::Connection::open(&files.path)
        .unwrap()
        .execute_batch(sql)
        .unwrap();
}

#[tokio::test]
async fn an_earlier_match_is_kept_only_for_untouched_tables() {
    let sql = orders("t", "id", "total", "note");
    // The number of rows stays the same, so only the mark can tell. A file
    // that writes to a log first has no mark.
    for (setup, kept) in [("", true), ("PRAGMA journal_mode = WAL", false)] {
        let pair = Pair::new(&sql, &sql);
        alter(&pair.target, setup);
        let plan = pair.plan().await;
        let path = pair.dir.path().join("run.jsonl");
        let open = |how| Checkpoint::open(&path, &header(&plan), "t", how).unwrap();
        let (checkpoint, earlier) = open(Existing::Refuse);
        let first = pair.run_with(plan.clone(), checkpoint, earlier).await;
        assert_eq!(first.tables[0].verdict, Verdict::Matched);

        let (checkpoint, earlier) = open(Existing::Resume);
        let second = pair.run_with(plan.clone(), checkpoint, earlier).await;
        assert_eq!(second.tables[0].verdict, Verdict::Matched);
        assert_eq!(second.tables[0].from_earlier_run, kept, "{setup}");

        alter(&pair.target, "UPDATE t SET note = 'late' WHERE id = 5");
        let (checkpoint, earlier) = open(Existing::Resume);
        let third = pair.run_with(plan.clone(), checkpoint, earlier).await;
        assert_eq!(third.tables[0].verdict, Verdict::Different, "{setup}");
        assert!(!third.tables[0].from_earlier_run);
    }
}

#[tokio::test]
async fn finished_ranges_are_not_kept_when_a_change_happened_in_between() {
    let sql = orders("t", "id", "total", "note");
    for setup in ["", "PRAGMA journal_mode = WAL"] {
        let pair = Pair::new(&sql, &sql);
        alter(&pair.target, setup);
        let mut plan = pair.plan().await;
        plan.limits.rows_per_range = 50;
        let path = pair.dir.path().join("run.jsonl");
        let cancel = CancellationToken::new();
        let stop = cancel.clone();
        let (a, b) = pair.sides();
        let (checkpoint, earlier) =
            Checkpoint::open(&path, &header(&plan), "first", Existing::Refuse).unwrap();
        let stopped = run(
            plan.clone(),
            a,
            b,
            checkpoint,
            earlier,
            cancel,
            Arc::new(move |p| {
                if matches!(p, Progress::Rows { rows, .. } if rows > 400) {
                    stop.cancel();
                }
            }),
        )
        .await
        .unwrap();
        assert!(stopped.tables[0].ranges_done > 0);
        // Row 5 is in the first range, which is finished.
        alter(&pair.target, "UPDATE t SET note = 'late' WHERE id = 5");
        let (checkpoint, earlier) =
            Checkpoint::open(&path, &header(&plan), "second", Existing::Resume).unwrap();
        let table = pair
            .run_with(plan, checkpoint, earlier)
            .await
            .tables
            .remove(0);
        assert_eq!(table.verdict, Verdict::Different, "{setup}");
        assert_eq!(table.counts.changed, 1);
    }
}

#[tokio::test]
async fn a_change_to_rows_already_read_is_never_a_match() {
    let sql = orders("t", "id", "total", "note");
    // With a counter, and with a file that writes to a log first, which has
    // none. Five ranges: the change comes during the first reading, and
    // during the second one after its first range was read again.
    for (setup, reads) in [("", &[3][..]), ("PRAGMA journal_mode = WAL", &[3, 5])] {
        for at in reads {
            let pair = Pair::new(&sql, &sql);
            alter(&pair.target, setup);
            let mut plan = pair.plan().await;
            plan.limits.rows_per_range = 100;
            *pair.target.before_read.lock().unwrap() =
                Some((*at, "UPDATE t SET note = 'late' WHERE id = 5".into()));
            let report = pair.run(plan).await;
            assert!(pair.target.before_read.lock().unwrap().is_none());
            let table = &report.tables[0];
            assert_eq!(table.verdict, Verdict::NotChecked, "{setup} {at}");
            assert_eq!(table.target_activity, Activity::Changed, "{setup} {at}");
            assert_eq!(report.outcome, Outcome::NotProven, "{setup} {at}");
        }
    }
}

/// An idle database whose server does not let anyone watch is still proven:
/// it is read twice.
#[tokio::test]
async fn without_a_counter_the_data_is_read_twice() {
    let sql = orders("t", "id", "total", "note");
    let pair = Pair::new(&sql, &sql);
    alter(&pair.target, "PRAGMA journal_mode = WAL");
    let mut plan = pair.plan().await;
    plan.limits.rows_per_range = 100;
    let report = pair.run(plan.clone()).await;
    let table = &report.tables[0];
    assert_eq!(table.source_activity, Activity::Quiet);
    assert_eq!(table.target_activity, Activity::SameTwice);
    assert_eq!(report.outcome, Outcome::Matched);
    let reads = |files: &Files| files.reads.swap(0, Ordering::SeqCst);
    assert_eq!((reads(&pair.source), reads(&pair.target)), (5, 10));
    assert!(super::render::text(&report).contains("read twice"));

    // The second reading keeps to the limit and shows how far it is.
    let mut slow = plan.clone();
    slow.limits.rows_per_second = 1_000;
    let (a, b) = pair.sides();
    let again = Arc::new(Mutex::new(Vec::new()));
    let seen = again.clone();
    let started = std::time::Instant::now();
    let report = run(
        slow,
        a,
        b,
        Checkpoint::none(),
        Earlier::default(),
        CancellationToken::new(),
        Arc::new(move |p| {
            if let Progress::RowsAgain { rows, total, .. } = p {
                seen.lock().unwrap().push((rows, total));
            }
        }),
    )
    .await
    .unwrap();
    let took = started.elapsed().as_secs_f64();
    let rows = report.tables[0].target_rows.unwrap();
    let again = again.lock().unwrap().clone();
    assert_eq!(again.first(), Some(&(0, rows)), "{again:?}");
    assert_eq!(again.last(), Some(&(rows, rows)), "{again:?}");
    let least = 2.0 * rows as f64 / 1_000.0;
    assert!(took > 0.9 * least, "{took} of {least}");
    let text = super::render::text(&report);
    assert!(text.contains("read twice, with the same result"), "{text}");
    assert!(!text.to_lowercase().contains("no changes"), "{text}");
    reads(&pair.source);
    reads(&pair.target);

    // The counter vanishing during the check is not taken for quiet either.
    let vanishing = Pair::new(&sql, &sql);
    *vanishing.target.before_read.lock().unwrap() = Some((3, "PRAGMA journal_mode = WAL".into()));
    let report = vanishing.run(plan.clone()).await;
    assert_eq!(report.tables[0].target_activity, Activity::SameTwice);

    // Accepted: read once, and the report says what that means.
    let (a, b) = pair.sides();
    plan.set_accepted(
        &acceptances(DoubtAbout::Changes, &a.profile, &b.profile),
        true,
    );
    let report = pair.run(plan).await;
    assert_eq!((reads(&pair.source), reads(&pair.target)), (5, 5));
    assert_eq!(report.outcome, Outcome::Matched);
    assert_eq!(report.tables[0].target_activity, Activity::Unknown);
    let doubts = report.doubts();
    assert_eq!(doubts.len(), 1, "{doubts:?}");
    assert_eq!(doubts[0].side, Some(SideName::Target));
    assert!(report.remarks()[0].to_string().contains("gone unnoticed"));
}

/// A difference is shown as such, and not read a second time first.
#[tokio::test]
async fn a_difference_needs_no_second_reading() {
    let sql = orders("t", "id", "total", "note");
    let changed = format!("{sql}; UPDATE t SET note = 'x' WHERE id = 3");
    let pair = Pair::new(&sql, &changed);
    alter(&pair.target, "PRAGMA journal_mode = WAL");
    let report = pair.check().await;
    assert_eq!(report.outcome, Outcome::Different);
    // Once for all rows, once for the one that differs.
    assert_eq!(pair.target.reads.load(Ordering::SeqCst), 2);
}

/// Two files nobody can tell apart: found out here by an address that leads
/// elsewhere than it says.
#[tokio::test]
async fn databases_that_cannot_be_told_apart_need_the_plan_to_accept_it() {
    let sql = orders("t", "id", "total", "note");
    let pair = Pair::new(&sql, &sql);
    let hidden = |files: &Arc<Files>, name: &str| {
        let mut one = side(files, name);
        // Through a relay nobody here can look at the file itself.
        Arc::make_mut(&mut one.profile).route = sqlly_core::ConnectionRoute::ViaRelay {
            relay_device_id: name.into(),
            pair_id: "p".into(),
            relay_hint: None,
        };
        one
    };
    let (a, b) = (hidden(&pair.source, "old"), hidden(&pair.target, "new"));
    let go = async |plan: Plan| {
        run(
            plan,
            a.clone(),
            b.clone(),
            Checkpoint::none(),
            Earlier::default(),
            CancellationToken::new(),
            Arc::new(|_| {}),
        )
        .await
        .unwrap()
    };
    let mut plan = pair.plan().await;
    let report = go(plan.clone()).await;
    assert_eq!(report.outcome, Outcome::NotProven);
    // Compared all the same.
    assert_eq!(report.tables[0].counts.equal, 500);
    assert!(report.source.indirect);

    let accepted = acceptances(DoubtAbout::Identity, &a.profile, &b.profile);
    assert_eq!(accepted[0].connection, pair_key(&a.profile, &b.profile));
    // The other way round is another pair.
    plan.set_accepted(
        &acceptances(DoubtAbout::Identity, &b.profile, &a.profile),
        true,
    );
    assert_eq!(go(plan.clone()).await.outcome, Outcome::NotProven);
    plan.set_accepted(&accepted, true);
    let report = go(plan.clone()).await;
    assert_eq!(report.outcome, Outcome::Matched);
    assert!(report.remarks()[0].to_string().starts_with("ACCEPTED"));

    // Nothing can be accepted where both are known to be one.
    let same = run(
        plan,
        a.clone(),
        a.clone(),
        Checkpoint::none(),
        Earlier::default(),
        CancellationToken::new(),
        Arc::new(|_| {}),
    )
    .await
    .unwrap();
    assert_eq!(same.tables[0].not_run, Some(NotRun::SameTable));
    assert_eq!(same.outcome, Outcome::NotProven);
}

#[tokio::test]
async fn lost_structure_is_reported() {
    let pair = Pair::new(
        "CREATE TABLE p (id INTEGER PRIMARY KEY); CREATE TABLE c (id INTEGER PRIMARY KEY, p INTEGER NOT NULL REFERENCES p(id), v TEXT); CREATE INDEX c_v ON c (v)",
        "CREATE TABLE p (id INTEGER PRIMARY KEY); CREATE TABLE c (id INTEGER, p INTEGER, v TEXT)",
    );
    let report = pair.check().await;
    let kinds: Vec<_> = report.structure.iter().map(|f| f.kind).collect();
    for kind in [
        FindingKind::PrimaryKeyMissing,
        FindingKind::ForeignKeyMissing,
        FindingKind::IndexMissing,
        FindingKind::NullsNowAllowed,
    ] {
        assert!(kinds.contains(&kind), "{kinds:?}");
    }
    assert_eq!(report.outcome, Outcome::Different);
}

#[tokio::test]
async fn values_can_be_kept_out_of_the_report() {
    let a =
        "CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT); INSERT INTO t VALUES (4242, 'topsecret')";
    let pair = Pair::new(a, &a.replace("topsecret", "topsecre"));
    let mut plan = pair.plan().await;
    plan.values_in_report = false;
    let json = pair.run(plan).await.to_json();
    assert!(!json.contains("topsecre"), "{json}");
    assert!(json.contains("cut_short"));
}

/// One random edit to a copy of a table.
#[derive(Debug, Clone)]
enum Edit {
    Delete(i64),
    Insert(i64),
    Text(i64),
    Null(i64),
    Amount(i64),
    Space(i64),
}

fn edits() -> impl Strategy<Value = Edit> {
    (0u8..6, 1i64..300).prop_map(|(kind, id)| match kind {
        0 => Edit::Delete(id),
        1 => Edit::Insert(id + 1_000),
        2 => Edit::Text(id),
        3 => Edit::Null(id),
        4 => Edit::Amount(id),
        _ => Edit::Space(id),
    })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(40))]

    /// Whatever was seeded is counted exactly, for any range size and any
    /// amount of memory.
    #[test]
    fn seeded_differences_are_always_found(
        edits in prop::collection::btree_map(0u8..200, edits(), 0..6),
        rows_per_range in 5u64..400,
        rows_in_memory in 3usize..400,
        keyed in any::<bool>(),
    ) {
        let mut touched = std::collections::BTreeMap::new();
        for edit in edits.into_values() {
            let (id, sql) = match edit {
                Edit::Delete(id) => (id, format!("DELETE FROM t WHERE id = {id}")),
                Edit::Insert(id) => (id, format!("INSERT INTO t VALUES ({id}, 1, 'n')")),
                Edit::Text(id) => (id, format!("UPDATE t SET note = 'z' WHERE id = {id}")),
                Edit::Null(id) => (id, format!("UPDATE t SET note = CASE WHEN note IS NULL THEN '' END WHERE id = {id}")),
                Edit::Amount(id) => (id, format!("UPDATE t SET total = total + 0.01 WHERE id = {id}")),
                Edit::Space(id) => (id, format!("UPDATE t SET note = COALESCE(note, '') || ' ' WHERE id = {id}")),
            };
            touched.entry(id).or_insert((sql, edit));
        }
        let mut base = orders("t", "id", "total", "note");
        if !keyed {
            base = base.replace(" PRIMARY KEY", "");
        }
        let mut target = base.clone();
        let (mut missing, mut extra, mut changed) = (0, 0, 0);
        for (sql, edit) in touched.values() {
            target.push_str("; ");
            target.push_str(sql);
            match edit {
                Edit::Delete(_) => missing += 1,
                Edit::Insert(_) => extra += 1,
                _ if keyed => changed += 1,
                _ => { missing += 1; extra += 1; }
            }
        }
        let pair = Pair::new(&base, &target);
        let table = tokio::runtime::Runtime::new().unwrap().block_on(async {
            let mut plan = pair.plan().await;
            plan.limits.rows_per_range = rows_per_range;
            plan.limits.rows_in_memory = rows_in_memory;
            pair.run(plan).await.tables.remove(0)
        });
        prop_assert_eq!(
            (table.counts.missing, table.counts.extra, table.counts.changed),
            (missing, extra, changed)
        );
        prop_assert_eq!(table.verdict == Verdict::Matched, touched.is_empty());
    }
}

/// What the report and the resume file say, in every form.
fn everything_written(report: &Report, progress: &Path) -> String {
    use super::render;
    [
        render::text(report),
        render::html(report),
        render::csv(report),
        report.to_json(),
        std::fs::read_to_string(progress).unwrap(),
    ]
    .join("\n")
}

#[tokio::test]
async fn values_of_masked_columns_are_compared_but_never_shown() {
    let tables = |ssn: &str, nick: &str, token: &str, password: &str| {
        format!(
            "CREATE TABLE people (id INTEGER PRIMARY KEY, ssn TEXT, nick TEXT, city TEXT); \
             INSERT INTO people VALUES (1, '{ssn}', 'hush-a', 'Oslo'), (2, 'hush-b', '{nick}', 'Bergen'); \
             CREATE TABLE logins (token TEXT PRIMARY KEY, n INTEGER); \
             INSERT INTO logins VALUES ('hush-c', 1), ('{token}', 2); \
             CREATE TABLE log (password TEXT, n INTEGER); \
             INSERT INTO log VALUES ('{password}', 7)"
        )
    };
    let pair = Pair::new(
        &tables("hush-d", "hush-e", "hush-f", "hush-g"),
        &tables("hush-h", "hush-i", "hush-j", "hush-k"),
    );
    let plan = pair.plan().await;
    let check = |file: &'static str, how, enabled| {
        let (plan, path) = (plan.clone(), pair.dir.path().join(file));
        let (mut a, mut b) = pair.sides();
        // A rule of one connection covers the copy of the column as well.
        let mut profile = (*b.profile).clone();
        profile.masking.include.push(MaskRule {
            pattern: "nick".into(),
            scope: RuleScope::ColumnName,
        });
        b.profile = Arc::new(profile);
        let rules = Arc::new(MaskingRules {
            enabled,
            ..MaskingRules::default()
        });
        (a.masking, b.masking) = (rules.clone(), rules);
        async move {
            let (checkpoint, earlier) = Checkpoint::open(&path, &header(&plan), "t", how).unwrap();
            let none = CancellationToken::new();
            let report = run(plan, a, b, checkpoint, earlier, none, Arc::new(|_| {}))
                .await
                .unwrap();
            let written = everything_written(&report, &path);
            (report, written)
        }
    };
    let (open, written) = check("open.jsonl", Existing::Refuse, false).await;
    for secret in ["hush-d", "hush-h", "hush-e", "hush-i", "hush-f", "hush-j"] {
        assert!(written.contains(secret), "{secret} is there without rules");
    }
    let (mut masked, written) = check("masked.jsonl", Existing::Refuse, true).await;
    assert!(!written.contains("hush"), "{written}");
    assert!(written.contains("[masked]") && written.contains("id = '1'"));
    let found = |r: &Report| -> Vec<_> {
        r.tables
            .iter()
            .map(|t| (t.verdict, t.counts, t.examples.len()))
            .collect()
    };
    assert_eq!(found(&masked), found(&open));
    assert!(
        masked
            .tables
            .iter()
            .all(|t| t.verdict == Verdict::Different)
    );

    // SQLite has no sequences, so the finding is made here. The live test has
    // PostgreSQL report one.
    let behind = |column: &str| Finding {
        kind: FindingKind::AutomaticNumberBehind,
        table: masked.tables[0].target.clone().unwrap(),
        object: String::new(),
        columns: vec![column.into()],
        source_value: Some("81234567".into()),
        target_value: Some("81234560".into()),
    };
    let masked_file = pair.dir.path().join("masked.jsonl");
    for (column, hidden) in [("ssn", true), ("id", false)] {
        let mut findings = vec![behind(column)];
        super::hide::numbers(&mut findings, |_, column| column == "ssn");
        assert!(findings[0].is_problem());
        masked.structure = findings;
        let written = everything_written(&masked, &masked_file);
        assert_eq!(!written.contains("812345"), hidden, "{written}");
        assert_eq!(
            written.contains("is lower than a value already in use"),
            hidden
        );
    }

    // The first run kept the values; the rules are switched on before resuming.
    let (resumed, _) = check("open.jsonl", Existing::Resume, true).await;
    assert!(!resumed.to_json().contains("hush"), "{}", resumed.to_json());
    assert_eq!(found(&resumed), found(&open));
}
