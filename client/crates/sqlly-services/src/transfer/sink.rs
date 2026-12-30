//! Native driver sink for parameterized transfer writes.

use async_trait::async_trait;
use sqlly_core::{CellValue, ConnectionProfile, DatabaseType, SqlParam, StudioError, StudioResult};

pub use super::plan::InsertTarget;

#[derive(Debug, Default)]
pub struct Inserted {
    /// Columns whose times were rounded to microseconds.
    pub rounded: Vec<String>,
}

/// Why a batch was not inserted.
#[derive(Debug)]
pub enum InsertError {
    /// The column would hold something else than the source.
    WouldChange {
        column: String,
        value: String,
        data_type: String,
    },
    /// The server refused the value of this column.
    Column {
        column: String,
        error: StudioError,
    },
    Failed(StudioError),
}

/// Parameterized write surface for data transfer. Plans 154 and 159 reuse this trait.
#[async_trait]
pub trait TransferSink: Send {
    fn database_type(&self) -> DatabaseType;
    async fn execute(&mut self, sql: &str, params: &[SqlParam]) -> StudioResult<u64>;
    /// Insert rows. An engine that has to know the target's column types looks
    /// them up here.
    async fn insert(
        &mut self,
        sql: &str,
        params: &[SqlParam],
        _target: &InsertTarget,
    ) -> Result<Inserted, InsertError> {
        self.execute(sql, params)
            .await
            .map_err(InsertError::Failed)?;
        Ok(Inserted::default())
    }
    /// Read rows in the target session.
    async fn query(&mut self, sql: &str) -> StudioResult<Vec<Vec<CellValue>>>;
    async fn begin(&mut self) -> StudioResult<()>;
    async fn commit(&mut self) -> StudioResult<()>;
    async fn rollback(&mut self) -> StudioResult<()>;
}

pub enum NativeSink {
    Tds(Box<sqlly_engines::tds::TdsClient>, DatabaseType),
    Pg(sqlly_engines::pg::PgClient, DatabaseType),
    MySql(sqlly_engines::mysql::MySqlClient, DatabaseType),
    Sqlite(sqlly_engines::sqlite::SqliteClient, DatabaseType),
    /// libSQL / Turso over Hrana: the SQLite sink's DDL and batched
    /// multi-row `INSERT … VALUES (?, …)` statements, each sent as one
    /// request with typed arguments on a server-side stream that
    /// [`LibSqlSink::begin`] opens with `BEGIN` and `commit`/`rollback`
    /// close, so a table's whole transfer is one server transaction.
    LibSql(LibSqlSink, DatabaseType),
    /// In-process DuckDB: batched multi-row `INSERT … VALUES (?, …)` inside
    /// one transaction per table, the same shape as the SQLite sink.
    DuckDb(sqlly_engines::duckdb::DuckDbClient, DatabaseType),
    /// ClickHouse over HTTP: parameters are bound as literals into each
    /// multi-row `INSERT … VALUES`; there are no transactions, so
    /// begin/commit/rollback are no-ops and each statement stands alone.
    ClickHouse(
        Box<sqlly_engines::clickhouse::ClickHouseClient>,
        DatabaseType,
    ),
    /// A session opened with autocommit off, so `COMMIT` / `ROLLBACK` below
    /// mean something; Oracle starts a transaction implicitly on the first
    /// statement, which is why [`TransferSink::begin`] has nothing to send.
    Oracle(sqlly_engines::oracle::OracleClient, DatabaseType),
}

/// Session formats so ISO-8601 text from any source engine (`2024-01-02`,
/// `2024-01-02 03:04:05`, `…05.123`) converts implicitly into `DATE` and
/// `TIMESTAMP` columns; Oracle allows trailing format elements to be absent
/// from the input.
const ORACLE_SESSION_FORMATS: &str = "ALTER SESSION SET \
NLS_DATE_FORMAT = 'YYYY-MM-DD HH24:MI:SS' \
NLS_TIMESTAMP_FORMAT = 'YYYY-MM-DD HH24:MI:SS.FF' \
NLS_TIMESTAMP_TZ_FORMAT = 'YYYY-MM-DD HH24:MI:SS.FF TZH:TZM'";

/// The libSQL client plus the stream carrying the current transaction.
pub struct LibSqlSink {
    client: sqlly_engines::libsql::LibSqlClient,
    stream: Option<sqlly_engines::libsql::LibSqlStream>,
}

impl LibSqlSink {
    pub fn new(client: sqlly_engines::libsql::LibSqlClient) -> Self {
        Self {
            client,
            stream: None,
        }
    }

    async fn execute(&mut self, sql: &str, params: &[SqlParam]) -> StudioResult<u64> {
        match self.stream.as_mut() {
            Some(stream) => Ok(stream.execute(sql, params).await?.affected_rows),
            None => {
                sqlly_engines::libsql::execute_params_on_client(&self.client, sql, params).await
            }
        }
    }

