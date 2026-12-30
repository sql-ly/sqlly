//! A script's own COMMIT that PostgreSQL answers with a rollback, because a
//! statement of the transaction had failed. The same cases run against a
//! small stand-in that speaks the protocol and, with `SQLLY_PG_SERVER` /
//! `_PORT` / `_USER` / `_PASSWORD`, against a real server, where they use a
//! database of their own, `script_commit_live`.

#![cfg(not(target_arch = "wasm32"))]

use std::sync::{Arc, Mutex};

use sqlly_core::{ConnectionProfile, DatabaseType, SecretProvider, SecretRef};
use sqlly_services::query::{QueryEvent, QueryExecutor, ScriptTransactionState};
use sqlly_services::{
    ChunkReader, DefaultQueryExecutor, ErrorDecision, OnError, ScriptCancel, ScriptOutcome,
    ScriptRunOptions, TransactionMode, run_script,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

const ROLLED_BACK: &str = "Nothing was committed";
const NO_TABLE: &str = "\"nope\" does not exist";
const DUPLICATE: &str = "duplicate key";

struct Case {
    script: &'static str,
    /// What each failed statement has to say, in order.
    fails: &'static [&'static str],
    saved: &'static [i64],
}

/// Each run goes on after errors.
const CASES: &[Case] = &[
    Case {
        script: "BEGIN;\nINSERT INTO t VALUES (1);\nINSERT INTO nope VALUES (1);\nCOMMIT;",
        fails: &[NO_TABLE, ROLLED_BACK],
        saved: &[],
    },
    Case {
        script: "BEGIN;\nINSERT INTO t VALUES (1);\nINSERT INTO nope VALUES (1);\nEND;",
        fails: &[NO_TABLE, ROLLED_BACK],
        saved: &[],
    },
    Case {
        script: "BEGIN;\nINSERT INTO nope VALUES (1);\n-- save it\n/* now */ commit work;",
        fails: &[NO_TABLE, ROLLED_BACK],
        saved: &[],
    },
    // The new transaction is a good one.
    Case {
        script: "BEGIN;\nINSERT INTO t VALUES (1);\nINSERT INTO nope VALUES (1);\n\
                 COMMIT AND CHAIN;\nINSERT INTO t VALUES (2);\nCOMMIT;",
        fails: &[NO_TABLE, ROLLED_BACK],
        saved: &[2],
    },
    // Until a statement fails in it too.
    Case {
        script: "BEGIN;\nINSERT INTO nope VALUES (1);\nCOMMIT AND CHAIN;\n\
                 INSERT INTO t VALUES (2);\nINSERT INTO nope VALUES (1);\nCOMMIT;",
        fails: &[NO_TABLE, ROLLED_BACK, NO_TABLE, ROLLED_BACK],
        saved: &[],
    },
    // Undone as asked.
    Case {
        script: "BEGIN;\nINSERT INTO t VALUES (1);\nINSERT INTO nope VALUES (1);\nROLLBACK;\n\
                 INSERT INTO t VALUES (2);",
        fails: &[NO_TABLE],
        saved: &[2],
    },
    // Mended, so this COMMIT is a real one.
    Case {
        script: "BEGIN;\nINSERT INTO t VALUES (1);\nSAVEPOINT s;\nINSERT INTO nope VALUES (1);\n\
                 ROLLBACK TO s;\nCOMMIT;",
        fails: &[NO_TABLE],
        saved: &[1],
    },
    Case {
        script: "BEGIN;\nINSERT INTO t VALUES (1);\nINSERT INTO nope VALUES (1);\nCOMMIT;\n\
                 BEGIN;\nINSERT INTO t VALUES (2);\nCOMMIT;",
        fails: &[NO_TABLE, ROLLED_BACK],
        saved: &[2],
    },
    // Checked at the COMMIT, which then fails by itself.
    Case {
        script: "BEGIN;\nINSERT INTO t VALUES (5);\nINSERT INTO t VALUES (5);\nCOMMIT;\n\
                 INSERT INTO t VALUES (6);",
        fails: &[DUPLICATE],
        saved: &[6],
    },
];

async fn run(profile: &ConnectionProfile, on_error: OnError, sql: &str) -> ScriptOutcome {
    let (tx, mut rx) = mpsc::channel(64);
    tokio::spawn(async move { while rx.recv().await.is_some() {} });
    let options = ScriptRunOptions {
        dialect: profile.database_type.family(),
        on_error,
        transaction: TransactionMode::None,
        coalesce_inserts: false,
        session_key: "run-file:commit".into(),
        coalesce_max_rows: 500,
        coalesce_max_bytes: 1024 * 1024,
        definer: None,
    };
    run_script(
        &DefaultQueryExecutor::new(),
        profile,
        ChunkReader::new(std::io::Cursor::new(sql.as_bytes().to_vec())),
        sql.len() as u64,
        &options,
        tx,
        ScriptCancel::new(),
        |_| Box::pin(async { ErrorDecision::Stop }),
    )
    .await
    .expect("the script is accepted")
}

