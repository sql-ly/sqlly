//! Change requests against real servers. Ignored by default and does nothing
//! without `SQLLY_CHANGE_LIVE=1`; it only ever uses a database it creates,
//! named `safe_data_changes_live`, on the server the variables point at.
//!
//! `NICHE_DB_HOST`, `NICHE_DB_PASSWORD` and `{MSSQL,PG,MYSQL,MARIADB}_{PORT,USER}`
//! name the disposable servers.
#![cfg(not(target_arch = "wasm32"))]

#[path = "data_change_live/hidden_columns.rs"]
mod hidden_columns;
#[path = "data_change_live/kept_back.rs"]
mod kept_back;
#[path = "data_change_live/masked.rs"]
mod masked;
#[path = "data_change_live/outcomes.rs"]
mod outcomes;

use sqlly_core::{ConnectionKind, ConnectionProfile, DatabaseType, SecretProvider, SecretRef};
use sqlly_services::data_change::session::{ChangeSession, Connector, ProfileConnector};
use sqlly_services::data_change::*;

const DATABASE: &str = "safe_data_changes_live";

fn profile(db: DatabaseType, prefix: &str, database: &str) -> Option<ConnectionProfile> {
    if std::env::var("SQLLY_CHANGE_LIVE").as_deref() != Ok("1") {
        return None;
    }
    let env = |name: String| std::env::var(&name).unwrap_or_else(|_| panic!("{name} is not set"));
    let mut profile = ConnectionProfile::sql_login(
        "live",
        env("NICHE_DB_HOST".into()),
        env(format!("{prefix}_USER")),
        SecretRef {
            provider: SecretProvider::InMemory,
            key: env("NICHE_DB_PASSWORD".into()),
        },
    );
    profile.port = env(format!("{prefix}_PORT")).parse().unwrap();
    profile.database = Some(database.into());
    profile.database_type = db;
    profile.trust_server_certificate = true;
    // Only the SQL Server container speaks TLS.
    profile.encrypt = db == DatabaseType::SqlServer;
    Some(profile)
}

struct Live {
    profile: ConnectionProfile,
    store: ChangeStore,
    people: People,
    ada: Identity,
    grace: Identity,
    /// The same server, on its administrative database.
    server: ConnectionProfile,
    wrong: std::sync::Mutex<Vec<String>>,
    _dir: tempfile::TempDir,
}

impl Live {
    async fn sql(&self, sql: &str) {
        let mut session = self.session().await;
        for part in sql.split(";;").filter(|p| !p.trim().is_empty()) {
            session
                .batch(part.trim())
                .await
                .unwrap_or_else(|e| panic!("{part}: {e}"));
        }
    }

    async fn session(&self) -> Box<dyn ChangeSession> {
        ProfileConnector(self.profile.clone()).open().await.unwrap()
    }

    async fn preview(&self, sql: &str) -> ChangeResult<Preview> {
        preview(&self.profile, sql, &PreviewOptions::default()).await
    }

    /// Covers every captured value of every row.
    async fn digest(&self, table: &str) -> String {
        let all = self
            .preview(&format!("DELETE FROM {table} WHERE id > 0"))
            .await;
        all.unwrap().effect.before_digest
    }

    fn request(&self, found: &Preview, second_person: bool) -> ChangeRequest {
        ChangeRequest::create(
            RequestDraft {
                reason: "live check".into(),
                ticket: None,
                second_person,
                valid_hours: 1,
                target: found.target.clone(),
                change: found.change.clone(),
                effect: found.effect.clone(),
            },
            &self.ada,
        )
        .unwrap()
    }

    async fn run(&self, request: &ChangeRequest) -> ChangeResult<RunReport> {
        let context = RunContext {
            store: &self.store,
            people: &self.people,
            me: Some(&self.ada),
            require_second_person: false,
            ran_by: "Ada".into(),
            undo_copy: UndoCopy::Encrypted,
            restore_from: None,
            masks: Default::default(),
            cancel: Default::default(),
        };
        run(&self.profile, request, context).await
    }