    async fn begin(&mut self) -> StudioResult<()> {
        if self.stream.is_some() {
            return Err(StudioError::QueryExecution(
                "a libSQL transfer transaction is already open".into(),
            ));
        }
        let mut stream = sqlly_engines::libsql::LibSqlStream::open(self.client.clone());
        stream.execute("BEGIN IMMEDIATE", &[]).await?;
        self.stream = Some(stream);
        Ok(())
    }

    async fn finish(&mut self, verb: &str) -> StudioResult<()> {
        let Some(mut stream) = self.stream.take() else {
            // Nothing open (the transaction failed to begin): nothing to end.
            return Ok(());
        };
        stream.execute_closing(verb, &[]).await.map(|_| ())
    }
}

pub async fn open_sink(profile: &ConnectionProfile) -> StudioResult<NativeSink> {
    crate::approved_changes::ensure_direct_writes(profile)?;
    use sqlly_core::ConnectionKind;
    let db = profile.database_type;
    match profile.database_type.connection_kind() {
        ConnectionKind::Tds => Ok(NativeSink::Tds(
            Box::new(crate::own_tds::open(profile).await?),
            db,
        )),
        ConnectionKind::PostgresWire => Ok(NativeSink::Pg(
            sqlly_engines::pg::open_client(profile).await?,
            db,
        )),
        ConnectionKind::MySqlWire => Ok(NativeSink::MySql(
            sqlly_engines::mysql::open_client_found_rows(profile).await?,
            db,
        )),
        ConnectionKind::SqliteFile => Ok(NativeSink::Sqlite(
            sqlly_engines::sqlite::open_client(profile).await?,
            db,
        )),
        ConnectionKind::HranaHttp => Ok(NativeSink::LibSql(
            LibSqlSink::new(sqlly_engines::libsql::open_client(profile).await?),
            db,
        )),
        ConnectionKind::DuckDbFile => Ok(NativeSink::DuckDb(
            sqlly_engines::duckdb::open_client(profile).await?,
            db,
        )),
        ConnectionKind::ClickHouseHttp => Ok(NativeSink::ClickHouse(
            Box::new(sqlly_engines::clickhouse::open_client(profile).await?),
            db,
        )),
        ConnectionKind::OracleNet => {
            let client = sqlly_engines::oracle::open_client_manual_commit(profile).await?;
            sqlly_engines::oracle::execute_batch_on_client(&client, ORACLE_SESSION_FORMATS).await?;
            Ok(NativeSink::Oracle(client, db))
        }
        kind => Err(StudioError::CapabilityNotSupported(format!(
            "data transfer is not supported for {} ({kind:?} connections)",
            profile.database_type.display_name()
        ))),
    }
}

/// SQLite and DuckDB end a transaction themselves after some errors, such as a
/// full disk, and then have nothing to roll back.
fn unless_over(done: StudioResult<()>) -> StudioResult<()> {
    match done {
        Err(error) if error.to_string().contains("no transaction is active") => Ok(()),
        done => done,
    }
}

async fn insert_into_postgres(
    client: &sqlly_engines::pg::PgClient,
    sql: &str,
    params: &[SqlParam],
    target: &InsertTarget,
) -> Result<Inserted, InsertError> {
    use sqlly_engines::pg::insert;
    let name = |column: usize| target.columns.get(column).cloned().unwrap_or_default();
    let columns = insert::insert_columns(client, &target.select)
        .await
        .map_err(InsertError::Failed)?;
    match insert::insert_rows_on_client(client, sql, params, &columns).await {
        Ok(done) => Ok(Inserted {
            rounded: done.rounded.into_iter().map(name).collect(),
        }),
        Err(insert::InsertError::WouldChange {
            column,
            value,
            data_type,
        }) => Err(InsertError::WouldChange {
            column: name(column),
            value,
            data_type,
        }),
        Err(insert::InsertError::Refused { column, error }) => Err(match column {
            Some(column) => InsertError::Column {
                column: name(column),
                error,
            },
            None => InsertError::Failed(error),
        }),
    }
}

#[async_trait]
impl TransferSink for NativeSink {
    fn database_type(&self) -> DatabaseType {
        match self {
            NativeSink::Tds(_, db)
            | NativeSink::Pg(_, db)
            | NativeSink::MySql(_, db)
            | NativeSink::Sqlite(_, db)
            | NativeSink::LibSql(_, db)
            | NativeSink::DuckDb(_, db)
            | NativeSink::ClickHouse(_, db)
            | NativeSink::Oracle(_, db) => *db,
        }
    }