/// Runs `sql` as one text. The error, if there was one.
async fn send(
    queries: &DefaultQueryExecutor,
    profile: &ConnectionProfile,
    session: &str,
    sql: &str,
) -> Option<String> {
    let run = queries.execute_in_session(profile, Some(session), sql, 64);
    let mut events = run.await.expect("starts").events;
    let mut failed = None;
    while let Some(event) = events.recv().await {
        if let QueryEvent::Error { message } = event {
            assert_eq!(failed.replace(message), None, "one message");
        }
    }
    failed
}

/// A server with the table `t`, whose values are unique, checked at COMMIT.
trait Place {
    fn profile(&self) -> &ConnectionProfile;
    async fn empty(&self);
    /// As others see it.
    async fn saved(&self) -> Vec<i64>;
}

async fn every_case(place: &impl Place) {
    let profile = place.profile();
    for Case {
        script,
        fails,
        saved,
    } in CASES
    {
        place.empty().await;
        let outcome = run(profile, OnError::Continue, script).await;
        let said: Vec<_> = outcome.failures.iter().map(|f| &f.message).collect();
        assert_eq!(said.len(), fails.len(), "{script}\n{said:?}");
        for (said, expected) in said.iter().zip(*fails) {
            assert!(said.contains(expected), "{script}\n{said}");
        }
        let statements = script.matches(';').count();
        assert_eq!(outcome.units_failed, fails.len(), "{script}");
        assert_eq!(outcome.units_done, statements - fails.len(), "{script}");
        assert!(
            outcome.notices.is_empty(),
            "{script}\n{:?}",
            outcome.notices
        );
        assert_eq!(place.saved().await, *saved, "{script}");
    }

    // Stopped at the first error, the COMMIT is not reached.
    place.empty().await;
    let outcome = run(profile, OnError::Stop, CASES[0].script).await;
    assert!(outcome.stopped_on_error);
    assert_eq!((outcome.units_done, outcome.units_failed), (2, 1));
    assert_eq!(outcome.failures.len(), 1);
    assert!(outcome.failures[0].message.contains(NO_TABLE));
    assert!(place.saved().await.is_empty());

    several_in_one_text(place).await;
}

/// The runner sends statements one by one; others may not.
async fn several_in_one_text(place: &impl Place) {
    place.empty().await;
    let (queries, profile) = (DefaultQueryExecutor::new(), place.profile());
    let session = "run-file:one text";
    let opened = queries.open_script_session(profile, session, false).await;
    assert!(opened.expect("opens"));
    // The error ends the text: its COMMIT never reached the server's hands.
    let text = "BEGIN; INSERT INTO t VALUES (1); INSERT INTO nope VALUES (1); COMMIT";
    let told = send(&queries, profile, session, text).await;
    let told = told.expect("fails");
    assert!(
        told.contains(NO_TABLE) && !told.contains(ROLLED_BACK),
        "{told}"
    );
    let state = queries.script_transaction_state(profile, session, false);
    let state = state.await.expect("answers");
    assert_eq!(state, Some(ScriptTransactionState::Aborted));
    // Refused before the COMMIT, once more.
    let told = send(
        &queries,
        profile,
        session,
        "INSERT INTO t VALUES (2); COMMIT",
    )
    .await;
    let told = told.expect("refused");
    assert!(
        told.contains("is aborted") && !told.contains(ROLLED_BACK),
        "{told}"
    );
    // "Nothing was committed" would be wrong for what follows this COMMIT.
    let told = send(
        &queries,
        profile,
        session,
        "COMMIT; INSERT INTO t VALUES (3)",
    )
    .await;
    assert_eq!(told, None);
    assert_eq!(place.saved().await, [3]);
    let closed = queries.close_script_session(profile, session, None).await;
    assert!(!closed.expect("closes"), "nothing left open");
}

/// What the stand-in keeps for all its connections.
#[derive(Default)]
struct Table(Mutex<Vec<i64>>);

struct StandIn {
    profile: ConnectionProfile,
    table: Arc<Table>,
}