    async fn refused(&self, request: &ChangeRequest) -> String {
        let error = match self.run(request).await {
            Err(error) => error,
            Ok(RunReport {
                outcome: RunOutcome::RolledBack(error),
                ..
            }) => error,
            Ok(other) => panic!("expected a refusal, got {other:?}"),
        };
        let key = error.key().unwrap_or_default();
        key.rsplit('.').next().unwrap().to_string()
    }

    async fn undo(&self, run: uuid::Uuid) {
        let images = self.store.images(run).unwrap();
        let found = undo_preview(&self.profile, &images, &PreviewOptions::default())
            .await
            .unwrap();
        let mut request = self.request(&found, true);
        request.decide(&self.grace, true, "undo it").unwrap();
        let report = self.run(&request).await.unwrap();
        assert_eq!(report.outcome, RunOutcome::Committed);
    }
}

fn schema(db: DatabaseType) -> &'static str {
    match db.connection_kind() {
        ConnectionKind::Tds => {
            "CREATE TABLE [Odd Orders] (id int IDENTITY PRIMARY KEY, code varchar(20) NOT NULL, title nvarchar(50), \
             pad char(6), big bigint, dec38 decimal(38,10), cash money, flt float, rl real, ok bit, d date, dt datetime, \
             dt2 datetime2(7), sdt smalldatetime, dto datetimeoffset(7), tm time(7), bin varbinary(max), uid uniqueidentifier, \
             x xml, doc text, ndoc ntext, twice AS (big * 2), rv rowversion, status varchar(10) NOT NULL);; \
             INSERT INTO [Odd Orders] (code, title, pad, big, dec38, cash, flt, rl, ok, d, dt, dt2, sdt, dto, tm, bin, uid, x, doc, ndoc, status) VALUES \
             ('it''s', N'日本 ''q''', 'ab', 9223372036854775807, 1234567890123456789012345678.0123456789, 1.2345, 0.1, 0.1, 1, '2026-02-28', \
             '2026-01-02T03:04:05.997', '2026-01-02T03:04:05.1234567', '2026-01-02T03:04:00', '2026-01-02T03:04:05.1234567+05:30', \
             '23:59:59.9999999', 0x00FF10, NEWID(), N'<a b=\"1\">x</a>', 'old text', N'ünï', 'open'), \
             ('b', NULL, NULL, NULL, NULL, NULL, 1e300, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, 'open'), \
             ('c', N'', '', 0, 0, -922337203685477.5808, -0.0, 3.4e38, 0, '0001-01-01', '1753-01-01', '9999-12-31T23:59:59.9999999', \
             '1900-01-01', '0001-01-01T00:00:00+00:00', '00:00', 0x, NEWID(), N'', '', N'', 'paid');; \
             CREATE TABLE order_lines (id int PRIMARY KEY, order_id int REFERENCES [Odd Orders](id) ON DELETE CASCADE);; \
             INSERT INTO order_lines VALUES (1, 1), (2, 1), (3, 2);;"
        }
        ConnectionKind::PostgresWire => {
            "CREATE TYPE mood AS ENUM ('sad', 'it''s ok');; \
             CREATE TABLE \"Odd Orders\" (id int GENERATED ALWAYS AS IDENTITY PRIMARY KEY, code varchar(20) NOT NULL, title text, \
             pad char(6), big bigint, dec38 numeric, flt float8, rl real, ok bool, d date, dt timestamp, dto timestamptz, tm time, \
             ttz timetz, iv interval, bin bytea, uid uuid, js json, jb jsonb, arr text[], m mood, ip inet, \
             twice bigint GENERATED ALWAYS AS (big / 2) STORED, status varchar(10) NOT NULL);; \
             INSERT INTO \"Odd Orders\" (code, title, pad, big, dec38, flt, rl, ok, d, dt, dto, tm, ttz, iv, bin, uid, js, jb, arr, m, ip, status) VALUES \
             ('it''s', '日本 \\ ''q''', 'ab', 9223372036854775807, 1234567890123456789012345678.0123456789, 0.1, 0.1, true, '2026-02-28', \
             '2026-01-02 03:04:05.123456', '2026-10-25 01:30:00.5+02', '23:59:59.999999', '10:00+05:30', '1 year 2 days 03:04:05.6', '\\x00ff10', \
             gen_random_uuid(), '{\"b\" : 1,  \"a\":2}', '{\"b\":1}', ARRAY['x,y', NULL, 'q\"z'], 'it''s ok', '10.0.0.1/8', 'open'), \
             ('b', NULL, NULL, NULL, 'NaN', 'Infinity', 'NaN', NULL, 'infinity', '-infinity', 'infinity', NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, 'open'), \
             ('c', '', '', 0, 0, 1e300, 3.4e38, false, '0044-03-15 BC', '0044-03-15 01:02:03 BC', '0044-03-15 01:02:03+00 BC', '00:00', '00:00-12', '0', '', NULL, '1', '1', '{}', 'sad', '::1', 'paid');; \
             CREATE TABLE order_lines (id int PRIMARY KEY, order_id int REFERENCES \"Odd Orders\"(id) ON DELETE CASCADE);; \
             INSERT INTO order_lines VALUES (1, 1), (2, 1), (3, 2);;"
        }
        _ => {
            "CREATE TABLE `Odd Orders` (id int AUTO_INCREMENT PRIMARY KEY, code varchar(20) NOT NULL, title text CHARACTER SET utf8mb4, \
             pad char(6), big bigint unsigned, dec38 decimal(38,10), flt double, rl float, ok tinyint(1), bits bit(9), d date, dt datetime(6), \
             ts timestamp(6) NULL, tm time(6), yr year, bin blob, fix binary(4), pick enum('a','it''s'), many set('x','y'), js json, \
             twice bigint AS (ok * 2) STORED, status varchar(10) CHARACTER SET latin1 NOT NULL) ENGINE=InnoDB;; \
             INSERT INTO `Odd Orders` (code, title, pad, big, dec38, flt, rl, ok, bits, d, dt, ts, tm, yr, bin, fix, pick, many, js, status) VALUES \
             ('it''s', '日本 ''q''', 'ab', 18446744073709551615, 1234567890123456789012345678.0123456789, 0.1, 0.1, 1, b'100000001', '2026-02-28', \
             '2026-01-02 03:04:05.123456', '2026-01-02 03:04:05.123456', '-838:59:59', 2026, X'00FF10', X'01', 'it''s', 'x,y', '{\"b\": 1}', 'open'), \
             ('b', NULL, NULL, NULL, NULL, 1e300, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, 'open'), \
             ('c', '', '', 0, 0, -0.5, 3.4e38, 0, 0, '1000-01-01', '9999-12-31 23:59:59.999999', NULL, '00:00', 1901, '', X'00000000', 'a', '', '[]', 'paid');; \
             CREATE TABLE order_lines (id int PRIMARY KEY, order_id int, FOREIGN KEY (order_id) REFERENCES `Odd Orders`(id) ON DELETE CASCADE) ENGINE=InnoDB;; \
             INSERT INTO order_lines VALUES (1, 1), (2, 1), (3, 2);;"
        }
    }
}