    async fn insert(
        &mut self,
        sql: &str,
        params: &[SqlParam],
        target: &InsertTarget,
    ) -> Result<Inserted, InsertError> {
        let NativeSink::Pg(client, _) = self else {
            self.execute(sql, params)
                .await
                .map_err(InsertError::Failed)?;
            return Ok(Inserted::default());
        };
        insert_into_postgres(client, sql, params, target).await
    }

    async fn execute(&mut self, sql: &str, params: &[SqlParam]) -> StudioResult<u64> {
        match self {
            // As a plain batch: the call for parameters has a scope of its own,
            // and a setting such as IDENTITY_INSERT ends with that scope.
            NativeSink::Tds(client, _) if params.is_empty() => {
                sqlly_engines::tds::execute_batch_on_client(client, sql).await?;
                Ok(0)
            }
            NativeSink::Tds(client, _) => {
                sqlly_engines::tds::execute_params_on_client(client, sql, params).await
            }
            NativeSink::Pg(client, _) => {
                sqlly_engines::pg::execute_params_on_client(client, sql, params).await
            }
            NativeSink::MySql(client, _) => {
                sqlly_engines::mysql::execute_params_on_client(client, sql, params).await
            }
            NativeSink::Sqlite(client, _) => {
                sqlly_engines::sqlite::execute_params_on_client(client, sql, params).await
            }
            NativeSink::LibSql(sink, _) => sink.execute(sql, params).await,
            NativeSink::DuckDb(client, _) => {
                sqlly_engines::duckdb::execute_params_on_client(client, sql, params).await
            }
            NativeSink::ClickHouse(client, _) => {
                sqlly_engines::clickhouse::execute_params_on_client(client, sql, params).await
            }
            NativeSink::Oracle(client, _) => {
                // A boolean bind is a PL/SQL-only type before Oracle 23ai;
                // booleans land in NUMBER(1) columns as 1 / 0.
                let params: Vec<SqlParam> = params
                    .iter()
                    .map(|p| match p {
                        SqlParam::Bool(b) => SqlParam::I64(i64::from(*b)),
                        other => other.clone(),
                    })
                    .collect();
                sqlly_engines::oracle::execute_params_on_client(client, sql, &params).await
            }
        }
    }

    async fn query(&mut self, sql: &str) -> StudioResult<Vec<Vec<CellValue>>> {
        let sets = match self {
            NativeSink::Tds(client, _) => {
                sqlly_engines::tds::query_rows_on_client(client, sql, &[]).await?
            }
            NativeSink::Pg(client, _) => {
                sqlly_engines::pg::query_rows_on_client(client, sql, &[]).await?
            }
            NativeSink::MySql(client, _) => {
                sqlly_engines::mysql::query_rows_on_client(client, sql, &[]).await?
            }
            NativeSink::Sqlite(client, _) => {
                sqlly_engines::sqlite::query_rows_on_client(client, sql, &[]).await?
            }
            NativeSink::LibSql(sink, _) => {
                vec![sqlly_engines::libsql::query_rows_on_client(&sink.client, sql).await?]
            }
            NativeSink::DuckDb(client, _) => {
                sqlly_engines::duckdb::query_rows_on_client(client, sql, &[]).await?
            }
            NativeSink::ClickHouse(client, _) => {
                vec![sqlly_engines::clickhouse::query_rows_on_client(client, sql).await?]
            }
            NativeSink::Oracle(client, _) => {
                sqlly_engines::oracle::query_rows_on_client(client, sql, &[]).await?
            }
        };
        Ok(sets
            .into_iter()
            .next()
            .map(|set| set.rows)
            .unwrap_or_default())
    }

    async fn begin(&mut self) -> StudioResult<()> {
        match self {
            NativeSink::Tds(client, _) => {
                sqlly_engines::tds::execute_batch_on_client(client, "BEGIN TRANSACTION").await
            }
            NativeSink::Pg(client, _) => {
                sqlly_engines::pg::execute_batch_on_client(client, "BEGIN").await
            }
            NativeSink::MySql(client, _) => {
                sqlly_engines::mysql::execute_batch_on_client(client, "START TRANSACTION").await
            }
            NativeSink::Sqlite(client, _) => {
                sqlly_engines::sqlite::execute_params_on_client(client, "BEGIN IMMEDIATE", &[])
                    .await?;
                Ok(())
            }
            NativeSink::LibSql(sink, _) => sink.begin().await,
            NativeSink::DuckDb(client, _) => {
                sqlly_engines::duckdb::execute_batch_on_client(client, "BEGIN TRANSACTION").await
            }
            NativeSink::ClickHouse(_, _) => Ok(()),
            // Oracle: the session is already in manual-commit mode and the
            // first DML statement opens the transaction.
            NativeSink::Oracle(_, _) => Ok(()),
        }
    }