impl StandIn {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("a port");
        let port = listener.local_addr().expect("bound").port();
        let table = Arc::new(Table::default());
        let shared = table.clone();
        tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                tokio::spawn(serve(socket, shared.clone()));
            }
        });
        let secret = SecretRef {
            provider: SecretProvider::InMemory,
            key: "none".into(),
        };
        let mut profile = ConnectionProfile::sql_login("stand-in", "127.0.0.1", "u", secret);
        profile.port = port;
        profile.database = Some("d".into());
        profile.database_type = DatabaseType::Postgres;
        profile.encrypt = false;
        Self { profile, table }
    }
}

impl Place for StandIn {
    fn profile(&self) -> &ConnectionProfile {
        &self.profile
    }
    async fn empty(&self) {
        self.table.0.lock().unwrap().clear();
    }
    async fn saved(&self) -> Vec<i64> {
        self.table.0.lock().unwrap().clone()
    }
}

fn message(kind: u8, body: &[u8]) -> Vec<u8> {
    let length = u32::try_from(body.len() + 4).expect("short");
    [&[kind], &length.to_be_bytes()[..], body].concat()
}

async fn serve(mut socket: TcpStream, table: Arc<Table>) -> std::io::Result<()> {
    let length = socket.read_u32().await?;
    let mut startup = vec![0; length as usize - 4];
    socket.read_exact(&mut startup).await?;
    if startup[..4] != 196_608_u32.to_be_bytes() {
        // A cancel request, or one for TLS.
        return Ok(());
    }
    let hello = [
        message(b'R', &0_u32.to_be_bytes()),
        message(b'K', &[0; 8]),
        message(b'Z', b"I"),
    ];
    socket.write_all(&hello.concat()).await?;
    let mut session = Session {
        table,
        status: b'I',
        waiting: Vec::new(),
        mark: 0,
    };
    loop {
        let kind = socket.read_u8().await?;
        let mut body = vec![0; socket.read_u32().await? as usize - 4];
        socket.read_exact(&mut body).await?;
        if kind == b'X' {
            // Goodbye.
            return Ok(());
        }
        assert_eq!(kind, b'Q', "only simple queries are played");
        body.pop();
        let answer = session.answer(&String::from_utf8(body).expect("text"));
        socket.write_all(&answer).await?;
    }
}

/// One connection, with the transaction rules of PostgreSQL.
struct Session {
    table: Arc<Table>,
    /// `I`dle, in a `T`ransaction, or in one that failed (`E`).
    status: u8,
    waiting: Vec<i64>,
    /// How much was waiting at the savepoint.
    mark: usize,
}

impl Session {
    fn answer(&mut self, text: &str) -> Vec<u8> {
        let mut out = Vec::new();
        for statement in text.split(';').map(bare).filter(|s| !s.is_empty()) {
            match self.run(&statement) {
                Ok(tag) => out.extend(message(b'C', format!("{tag}\0").as_bytes())),
                Err((code, told)) => {
                    let body = format!("SERROR\0VERROR\0C{code}\0M{told}\0\0");
                    out.extend(message(b'E', body.as_bytes()));
                    if self.status == b'T' {
                        self.status = b'E';
                    }
                    break;
                }
            }
        }
        out.extend(message(b'Z', &[self.status]));
        out
    }

    fn run(&mut self, statement: &str) -> Result<&'static str, (&'static str, &'static str)> {
        let words: Vec<&str> = statement.split_whitespace().collect();
        let ends = matches!(words[0], "COMMIT" | "END" | "ROLLBACK");
        if self.status == b'E' && !ends {
            let told = "current transaction is aborted, commands ignored until end of \
                        transaction block";
            return Err(("25P02", told));
        }
        match words[0] {
            "BEGIN" => {
                self.status = b'T';
                Ok("BEGIN")
            }
            "COMMIT" | "END" => {
                let failed = self.status == b'E';
                let mut waiting = std::mem::take(&mut self.waiting);
                self.status = if words.contains(&"CHAIN") { b'T' } else { b'I' };
                if failed {
                    return Ok("ROLLBACK");
                }
                let mut saved = self.table.0.lock().unwrap();
                waiting.extend(&*saved);
                waiting.sort_unstable();
                if waiting.windows(2).any(|two| two[0] == two[1]) {
                    self.status = b'I';
                    let told = "duplicate key value violates unique constraint \"t_a_key\"";
                    return Err(("23505", told));
                }
                *saved = waiting;
                Ok("COMMIT")
            }
            "ROLLBACK" if words.contains(&"TO") => {
                self.waiting.truncate(self.mark);
                self.status = b'T';
                Ok("ROLLBACK")
            }
            "ROLLBACK" => {
                self.waiting.clear();
                self.status = b'I';
                Ok("ROLLBACK")
            }
            "SAVEPOINT" | "RELEASE" if self.status == b'I' => {
                Err(("25P01", "SAVEPOINT can only be used in transaction blocks"))
            }
            "SAVEPOINT" => {
                self.mark = self.waiting.len();
                Ok("SAVEPOINT")
            }
            "RELEASE" => Ok("RELEASE"),
            "INSERT" if words[2] == "NOPE" => Err(("42P01", "relation \"nope\" does not exist")),
            "INSERT" => {
                let value = statement.split(['(', ')']).nth(1).expect("a value");
                let value = value.parse().expect("a number");
                if self.status == b'I' {
                    self.table.0.lock().unwrap().push(value);
                } else {
                    self.waiting.push(value);
                }
                Ok("INSERT 0 1")
            }
            // What SQLly sends by itself.
            _ => Ok("SET"),
        }
    }
}