/// An empty database of its own, dropped again by [`close`].
async fn open(db: DatabaseType, prefix: &str, admin: &str, database: &str) -> Option<Live> {
    assert!(database.starts_with("safe_data_changes_"));
    let server = profile(db, prefix, admin)?;
    let dir = tempfile::tempdir().unwrap();
    let grace = Identity::load_or_create(&MemorySecrets::default(), "Grace").unwrap();
    let mut people = People::default();
    people.add("Grace", &grace.public_key()).unwrap();
    let mut session = ProfileConnector(server.clone()).open().await.unwrap();
    for sql in ["DROP DATABASE IF EXISTS", "CREATE DATABASE"] {
        session.batch(&format!("{sql} {database}")).await.unwrap();
    }
    Some(Live {
        profile: profile(db, prefix, database).unwrap(),
        store: ChangeStore::new(dir.path().into(), Box::<MemorySecrets>::default()),
        people,
        ada: Identity::load_or_create(&MemorySecrets::default(), "Ada").unwrap(),
        grace,
        server,
        wrong: Default::default(),
        _dir: dir,
    })
}

async fn close(live: Live) {
    let database = live.profile.database.clone().unwrap();
    let mut session = ProfileConnector(live.server.clone()).open().await.unwrap();
    session
        .batch(&match live.server.database_type.connection_kind() {
            ConnectionKind::Tds => format!(
                "ALTER DATABASE {database} SET SINGLE_USER WITH ROLLBACK IMMEDIATE; DROP DATABASE {database}"
            ),
            ConnectionKind::PostgresWire => format!("DROP DATABASE {database} WITH (FORCE)"),
            _ => format!("DROP DATABASE {database}"),
        })
        .await
        .unwrap();
}

