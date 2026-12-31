//! What happens to a statement whose connection dies under it, against
//! scripted SQL Server, MySQL and PostgreSQL servers in this process. They count every
//! statement that arrives, and hang up on a chosen one after reading it: the
//! moment at which the client cannot know whether it ran.

use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};

use sqlly_core::{
    ConnectionProfile, DatabaseType, EventBus, SecretProvider, SecretRef, StudioError, StudioResult,
};

use super::*;

const WRITE: &str = "UPDATE counters SET n = n + 1";
const READ: &str = "SELECT n FROM counters";
const ENGINES: [DatabaseType; 3] = [
    DatabaseType::SqlServer,
    DatabaseType::MySql,
    DatabaseType::Postgres,
];

/// The MySQL stand-in answers a text with this in it with an error.
const TYPO: &str = "SELECT FORM";

#[derive(Default)]
struct Log {
    statements: Vec<String>,
    sockets: Vec<TcpStream>,
    hang_up_on: Option<String>,
    /// Hang up in the middle of the answer, after one row.
    after_a_row: bool,
    /// Takes a moment to answer this.
    slow: Option<&'static str>,
    committed: usize,
    /// MySQL with autocommit off as the server's own default.
    no_autocommit: bool,
}

/// Whether a session has a transaction open after `sql`.
fn follow_transaction(open: &mut bool, sql: &str) {
    if sql.contains("BEGIN") {
        *open = true;
    } else if sql.contains("COMMIT") || sql.contains("ROLLBACK") {
        *open = false;
    }
}

/// The code of the error that the server is to answer with.
fn refused_with(sql: &str) -> Option<&str> {
    let (_, code) = sql.split_once("/* refused with ")?;
    Some(code.split_once(' ')?.0)
}

fn wait_if_slow(log: &Mutex<Log>, sql: &str) {
    if log
        .lock()
        .unwrap()
        .slow
        .is_some_and(|slow| sql.contains(slow))
    {
        std::thread::sleep(std::time::Duration::from_millis(600));
    }
}

#[derive(PartialEq)]
enum Reply {
    Whole,
    OneRow,
    Nothing,
}

impl Log {
    /// Notes a statement. Anything but a whole reply hangs up, once.
    fn heard(&mut self, sql: &str) -> Reply {
        self.statements.push(sql.to_string());
        match self.hang_up_on.take_if(|text| sql.contains(&**text)) {
            None => Reply::Whole,
            Some(_) if self.after_a_row => Reply::OneRow,
            Some(_) => Reply::Nothing,
        }
    }
}

struct FakeServer {
    profile: ConnectionProfile,
    log: Arc<Mutex<Log>>,
    pools: (TdsPool, PgPool, MySqlPool),
    pinned: manual_tx::PinnedSessions,
}

impl FakeServer {
    fn start(engine: DatabaseType) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let log = Arc::new(Mutex::new(Log::default()));
        let shared = log.clone();
        std::thread::spawn(move || {
            while let Ok((socket, _)) = listener.accept() {
                let log = shared.clone();
                log.lock()
                    .unwrap()
                    .sockets
                    .push(socket.try_clone().unwrap());
                std::thread::spawn(move || {
                    let _ = match engine {
                        DatabaseType::MySql => serve_mysql(&socket, &log),
                        DatabaseType::Postgres => serve_postgres(&socket, &log),
                        _ => {
                            answer_as_proxy(&socket).and_then(|()| serve_sql_server(&socket, &log))
                        }
                    };
                    let _ = socket.shutdown(Shutdown::Both);
                });
            }
        });
        let password = SecretRef {
            provider: SecretProvider::InMemory,
            key: "pw".into(),
        };
        let mut profile = ConnectionProfile::sql_login("fake", "127.0.0.1", "app", password);
        profile.port = port;
        profile.database_type = engine;
        profile.timeout_seconds = 10;
        profile.encrypt = false;
        profile.trust_server_certificate = true;
        Self {
            profile,
            log,
            pools: (TdsPool::new(), PgPool::new(), MySqlPool::new()),
            pinned: Default::default(),
        }
    }

    async fn run(&self, sql: &str) -> StudioResult<Option<String>> {
        let events = EventBus::new(64);
        let _events = events.subscribe();
        let (rows_tx, _rows) = sqlly_core::row_channel(16);
        // Boxed: unoptimised, it is too big for the stack of a test thread.
        Box::pin(run_query_producer_with_pinned(
            &self.profile,
            sql,
            &events,
            &rows_tx,
            &self.pools.0,
            &self.pools.1,
            &self.pools.2,
            Some("tab"),
            &self.pinned,
            &CancelSlot::default(),
            false,
        ))
        .await
    }

    /// The app's executor on the same pools.
    fn executor(&self) -> crate::query::DefaultQueryExecutor {
        crate::query::DefaultQueryExecutor {
            tasks: Default::default(),
            pool: self.pools.0.clone(),
            pg_pool: self.pools.1.clone(),
            mysql_pool: self.pools.2.clone(),
            pinned: self.pinned.clone(),
            failures: Default::default(),
        }
    }

    /// Runs one statement, so that the tab has an open connection.
    async fn warm_up(&self) {
        self.run("SELECT 1").await.unwrap();
        assert_eq!(self.connections(), 1);
    }

    /// Gives the tab a connection with a transaction, as in manual mode.
    async fn pin(&self) {
        use sqlly_engines::{mysql, pg, tds};
        let at = &self.profile;
        let client = match at.database_type {
            DatabaseType::MySql => PinnedClient::MySql(mysql::open_client(at).await.unwrap()),
            DatabaseType::Postgres => PinnedClient::Pg(pg::open_client(at).await.unwrap()),
            _ => PinnedClient::Tds(tds::open_client(at).await.unwrap()),
        };
        let key = pinned_pool_key("tab", at);
        self.pinned.open(key, client, "home".into());
    }

    fn hang_up_on(&self, sql: &str) {
        self.log.lock().unwrap().hang_up_on = Some(sql.to_string());
    }

    /// What a firewall or a restart does to a connection that sits idle.
    async fn cut_idle_connections(&self) {
        for socket in &self.log.lock().unwrap().sockets {
            let _ = socket.shutdown(Shutdown::Both);
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }

    fn arrived(&self, sql: &str) -> usize {
        let log = self.log.lock().unwrap();
        log.statements.iter().filter(|s| s.contains(sql)).count()
    }

    /// How often a COMMIT had a transaction to commit.
    fn committed(&self) -> usize {
        self.log.lock().unwrap().committed
    }

    fn connections(&self) -> usize {
        self.log.lock().unwrap().sockets.len()
    }
}