    async fn commit(&mut self) -> StudioResult<()> {
        match self {
            NativeSink::Tds(client, _) => crate::own_tds::commit(client).await,
            NativeSink::Pg(client, _) => {
                sqlly_engines::pg::execute_batch_on_client(client, "COMMIT").await
            }
            NativeSink::MySql(client, _) => {
                sqlly_engines::mysql::execute_batch_on_client(client, "COMMIT").await
            }
            NativeSink::Sqlite(client, _) => {
                sqlly_engines::sqlite::execute_params_on_client(client, "COMMIT", &[]).await?;
                Ok(())
            }
            NativeSink::LibSql(sink, _) => sink.finish("COMMIT").await,
            NativeSink::DuckDb(client, _) => {
                sqlly_engines::duckdb::execute_batch_on_client(client, "COMMIT").await
            }
            NativeSink::ClickHouse(_, _) => Ok(()),
            NativeSink::Oracle(client, _) => {
                sqlly_engines::oracle::execute_params_on_client(client, "COMMIT", &[]).await?;
                Ok(())
            }
        }
    }

    async fn rollback(&mut self) -> StudioResult<()> {
        match self {
            NativeSink::Tds(client, _) => {
                // An error such as a failed conversion has ended it already.
                let sql = "IF @@TRANCOUNT > 0 ROLLBACK TRANSACTION";
                sqlly_engines::tds::execute_batch_on_client(client, sql).await
            }
            NativeSink::Pg(client, _) => {
                sqlly_engines::pg::execute_batch_on_client(client, "ROLLBACK").await
            }
            NativeSink::MySql(client, _) => {
                sqlly_engines::mysql::execute_batch_on_client(client, "ROLLBACK").await
            }
            NativeSink::Sqlite(client, _) => {
                let done =
                    sqlly_engines::sqlite::execute_params_on_client(client, "ROLLBACK", &[]).await;
                unless_over(done.map(|_| ()))
            }
            NativeSink::LibSql(sink, _) => sink.finish("ROLLBACK").await,
            NativeSink::DuckDb(client, _) => unless_over(
                sqlly_engines::duckdb::execute_batch_on_client(client, "ROLLBACK").await,
            ),
            // Nothing to undo: rows already written by earlier statements
            // stay; the runner reports the failing table.
            NativeSink::ClickHouse(_, _) => Ok(()),
            NativeSink::Oracle(client, _) => {
                sqlly_engines::oracle::execute_params_on_client(client, "ROLLBACK", &[]).await?;
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transfer::plan::{
        NameCasing, TransferColumn, TransferMode, TransferPlan, TransferTable,
    };
    use crate::transfer::run::{TransferCancel, run_transfer};
    use sqlly_core::{SecretProvider, SecretRef};

    fn file_profile(db: DatabaseType, path: &std::path::Path) -> ConnectionProfile {
        let mut profile = ConnectionProfile::sql_login(
            "transfer",
            path.to_string_lossy().as_ref(),
            "",
            SecretRef {
                provider: SecretProvider::InMemory,
                key: String::new(),
            },
        );
        profile.database_type = db;
        profile
    }

    /// Only the target's rule counts: reading from a SELECT-only connection
    /// is what that connection is for.
    #[tokio::test]
    async fn rows_are_copied_from_a_select_only_connection_but_not_into_one() {
        let dir = tempfile::tempdir().unwrap();
        let mut source = file_profile(DatabaseType::Sqlite, &dir.path().join("source.db"));
        let mut target = file_profile(DatabaseType::DuckDb, &dir.path().join("target.duckdb"));
        let sqlite = sqlly_engines::sqlite::open_client(&source).await.unwrap();
        for statement in [
            "CREATE TABLE items (id INTEGER PRIMARY KEY)",
            "INSERT INTO items VALUES (1), (2)",
        ] {
            sqlly_engines::sqlite::execute_params_on_client(&sqlite, statement, &[])
                .await
                .unwrap();
        }
        drop(sqlite);
        source.block_all_but_select = true;
        source.enforce_read_only = true;
        target.block_all_but_select = true;
        assert!(open_sink(&target).await.is_err());

        target.block_all_but_select = false;
        let mut sink = open_sink(&target).await.unwrap();
        let plan = TransferPlan {
            source: DatabaseType::Sqlite,
            target: DatabaseType::DuckDb,
            target_schema: Some("main".into()),
            mode: TransferMode::CreateTable,
            casing: NameCasing::AsIs,
            tables: vec![TransferTable {
                schema: None,
                name: "items".into(),
                columns: vec![TransferColumn {
                    name: "id".into(),
                    source_type: "INTEGER".into(),
                    nullable: false,
                    is_identity: false,
                    pk_ordinal: Some(1),
                }],
                depends_on: vec![],
            }],
        };
        let (progress, _events) = tokio::sync::mpsc::channel(64);
        let outcome = run_transfer(
            &crate::services::Services::new(),
            &source,
            &mut sink,
            &plan,
            progress,
            TransferCancel::default(),
        )
        .await;
        assert_eq!(outcome.error, None, "{outcome:?}");
        assert_eq!(outcome.tables, vec![("items".to_string(), 2)]);
    }

    /// SQLite source → DuckDB sink through the real runner: the DuckDB sink
    /// creates the table, batches parameterized inserts inside one
    /// transaction per table, and the rows come back intact.
    #[tokio::test]
    async fn sqlite_rows_transfer_into_a_duckdb_sink() {
        let dir = tempfile::tempdir().unwrap();
        let source = file_profile(DatabaseType::Sqlite, &dir.path().join("source.db"));
        let target = file_profile(DatabaseType::DuckDb, &dir.path().join("target.duckdb"));

        let sqlite = sqlly_engines::sqlite::open_client(&source).await.unwrap();
        for statement in [
            "CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT NOT NULL, price REAL, note TEXT, active INTEGER)",
            "INSERT INTO items VALUES (1, 'apple', 1.25, NULL, 1), (2, 'pear', 2.5, 'ripe', 0), (3, 'o''brien', NULL, 'quote', 1)",
        ] {
            sqlly_engines::sqlite::execute_params_on_client(&sqlite, statement, &[])
                .await
                .unwrap();
        }
        drop(sqlite);

        let plan = TransferPlan {
            source: DatabaseType::Sqlite,
            target: DatabaseType::DuckDb,
            target_schema: Some("main".into()),
            mode: TransferMode::CreateTable,
            casing: NameCasing::AsIs,
            tables: vec![TransferTable {
                schema: None,
                name: "items".into(),
                columns: vec![
                    TransferColumn {
                        name: "id".into(),
                        source_type: "INTEGER".into(),
                        nullable: false,
                        is_identity: false,
                        pk_ordinal: Some(1),
                    },
                    TransferColumn {
                        name: "name".into(),
                        source_type: "TEXT".into(),
                        nullable: false,
                        is_identity: false,
                        pk_ordinal: None,
                    },
                    TransferColumn {
                        name: "price".into(),
                        source_type: "REAL".into(),
                        nullable: true,
                        is_identity: false,
                        pk_ordinal: None,
                    },
                    TransferColumn {
                        name: "note".into(),
                        source_type: "TEXT".into(),
                        nullable: true,
                        is_identity: false,
                        pk_ordinal: None,
                    },
                    TransferColumn {
                        name: "active".into(),
                        source_type: "INTEGER".into(),
                        nullable: true,
                        is_identity: false,
                        pk_ordinal: None,
                    },
                ],
                depends_on: vec![],
            }],
        };

        let services = crate::services::Services::new();
        let mut sink = open_sink(&target).await.unwrap();
        assert_eq!(sink.database_type(), DatabaseType::DuckDb);
        let (progress, mut events) = tokio::sync::mpsc::channel(64);
        let outcome = run_transfer(
            &services,
            &source,
            &mut sink,
            &plan,
            progress,
            TransferCancel::default(),
        )
        .await;
        assert_eq!(outcome.error, None, "{outcome:?}");
        assert!(!outcome.cancelled);
        assert_eq!(outcome.tables, vec![("items".to_string(), 3)]);
        let mut finished = false;
        while let Ok(event) = events.try_recv() {
            if matches!(event, crate::transfer::run::TransferProgress::Finished(_)) {
                finished = true;
            }
        }
        assert!(finished);
        drop(sink);

        let duck = sqlly_engines::duckdb::open_client(&target).await.unwrap();
        let sets = sqlly_engines::duckdb::query_rows_on_client(
            &duck,
            "SELECT id, name, price, note, active FROM main.items ORDER BY id",
            &[],
        )
        .await
        .unwrap();
        let rows = &sets[0].rows;
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0][1], CellValue::String("apple".into()));
        assert_eq!(rows[0][2], CellValue::F64(1.25));
        assert_eq!(rows[0][3], CellValue::Null);
        assert_eq!(rows[1][3], CellValue::String("ripe".into()));
        assert_eq!(rows[2][1], CellValue::String("o'brien".into()));
        assert_eq!(rows[2][2], CellValue::Null);
        assert_eq!(rows[2][4], CellValue::I64(1));

        // The created table carries the primary key the plan declared.
        let sets = sqlly_engines::duckdb::query_rows_on_client(
            &duck,
            "SELECT constraint_type FROM duckdb_constraints() WHERE table_name = 'items' AND constraint_type = 'PRIMARY KEY'",
            &[],
        )
        .await
        .unwrap();
        assert_eq!(sets[0].rows.len(), 1);
    }

    /// The database has ended the transaction: that is no failed rollback.
    #[tokio::test]
    async fn a_transaction_that_is_over_needs_no_rollback() {
        for db in [DatabaseType::Sqlite, DatabaseType::DuckDb] {
            let dir = tempfile::tempdir().unwrap();
            let target = file_profile(db, &dir.path().join("target.db"));
            let mut sink = open_sink(&target).await.unwrap();
            sink.begin().await.unwrap();
            sink.execute("ROLLBACK", &[]).await.unwrap();
            sink.rollback()
                .await
                .unwrap_or_else(|error| panic!("{db:?}: {error}"));
        }
    }

    /// Presses Stop while a statement that starts with one of `verbs` and
    /// names the table `at` runs.
    struct StopsAt {
        sink: NativeSink,
        verbs: &'static [&'static str],
        at: &'static str,
        cancel: TransferCancel,
        sent: Vec<String>,
    }