async fn whole_flow(db: DatabaseType, prefix: &str, admin: &str) {
    let Some(mut live) = open(db, prefix, admin, DATABASE).await else {
        return;
    };
    live.sql(schema(db)).await;

    let q = |name: &str| db.quote_identifier(name);
    let table = q("Odd Orders");
    let original = live.digest(&table).await;

    // Approved by someone else, run, undone: twice the same digest.
    let update = format!(
        "UPDATE {table} SET title = 'new ''title''', {} = NULL, status = 'void' WHERE status = 'open'",
        q("dec38")
    );
    let found = live.preview(&update).await.unwrap();
    assert_eq!(found.effect.row_count, 2);
    let mut request = live.request(&found, true);
    assert_eq!(live.refused(&request).await, "not_approved");
    request.decide(&live.grace, true, "ok").unwrap();
    let edited = request.to_json().unwrap().replace("'void'", "'paid'");
    assert!(
        ChangeRequest::parse(&edited).is_err(),
        "a tampered file is refused"
    );
    let report = live.run(&request).await.unwrap();
    assert_eq!(report.outcome, RunOutcome::Committed);
    assert_ne!(live.digest(&table).await, original);
    assert_eq!(live.refused(&request).await, "already_run");
    live.undo(report.run).await;
    assert_eq!(live.digest(&table).await, original, "update undone exactly");

    // Every type survives a delete and its undo; the cascade is announced.
    let found = live
        .preview(&format!("DELETE FROM {table} WHERE id > 0"))
        .await
        .unwrap();
    assert!(
        found
            .effect
            .warnings
            .iter()
            .any(|w| matches!(w, Warning::Cascade { rows: Some(3), .. })),
        "{:?}",
        found.effect.warnings
    );
    let mut request = live.request(&found, true);
    request.decide(&live.grace, true, "").unwrap();
    let report = live.run(&request).await.unwrap();
    assert_eq!(report.outcome, RunOutcome::Committed);
    live.undo(report.run).await;
    assert_eq!(live.digest(&table).await, original, "delete undone exactly");

    // One more matching row than was approved.
    let request = live.request(&live.preview(&update).await.unwrap(), false);
    live.sql(&format!(
        "INSERT INTO {table} (code, status) VALUES ('late', 'open')"
    ))
    .await;
    let before = live.digest(&table).await;
    assert_eq!(live.refused(&request).await, "rows_now");
    assert_eq!(live.digest(&table).await, before);

    // Somebody else holds one of the rows.
    let request = live.request(&live.preview(&update).await.unwrap(), false);
    let mut other = live.session().await;
    other
        .batch(match db.connection_kind() {
            ConnectionKind::Tds => "BEGIN TRANSACTION",
            _ => "START TRANSACTION",
        })
        .await
        .unwrap();
    other
        .execute(&format!("UPDATE {table} SET code = 'held' WHERE id = 1"))
        .await
        .unwrap();
    assert_eq!(live.refused(&request).await, "database");
    other.batch("ROLLBACK").await.unwrap();
    assert_eq!(live.digest(&table).await, before);

    // A trigger that fights the approved value.
    live.sql(trigger(db)).await;
    let request = live.request(&live.preview(&update).await.unwrap(), false);
    assert!(matches!(
        request.body.effect.warnings[0],
        Warning::Trigger { .. }
    ));
    assert_eq!(live.refused(&request).await, "stored_differently");
    assert_eq!(live.digest(&table).await, before);

    drop(other);
    hostile(&mut live).await;
    close(live).await;
}