/// Reached as an HTTP proxy, the server lets the caller through to itself,
/// whichever host was asked for.
fn answer_as_proxy(mut socket: &TcpStream) -> std::io::Result<()> {
    let mut first = [0];
    socket.peek(&mut first)?;
    if first != *b"C" {
        return Ok(());
    }
    let mut asked = Vec::new();
    while !asked.ends_with(b"\r\n\r\n") {
        socket.read_exact(&mut first)?;
        asked.push(first[0]);
    }
    socket.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
}

#[track_caller]
fn assert_message<T: std::fmt::Debug>(result: StudioResult<T>, key: &str) {
    match result {
        Err(StudioError::QueryExecutionMessage(message)) => assert_eq!(message.key(), Some(key)),
        other => panic!("not {key}: {other:?}"),
    }
}

#[track_caller]
fn assert_says_unknown(result: StudioResult<Option<String>>) {
    match result {
        Err(StudioError::QueryExecutionMessage(message)) => {
            assert_eq!(message.key(), Some("services.query.errors.change_unknown"));
        }
        other => panic!("not the honest message: {other:?}"),
    }
}

#[tokio::test]
async fn a_write_that_reached_the_server_is_never_sent_twice() {
    for engine in ENGINES {
        let server = FakeServer::start(engine);
        server.warm_up().await;
        server.hang_up_on(WRITE);
        let result = server.run(WRITE).await;
        assert_eq!(server.arrived(WRITE), 1, "{engine:?}: {result:?}");
        assert_says_unknown(result);
    }
}

/// A Fabric warehouse is reached as Azure SQL, under a host name of its own.
#[tokio::test]
async fn an_insert_on_a_fabric_warehouse_is_sent_once() {
    use sqlly_core::connection::{ProxyHop, ProxyKind};
    const INSERT: &str = "INSERT INTO dbo.orders (id) VALUES (1)";
    for warm in [true, false] {
        let mut server = FakeServer::start(DatabaseType::AzureSqlDatabase);
        let at = &mut server.profile;
        at.transport.proxy = Some(ProxyHop {
            kind: ProxyKind::HttpConnect,
            host: std::mem::replace(
                &mut at.server,
                "abc.datawarehouse.fabric.microsoft.com".into(),
            ),
            port: std::mem::replace(&mut at.port, 1433),
            username: None,
            password: None,
        });
        if warm {
            server.run("SELECT 1").await.unwrap();
        }
        server.hang_up_on(INSERT);
        let result = server.run(INSERT).await;
        assert_eq!(server.arrived(INSERT), 1, "warm {warm}: {result:?}");
        assert_says_unknown(result);
    }
}

#[tokio::test]
async fn a_write_lost_on_a_new_connection_gets_the_same_message() {
    for engine in ENGINES {
        let server = FakeServer::start(engine);
        server.hang_up_on(WRITE);
        let result = server.run(WRITE).await;
        assert_eq!(server.arrived(WRITE), 1, "{engine:?}: {result:?}");
        assert_says_unknown(result);
    }
}

#[tokio::test]
async fn a_text_that_may_write_is_never_sent_twice() {
    for engine in ENGINES {
        for sql in [
            "SELECT dbo.next_number()",
            "SELECT n FROM counters; SELECT 2",
            "WITH c AS (SELECT 1 AS n) UPDATE counters SET n = 2",
        ] {
            let server = FakeServer::start(engine);
            server.warm_up().await;
            server.hang_up_on(sql);
            let result = server.run(sql).await;
            assert_eq!(server.arrived(sql), 1, "{engine:?} {sql}: {result:?}");
            assert_says_unknown(result);
        }
    }
}

#[tokio::test]
async fn no_batch_of_a_script_is_sent_twice() {
    let script = "INSERT INTO log VALUES (1)\nGO\nUPDATE counters SET n = 2\nGO\nDELETE FROM log";
    let batches = ["INSERT INTO log", "UPDATE counters", "DELETE FROM log"];
    for (lost, batch) in batches.iter().enumerate() {
        let server = FakeServer::start(DatabaseType::SqlServer);
        server.warm_up().await;
        server.hang_up_on(batch);
        let result = server.run(script).await;
        for (i, batch) in batches.iter().enumerate() {
            let expected = usize::from(i <= lost);
            assert_eq!(server.arrived(batch), expected, "{batch}: {result:?}");
        }
        assert_eq!(server.connections(), 1);
        assert_says_unknown(result);
    }
}

