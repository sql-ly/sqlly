//! Proof that a run's own transaction ended without a commit.
//!
//! SQL Server: a temporary table from before the transaction holds a 0, which
//! becomes 1 inside it. A rollback brings the 0 back; anything that commits, a
//! trigger included, leaves the 1. A table that is gone, because something
//! cleared it away or this is another session, says nothing. Making the table
//! first also keeps others from waiting for a run: one that is made inside a
//! transaction blocks every list of the tables in tempdb until it ends.
//! PostgreSQL keeps the end of each transaction itself.

use uuid::Uuid;

use super::session::{CURRENT_NUMBER, ChangeSession, begin_write_sql, is_closed, rollback_sql};
use sqlly_core::{CellValue, ConnectionKind, DatabaseType, StudioResult};

pub(super) struct Marker {
    /// The temporary table, or the number of the transaction.
    name: String,
    /// The session's number and the time it began, on SQL Server with the
    /// number of the table.
    session: String,
}

fn table_of(run: Uuid) -> String {
    format!("#sqlly_change_{}", run.simple())
}

impl Marker {
    /// Before the transaction of `run`. `None` where there is no marker to be
    /// had, or none is needed yet.
    pub async fn prepare(session: &mut dyn ChangeSession, run: Uuid) -> Option<Self> {
        // An error could end a transaction that a startup script left open.
        // It is not ours to touch; the run is refused for it.
        if session.database_type().connection_kind() != ConnectionKind::Tds
            || !is_closed(session).await
        {
            return None;
        }
        let name = table_of(run);
        let sql = format!("SELECT 0 AS kept INTO {name}");
        if let Err(error) = session.batch(&sql).await {
            tracing::debug!("a data change runs without a marker: {error}");
            return None;
        }
        let session = look(session, &name)
            .await?
            .strip_prefix("0 0 ")?
            .to_string();
        Some(Self { name, session })
    }

    /// Marks the transaction that was just begun, and looks whether it is
    /// marked. If the attempt fails, the transaction is a new one, unmarked.
    pub async fn place(
        prepared: Option<Self>,
        session: &mut dyn ChangeSession,
    ) -> StudioResult<Option<Self>> {
        let db = session.database_type();
        let Some(marker) = prepared else {
            return match db.connection_kind() {
                ConnectionKind::PostgresWire
                    if !matches!(db, DatabaseType::CockroachDb | DatabaseType::YugabyteDb) =>
                {
                    Self::take_number(session).await
                }
                _ => Ok(None),
            };
        };
        let sql = format!("UPDATE {} SET kept = 1", marker.name);
        if session.batch(&sql).await.is_ok()
            && look(session, &marker.name).await == Some(format!("1 1 {}", marker.session))
        {
            return Ok(Some(marker));
        }
        session.batch(rollback_sql(db)).await?;
        session.batch(begin_write_sql(db)).await?;
        Ok(None)
    }

    async fn take_number(session: &mut dyn ChangeSession) -> StudioResult<Option<Self>> {
        // An older server without `txid_status` answers with an error, which
        // would end the transaction.
        session.batch("SAVEPOINT sqlly_marker").await?;
        let rows = session.query(CURRENT_NUMBER, &[]).await.unwrap_or_default();
        if let Some(CellValue::String(number)) = rows.first().and_then(|row| row.first())
            && number.parse::<u64>().is_ok()
            && let Some(state) = look(session, number).await
            && let Some(own) = state.strip_prefix("1 1 ")
        {
            let marker = Self {
                name: number.clone(),
                session: own.to_string(),
            };
            session.batch("RELEASE SAVEPOINT sqlly_marker").await?;
            return Ok(Some(marker));
        }
        session.batch("ROLLBACK TO SAVEPOINT sqlly_marker").await?;
        Ok(None)
    }

