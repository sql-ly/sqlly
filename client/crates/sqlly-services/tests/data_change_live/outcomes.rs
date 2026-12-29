//! What a run reports against what the server really kept, for every way a
//! transaction can end that SQLLY does not control. Included by
//! `data_change_live.rs`; each test owns one database.

use super::*;
use sqlly_services::masking::MaskingRules;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const NOTES: &str = "CREATE TABLE notes (id int PRIMARY KEY, body varchar(50));; \
     INSERT INTO notes VALUES (1, 'a'), (2, 'b'), (3, 'c'), (4, 'd')";

#[derive(Debug, Clone, Copy, PartialEq)]
enum Expect {
    Kept,
    NotKept,
    /// Any answer that is true, or "unknown".
    Honest,
}

impl Live {
    /// Notes a failure and goes on, so one run shows all of them.
    fn check(&self, fine: bool, what: &str) {
        if !fine {
            println!("  WRONG · {what}");
            self.wrong.lock().unwrap().push(what.to_string());
        }
    }

    fn same(&self, found: impl std::fmt::Debug, wanted: impl std::fmt::Debug, what: &str) {
        let (found, wanted) = (format!("{found:?}"), format!("{wanted:?}"));
        self.check(
            found == wanted,
            &format!("{what}: {found} instead of {wanted}"),
        );
    }

    async fn count(&self, from: &str) -> i64 {
        let rows = self
            .session()
            .await
            .query(&format!("SELECT COUNT(*) FROM {from}"), &[])
            .await
            .unwrap();
        match &rows[0][0] {
            sqlly_core::CellValue::I64(n) => *n,
            other => panic!("{other:?}"),
        }
    }

    /// Runs `sql`, looks at the table with another session, and compares.
    /// `there` matches the rows that exist only while the change is not kept.
    async fn truth(&self, what: &str, sql: &str, there: &str, expect: Expect) -> RunReport {
        let db = self.profile.database_type;
        let found = self
            .preview(sql)
            .await
            .unwrap_or_else(|e| panic!("{db:?} {what}: {e}"));
        let report = self.run(&self.request(&found, false)).await.unwrap();
        // A server may still be undoing a session it lost.
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        let kept = self.count(there).await == 0;
        let outcome = &report.outcome;
        println!("{db:?} · {what}: {outcome:?}; kept: {kept}");
        match outcome {
            RunOutcome::Committed => self.check(kept, &format!("{what}: FALSE Committed")),
            RunOutcome::RolledBack(_) => self.check(!kept, &format!("{what}: FALSE Rolled back")),
            RunOutcome::Unknown => {
                self.check(expect == Expect::Honest, &format!("{what}: unknown"));
            }
        }
        if expect != Expect::Honest {
            self.check(kept == (expect == Expect::Kept), what);
        }
        report
    }

    async fn refusal(&self, sql: &str) -> String {
        match self.preview(sql).await {
            Ok(found) => format!("accepted: {:?}", found.effect.warnings),
            Err(error) => {
                let key = error.key().unwrap_or_default();
                key.rsplit('.').next().unwrap().to_string()
            }
        }
    }

    async fn warnings(&self, sql: &str) -> String {
        format!("{:?}", self.preview(sql).await.unwrap().effect.warnings)
    }
}

/// Forwards to the real server and cuts the line at a chosen moment.
struct Cutter {
    port: u16,
    mode: Arc<AtomicU8>,
}

const PASS: u8 = 0;
const BEFORE_COMMIT: u8 = 1;
const AFTER_COMMIT: u8 = 2;
const DURING_STATEMENT: u8 = 3;

impl Cutter {
    async fn start(host: String, port: u16) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let own = listener.local_addr().unwrap().port();
        let mode = Arc::new(AtomicU8::new(PASS));
        let shared = mode.clone();
        tokio::spawn(async move {
            while let Ok((client, _)) = listener.accept().await {
                let (mode, server) = (shared.clone(), TcpStream::connect((host.clone(), port)));
                tokio::spawn(async move { forward(client, server.await.unwrap(), mode).await });
            }
        });
        Cutter { port: own, mode }
    }
}

async fn forward(mut client: TcpStream, mut server: TcpStream, mode: Arc<AtomicU8>) {
    let (mut up, mut down) = (vec![0u8; 64 * 1024], vec![0u8; 64 * 1024]);
    loop {
        tokio::select! {
            read = client.read(&mut up) => {
                let Ok(n @ 1..) = read else { return };
                // SQL Server sends text as UTF-16.
                let text: String = up[..n].iter().filter(|b| **b != 0).map(|b| *b as char).collect();
                // The lock hint of the marker is no commit.
                let text = text.replace("READCOMMITTEDLOCK", "");
                let wanted = match mode.load(Ordering::SeqCst) {
                    BEFORE_COMMIT | AFTER_COMMIT => "COMMIT",
                    DURING_STATEMENT => "DELETE FROM notes",
                    _ => "\u{0}",
                };
                if text.contains(wanted) && !text.contains("ROLLBACK") {
                    if mode.swap(PASS, Ordering::SeqCst) != BEFORE_COMMIT {
                        let _ = server.write_all(&up[..n]).await;
                        tokio::time::sleep(std::time::Duration::from_millis(800)).await;
                    }
                    return;
                }
                if server.write_all(&up[..n]).await.is_err() { return }
            }
            read = server.read(&mut down) => {
                let Ok(n @ 1..) = read else { return };
                if client.write_all(&down[..n]).await.is_err() { return }
            }
        }
    }
}