    impl StopsAt {
        fn sends(&mut self, sql: &str) {
            let verb = self.verbs.iter().any(|verb| sql.starts_with(verb));
            if verb && sql.contains(self.at) {
                self.cancel.request();
            }
            self.sent.push(sql.to_string());
        }
    }

    #[async_trait]
    impl TransferSink for StopsAt {
        fn database_type(&self) -> DatabaseType {
            self.sink.database_type()
        }
        async fn execute(&mut self, sql: &str, params: &[SqlParam]) -> StudioResult<u64> {
            self.sends(sql);
            self.sink.execute(sql, params).await
        }
        async fn query(&mut self, sql: &str) -> StudioResult<Vec<Vec<CellValue>>> {
            self.sink.query(sql).await
        }
        async fn begin(&mut self) -> StudioResult<()> {
            self.sink.begin().await
        }
        async fn commit(&mut self) -> StudioResult<()> {
            self.sink.commit().await
        }
        async fn rollback(&mut self) -> StudioResult<()> {
            self.sink.rollback().await
        }
    }

    async fn run_all(at: &ConnectionProfile, statements: &[String]) {
        use sqlly_engines::{duckdb, sqlite};
        if at.database_type == DatabaseType::DuckDb {
            let client = duckdb::open_client(at).await.unwrap();
            for sql in statements {
                duckdb::execute_batch_on_client(&client, sql).await.unwrap();
            }
        } else {
            let client = sqlite::open_client(at).await.unwrap();
            for sql in statements {
                sqlite::execute_params_on_client(&client, sql, &[])
                    .await
                    .unwrap();
            }
        }
    }