    /// Takes the table of `run` away, for sessions that something between here
    /// and the server keeps. Only for a session without a transaction; that it
    /// fails changes nothing.
    pub async fn clear(session: &mut dyn ChangeSession, run: Uuid) {
        if session.database_type().connection_kind() != ConnectionKind::Tds {
            return;
        }
        let name = table_of(run);
        let sql = format!("IF OBJECT_ID(N'tempdb..{name}') IS NOT NULL DROP TABLE {name}");
        let wait = std::time::Duration::from_secs(5);
        if !matches!(
            tokio::time::timeout(wait, session.batch(&sql)).await,
            Ok(Ok(()))
        ) {
            tracing::debug!("the marker of a data change was not removed");
        }
    }

    /// Whether the transaction of the run was committed, by whatever did it.
    /// `None` unless `session` is still the run's and has no transaction left.
    pub async fn was_committed(&self, session: &mut dyn ChangeSession) -> Option<bool> {
        let state = look(session, &self.name).await?;
        match state.strip_suffix(self.session.as_str())? {
            "0 0 " => Some(false),
            "1 0 " => Some(true),
            _ => None,
        }
    }
}

/// 1 or 0 for marked or not, how many transactions are open, and which session
/// this is. `None` without a clear answer to this very question.
async fn look(session: &mut dyn ChangeSession, name: &str) -> Option<String> {
    let sql = match session.database_type().connection_kind() {
        ConnectionKind::Tds => format!(
            "SELECT CONCAT('{name} ', m.kept, ' ', @@TRANCOUNT, ' ', @@SPID, ' ', \
             CONVERT(varchar(33), s.login_time, 126), ' ', OBJECT_ID(N'tempdb..{name}')) \
             FROM {name} m WITH (READCOMMITTEDLOCK) LEFT JOIN sys.dm_exec_sessions s ON s.session_id = @@SPID"
        ),
        _ => format!(
            "SELECT concat('{name} ', CASE pg_catalog.txid_status({name}) WHEN 'aborted' THEN '0 0' \
             WHEN 'in progress' THEN '1 1' ELSE '1 0' END, ' ', pid, ' ', \
             extract(epoch FROM backend_start), ' -') \
             FROM pg_catalog.pg_stat_activity WHERE pid = pg_catalog.pg_backend_pid()"
        ),
    };
    let rows = session.query(&sql, &[]).await.ok()?;
    let [row] = rows.as_slice() else { return None };
    let Some(CellValue::String(answer)) = row.first() else {
        return None;
    };
    let state = answer.strip_prefix(name)?.strip_prefix(' ')?;
    // Without the time it began, another session could pass for this one.
    let known = state.split(' ').filter(|word| !word.is_empty()).count() == 5;
    known.then(|| state.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use sqlly_core::{SqlParam, StudioError};

    /// Answers each look with the next of `states`, and keeps the batches.
    struct Server {
        db: DatabaseType,
        states: Vec<Option<&'static str>>,
        rows: usize,
        /// Transactions open before the run.
        open: i64,
        /// The batch that fails.
        refuses: &'static str,
        batches: Vec<String>,
    }

    #[async_trait]
    impl ChangeSession for Server {
        fn database_type(&self) -> DatabaseType {
            self.db
        }
        async fn query(&mut self, sql: &str, _: &[SqlParam]) -> StudioResult<Vec<Vec<CellValue>>> {
            if sql.contains("SELECT CONVERT(bigint, @@TRANCOUNT)") {
                return Ok(vec![vec![CellValue::I64(self.open)]]);
            }
            if sql == CURRENT_NUMBER {
                return Ok(vec![vec![CellValue::String("4711".into())]]);
            }
            let start = sql.find("('").unwrap() + 2;
            let table = sql[start..].split(' ').next().unwrap();
            // More or fewer rows than one are no answer.
            if self.rows != 1 {
                let row = vec![CellValue::String(format!("{table} {}", NEW.unwrap()))];
                return Ok(vec![row; self.rows]);
            }
            match self.states.remove(0) {
                Some(state) => Ok(vec![vec![CellValue::String(format!("{table} {state}"))]]),
                None => Err(StudioError::Connection("gone".into())),
            }
        }
        async fn execute(&mut self, _: &str) -> StudioResult<u64> {
            unreachable!()
        }
        async fn batch(&mut self, sql: &str) -> StudioResult<()> {
            self.batches.push(sql.to_string());
            match !self.refuses.is_empty() && sql.contains(self.refuses) {
                true => Err(StudioError::QueryExecution("no".into())),
                false => Ok(()),
            }
        }
    }

    fn server(states: &[Option<&'static str>]) -> Server {
        Server {
            db: DatabaseType::SqlServer,
            states: states.to_vec(),
            rows: 1,
            open: 0,
            refuses: "",
            batches: Vec::new(),
        }
    }

    const NEW: Option<&str> = Some("0 0 57 2026-12-28T01:02:03.457 -9");
    const OWN: Option<&str> = Some("1 1 57 2026-12-28T01:02:03.457 -9");

    async fn marked(server: &mut Server) -> Option<Marker> {
        let prepared = Marker::prepare(server, Uuid::new_v4()).await;
        Marker::place(prepared, server).await.unwrap()
    }

    #[tokio::test]
    async fn only_the_same_session_and_table_prove_an_end() {
        for (state, proves) in [
            (NEW, Some(false)),
            (Some("1 0 57 2026-12-28T01:02:03.457 -9"), Some(true)),
            // Still open.
            (OWN, None),
            (Some("0 1 57 2026-12-28T01:02:03.457 -9"), None),
            // Another session, or another table with that name.
            (Some("0 0 58 2026-12-28T01:02:03.457 -9"), None),
            (Some("0 0 57 2026-12-28T01:02:09.120 -9"), None),
            (Some("0 0 57 2026-12-28T01:02:03.457 -8"), None),
            (Some("0 0 57  -9"), None),
            (Some(""), None),
            // The table is gone.
            (None, None),
            (Some("NULL 0 57 2026-12-28T01:02:03.457 -9"), None),
            (Some(" 0 57 2026-12-28T01:02:03.457 -9"), None),
        ] {
            for (db, before) in [
                (DatabaseType::SqlServer, vec![NEW, OWN]),
                (DatabaseType::Postgres, vec![OWN]),
            ] {
                let mut server = Server {
                    db,
                    ..server(&[before.clone(), vec![state]].concat())
                };
                let marker = marked(&mut server).await.expect("a marker");
                let found = marker.was_committed(&mut server).await;
                assert_eq!(found, proves, "{db:?} {state:?}");
                // Set once: again would hide that something committed.
                let sets = server.batches.iter().filter(|b| b.contains("SET kept"));
                assert_eq!(sets.count(), before.len() - 1);
            }
        }
    }

    #[tokio::test]
    async fn only_one_row_is_an_answer() {
        for rows in [0, 2] {
            let mut server = server(&[NEW, OWN]);
            let marker = marked(&mut server).await.expect("a marker");
            server.rows = rows;
            assert_eq!(marker.was_committed(&mut server).await, None, "{rows}");
        }
    }

    #[tokio::test]
    async fn a_marker_that_fails_leaves_a_new_transaction() {
        for (after, refuses) in [(NEW, ""), (None, ""), (OWN, "UPDATE")] {
            let mut server = Server {
                refuses,
                ..server(&[NEW, after])
            };
            assert!(marked(&mut server).await.is_none(), "{after:?}");
            let db = DatabaseType::SqlServer;
            let end = [rollback_sql(db), begin_write_sql(db)];
            assert_eq!(server.batches[2..], end, "{after:?}");
        }
    }

    #[tokio::test]
    async fn without_a_marker_nothing_else_is_touched() {
        let mut left_open = Server {
            open: 1,
            ..server(&[])
        };
        assert!(marked(&mut left_open).await.is_none() && left_open.batches.is_empty());
        for (state, refuses) in [(OWN, ""), (None, ""), (NEW, "INTO")] {
            let mut server = Server {
                refuses,
                ..server(&[state])
            };
            assert!(marked(&mut server).await.is_none(), "{state:?}");
            assert_eq!(server.batches.len(), 1, "{state:?}");
        }
        // PostgreSQL: only what was asked for the marker is taken back.
        let mut old = Server {
            db: DatabaseType::Postgres,
            ..server(&[None])
        };
        assert!(marked(&mut old).await.is_none());
        let undone = "ROLLBACK TO SAVEPOINT sqlly_marker";
        assert_eq!(old.batches, ["SAVEPOINT sqlly_marker", undone]);
        for db in [DatabaseType::CockroachDb, DatabaseType::MySql] {
            let mut other = Server { db, ..server(&[]) };
            assert!(marked(&mut other).await.is_none() && other.batches.is_empty());
        }
    }

    /// A real server refuses the marker: what comes after has to be a
    /// transaction of its own, with the settings of any other run.
    #[tokio::test]
    #[ignore = "needs the disposable SQL Server"]
    async fn mssql_a_refused_marker_leaves_a_good_transaction() {
        use super::super::session::{Connector, ProfileConnector};
        use sqlly_core::{ConnectionProfile, SecretProvider, SecretRef};

        struct Refusing(Box<dyn ChangeSession>);

        #[async_trait]
        impl ChangeSession for Refusing {
            fn database_type(&self) -> DatabaseType {
                self.0.database_type()
            }
            async fn query(
                &mut self,
                sql: &str,
                params: &[SqlParam],
            ) -> StudioResult<Vec<Vec<CellValue>>> {
                self.0.query(sql, params).await
            }
            async fn execute(&mut self, sql: &str) -> StudioResult<u64> {
                self.0.execute(sql).await
            }
            async fn batch(&mut self, sql: &str) -> StudioResult<()> {
                let sql = match sql.starts_with("UPDATE #sqlly_change_") {
                    true => sql.replace("= 1", "= 1 / 0"),
                    false => sql.to_string(),
                };
                self.0.batch(&sql).await
            }
        }

        if std::env::var("SQLLY_CHANGE_LIVE").as_deref() != Ok("1") {
            return;
        }
        let env = |name: &str| std::env::var(name).unwrap_or_else(|_| panic!("{name} is not set"));
        let mut profile = ConnectionProfile::sql_login(
            "live",
            env("NICHE_DB_HOST"),
            env("MSSQL_USER"),
            SecretRef {
                provider: SecretProvider::InMemory,
                key: env("NICHE_DB_PASSWORD"),
            },
        );
        profile.port = env("MSSQL_PORT").parse().unwrap();
        profile.database = Some("master".into());
        profile.trust_server_certificate = true;
        profile.encrypt = true;
        let real = ProfileConnector(profile).open().await.unwrap();
        let mut session = Refusing(real);
        let prepared = Marker::prepare(&mut session, Uuid::new_v4()).await;
        assert!(prepared.is_some());
        let begin = begin_write_sql(DatabaseType::SqlServer);
        session.batch(begin).await.unwrap();
        let marker = Marker::place(prepared, &mut session).await.unwrap();
        assert!(marker.is_none());
        let state = "SELECT CONCAT(@@TRANCOUNT, ' ', XACT_STATE(), ' ', @@OPTIONS & 16384, ' ', \
                     (SELECT transaction_isolation_level FROM sys.dm_exec_sessions WHERE session_id = @@SPID))";
        let rows = session.query(state, &[]).await.unwrap();
        session
            .batch(rollback_sql(DatabaseType::SqlServer))
            .await
            .unwrap();
        assert_eq!(rows[0][0], CellValue::String("1 1 16384 4".into()));
    }
}