/// The server had begun to answer, so nothing is repeated, not even a read.
#[tokio::test]
async fn a_loss_in_the_middle_of_an_answer_is_told_as_one() {
    for engine in ENGINES {
        for warm in [true, false] {
            let server = FakeServer::start(engine);
            if warm {
                server.warm_up().await;
            }
            server.log.lock().unwrap().after_a_row = true;
            server.hang_up_on(WRITE);
            let result = server.run(WRITE).await;
            assert_eq!(server.arrived(WRITE), 1, "{engine:?}: {result:?}");
            assert_says_unknown(result);

            server.hang_up_on(READ);
            let result = server.run(READ).await;
            assert_eq!(server.arrived(READ), 1, "{engine:?}: {result:?}");
            assert!(
                matches!(result, Err(StudioError::Connection(_))),
                "{engine:?}: {result:?}"
            );
        }
    }
}

/// Begun by hand, without the app's manual mode. On a new connection the write
/// would be committed at once, outside the transaction the person counts on.
#[tokio::test]
async fn nothing_goes_to_a_new_connection_after_an_open_transaction_was_lost() {
    for engine in [DatabaseType::MySql, DatabaseType::Postgres] {
        for (closed_for_age, sql) in [
            (false, WRITE),
            (true, WRITE),
            (false, READ),
            (true, "COMMIT"),
            (false, "COMMIT"),
            (false, "ROLLBACK"),
        ] {
            let server = FakeServer::start(engine);
            server.run("BEGIN").await.unwrap();
            if closed_for_age {
                let identity = server.profile.session_identity();
                let closed = server.pools.1.evict_identity(&identity)
                    + server.pools.2.evict_identity(&identity);
                assert_eq!(closed, 1);
            } else {
                server.cut_idle_connections().await;
            }
            match server.run(sql).await {
                Err(StudioError::QueryExecutionMessage(message)) => {
                    let key = Some("services.query.errors.transaction_lost");
                    assert_eq!(message.key(), key, "{engine:?}");
                }
                other => panic!("{engine:?}: {other:?}"),
            }
            assert_eq!(server.arrived(sql), 0, "{engine:?}");
            // Told once. Now the person knows.
            server.run(sql).await.unwrap();
            assert_eq!(server.arrived(sql), 1, "{engine:?}");
        }
    }
}

#[tokio::test]
async fn a_finished_transaction_is_not_reported_as_lost() {
    for engine in [DatabaseType::MySql, DatabaseType::Postgres] {
        let server = FakeServer::start(engine);
        for end in ["COMMIT", "ROLLBACK"] {
            server.run("BEGIN").await.unwrap();
            server.run(WRITE).await.unwrap();
            server.run(end).await.unwrap();
            server.cut_idle_connections().await;
            server.run(WRITE).await.unwrap();
        }
        assert_eq!(server.arrived(WRITE), 4, "{engine:?}");
    }
}

/// A statement under way when the connection broke may have ended the
/// transaction itself. Then nobody may say that the changes are gone.
#[tokio::test]
async fn a_transaction_that_may_have_been_saved_is_not_called_lost() {
    for (engine, sql) in [
        (DatabaseType::MySql, "COMMIT"),
        (DatabaseType::Postgres, "COMMIT"),
        (DatabaseType::MySql, "CALL save_all()"),
        (DatabaseType::Postgres, "CALL save_all()"),
        (DatabaseType::MySql, "ALTER TABLE counters ADD m INT"),
    ] {
        let server = FakeServer::start(engine);
        server.run("BEGIN").await.unwrap();
        server.run(WRITE).await.unwrap();
        server.hang_up_on(sql);
        assert_says_unknown(server.run(sql).await);
        match server.run(WRITE).await {
            Err(StudioError::QueryExecutionMessage(message)) => {
                let key = Some("services.query.errors.transaction_unsure");
                assert_eq!(message.key(), key, "{engine:?} {sql}");
            }
            other => panic!("{engine:?} {sql}: {other:?}"),
        }
        assert_eq!(server.arrived(WRITE), 1, "{engine:?} {sql}");
        server.run(WRITE).await.unwrap();
        assert_eq!(server.arrived(WRITE), 2, "{engine:?} {sql}");
    }
}