    async fn ids(at: &ConnectionProfile, table: &str) -> Vec<Vec<CellValue>> {
        use sqlly_engines::{duckdb, sqlite};
        let sql = format!("SELECT id FROM {table} ORDER BY id");
        let sets = if at.database_type == DatabaseType::DuckDb {
            let client = duckdb::open_client(at).await.unwrap();
            duckdb::query_rows_on_client(&client, &sql, &[]).await
        } else {
            let client = sqlite::open_client(at).await.unwrap();
            sqlite::query_rows_on_client(&client, &sql, &[]).await
        };
        sets.unwrap()[0].rows.clone()
    }

    /// An empty source sends no rows, so nothing after the emptying statement
    /// looked for Stop: the target was emptied and the last transfer
    /// "finished". The same goes for Stop during the last insert.
    #[tokio::test]
    async fn stop_before_the_commit_keeps_the_rows_of_the_target() {
        const EMPTYING: &[&str] = &["DELETE", "TRUNCATE"];
        // The tables of the source and whether each has a row. Stop always
        // comes at `tb_stop`.
        type Case = (&'static [&'static str], &'static [(&'static str, bool)]);
        let cases: [Case; 3] = [
            (EMPTYING, &[("tb_stop", false)]),
            (&["INSERT"], &[("tb_stop", true)]),
            (
                EMPTYING,
                &[("ta_done", true), ("tb_stop", false), ("tc_later", true)],
            ),
        ];
        for db in [DatabaseType::Sqlite, DatabaseType::DuckDb] {
            for (verbs, tables) in cases {
                let case = format!("{db:?}, {verbs:?}, {tables:?}");
                let dir = tempfile::tempdir().unwrap();
                let source = file_profile(DatabaseType::Sqlite, &dir.path().join("source.db"));
                let target = file_profile(db, &dir.path().join("target.db"));
                let mut plan = TransferPlan {
                    source: DatabaseType::Sqlite,
                    target: db,
                    target_schema: (db == DatabaseType::DuckDb).then(|| "main".into()),
                    mode: TransferMode::TruncateThenInsert,
                    casing: NameCasing::AsIs,
                    tables: Vec::new(),
                };
                for (name, filled) in tables {
                    let create = format!("CREATE TABLE {name} (id INTEGER PRIMARY KEY)");
                    let mut fill = vec![create.clone()];
                    if *filled {
                        fill.push(format!("INSERT INTO {name} VALUES (1)"));
                    }
                    run_all(&source, &fill).await;
                    let old = format!("INSERT INTO {name} VALUES (8), (9)");
                    run_all(&target, &[create, old]).await;
                    plan.tables.push(TransferTable {
                        schema: None,
                        name: (*name).into(),
                        columns: vec![TransferColumn {
                            name: "id".into(),
                            source_type: "INTEGER".into(),
                            nullable: false,
                            is_identity: false,
                            pk_ordinal: Some(1),
                        }],
                        depends_on: Vec::new(),
                    });
                }

                let cancel = TransferCancel::default();
                let mut sink = StopsAt {
                    sink: open_sink(&target).await.unwrap(),
                    verbs,
                    at: "tb_stop",
                    cancel: cancel.clone(),
                    sent: Vec::new(),
                };
                let services = crate::services::Services::new();
                let (progress, mut events) = tokio::sync::mpsc::channel(64);
                let stop = cancel.clone();
                let outcome =
                    run_transfer(&services, &source, &mut sink, &plan, progress, stop).await;
                let sent = std::mem::take(&mut sink.sent);
                drop(sink);
                assert!(cancel.is_requested(), "{case}: {sent:?}");

                // Stopped, and only what was saved counts as finished.
                assert!(outcome.cancelled, "{case}: {outcome:?}");
                assert_eq!(outcome.error, None, "{case}");
                let saved: Vec<_> = tables
                    .iter()
                    .take_while(|(name, _)| *name != "tb_stop")
                    .map(|(name, _)| (name.to_string(), 1))
                    .collect();
                assert_eq!(outcome.tables, saved, "{case}");
                for (name, _) in tables {
                    let done = saved.iter().any(|(saved, _)| saved == name);
                    let kept: &[i64] = if done { &[1] } else { &[8, 9] };
                    let kept: Vec<_> = kept.iter().map(|id| vec![CellValue::I64(*id)]).collect();
                    assert_eq!(ids(&target, name).await, kept, "{case}: {name}");
                }
                let later = sent.iter().any(|sql| sql.contains("tc_later"));
                assert!(!later, "{case}: {sent:?}");

                // The app takes the first Finished as the end.
                let mut ends = Vec::new();
                while let Ok(event) = events.try_recv() {
                    if let crate::transfer::run::TransferProgress::Finished(end) = event {
                        ends.push(end.cancelled);
                    }
                }
                assert_eq!(ends, [true], "{case}");
            }
        }
    }

    /// A failing statement rolls the DuckDB sink's transaction back so the
    /// table is left untouched.
    // https://github.com/dbeaver/dbeaver/issues/42769
    #[tokio::test]
    async fn append_into_a_wider_target_names_only_the_mapped_columns() {
        let dir = tempfile::tempdir().unwrap();
        let source = file_profile(DatabaseType::Sqlite, &dir.path().join("source.db"));
        let sqlite = sqlly_engines::sqlite::open_client(&source).await.unwrap();
        for statement in [
            "CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT NOT NULL)",
            "INSERT INTO items VALUES (1, 'apple'), (2, 'pear'), (3, 'plum')",
        ] {
            sqlly_engines::sqlite::execute_params_on_client(&sqlite, statement, &[])
                .await
                .unwrap();
        }
        drop(sqlite);

        let column = |name: &str, source_type: &str, pk_ordinal: Option<i64>| TransferColumn {
            name: name.into(),
            source_type: source_type.into(),
            nullable: pk_ordinal.is_none(),
            is_identity: false,
            pk_ordinal,
        };
        let plan_for = |target: DatabaseType, target_schema: &str| TransferPlan {
            source: DatabaseType::Sqlite,
            target,
            target_schema: Some(target_schema.into()),
            mode: TransferMode::Append,
            casing: NameCasing::AsIs,
            tables: vec![TransferTable {
                schema: None,
                name: "items".into(),
                columns: vec![
                    column("id", "INTEGER", Some(1)),
                    column("name", "TEXT", None),
                ],
                depends_on: vec![],
            }],
        };
        let services = crate::services::Services::new();

        // PostgreSQL target: every write is a parameterized INSERT with the
        // mapped column list, never a column-less COPY.
        let mut pg = RecordingSink {
            db: DatabaseType::Postgres,
            ..Default::default()
        };
        let (progress, _events) = tokio::sync::mpsc::channel(64);
        let outcome = run_transfer(
            &services,
            &source,
            &mut pg,
            &plan_for(DatabaseType::Postgres, "public"),
            progress,
            TransferCancel::default(),
        )
        .await;
        assert_eq!(outcome.error, None, "{outcome:?}");
        assert_eq!(outcome.tables, vec![("items".to_string(), 3)]);
        assert!(!pg.statements.is_empty());
        for (sql, _) in &pg.statements {
            assert!(!sql.to_ascii_uppercase().contains("COPY"), "{sql}");
            assert!(
                sql.starts_with(r#"INSERT INTO "public"."items" ("id", "name") VALUES"#),
                "{sql}"
            );
        }

        // A real target whose table has columns the source does not map:
        // a nullable one and two NOT NULL ones with defaults.
        let target = file_profile(DatabaseType::DuckDb, &dir.path().join("target.duckdb"));
        let mut sink = open_sink(&target).await.unwrap();
        sink.execute(
            "CREATE TABLE main.items (id INTEGER PRIMARY KEY, name TEXT NOT NULL, note TEXT, status TEXT NOT NULL DEFAULT 'new', imported_at TIMESTAMP NOT NULL DEFAULT current_timestamp)",
            &[],
        )
        .await
        .unwrap();
        let (progress, _events) = tokio::sync::mpsc::channel(64);
        let outcome = run_transfer(
            &services,
            &source,
            &mut sink,
            &plan_for(DatabaseType::DuckDb, "main"),
            progress,
            TransferCancel::default(),
        )
        .await;
        assert_eq!(outcome.error, None, "{outcome:?}");
        assert_eq!(outcome.tables, vec![("items".to_string(), 3)]);
        drop(sink);

        let duck = sqlly_engines::duckdb::open_client(&target).await.unwrap();
        let sets = sqlly_engines::duckdb::query_rows_on_client(
            &duck,
            "SELECT id, name, note, status, imported_at IS NOT NULL FROM main.items ORDER BY id",
            &[],
        )
        .await
        .unwrap();
        let rows = &sets[0].rows;
        assert_eq!(rows.len(), 3, "the target must not stay empty");
        assert_eq!(rows[1][1], CellValue::String("pear".into()));
        for row in rows {
            assert_eq!(row[2], CellValue::Null);
            assert_eq!(row[3], CellValue::String("new".into()));
            assert_eq!(row[4], CellValue::Bool(true));
        }
    }

    #[tokio::test]
    async fn duckdb_sink_rolls_back_a_failed_transaction() {
        let dir = tempfile::tempdir().unwrap();
        let target = file_profile(DatabaseType::DuckDb, &dir.path().join("rollback.duckdb"));
        let mut sink = open_sink(&target).await.unwrap();
        sink.execute("CREATE TABLE t (id INTEGER PRIMARY KEY)", &[])
            .await
            .unwrap();
        sink.begin().await.unwrap();
        assert_eq!(
            sink.execute("INSERT INTO t VALUES (?)", &[SqlParam::I64(1)])
                .await
                .unwrap(),
            1
        );
        assert!(
            sink.execute("INSERT INTO t VALUES (?)", &[SqlParam::I64(1)])
                .await
                .is_err(),
            "duplicate key"
        );
        sink.rollback().await.unwrap();
        drop(sink);
        let duck = sqlly_engines::duckdb::open_client(&target).await.unwrap();
        let sets =
            sqlly_engines::duckdb::query_rows_on_client(&duck, "SELECT COUNT(*) FROM t", &[])
                .await
                .unwrap();
        assert_eq!(sets[0].rows[0][0], CellValue::I64(0));
    }
}