/// Lost connections, a killed session and a deadlock: the same on every server.
async fn interrupted(live: &mut Live) {
    let db = live.profile.database_type;
    live.sql(NOTES).await;
    live.sql("CREATE TABLE side (id int PRIMARY KEY, n int);; INSERT INTO side VALUES (1, 0)")
        .await;
    let row = |id: i32| {
        (
            format!("DELETE FROM notes WHERE id = {id}"),
            format!("notes WHERE id = {id}"),
        )
    };

    let direct = live.profile.clone();
    let cutter = Cutter::start(direct.server.clone(), direct.port).await;
    live.profile.server = "127.0.0.1".into();
    live.profile.port = cutter.port;
    live.profile.encrypt = false;
    for (id, mode, what, expect) in [
        (
            1,
            BEFORE_COMMIT,
            "line cut before the commit",
            Expect::NotKept,
        ),
        (
            1,
            DURING_STATEMENT,
            "line cut during the statement",
            Expect::NotKept,
        ),
        (1, AFTER_COMMIT, "line cut after the commit", Expect::Kept),
    ] {
        let (sql, there) = row(id);
        // Armed only now, so the preview passes.
        let found = live.preview(&sql).await.unwrap();
        cutter.mode.store(mode, Ordering::SeqCst);
        let report = live.run(&live.request(&found, false)).await.unwrap();
        assert_eq!(
            cutter.mode.load(Ordering::SeqCst),
            PASS,
            "{db:?} {what}: not cut"
        );
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        let kept = live.count(&there).await == 0;
        println!("{db:?} · {what}: {:?}; kept: {kept}", report.outcome);
        assert_eq!(kept, expect == Expect::Kept, "{db:?} {what}");
        match expect {
            Expect::Kept => assert_eq!(report.outcome, RunOutcome::Committed, "{db:?} {what}"),
            _ => assert!(
                matches!(report.outcome, RunOutcome::RolledBack(_)),
                "{db:?} {what}: {:?}",
                report.outcome
            ),
        }
    }
    live.profile = direct;

    // A trigger that takes a while, so the session can be hit in the middle.
    live.sql(match db.connection_kind() {
        ConnectionKind::Tds => {
            "CREATE TRIGGER slow ON notes AFTER DELETE AS BEGIN WAITFOR DELAY '00:00:03'; UPDATE side SET n = n + 1; END"
        }
        ConnectionKind::PostgresWire => {
            "CREATE FUNCTION slow() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN PERFORM pg_sleep(3); \
             UPDATE side SET n = n + 1; RETURN NULL; END $$;; \
             CREATE TRIGGER slow AFTER DELETE ON notes FOR EACH ROW EXECUTE FUNCTION slow()"
        }
        _ => {
            "CREATE TRIGGER slow AFTER DELETE ON notes FOR EACH ROW BEGIN DO SLEEP(3); UPDATE side SET n = n + 1; END"
        }
    })
    .await;
    let (sql, there) = row(2);
    let kill = async {
        let mut killer = live.session().await;
        let id = in_the_trigger(&mut killer).await;
        killer
            .batch(&match db.connection_kind() {
                ConnectionKind::PostgresWire => format!("SELECT pg_terminate_backend({id})"),
                _ => format!("KILL {id}"),
            })
            .await
            .unwrap();
    };
    let (_, ()) = tokio::join!(
        live.truth(
            "session killed inside a trigger",
            &sql,
            &there,
            Expect::NotKept
        ),
        kill
    );

    let (sql, there) = row(3);
    live.sql("CREATE TABLE heavy (n int)").await;
    // This one holds `side` before the change starts, and asks for the row once
    // the change holds that.
    let mut other = live.session().await;
    if db.connection_kind() == ConnectionKind::Tds {
        other.batch("SET DEADLOCK_PRIORITY HIGH").await.unwrap();
    }
    let begin = match db.connection_kind() {
        ConnectionKind::Tds => "BEGIN TRANSACTION",
        _ => "START TRANSACTION",
    };
    other.batch(begin).await.unwrap();
    if db.connection_kind() == ConnectionKind::MySqlWire {
        // InnoDB ends the transaction that changed the least.
        let many = vec!["(1)"; 500].join(", ");
        other
            .execute(&format!("INSERT INTO heavy VALUES {many}"))
            .await
            .unwrap();
    }
    other
        .execute("UPDATE side SET n = 100 WHERE id = 1")
        .await
        .unwrap();
    let quarrel = async {
        in_the_trigger(&mut live.session().await).await;
        let _ = other
            .execute("UPDATE notes SET body = 'other' WHERE id = 3")
            .await;
        let _ = other.batch("ROLLBACK").await;
    };
    tokio::join!(
        live.truth("chosen as deadlock victim", &sql, &there, Expect::NotKept),
        quarrel
    );
    live.sql(match db.connection_kind() {
        ConnectionKind::PostgresWire => "DROP TRIGGER slow ON notes",
        _ => "DROP TRIGGER slow",
    })
    .await;
}