/// Some codes of a server say that its own answer may be missing.
#[tokio::test]
async fn the_code_of_a_refusal_tells_whether_it_is_an_answer() {
    use crate::query::{QueryEvent, QueryExecutor, RunFailure};
    let answers = [
        (DatabaseType::Postgres, "23505"),
        (DatabaseType::Postgres, "40001"),
        (DatabaseType::Postgres, "42601"),
        (DatabaseType::MySql, "1062"),
        (DatabaseType::MySql, "1213"),
    ];
    let unsure = [
        (DatabaseType::Postgres, "40003"),
        (DatabaseType::Postgres, "08006"),
        (DatabaseType::Postgres, "08P01"),
        (DatabaseType::Postgres, "57P01"),
        (DatabaseType::Postgres, "57P02"),
        (DatabaseType::Postgres, "57P03"),
        (DatabaseType::MySql, "1053"),
        (DatabaseType::MySql, "1180"),
        (DatabaseType::MySql, "1927"),
        (DatabaseType::MySql, "2006"),
        (DatabaseType::MySql, "2013"),
        (DatabaseType::MySql, "4031"),
        (DatabaseType::MySql, "8501"),
    ];
    let answers = answers.map(|at| (at, RunFailure::Answered));
    let unsure = unsure.map(|at| (at, RunFailure::Unknown));
    let mut wrong = Vec::new();
    for ((engine, code), failure) in answers.into_iter().chain(unsure) {
        let server = FakeServer::start(engine);
        let executor = server.executor();
        let sql = format!("{WRITE} /* refused with {code} */");
        let run = executor.execute_in_session(&server.profile, Some("tab"), &sql, 4);
        let mut run = run.await.unwrap();
        let mut error = None;
        while let Some(event) = run.events.recv().await {
            if let QueryEvent::Error { message } = event {
                error = Some((message, executor.run_failure(&run.task_id)));
            }
        }
        let (message, told) = error.expect("it fails");
        assert_eq!(server.arrived(WRITE), 1, "{engine:?} {code}");
        if told != Some(failure) {
            wrong.push(format!("{engine:?} {code}: {told:?}: {message}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[tokio::test]
async fn a_transaction_left_open_is_known_after_the_run() {
    use crate::query::QueryExecutor;
    for engine in [DatabaseType::MySql, DatabaseType::Postgres] {
        let server = FakeServer::start(engine);
        let executor = server.executor();
        for (sql, open) in [
            (WRITE, false),
            ("BEGIN", true),
            (WRITE, true),
            ("COMMIT", false),
        ] {
            let run = executor.execute_in_session(&server.profile, Some("tab"), sql, 4);
            let mut run = run.await.unwrap();
            while run.events.recv().await.is_some() {}
            let left = executor.leaves_transaction_open(&server.profile, "tab");
            assert_eq!(left, open, "{engine:?} {sql}");
            assert!(!executor.leaves_transaction_open(&server.profile, "another"));
        }
    }
}

/// The transaction goes with its client into manual mode, and what becomes of
/// it is told there.
#[tokio::test]
async fn manual_mode_takes_the_transaction_over() {
    use crate::query::{QueryExecutor, TransactionEnd};
    let server = FakeServer::start(DatabaseType::Postgres);
    let executor = server.executor();
    server.run("BEGIN").await.unwrap();
    let session = "tab";
    executor
        .begin_manual_transaction(&server.profile, session)
        .await
        .unwrap();
    server.run(WRITE).await.unwrap();
    executor
        .end_manual_transaction(&server.profile, session, TransactionEnd::Commit)
        .await
        .unwrap();
    assert_eq!(server.connections(), 1);
    server.cut_idle_connections().await;
    server.run(WRITE).await.unwrap();
    assert_eq!(server.arrived(WRITE), 2);
}

/// `START TRANSACTION` would commit what the person began on MySQL.
#[tokio::test]
async fn manual_mode_does_not_commit_an_open_mysql_transaction() {
    use crate::query::{QueryExecutor, TransactionEnd};
    for begin in ["BEGIN", "SET autocommit=0"] {
        let server = FakeServer::start(DatabaseType::MySql);
        let executor = server.executor();
        server.run(begin).await.unwrap();
        server.run(WRITE).await.unwrap();
        let begun = executor.begin_manual_transaction(&server.profile, "tab");
        assert_message(
            begun.await,
            "services.query.errors.transaction_already_open",
        );
        assert_eq!(server.arrived("START TRANSACTION"), 0, "{begin}");
        // The tab still has it, in the same connection.
        server.run("ROLLBACK").await.unwrap();
        assert_eq!(server.connections(), 1, "{begin}");
        let begun = executor.begin_manual_transaction(&server.profile, "tab");
        begun.await.unwrap();
        let rolled_back =
            executor.end_manual_transaction(&server.profile, "tab", TransactionEnd::Rollback);
        rolled_back.await.unwrap();
    }
    // Where autocommit is off for everybody, reads are no reason to refuse.
    let server = FakeServer::start(DatabaseType::MySql);
    server.log.lock().unwrap().no_autocommit = true;
    server.run(READ).await.unwrap();
    let executor = server.executor();
    let begun = executor.begin_manual_transaction(&server.profile, "tab");
    begun.await.unwrap();
}

#[tokio::test]
async fn manual_mode_tells_that_the_transaction_was_lost() {
    use crate::query::QueryExecutor;
    for engine in [DatabaseType::MySql, DatabaseType::Postgres] {
        for closed_for_age in [true, false] {
            let server = FakeServer::start(engine);
            let executor = server.executor();
            server.run("BEGIN").await.unwrap();
            if closed_for_age {
                let identity = server.profile.session_identity();
                server.pools.1.evict_identity(&identity);
                server.pools.2.evict_identity(&identity);
            } else {
                server.cut_idle_connections().await;
            }
            let begun = executor
                .begin_manual_transaction(&server.profile, "tab")
                .await;
            assert_message(begun, "services.query.errors.transaction_lost");
            assert_eq!(server.connections(), 1, "{engine:?}");
            // Told once.
            server.run(WRITE).await.unwrap();
        }
    }
}

/// Two notebook cells without a group run on the tab's lane at the same time.
#[tokio::test]
async fn a_transaction_in_use_is_not_called_lost() {
    for engine in [DatabaseType::MySql, DatabaseType::Postgres] {
        let server = FakeServer::start(engine);
        server.run("BEGIN").await.unwrap();
        server.log.lock().unwrap().slow = Some(WRITE);
        let soon = async {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            server.run(READ).await
        };
        let (first, second) = tokio::join!(server.run(WRITE), soon);
        first.unwrap();
        let refused = second.unwrap_err().to_string();
        assert!(refused.contains("already running"), "{engine:?}: {refused}");
        assert_eq!(server.arrived(READ), 0, "{engine:?}");
        server.run(READ).await.unwrap();
        assert_eq!(server.connections(), 1, "{engine:?}");
    }
}

/// A run beside the one that begins the transaction has a connection of its
/// own. It must not take the place of the first in the pool.
#[tokio::test]
async fn a_run_beside_it_does_not_end_a_new_transaction() {
    for engine in [DatabaseType::MySql, DatabaseType::Postgres] {
        for slow in ["BEGIN", READ] {
            let server = FakeServer::start(engine);
            server.log.lock().unwrap().slow = Some(slow);
            let (first, second) = tokio::join!(server.run("BEGIN"), server.run(READ));
            first.unwrap();
            second.unwrap();
            assert_eq!(server.connections(), 2, "{engine:?}");
            // On the first connection still, or refused if that was lost.
            server.run("COMMIT").await.unwrap();
            assert_eq!(server.connections(), 2, "{engine:?}");
            assert_eq!(server.committed(), 1, "{engine:?} {slow}");
        }
    }
}

/// An error says nothing about the transaction, and what stood before it in
/// the same run may have ended or begun one.
#[tokio::test]
async fn after_an_error_the_server_is_asked_about_the_transaction() {
    for (sql, open) in [
        (format!("{WRITE}; COMMIT; {TYPO}"), false),
        (format!("ALTER TABLE counters {TYPO}"), false),
        (format!("{WRITE}; {TYPO}"), true),
        (format!("SET @a = 1; {TYPO}"), true),
    ] {
        let server = FakeServer::start(DatabaseType::MySql);
        server.run("BEGIN").await.unwrap();
        server.run(WRITE).await.unwrap();
        server.run(&sql).await.unwrap_err();
        server.cut_idle_connections().await;
        let next = server.run(WRITE).await;
        if open {
            assert_message(next, "services.query.errors.transaction_lost");
        } else {
            next.unwrap();
        }
    }
    let server = FakeServer::start(DatabaseType::MySql);
    let first = format!("BEGIN; {WRITE}; {TYPO}");
    server.run(&first).await.unwrap_err();
    server.cut_idle_connections().await;
    let next = server.run(WRITE).await;
    assert_message(next, "services.query.errors.transaction_lost");
}

/// `ROW_COUNT()` is -1 after an error, and a ping would make it 0.
#[tokio::test]
async fn a_failed_row_change_is_not_followed_by_a_ping() {
    let server = FakeServer::start(DatabaseType::MySql);
    server.run(&format!("{WRITE}; {TYPO}")).await.unwrap_err();
    assert_eq!(server.arrived("PING"), 0);
}

/// Where autocommit is off for everybody, a transaction with nothing but reads
/// in it is no loss.
#[tokio::test]
async fn reads_without_autocommit_are_no_loss() {
    for (sql, counts) in [(READ, false), (WRITE, true)] {
        let server = FakeServer::start(DatabaseType::MySql);
        server.log.lock().unwrap().no_autocommit = true;
        server.run(READ).await.unwrap();
        server.run(sql).await.unwrap();
        server.run(READ).await.unwrap();
        server.cut_idle_connections().await;
        assert_eq!(server.run(WRITE).await.is_err(), counts, "{sql}");
    }
}

/// Autocommit switched off by the person is a transaction as good as begun. A
/// server that has it off for everybody says nothing about the person.
#[tokio::test]
async fn only_autocommit_switched_off_by_hand_counts_as_a_transaction() {
    for by_hand in [true, false] {
        let server = FakeServer::start(DatabaseType::MySql);
        if by_hand {
            server.run("SET autocommit=0").await.unwrap();
        } else {
            server.log.lock().unwrap().no_autocommit = true;
            server.run(READ).await.unwrap();
        }
        server.cut_idle_connections().await;
        assert_eq!(server.run(WRITE).await.is_err(), by_hand);
    }
}

/// PostgreSQL says whether a statement was sent. One that was is not repeated.
#[tokio::test]
async fn postgres_does_not_repeat_a_read_that_was_sent() {
    let server = FakeServer::start(DatabaseType::Postgres);
    server.warm_up().await;
    server.hang_up_on(READ);
    let result = server.run(READ).await;
    assert_eq!(server.arrived(READ), 1, "{result:?}");
    assert!(
        matches!(result, Err(StudioError::Connection(_))),
        "{result:?}"
    );
}

#[tokio::test]
async fn a_plain_read_is_still_repeated() {
    for engine in [DatabaseType::SqlServer, DatabaseType::MySql] {
        let server = FakeServer::start(engine);
        server.warm_up().await;
        server.hang_up_on(READ);
        assert_eq!(server.run(READ).await.unwrap(), None, "{engine:?}");
        assert_eq!(server.arrived(READ), 2, "{engine:?}");
    }
}

#[tokio::test]
async fn a_write_after_the_idle_connection_died_works_at_once() {
    for engine in ENGINES {
        let server = FakeServer::start(engine);
        server.warm_up().await;
        server.cut_idle_connections().await;
        assert_eq!(server.run(WRITE).await.unwrap(), None, "{engine:?}");
        assert_eq!(server.arrived(WRITE), 1, "{engine:?}");
        assert_eq!(server.connections(), 2, "{engine:?}");
    }
}

/// This SQL Server answers the probe without a row, as one does under
/// `SET NOEXEC ON`. On another connection the write would really run.
#[tokio::test]
async fn a_write_stays_on_a_living_connection() {
    for engine in ENGINES {
        let server = FakeServer::start(engine);
        server.warm_up().await;
        server.run(WRITE).await.unwrap();
        assert_eq!(server.arrived(WRITE), 1, "{engine:?}");
        assert_eq!(server.connections(), 1, "{engine:?}");
    }
}

/// The sign of life would itself become the last statement, whose outcome the
/// next run asks for.
#[tokio::test]
async fn what_reads_the_last_outcome_is_sent_right_after_it() {
    for (engine, probe, sql) in [
        (
            DatabaseType::SqlServer,
            "@@SPID",
            "IF @@RowCount > 0 DELETE FROM log",
        ),
        (
            DatabaseType::SqlServer,
            "@@SPID",
            "IF @@ERROR = 0 DELETE FROM log",
        ),
        (
            DatabaseType::MySql,
            "PING",
            "INSERT INTO log SELECT row_count()",
        ),
    ] {
        let server = FakeServer::start(engine);
        server.warm_up().await;
        let before = server.arrived(probe);
        server.run(sql).await.unwrap();
        assert_eq!(server.arrived(probe), before, "{sql}");
        server.run(WRITE).await.unwrap();
        assert_eq!(server.arrived(probe), before + 1, "{engine:?}");
    }
}

#[tokio::test]
async fn nothing_is_repeated_outside_a_transaction_that_was_lost() {
    for engine in ENGINES {
        for sql in [READ, WRITE] {
            let server = FakeServer::start(engine);
            server.pin().await;
            server.hang_up_on(sql);
            // The changes are gone with the transaction, so nothing is unknown.
            let result = server.run(sql).await;
            assert!(
                matches!(result, Err(StudioError::Connection(_))),
                "{engine:?}: {result:?}"
            );
            assert_eq!(server.arrived(sql), 1, "{engine:?}");
            assert_eq!(server.connections(), 1, "{engine:?}");
        }
    }
}

// MySQL ---------------------------------------------------------------------

fn serve_mysql(mut socket: &TcpStream, log: &Mutex<Log>) -> std::io::Result<()> {
    // LONG_PASSWORD, CONNECT_WITH_DB, PROTOCOL_41, TRANSACTIONS,
    // SECURE_CONNECTION, MULTI_STATEMENTS, MULTI_RESULTS, PLUGIN_AUTH.
    let capabilities: u32 = 1 | 1 << 3 | 1 << 9 | 1 << 13 | 1 << 15 | 1 << 16 | 1 << 17 | 1 << 19;
    let mut hello = b"\x0a8.0.22\0\x07\0\0\0abcdefgh\0".to_vec();
    hello.extend_from_slice(&(capabilities as u16).to_le_bytes());
    hello.extend_from_slice(&[33, 2, 0]);
    hello.extend_from_slice(&((capabilities >> 16) as u16).to_le_bytes());
    hello.push(21);
    hello.extend_from_slice(&[0; 10]);
    hello.extend_from_slice(b"ijklmnopqrst\0mysql_native_password\0");
    send_mysql(socket, 0, &hello)?;
    let (seq, _) = read_mysql(socket)?;
    let mut no_autocommit = log.lock().unwrap().no_autocommit;
    let mut ok = [0, 0, 0, if no_autocommit { 0 } else { 2 }, 0, 0, 0];
    send_mysql(socket, seq + 1, &ok)?;
    let mut open = false;
    loop {
        let (seq, packet) = read_mysql(socket)?;
        if packet[0] == 0x03 {
            let sql = String::from_utf8_lossy(&packet);
            log.lock().unwrap().committed += usize::from(open && sql.contains("COMMIT"));
            follow_transaction(&mut open, &sql);
            no_autocommit |= sql.contains("autocommit=0");
            // MySQL commits before it looks at a schema change.
            open &= !sql.contains("ALTER");
            // Without autocommit a read begins a transaction too.
            open |= no_autocommit && (sql.contains(READ) || sql.contains(WRITE));
        }
        ok[3] = u8::from(open) | if no_autocommit { 0 } else { 2 };
        let mut answer = vec![ok.to_vec()];
        match packet[0] {
            0x03 => {
                let sql = String::from_utf8_lossy(&packet[1..]).into_owned();
                let column = b"\x03def\0\0\0\x01v\0\x0c\x21\0\0\x04\0\0\xfd\0\0\0\0\0".to_vec();
                let eof = vec![0xfe, 0, 0, ok[3], 0];
                let reply = log.lock().unwrap().heard(&sql);
                wait_if_slow(log, &sql);
                if reply == Reply::OneRow {
                    for (i, payload) in [&[1][..], &column, &eof, b"\x011"].iter().enumerate() {
                        send_mysql(socket, seq + 1 + i as u8, payload)?;
                    }
                }
                if reply != Reply::Whole {
                    return Ok(());
                }
                if let Some(code) = refused_with(&sql) {
                    let code: u16 = code.parse().unwrap();
                    let mut error = vec![0xff];
                    error.extend_from_slice(&code.to_le_bytes());
                    error.extend_from_slice(b"#HY000refused");
                    answer = vec![error];
                }
                if sql.contains(TYPO) {
                    answer = vec![b"\xff\x28\x04#42000You have an error".to_vec()];
                }
                if let Some(names) = sql.strip_prefix("SELECT @@") {
                    // The driver's questions after the login.
                    let count = names.split(',').count();
                    answer = vec![vec![count as u8]];
                    answer.extend(vec![column; count]);
                    answer.push(eof.clone());
                    answer.push(b"\x0867108864".repeat(count));
                    answer.push(eof);
                }
            }
            0x0e => log.lock().unwrap().statements.push("PING".into()),
            _ => return Ok(()),
        }
        for (i, payload) in answer.iter().enumerate() {
            send_mysql(socket, seq + 1 + i as u8, payload)?;
        }
        socket.flush()?;
    }
}

fn read_mysql(mut socket: &TcpStream) -> std::io::Result<(u8, Vec<u8>)> {
    let mut header = [0; 4];
    socket.read_exact(&mut header)?;
    let mut payload = vec![0; u32::from_le_bytes([header[0], header[1], header[2], 0]) as usize];
    socket.read_exact(&mut payload)?;
    Ok((header[3], payload))
}

fn send_mysql(mut socket: &TcpStream, seq: u8, payload: &[u8]) -> std::io::Result<()> {
    let mut packet = (payload.len() as u32).to_le_bytes().to_vec();
    packet[3] = seq;
    packet.extend_from_slice(payload);
    socket.write_all(&packet)
}

// PostgreSQL ----------------------------------------------------------------

fn serve_postgres(mut socket: &TcpStream, log: &Mutex<Log>) -> std::io::Result<()> {
    loop {
        match read_postgres(socket)?.get(..4) {
            // A request for TLS, which this server does not have.
            Some([4, 210, 22, 47]) => socket.write_all(b"N")?,
            Some([0, 3, 0, 0]) => break,
            // A cancel request.
            _ => return Ok(()),
        }
    }
    send_postgres(socket, b'R', &[0; 4])?;
    send_postgres(socket, b'S', b"server_version\x0017.0\0")?;
    send_postgres(socket, b'K', &[0, 0, 0, 1, 0, 0, 0, 1])?;
    send_postgres(socket, b'Z', b"I")?;
    let mut open = false;
    loop {
        let mut kind = [0];
        socket.read_exact(&mut kind)?;
        let body = read_postgres(socket)?;
        match kind[0] {
            b'Q' => {
                let sql = String::from_utf8_lossy(&body).into_owned();
                let reply = log.lock().unwrap().heard(&sql);
                wait_if_slow(log, &sql);
                if reply == Reply::OneRow {
                    let mut column = b"\0\x01n\0".to_vec();
                    column.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 0, 0, 23, 0, 4]);
                    column.extend_from_slice(&[255, 255, 255, 255, 0, 0]);
                    send_postgres(socket, b'T', &column)?;
                    send_postgres(socket, b'D', b"\0\x01\0\0\0\x011")?;
                }
                if reply != Reply::Whole {
                    return Ok(());
                }
                if let Some(code) = refused_with(&sql) {
                    let error = format!("SERROR\0VERROR\0C{code}\0Mrefused\0\0");
                    send_postgres(socket, b'E', error.as_bytes())?;
                    send_postgres(socket, b'Z', if open { b"E" } else { b"I" })?;
                    continue;
                }
                log.lock().unwrap().committed += usize::from(open && sql.contains("COMMIT"));
                follow_transaction(&mut open, &sql);
                send_postgres(socket, b'C', b"UPDATE 1\0")?;
                send_postgres(socket, b'Z', if open { b"T" } else { b"I" })?;
            }
            b'P' => send_postgres(socket, b'1', b"")?,
            b'D' => {
                send_postgres(socket, b't', &[0, 0])?;
                send_postgres(socket, b'n', b"")?;
            }
            b'C' => send_postgres(socket, b'3', b"")?,
            b'S' => send_postgres(socket, b'Z', b"I")?,
            _ => return Ok(()),
        }
    }
}

fn read_postgres(mut socket: &TcpStream) -> std::io::Result<Vec<u8>> {
    let mut length = [0; 4];
    socket.read_exact(&mut length)?;
    let mut body = vec![0; u32::from_be_bytes(length) as usize - length.len()];
    socket.read_exact(&mut body)?;
    Ok(body)
}

fn send_postgres(mut socket: &TcpStream, kind: u8, body: &[u8]) -> std::io::Result<()> {
    let mut message = vec![kind];
    message.extend_from_slice(&(body.len() as u32 + 4).to_be_bytes());
    message.extend_from_slice(body);
    socket.write_all(&message)
}

// SQL Server ----------------------------------------------------------------

/// A self-signed certificate made for these tests, and its key.
const CERTIFICATE: &str = "MIIBXjCCAQSgAwIBAgIUPax0dNEVQEuLfPH+sAK859XLTc0wCgYIKoZIzj0EAwIwFDESMBAGA1UEAwwJbG9jYWxob3N0MCAXDTI2MTIyOTIyMzIwMFoYDzIxMjYxMjA1MjIzMjAwWjAUMRIwEAYDVQQDDAlsb2NhbGhvc3QwWTATBgcqhkjOPQIBBggqhkjOPQMBBwNCAASyQbOc3cnyac9hCjoJXpZlBp8jH3kL3RklX/lxQAqHCILDlJBEOn9rlXhM1eQuZVt2go6u2aUsSrdcHYky794XozIwMDAdBgNVHQ4EFgQUnu5njIzKTLZkBQ6NCtWIY9s38XowDwYDVR0TAQH/BAUwAwEB/zAKBggqhkjOPQQDAgNIADBFAiEA95ZB8etjt1sYhyonmJ5Y4iPTdvDAPeQuT1vf2gUEGSwCIDiRGSVKObkBgaBW1cvogZyVCWZpyCenr6fbYQJyQdP2";
const CERTIFICATE_KEY: &str = "MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQg1b3lqeJq69/JNFeySjUDAZ8wvBGXmReBv5ipBKzbCqKhRANCAASyQbOc3cnyac9hCjoJXpZlBp8jH3kL3RklX/lxQAqHCILDlJBEOn9rlXhM1eQuZVt2go6u2aUsSrdcHYky794X";

const PRELOGIN: u8 = 0x12;

fn serve_sql_server(mut socket: &TcpStream, log: &Mutex<Log>) -> std::io::Result<()> {
    use base64::Engine as _;
    let bytes = |text: &str| {
        base64::engine::general_purpose::STANDARD
            .decode(text)
            .unwrap()
    };

    read_tds(&mut socket)?;
    // VERSION and ENCRYPTION (on), as offsets into what follows.
    let options = b"\0\0\x0b\0\x06\x01\0\x11\0\x01\xff\x0f\0\x0f\xa0\0\0\x01";
    send_tds(&mut socket, 0x04, options)?;

    let key = rustls::pki_types::PrivatePkcs8KeyDer::from(bytes(CERTIFICATE_KEY));
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS12])
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![bytes(CERTIFICATE).into()], key.into())
        .unwrap();
    let mut tls = rustls::ServerConnection::new(Arc::new(config)).unwrap();
    let mut wire = Handshake {
        socket,
        open: true,
        left: 0,
    };
    while tls.is_handshaking() {
        tls.complete_io(&mut wire)?;
    }
    wire.open = false;
    let mut stream = rustls::Stream::new(&mut tls, &mut wire);

    // DONE, final, no count.
    let done = [0xfd, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    loop {
        let (kind, payload) = read_tds(&mut stream)?;
        let mut answer = Vec::new();
        if kind == 0x01 {
            // The headers in front of the text give their own length.
            let headers = u32::from_le_bytes(payload[..4].try_into().unwrap()) as usize;
            let units: Vec<u16> = payload[headers..]
                .as_chunks()
                .0
                .iter()
                .map(|pair| u16::from_le_bytes(*pair))
                .collect();
            let reply = log.lock().unwrap().heard(&String::from_utf16_lossy(&units));
            if reply == Reply::OneRow {
                // An INT column "n" and a row, in a packet that is not the last.
                let row = b"\x81\x01\0\0\0\0\0\0\0\x38\x01n\0\xd1\x01\0\0\0";
                let length = ((row.len() + 8) as u16).to_be_bytes();
                stream.write_all(&[0x04, 0, length[0], length[1], 0, 0, 1, 0])?;
                stream.write_all(row)?;
                stream.flush()?;
            }
            if reply != Reply::Whole {
                return Ok(());
            }
        } else if kind == 0x10 {
            // LOGINACK: SQL, TDS 7.4, program "S", version 15.
            answer.extend_from_slice(b"\xad\x0c\0\x01\x74\0\0\x04\x01S\0\x0f\0\x0f\xa0");
        }
        answer.extend_from_slice(&done);
        send_tds(&mut stream, 0x04, &answer)?;
        stream.flush()?;
    }
}

fn read_tds(from: &mut impl Read) -> std::io::Result<(u8, Vec<u8>)> {
    let mut message = Vec::new();
    loop {
        let mut header = [0; 8];
        from.read_exact(&mut header)?;
        let length = u16::from_be_bytes([header[2], header[3]]) as usize - header.len();
        let start = message.len();
        message.resize(start + length, 0);
        from.read_exact(&mut message[start..])?;
        if header[1] & 1 == 1 {
            return Ok((header[0], message));
        }
    }
}

fn send_tds(to: &mut impl Write, kind: u8, payload: &[u8]) -> std::io::Result<()> {
    let length = ((payload.len() + 8) as u16).to_be_bytes();
    let mut packet = vec![kind, 1, length[0], length[1], 0, 0, 1, 0];
    packet.extend_from_slice(payload);
    to.write_all(&packet)
}

/// SQL Server wraps the TLS handshake, and only that, in packets of its own.
struct Handshake<'a> {
    socket: &'a TcpStream,
    open: bool,
    left: usize,
}

impl Read for Handshake<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if !self.open {
            return self.socket.read(buf);
        }
        if self.left == 0 {
            let mut header = [0; 8];
            self.socket.read_exact(&mut header)?;
            self.left = u16::from_be_bytes([header[2], header[3]]) as usize - header.len();
        }
        let limit = buf.len().min(self.left);
        let read = self.socket.read(&mut buf[..limit])?;
        self.left -= read;
        Ok(read)
    }
}

impl Write for Handshake<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if !self.open {
            return self.socket.write(buf);
        }
        send_tds(&mut self.socket, PRELOGIN, buf)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.socket.flush()
    }
}