/// Test double that records statements and transaction events.
#[derive(Debug, Default)]
pub struct RecordingSink {
    pub db: DatabaseType,
    pub statements: Vec<(String, usize)>,
    pub tx_events: Vec<&'static str>,
    pub fail_on_statement: Option<usize>,
    pub fail_on_commit: bool,
    /// Answers to queries that contain the text; no rows for any other.
    pub answers: Vec<(&'static str, Vec<Vec<CellValue>>)>,
}

#[async_trait]
impl TransferSink for RecordingSink {
    fn database_type(&self) -> DatabaseType {
        self.db
    }

    async fn execute(&mut self, sql: &str, params: &[SqlParam]) -> StudioResult<u64> {
        let index = self.statements.len() + 1;
        if self.fail_on_statement == Some(index) {
            return Err(StudioError::QueryExecution("injected sink failure".into()));
        }
        self.statements.push((sql.to_string(), params.len()));
        Ok(params.len() as u64)
    }

    async fn query(&mut self, sql: &str) -> StudioResult<Vec<Vec<CellValue>>> {
        let answer = self.answers.iter().find(|(text, _)| sql.contains(text));
        Ok(answer.map(|(_, rows)| rows.clone()).unwrap_or_default())
    }

    async fn begin(&mut self) -> StudioResult<()> {
        self.tx_events.push("begin");
        Ok(())
    }

    async fn commit(&mut self) -> StudioResult<()> {
        self.tx_events.push("commit");
        match self.fail_on_commit {
            true => Err(StudioError::QueryExecution("connection lost".into())),
            false => Ok(()),
        }
    }

    async fn rollback(&mut self) -> StudioResult<()> {
        self.tx_events.push("rollback");
        Ok(())
    }
}