/// Upper case, without comments.
fn bare(statement: &str) -> String {
    let lines = statement.lines().filter(|line| !line.starts_with("--"));
    let text = lines.collect::<Vec<_>>().join(" ");
    let text = match text.split_once("/*") {
        Some((before, rest)) => {
            let after = rest.split_once("*/").map_or("", |(_, after)| after);
            format!("{before} {after}")
        }
        None => text,
    };
    text.trim().to_uppercase()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_commit_answered_with_a_rollback_failed() {
    every_case(&StandIn::start().await).await;
}

/// The engines that only speak PostgreSQL's protocol: as before, until they
/// have been tried.
#[tokio::test(flavor = "multi_thread")]
async fn other_engines_are_left_as_they_were() {
    let mut place = StandIn::start().await;
    place.profile.database_type = DatabaseType::YugabyteDb;
    let outcome = run(&place.profile, OnError::Continue, CASES[0].script).await;
    assert_eq!((outcome.units_done, outcome.units_failed), (3, 1));
}

struct Live {
    admin: ConnectionProfile,
    profile: ConnectionProfile,
}

impl Live {
    async fn rows(&self, sql: &str) -> Vec<Vec<sqlly_core::CellValue>> {
        let run = DefaultQueryExecutor::new();
        let mut events = run.execute(&self.profile, sql, 64).await.expect("starts");
        let mut out = Vec::new();
        while let Some(event) = events.events.recv().await {
            match event {
                QueryEvent::Rows { rows, .. } => out.extend(rows.iter().map(|row| row.to_vec())),
                QueryEvent::Error { message } => panic!("{sql}: {message}"),
                _ => {}
            }
        }
        out
    }
}

impl Place for Live {
    fn profile(&self) -> &ConnectionProfile {
        &self.profile
    }
    async fn empty(&self) {
        self.rows("TRUNCATE t").await;
    }
    async fn saved(&self) -> Vec<i64> {
        let rows = self.rows("SELECT a FROM t ORDER BY a").await;
        let number = |row: &Vec<sqlly_core::CellValue>| match row[0] {
            sqlly_core::CellValue::I64(number) => number,
            ref other => panic!("{other:?}"),
        };
        rows.iter().map(number).collect()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_real_server_does_the_same() {
    let var = |name: &str| std::env::var(format!("SQLLY_PG_{name}")).ok();
    let (Some(host), Some(user)) = (var("SERVER"), var("USER")) else {
        eprintln!("NOT TESTED: SQLLY_PG_SERVER / _USER not set");
        return;
    };
    let secret = SecretRef {
        provider: SecretProvider::Environment,
        key: "SQLLY_PG_PASSWORD".into(),
    };
    let mut admin = ConnectionProfile::sql_login("commit-live", host, user, secret);
    admin.port = var("PORT").and_then(|p| p.parse().ok()).unwrap_or(5432);
    admin.database = Some("postgres".into());
    admin.database_type = DatabaseType::Postgres;
    admin.encrypt = false;
    let mut profile = admin.clone();
    profile.id = sqlly_core::ConnectionId::new();
    profile.database = Some("script_commit_live".into());
    let live = Live { admin, profile };
    let drop = "DROP DATABASE IF EXISTS script_commit_live WITH (FORCE);";
    let create = format!("{drop}\nCREATE DATABASE script_commit_live;");
    let made = run(&live.admin, OnError::Stop, &create).await;
    assert!(made.failures.is_empty(), "{:?}", made.failures);
    live.rows("CREATE TABLE t (a INT UNIQUE DEFERRABLE INITIALLY DEFERRED)")
        .await;
    every_case(&live).await;
    eprintln!("MEASURED: {} scripts on a real server", CASES.len() + 1);
    let gone = run(&live.admin, OnError::Stop, drop).await;
    assert!(gone.failures.is_empty(), "{:?}", gone.failures);
}