/// Waits until a session sleeps in the slow trigger, and says which.
async fn in_the_trigger(watch: &mut Box<dyn ChangeSession>) -> String {
    let sql = match watch.database_type().connection_kind() {
        ConnectionKind::Tds => {
            "SELECT CONVERT(varchar(9), session_id) FROM sys.dm_exec_requests \
             WHERE database_id = DB_ID() AND session_id <> @@SPID AND wait_type = 'WAITFOR'"
        }
        ConnectionKind::PostgresWire => {
            "SELECT pid::text FROM pg_stat_activity \
             WHERE datname = current_database() AND wait_event = 'PgSleep'"
        }
        _ => {
            "SELECT CAST(ID AS CHAR) FROM information_schema.PROCESSLIST \
             WHERE DB = DATABASE() AND STATE = 'User sleep'"
        }
    };
    let end = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while std::time::Instant::now() < end {
        let hit = watch.query(sql, &[]).await.unwrap();
        if let Some(sqlly_core::CellValue::String(id)) = hit.first().and_then(|row| row.first()) {
            return id.clone();
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("no change reached the trigger");
}

async fn sql_server_traps(live: &mut Live) {
    // The reviewer's case: the table itself has no trigger; its child does.
    live.sql(
        "CREATE TABLE p (id int PRIMARY KEY, v int);; \
         CREATE TABLE c (id int PRIMARY KEY, p_id int NULL CONSTRAINT to_p REFERENCES p(id) ON DELETE CASCADE);; \
         CREATE TABLE g (id int PRIMARY KEY, c_id int NULL CONSTRAINT to_c REFERENCES c(id) ON DELETE CASCADE);; \
         INSERT INTO p VALUES (1, 0), (2, 0), (3, 0), (4, 0), (5, 0), (6, 0);; \
         INSERT INTO c SELECT id, id FROM p;; INSERT INTO g SELECT id, id FROM c;; \
         CREATE PROCEDURE keep_it AS COMMIT;; \
         CREATE PROCEDURE swap_it AS BEGIN COMMIT; BEGIN TRANSACTION; END;; \
         CREATE PROCEDURE drop_it AS BEGIN ROLLBACK; BEGIN TRANSACTION; END",
    )
    .await;
    for (table, body, why) in [
        ("c", "AFTER DELETE AS COMMIT", "statement_part"),
        ("g", "AFTER DELETE AS COMMIT", "statement_part"),
        (
            "g",
            "WITH ENCRYPTION AFTER DELETE AS SET NOCOUNT ON",
            "trigger_unreadable",
        ),
    ] {
        live.sql(&format!("CREATE TRIGGER trap ON {table} {body}"))
            .await;
        live.same(
            live.refusal("DELETE FROM p WHERE id = 1").await,
            why,
            &format!("{table} {body}"),
        );
        live.sql("DROP TRIGGER trap").await;
    }
    // Hidden behind a procedure, nothing can be refused: the report must be true.
    for (id, table, procedure, expect) in [
        (1, "c", "keep_it", Expect::Kept),
        (2, "g", "keep_it", Expect::Kept),
        (3, "c", "swap_it", Expect::Kept),
        (4, "p", "swap_it", Expect::Kept),
        (5, "c", "drop_it", Expect::NotKept),
        (5, "p", "drop_it", Expect::NotKept),
    ] {
        live.sql(&format!(
            "CREATE TRIGGER trap ON {table} AFTER DELETE AS EXEC {procedure}"
        ))
        .await;
        live.truth(
            &format!("{procedure} in a trigger on {table}"),
            &format!("DELETE FROM p WHERE id = {id}"),
            &format!("p WHERE id = {id}"),
            expect,
        )
        .await;
        live.sql("DROP TRIGGER trap").await;
    }
    // Kept, but no longer the reviewed value: neither answer would be true.
    live.sql(
        "CREATE TABLE stock (id int PRIMARY KEY, n int);; INSERT INTO stock VALUES (1, 1), (2, 1), (3, 1);; \
         CREATE PROCEDURE keep_and_spoil AS BEGIN COMMIT; UPDATE stock SET n = 99 WHERE id = 1; END;; \
         CREATE TRIGGER trap ON stock AFTER UPDATE AS IF TRIGGER_NESTLEVEL() = 1 EXEC keep_and_spoil",
    )
    .await;
    let report = live
        .truth(
            "kept, then changed again",
            "UPDATE stock SET n = 2 WHERE id = 1",
            "stock WHERE id = 1 AND n = 1",
            Expect::Honest,
        )
        .await;
    live.same(
        report.outcome,
        RunOutcome::Unknown,
        "kept, then changed again",
    );
    // Here DDL belongs to the transaction, unlike on MySQL.
    live.sql(
        "DROP TRIGGER trap;; CREATE TRIGGER trap ON stock AFTER UPDATE AS \
         BEGIN EXEC ('CREATE TABLE made (id int)'); THROW 50001, 'no', 1; END",
    )
    .await;
    live.truth(
        "DDL in a trigger, then an error",
        "UPDATE stock SET n = 2 WHERE id = 2",
        "stock WHERE id = 2 AND n = 1",
        Expect::NotKept,
    )
    .await;
    live.same(
        live.count("sys.tables WHERE name = 'made'").await,
        0,
        "the DDL is undone too",
    );
    live.sql(
        "DROP TRIGGER trap;; CREATE TRIGGER trap ON stock AFTER UPDATE AS EXEC ('CREATE TABLE made (id int)')",
    )
    .await;
    live.truth(
        "DDL in a trigger",
        "UPDATE stock SET n = 2 WHERE id = 3",
        "stock WHERE id = 3 AND n = 1",
        Expect::Kept,
    )
    .await;
    live.sql("DROP TRIGGER trap").await;

    // SET NULL updates the child, so its update triggers count.
    live.sql(
        "ALTER TABLE c DROP CONSTRAINT to_p;; \
         ALTER TABLE c ADD CONSTRAINT to_p FOREIGN KEY (p_id) REFERENCES p(id) ON DELETE SET NULL;; \
         CREATE TRIGGER trap ON c AFTER UPDATE AS COMMIT",
    )
    .await;
    live.same(
        live.refusal("DELETE FROM p WHERE id = 5").await,
        "statement_part",
        "live.refusal(\"DELETE FROM p WHERE id = 5\").await",
    );
    live.sql("DROP TRIGGER trap;; CREATE TRIGGER trap ON c AFTER UPDATE AS EXEC keep_it")
        .await;
    live.truth(
        "commit in SET NULL",
        "DELETE FROM p WHERE id = 5",
        "p WHERE id = 5",
        Expect::Kept,
    )
    .await;
    live.sql("DROP TRIGGER trap").await;

    // An error with XACT_ABORT on ends the transaction before SQLLY can.
    live.sql("CREATE TABLE strict (id int PRIMARY KEY, p_id int REFERENCES p(id));; INSERT INTO strict VALUES (1, 6)")
        .await;
    live.truth(
        "foreign key refuses",
        "DELETE FROM p WHERE id = 6",
        "p WHERE id = 6",
        Expect::NotKept,
    )
    .await;

    // Text the database's own code page cannot hold.
    live.sql(
        "CREATE TABLE names (name varchar(20) COLLATE Cyrillic_General_CI_AS PRIMARY KEY, \
         title varchar(20) COLLATE Greek_CI_AS, tag char(8) COLLATE Cyrillic_General_CI_AS);; \
         INSERT INTO names VALUES (N'Привет', N'αβγ', N'да'), (N'Пока', N'ωψ', N'нет');; \
         CREATE TRIGGER trap ON names AFTER DELETE AS BEGIN ROLLBACK; THROW 50001, 'no', 1; END",
    )
    .await;
    live.truth(
        "Cyrillic key, trigger rolls back",
        "DELETE FROM names WHERE name = N'Привет'",
        "names WHERE name = N'Привет'",
        Expect::NotKept,
    )
    .await;
    live.sql("DROP TRIGGER trap").await;
    let same = "names WHERE name = N'Привет' AND title = N'αβγ' AND tag = N'да'";
    let report = live
        .truth(
            "Cyrillic key, delete",
            "DELETE FROM names WHERE name = N'Привет'",
            "names WHERE name = N'Привет'",
            Expect::Kept,
        )
        .await;
    let script = undo_script(&live.store.images(report.run).unwrap()).unwrap();
    live.undo(report.run).await;
    live.same(live.count(same).await, 1, "undo keeps Cyrillic and Greek");
    live.sql("DELETE FROM names WHERE name = N'Привет'").await;
    let script = script
        .trim_end()
        .strip_suffix("ROLLBACK;")
        .unwrap()
        .to_string()
        + "COMMIT;";
    live.session().await.batch(&script).await.unwrap();
    live.same(live.count(same).await, 1, "so does the copied script");
    let report = live
        .truth(
            "Greek value, update",
            "UPDATE names SET title = N'δ' WHERE name = N'Привет'",
            "names WHERE title = N'αβγ'",
            Expect::Kept,
        )
        .await;
    live.undo(report.run).await;
    live.same(live.count(same).await, 1, "an update undoes to Greek");

    // A foreign key this login cannot see.
    live.sql(
        "CREATE SCHEMA hidden;; CREATE TABLE open_p (id int PRIMARY KEY, code int UNIQUE, v int);; \
         CREATE TABLE hidden.c (id int PRIMARY KEY, p_id int REFERENCES dbo.open_p(id) ON DELETE CASCADE);; \
         INSERT INTO open_p VALUES (1, 1, 1);; INSERT INTO hidden.c VALUES (1, 1);; \
         CREATE USER desk WITHOUT LOGIN;; GRANT SELECT, UPDATE, DELETE ON dbo.open_p TO desk",
    )
    .await;
    let delete = "DELETE FROM open_p WHERE id = 1";
    live.check(
        live.warnings(delete).await.contains("hidden"),
        "named for an owner",
    );
    live.profile.startup_sql = Some("EXECUTE AS USER = 'desk'".into());
    live.check(
        live.warnings(delete).await.contains("HiddenForeignKeys"),
        "live.warnings(delete).await.contains(\"HiddenForeignKeys\")",
    );
    let update = |column: &str| format!("UPDATE open_p SET {column} = 2 WHERE id = 1");
    live.check(
        live.warnings(&update("code"))
            .await
            .contains("HiddenForeignKeys"),
        "warnings",
    );
    live.check(
        !live
            .warnings(&update("v"))
            .await
            .contains("HiddenForeignKeys"),
        "!live .warnings(&update(\"v\")) .await .contains(\"HiddenForeignKeys\"",
    );
    live.profile.startup_sql = None;
}

async fn postgres_traps(live: &mut Live) {
    live.sql(
        "CREATE TABLE base (id int PRIMARY KEY, v int);; \
         CREATE TABLE extra (more text, PRIMARY KEY (id)) INHERITS (base);; \
         INSERT INTO extra VALUES (1, 1, 'only here');; \
         CREATE TABLE sales (id int PRIMARY KEY, v int) PARTITION BY RANGE (id);; \
         CREATE TABLE sales_1 PARTITION OF sales FOR VALUES FROM (0) TO (10);; \
         CREATE TABLE lines (id int PRIMARY KEY, s int REFERENCES sales_1(id) ON DELETE CASCADE);; \
         CREATE TABLE parts (id int PRIMARY KEY, s int REFERENCES sales(id) ON DELETE CASCADE);; \
         CREATE TABLE deep (id int PRIMARY KEY, l int REFERENCES lines(id) ON DELETE CASCADE);; \
         INSERT INTO sales VALUES (1, 1);; INSERT INTO lines VALUES (1, 1);; INSERT INTO parts VALUES (1, 1);; \
         INSERT INTO deep VALUES (1, 1)",
    )
    .await;
    live.same(
        live.refusal("DELETE FROM base WHERE id = 1").await,
        "inherited",
        "live.refusal(\"DELETE FROM base WHERE id = 1\").await",
    );
    live.same(
        live.refusal("UPDATE base SET v = 2 WHERE id = 1").await,
        "inherited",
        "live.refusal(\"UPDATE base SET v = 2 WHERE id = 1\").await",
    );
    for table in ["sales", "sales_1"] {
        let told = live
            .warnings(&format!("DELETE FROM {table} WHERE id = 1"))
            .await;
        for child in ["lines", "parts", "deep"] {
            live.same(
                told.matches(child).count(),
                1,
                &format!("{table}: {child} in {told}"),
            );
        }
    }
    live.same(
        live.refusal(r#"UPDATE sales SET U&"\0076" = 2 WHERE id = 1"#)
            .await,
        "statement_part",
        "live.refusal(r#\"UPDATE sales SET U&\"\\0076\" = 2 WHERE id = 1\"#) .a",
    );
    // `p.contact_of` calls the function, `p.email` reads the column although a
    // function has that name too.
    live.sql(
        "CREATE TABLE persons (id int PRIMARY KEY, email text);; \
         INSERT INTO persons VALUES (1, 'a@example.com');; \
         CREATE TABLE contacts (id int PRIMARY KEY, note text);; \
         INSERT INTO contacts VALUES (1, 'x');; \
         CREATE FUNCTION contact_of(p persons) RETURNS text LANGUAGE sql STABLE AS $$ SELECT p.email $$;; \
         CREATE FUNCTION email(c contacts) RETURNS text LANGUAGE sql STABLE AS $$ SELECT c.note $$",
    )
    .await;
    for (value, refused) in [
        ("(SELECT p.contact_of FROM persons p WHERE p.id = 1)", true),
        (
            "(SELECT p.to_json FROM persons p WHERE p.id = 1)::text",
            true,
        ),
        (
            "(SELECT (p).contact_of FROM persons p WHERE p.id = 1)",
            true,
        ),
        (
            "(SELECT p.contact_of[(1)] FROM persons p WHERE p.id = 1)",
            true,
        ),
        (
            "(SELECT p.contact_of FROM persons * p WHERE p.id = 1)",
            true,
        ),
        ("contacts.email", true),
        ("(SELECT p.email FROM persons p WHERE p.id = 1)", false),
        (
            "(SELECT s.total FROM (SELECT count(*)::text AS total FROM persons) s)",
            false,
        ),
    ] {
        let sql = format!("UPDATE contacts SET note = {value} WHERE id = 1");
        if refused {
            live.same(live.refusal(&sql).await, "row_function", &sql);
        } else {
            live.preview(&sql)
                .await
                .unwrap_or_else(|e| panic!("{sql}: {e}"));
        }
    }
    // A table called like a function that takes a row.
    live.sql(
        "CREATE SCHEMA app;; CREATE TABLE app.rank (id int PRIMARY KEY, a int);; \
         INSERT INTO app.rank VALUES (1, 1)",
    )
    .await;
    let sql = "UPDATE app.rank SET a = 2 WHERE id = 1";
    live.preview(sql)
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
    // A trigger may not commit here; trying to is an error.
    live.sql(NOTES).await;
    live.sql(
        "CREATE PROCEDURE keep_it() LANGUAGE plpgsql AS $$ BEGIN COMMIT; END $$;; \
         CREATE FUNCTION trap() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN CALL keep_it(); RETURN NULL; END $$;; \
         CREATE TRIGGER trap AFTER DELETE ON notes FOR EACH ROW EXECUTE FUNCTION trap()",
    )
    .await;
    live.truth(
        "trigger tries to commit",
        "DELETE FROM notes WHERE id = 1",
        "notes WHERE id = 1",
        Expect::NotKept,
    )
    .await;
    // Fires only at the commit.
    live.sql(
        "DROP TRIGGER trap ON notes;; \
         CREATE FUNCTION late() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE 'late'; END $$;; \
         CREATE CONSTRAINT TRIGGER late AFTER DELETE ON notes DEFERRABLE INITIALLY DEFERRED \
         FOR EACH ROW EXECUTE FUNCTION late()",
    )
    .await;
    live.truth(
        "deferred trigger fails",
        "DELETE FROM notes WHERE id = 1",
        "notes WHERE id = 1",
        Expect::NotKept,
    )
    .await;
    live.sql("DROP TABLE notes").await;
}

async fn mysql_family_traps(live: &mut Live) {
    let db = live.profile.database_type;
    live.sql(NOTES).await;
    // The server itself refuses a trigger that commits, by hand or through DDL.
    for body in ["COMMIT", "CREATE TABLE x (id int)"] {
        let made = live
            .session()
            .await
            .batch(&format!(
                "CREATE TRIGGER trap AFTER DELETE ON notes FOR EACH ROW {body}"
            ))
            .await;
        live.check(
            made.is_err(),
            &format!("{db:?} allowed {body} in a trigger"),
        );
    }
    live.sql(
        "CREATE PROCEDURE keep_it() COMMIT;; \
         CREATE TRIGGER trap AFTER DELETE ON notes FOR EACH ROW CALL keep_it()",
    )
    .await;
    live.truth(
        "trigger tries to commit",
        "DELETE FROM notes WHERE id = 1",
        "notes WHERE id = 1",
        Expect::NotKept,
    )
    .await;
    live.sql("DROP TABLE notes").await;

    // `--1` is two minus signs to the server, so nothing after it is a comment.
    live.sql(
        "CREATE TABLE sums (id int PRIMARY KEY, a int, b varchar(50), password varchar(50)) ENGINE=InnoDB;; \
         INSERT INTO sums VALUES (1, 0, 'x', 'planted-secret'), (2, 0, 'x', 'other')",
    )
    .await;
    let sql = "UPDATE sums SET a = 5--1, b = password WHERE id = 1";
    let masks = Masks::new(MaskingRules::default(), &live.profile);
    let hidden = masks.preview(&live.profile, sql).await.unwrap();
    live.check(
        hidden.effect.hidden.contains(&"b".to_string())
            && !format!("{:?}", hidden.effect).contains("planted-secret"),
        &format!("{db:?}: the copy after --1 is hidden: {:?}", hidden.effect),
    );
    let there = "sums WHERE id = 1 AND NOT (a = 6 AND b = 'planted-secret')";
    live.truth("a sum with --1", sql, there, Expect::Kept).await;
    let one = live
        .preview("DELETE FROM sums WHERE id = 1--1")
        .await
        .unwrap();
    live.check(
        one.effect.row_count == 1 && format!("{:?}", one.effect.rows).contains("other"),
        &format!("{db:?}: 1--1 is row 2: {:?}", one.effect.rows),
    );
    let mut gated = live.profile.clone();
    gated.require_approved_changes = true;
    let services = sqlly_services::Services::new();
    for (change, sent) in [
        (
            "UPDATE sums SET a = 1 WHERE id = 5--1; DELETE FROM sums WHERE id = 1",
            "SELECT 5--1; DELETE FROM sums WHERE id = 1",
        ),
        (
            "UPDATE sums SET a = 1 WHERE id = 5 # x\n; DELETE FROM sums WHERE id = 1",
            "SELECT 5 # x\n; DELETE FROM sums WHERE id = 1",
        ),
        (
            "UPDATE sums SET a = 1 WHERE id = 5 /*! ; DELETE FROM sums WHERE id = 1 */",
            "SELECT 5 /*! ; DELETE FROM sums WHERE id = 1 */",
        ),
        (
            "--DELETE FROM sums; DELETE FROM sums WHERE id = 1",
            "--DELETE FROM sums; DELETE FROM sums WHERE id = 1",
        ),
    ] {
        let refused = live.refusal(change).await;
        live.check(
            !refused.starts_with("accepted"),
            &format!("{db:?}: {change}: {refused}"),
        );
        let mut failed = false;
        match services.queries.execute(&gated, sent, 16).await {
            Ok(mut handle) => {
                while let Some(event) = handle.events.recv().await {
                    failed |= matches!(event, sqlly_services::QueryEvent::Error { .. });
                }
            }
            Err(_) => failed = true,
        }
        live.check(failed, &format!("{db:?}: ran without a request: {sent}"));
    }
    live.same(live.count("sums").await, 2, &format!("{db:?}: rows left"));
    live.sql("DROP TABLE sums").await;

    let found = live
        .session()
        .await
        .query("SELECT @@hostname, @@port", &[])
        .await;
    live.check(found.is_ok(), "found.is_ok()");
    live.sql("CREATE TABLE t (id int PRIMARY KEY, v int, name varchar(20) CHARACTER SET cp1251) ENGINE=InnoDB;; INSERT INTO t VALUES (1, 1, 'Привет')")
        .await;
    let found = live
        .preview("UPDATE t SET v = 2 WHERE id = 1")
        .await
        .unwrap();
    live.check(
        found.target.server_id.is_some(),
        &format!("{db:?} says who it is"),
    );

    // The child sits in a database this login has no rights on.
    let (own, id) = (
        live.profile.database.clone().unwrap(),
        uuid::Uuid::new_v4().simple().to_string(),
    );
    let (other, user) = (format!("{own}_x"), format!("sdc_{}", &id[..12]));
    live.sql(&format!(
        "DROP DATABASE IF EXISTS {other};; CREATE DATABASE {other};; \
         CREATE TABLE {other}.c (id int PRIMARY KEY, t_id int, FOREIGN KEY (t_id) REFERENCES {own}.t(id) ON DELETE CASCADE) ENGINE=InnoDB;; \
         CREATE USER '{user}'@'%' IDENTIFIED BY '{id}';; GRANT SELECT, UPDATE, DELETE, TRIGGER ON `{own}`.* TO '{user}'@'%'"
    ))
    .await;
    let delete = "DELETE FROM t WHERE id = 1";
    let owner = live.warnings(delete).await;
    let mut desk = live.profile.clone();
    let secret = SecretRef {
        provider: SecretProvider::InMemory,
        key: id,
    };
    desk.authentication =
        ConnectionProfile::sql_login("desk", "", user.clone(), secret).authentication;
    let mut told = Vec::new();
    for sql in [delete, "UPDATE t SET v = 2 WHERE id = 1"] {
        let found = preview(&desk, sql, &PreviewOptions::default()).await;
        told.push(found.map(|p| format!("{:?}", p.effect.warnings)));
    }
    // A right to the whole server, with that database taken back.
    let partial = live
        .session()
        .await
        .query("SELECT @@global.partial_revokes", &[])
        .await
        .is_ok_and(|rows| format!("{rows:?}").contains("(1)"));
    println!("{db:?} can take rights back in part: {partial}");
    if partial {
        live.sql(&format!(
            "GRANT SELECT, TRIGGER ON *.* TO '{user}'@'%';; REVOKE SELECT, TRIGGER ON {other}.* FROM '{user}'@'%'"
        ))
        .await;
        let found = preview(&desk, delete, &PreviewOptions::default()).await;
        let warned = format!("{:?}", found.unwrap().effect.warnings);
        live.check(warned.contains("HiddenForeignKeys"), &warned);
        live.check(!warned.contains("HiddenTriggers"), &warned);
    }
    // With the checks off, the child would be left referring to nothing.
    live.sql(&format!("INSERT INTO {other}.c VALUES (1, 1)"))
        .await;
    live.profile.startup_sql = Some("SET SESSION foreign_key_checks = 0".into());
    let said = live.warnings(delete).await;
    live.check(said.contains("KeyChecksWereOff"), &said);
    let request = live.request(&live.preview(delete).await.unwrap(), false);
    let report = live.run(&request).await.unwrap();
    live.profile.startup_sql = None;
    let said = live.warnings("DELETE FROM t WHERE id = 99").await;
    live.check(!said.contains("KeyChecksWereOff"), &said);
    live.check(
        report.outcome == RunOutcome::Committed,
        &format!("{:?}", report.outcome),
    );
    let left = live
        .session()
        .await
        .query(&format!("SELECT id FROM {other}.c"), &[])
        .await;
    live.check(left.unwrap().is_empty(), "the announced cascade ran");
    // Rows that refer to nothing from before do not stand in the way.
    live.sql(
        "CREATE TABLE lost (id int PRIMARY KEY, t_id int, v int, FOREIGN KEY (t_id) REFERENCES t(id)) ENGINE=InnoDB;; \
         SET SESSION foreign_key_checks = 0;; INSERT INTO lost VALUES (1, 77, 1), (2, 78, 1)",
    )
    .await;
    for sql in [
        "UPDATE lost SET v = 2 WHERE id = 1",
        "DELETE FROM lost WHERE id = 2",
    ] {
        let request = live.request(&live.preview(sql).await.unwrap(), false);
        let report = live.run(&request).await.unwrap();
        live.check(report.outcome == RunOutcome::Committed, sql);
    }
    live.sql(&format!("DROP USER '{user}'@'%';; DROP DATABASE {other}"))
        .await;
    live.check(owner.contains("Cascade"), &format!("{db:?}: {owner}"));
    live.check(
        told[0].as_ref().unwrap().contains("HiddenForeignKeys"),
        &format!("{db:?}: {told:?}"),
    );
    live.check(
        !told[1].as_ref().unwrap().contains("HiddenForeignKeys"),
        &format!("{db:?}: {told:?}"),
    );
}

/// A SELECT that writes, on a connection that needs approved requests.
async fn select_cannot_write(live: &Live) {
    let db = live.profile.database_type;
    let sql = match db.connection_kind() {
        ConnectionKind::PostgresWire => {
            live.sql(
                "CREATE TABLE q (id int);; INSERT INTO q VALUES (1);; \
                 CREATE FUNCTION wipe_q() RETURNS int LANGUAGE sql AS 'DELETE FROM q; SELECT 1'",
            )
            .await;
            "SELECT wipe_q()"
        }
        ConnectionKind::MySqlWire => {
            live.sql(
                "CREATE TABLE q (id int) ENGINE=InnoDB;; INSERT INTO q VALUES (1);; \
                 CREATE FUNCTION wipe_q() RETURNS int DETERMINISTIC MODIFIES SQL DATA BEGIN DELETE FROM q; RETURN 1; END",
            )
            .await;
            "SELECT wipe_q()"
        }
        _ => return,
    };
    let mut guarded = live.profile.clone();
    guarded.require_approved_changes = true;
    let services = sqlly_services::Services::new();
    let mut handle = services.queries.execute(&guarded, sql, 16).await.unwrap();
    let mut failed = None;
    while let Some(event) = handle.events.recv().await {
        if let sqlly_services::QueryEvent::Error { message } = event {
            failed = Some(message);
        }
    }
    println!("{db:?} · SELECT that writes: {failed:?}");
    live.same(
        live.count("q").await,
        1,
        &format!("{db:?}: a SELECT emptied the table"),
    );
    live.check(failed.is_some(), "failed.is_some()");
    if db.connection_kind() != ConnectionKind::PostgresWire {
        return;
    }
    // A second connection is outside the read-only transaction.
    live.sql("CREATE EXTENSION dblink").await;
    for sql in [
        "SELECT dblink_connect('c', 'dbname=' || current_database())",
        "SELECT dblink_send_query('c', 'DELETE FROM q')",
        r#"SELECT U&"dblink\005fexec"('dbname=' || current_database(), 'DELETE FROM q')"#,
        "SELECT pg_catalog.lo_export(1, '/tmp/sqlly')",
    ] {
        let refused = services.queries.execute(&guarded, sql, 16).await;
        let refused = match refused {
            Err(error) => Some(error.to_string()),
            Ok(mut handle) => {
                let mut failed = None;
                while let Some(event) = handle.events.recv().await {
                    if let sqlly_services::QueryEvent::Error { message } = event {
                        failed = Some(message);
                    }
                }
                failed
            }
        };
        println!("{db:?} · {sql}: {refused:?}");
        live.check(
            refused.is_some_and(|m| m.contains("approved")),
            &format!("{sql} is refused by SQLLY"),
        );
    }
    live.same(live.count("q").await, 1, "dblink emptied the table");
}

async fn outcomes(db: DatabaseType, prefix: &str, admin: &str, name: &str, traps: &str) {
    let Some(mut live) = open(db, prefix, admin, name).await else {
        return;
    };
    match traps {
        "interrupted" => interrupted(&mut live).await,
        "select" => select_cannot_write(&live).await,
        _ => match db.connection_kind() {
            ConnectionKind::Tds => sql_server_traps(&mut live).await,
            ConnectionKind::PostgresWire => postgres_traps(&mut live).await,
            _ => mysql_family_traps(&mut live).await,
        },
    }
    let wrong = std::mem::take(&mut *live.wrong.lock().unwrap());
    close(live).await;
    assert!(wrong.is_empty(), "{wrong:#?}");
}

macro_rules! servers {
    ($($name:ident: $db:ident $prefix:literal $admin:literal $traps:literal;)*) => {$(
        #[tokio::test]
        #[ignore = "needs the disposable servers"]
        async fn $name() {
            let database = concat!("safe_data_changes_", stringify!($name));
            outcomes(DatabaseType::$db, $prefix, $admin, database, $traps).await;
        }
    )*};
}

servers! {
    mssql_interrupted: SqlServer "MSSQL" "master" "interrupted";
    mssql_traps: SqlServer "MSSQL" "master" "traps";
    pg_interrupted: Postgres "PG" "postgres" "interrupted";
    pg_traps: Postgres "PG" "postgres" "traps";
    pg_select: Postgres "PG" "postgres" "select";
    mysql_interrupted: MySql "MYSQL" "mysql" "interrupted";
    mysql_traps: MySql "MYSQL" "mysql" "traps";
    mysql_select: MySql "MYSQL" "mysql" "select";
    mariadb_interrupted: MariaDb "MARIADB" "mysql" "interrupted";
    mariadb_traps: MariaDb "MARIADB" "mysql" "traps";
    mariadb_select: MariaDb "MARIADB" "mysql" "select";
}