/// Server features that could make a preview, a commit or an undo lie.
async fn hostile(live: &mut Live) {
    let db = live.profile.database_type;
    let refused = |result: ChangeResult<Preview>| {
        let error = result.map(|p| p.effect).unwrap_err();
        let key = error.key().unwrap_or_default().to_string();
        key.rsplit('.').next().unwrap().to_string()
    };
    live.sql("CREATE TABLE notes (id int PRIMARY KEY, body varchar(50));; INSERT INTO notes VALUES (1, 'a'), (2, 'b')")
        .await;
    match db.connection_kind() {
        ConnectionKind::Tds => {
            // A second transaction level would make COMMIT keep nothing.
            live.profile.startup_sql = Some("SET IMPLICIT_TRANSACTIONS ON".into());
            let found = live
                .preview("UPDATE notes SET body = 'kept' WHERE id = 1")
                .await;
            let report = live
                .run(&live.request(&found.unwrap(), false))
                .await
                .unwrap();
            assert_eq!(report.outcome, RunOutcome::Committed);
            live.profile.startup_sql = None;
            let left = live.preview("DELETE FROM notes WHERE body = 'kept'").await;
            assert_eq!(left.unwrap().effect.row_count, 1, "really committed");

            // A login that sees masks may not record them as values.
            live.sql(
                "CREATE TABLE people (id int PRIMARY KEY, email varchar(50) MASKED WITH (FUNCTION = 'email()'));; \
                 INSERT INTO people VALUES (1, 'someone@example.com');; \
                 CREATE USER desk WITHOUT LOGIN;; GRANT SELECT, UPDATE, DELETE ON SCHEMA::dbo TO desk",
            )
            .await;
            live.profile.startup_sql = Some("EXECUTE AS USER = 'desk'".into());
            let found = live.preview("DELETE FROM people WHERE id = 1").await;
            assert_eq!(refused(found), "masked_by_server");
            live.profile.startup_sql = None;
            assert!(
                live.preview("DELETE FROM people WHERE id = 1")
                    .await
                    .is_ok()
            );

            for (body, why) in [
                ("AFTER DELETE AS COMMIT", "statement_part"),
                (
                    "WITH ENCRYPTION AFTER DELETE AS SET NOCOUNT ON",
                    "trigger_unreadable",
                ),
            ] {
                live.sql(&format!("CREATE TRIGGER keep ON notes {body}"))
                    .await;
                let found = live.preview("DELETE FROM notes WHERE id = 2").await;
                assert_eq!(refused(found), why, "{body}");
                live.sql("DROP TRIGGER keep").await;
            }

            // Committing behind a procedure cannot be seen in advance. The
            // report must not claim that nothing was kept.
            live.sql(
                "CREATE PROCEDURE save_now AS COMMIT;; \
                 CREATE TRIGGER keep ON notes AFTER DELETE AS EXEC save_now",
            )
            .await;
            let found = live
                .preview("DELETE FROM notes WHERE id = 2")
                .await
                .unwrap();
            let report = live.run(&live.request(&found, false)).await.unwrap();
            let left = live
                .session()
                .await
                .query("SELECT COUNT(*) FROM notes WHERE id = 2", &[])
                .await;
            let gone = format!("{:?}", left.unwrap()).contains("(0)");
            assert!(gone, "this trigger keeps the delete");
            assert_eq!(report.outcome, RunOutcome::Committed);
            live.sql("DROP TRIGGER keep").await;

            // A trigger that refuses the change by rolling back.
            live.sql("CREATE TRIGGER guard ON notes AFTER DELETE AS BEGIN ROLLBACK; THROW 50001, 'no', 1; END")
                .await;
            let found = live
                .preview("DELETE FROM notes WHERE id = 1")
                .await
                .unwrap();
            let report = live.run(&live.request(&found, false)).await.unwrap();
            assert!(
                matches!(report.outcome, RunOutcome::RolledBack(_)),
                "{report:?}"
            );

            // A login that may not read the trigger cannot rule a commit out.
            live.profile.startup_sql = Some("EXECUTE AS USER = 'desk'".into());
            let found = live.preview("DELETE FROM notes WHERE id = 1").await;
            assert_eq!(refused(found), "trigger_unreadable");
        }
        ConnectionKind::PostgresWire => {
            live.sql(
                "CREATE FUNCTION touch(n int) RETURNS int LANGUAGE sql AS 'SELECT n';; \
                 CREATE FUNCTION plain(n int) RETURNS int LANGUAGE sql IMMUTABLE AS 'SELECT n'",
            )
            .await;
            for sql in [
                "DELETE FROM notes WHERE touch(id) = 1",
                r#"DELETE FROM notes WHERE public."touch"(id) = 1"#,
            ] {
                assert_eq!(refused(live.preview(sql).await), "statement_part", "{sql}");
            }
            let found = live.preview("DELETE FROM notes WHERE plain(id) = 1").await;
            assert_eq!(found.unwrap().effect.row_count, 1);
            live.sql(
                "CREATE TABLE sales (id int PRIMARY KEY, n int) PARTITION BY RANGE (id);; \
                 CREATE TABLE sales_1 PARTITION OF sales FOR VALUES FROM (0) TO (10);; \
                 INSERT INTO sales VALUES (1, 1);; \
                 CREATE FUNCTION nothing() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RETURN NEW; END';; \
                 CREATE TRIGGER deep BEFORE UPDATE ON sales_1 FOR EACH ROW EXECUTE FUNCTION nothing()",
            )
            .await;
            let found = live.preview("UPDATE sales SET n = 2 WHERE id = 1").await;
            assert_eq!(
                found.unwrap().effect.warnings,
                [Warning::Trigger {
                    name: "deep".into()
                }]
            );
            let found = live
                .preview("UPDATE notes SET body = gen_random_uuid()::text WHERE id = 1")
                .await;
            let report = live
                .run(&live.request(&found.unwrap(), false))
                .await
                .unwrap();
            assert_eq!(report.outcome, RunOutcome::Committed);
        }
        _ => {
            live.sql("CREATE TABLE odd (id int PRIMARY KEY, rl float, js json) ENGINE=InnoDB;; INSERT INTO odd VALUES (1, 2, '[]')")
                .await;
            let found = live
                .preview("UPDATE odd SET rl = 1.1, js = '{\"b\":1,  \"a\":2}' WHERE id = 1")
                .await;
            let report = live
                .run(&live.request(&found.unwrap(), false))
                .await
                .unwrap();
            assert_eq!(report.outcome, RunOutcome::Committed);
            // MySQL says nothing about triggers this login may not see.
            live.sql("CREATE TRIGGER quiet BEFORE UPDATE ON odd FOR EACH ROW SET NEW.js = NEW.js")
                .await;
            let database = live.profile.database.clone().unwrap();
            let user = format!("sdc_{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
            let secret = uuid::Uuid::new_v4().to_string();
            live.sql(&format!(
                "CREATE USER '{user}'@'%' IDENTIFIED BY '{secret}';; \
                 GRANT SELECT, UPDATE, DELETE ON `{database}`.* TO '{user}'@'%'"
            ))
            .await;
            let mut desk = live.profile.clone();
            desk.authentication = ConnectionProfile::sql_login(
                "desk",
                "",
                user.clone(),
                SecretRef {
                    provider: SecretProvider::InMemory,
                    key: secret,
                },
            )
            .authentication;
            let sql = "UPDATE odd SET rl = 3 WHERE id = 1";
            let found = preview(&desk, sql, &PreviewOptions::default()).await;
            live.sql(&format!("DROP USER '{user}'@'%'")).await;
            let named = Warning::Trigger {
                name: "quiet".into(),
            };
            // The latest MariaDB lists the trigger all the same; the missing
            // right is still told, because older ones don't.
            let mut told = found.unwrap().effect.warnings;
            if db == DatabaseType::MariaDb {
                told.retain(|w| *w != named);
            }
            assert_eq!(told, [Warning::HiddenTriggers]);
            assert_eq!(live.preview(sql).await.unwrap().effect.warnings, [named]);
            live.sql(
                "CREATE TABLE seen (id int PRIMARY KEY, body varchar(50), at timestamp NULL, \
                 edited timestamp NOT NULL DEFAULT CURRENT_TIMESTAMP ON UPDATE CURRENT_TIMESTAMP) ENGINE=InnoDB",
            )
            .await;
            // 01:30 happens twice in New York on this day; this is the second.
            live.profile.startup_sql = Some("SET time_zone = '+00:00'".into());
            live.sql(
                "INSERT INTO seen (id, body, at) VALUES (1, 'a', '2026-07-01 12:00:00'), (2, 'b', '2026-11-01 06:30:00')",
            )
            .await;
            live.profile.startup_sql = Some("SET time_zone = 'America/New_York'".into());
            let found = live
                .preview("UPDATE seen SET body = 'c' WHERE id = 1")
                .await
                .unwrap();
            assert_eq!(
                found.effect.warnings,
                [Warning::Automatic {
                    column: "edited".into()
                }]
            );
            for (id, exact) in [(1, true), (2, false)] {
                let found = live
                    .preview(&format!("DELETE FROM seen WHERE id = {id}"))
                    .await
                    .unwrap();
                let at = found.effect.columns.iter().position(|c| c == "at").unwrap();
                let shown = found.effect.rows[0].before.as_ref().unwrap()[at].clone();
                let utc = ["2026-07-01 12:00:00", "2026-11-01 06:30:00"][id - 1];
                assert_eq!(shown.as_deref(), Some(utc));
                let run = live.run(&live.request(&found, false)).await.unwrap().run;
                let images = live.store.images(run).unwrap();
                let undo = undo_preview(&live.profile, &images, &PreviewOptions::default())
                    .await
                    .unwrap();
                let report = live.run(&live.request(&undo, false)).await.unwrap();
                // The other 01:30 would be a different moment, so it is refused.
                assert_eq!(report.outcome == RunOutcome::Committed, exact, "{report:?}");
            }
        }
    }
    live.profile.startup_sql = None;
}

fn trigger(db: DatabaseType) -> &'static str {
    match db.connection_kind() {
        ConnectionKind::Tds => {
            "CREATE TRIGGER fight ON [Odd Orders] AFTER UPDATE AS \
             IF TRIGGER_NESTLEVEL() = 1 UPDATE o SET status = 'other' FROM [Odd Orders] o JOIN inserted i ON i.id = o.id"
        }
        ConnectionKind::PostgresWire => {
            "CREATE FUNCTION fight() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN NEW.status := 'other'; RETURN NEW; END $$;; \
             CREATE TRIGGER fight BEFORE UPDATE ON \"Odd Orders\" FOR EACH ROW EXECUTE FUNCTION fight()"
        }
        _ => {
            "CREATE TRIGGER fight BEFORE UPDATE ON `Odd Orders` FOR EACH ROW SET NEW.status = 'other'"
        }
    }
}

#[tokio::test]
#[ignore = "needs a disposable SQL Server"]
async fn sql_server() {
    whole_flow(DatabaseType::SqlServer, "MSSQL", "master").await;
}

#[tokio::test]
#[ignore = "needs a disposable PostgreSQL"]
async fn postgres() {
    whole_flow(DatabaseType::Postgres, "PG", "postgres").await;
}

#[tokio::test]
#[ignore = "needs a disposable MySQL"]
async fn mysql() {
    whole_flow(DatabaseType::MySql, "MYSQL", "mysql").await;
}

#[tokio::test]
#[ignore = "needs a disposable MariaDB"]
async fn mariadb() {
    whole_flow(DatabaseType::MariaDb, "MARIADB", "mysql").await;
}
