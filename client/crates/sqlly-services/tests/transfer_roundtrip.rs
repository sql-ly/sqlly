//! Integration tests for the transfer runner with a fake query executor and recording sink.

use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

use async_trait::async_trait;
use sqlly_core::{
    CellValue, ConnectionProfile, ResultColumn, SecretProvider, SecretRef, StudioResult,
};
use sqlly_lang::sqlmodel::DatabaseType;
use sqlly_services::{
    Services,
    intellisense::DefaultIntellisense,
    query::{QueryEvent, QueryExecutor, QueryHandle},
    transfer::{
        plan::{NameCasing, TransferColumn, TransferMode, TransferPlan, TransferTable},
        run::{TransferCancel, TransferOutcome, TransferProgress, run_transfer},
        sink::RecordingSink,
    },
};
use tokio::sync::mpsc;

struct FakeQueryExecutor {
    total_rows: usize,
    cancel_flag: Arc<AtomicBool>,
}

impl FakeQueryExecutor {
    fn row(n: i64) -> Vec<CellValue> {
        vec![
            CellValue::I64(n),
            CellValue::String(format!("row-{n}")),
            CellValue::I64(n * 10),
        ]
    }

    async fn pump_rows(
        tx: mpsc::Sender<QueryEvent>,
        total_rows: usize,
        cancel_flag: Arc<AtomicBool>,
    ) {
        let columns = vec![
            ResultColumn {
                name: "c1".into(),
                data_type: "int".into(),
                nullable: false,
            },
            ResultColumn {
                name: "c2".into(),
                data_type: "varchar".into(),
                nullable: true,
            },
            ResultColumn {
                name: "c3".into(),
                data_type: "int".into(),
                nullable: false,
            },
        ];
        let _ = tx.send(QueryEvent::ResultSet { index: 0, columns }).await;
        let mut sent = 0usize;
        while sent < total_rows {
            let chunk = (total_rows - sent).min(500);
            let rows: Vec<_> = (0..chunk)
                .map(|offset| Self::row((sent + offset) as i64))
                .collect();
            sent += chunk;
            let _ = tx.send(QueryEvent::Rows { index: 0, rows }).await;
            if cancel_flag.load(Ordering::SeqCst) {
                let _ = tx.send(QueryEvent::Cancelled).await;
                return;
            }
        }
        let _ = tx.send(QueryEvent::Completed { elapsed_ms: 1 }).await;
    }
}

#[async_trait]
impl QueryExecutor for FakeQueryExecutor {
    async fn execute(
        &self,
        _profile: &ConnectionProfile,
        _sql: &str,
        _row_buffer: usize,
    ) -> StudioResult<QueryHandle> {
        let (tx, rx) = mpsc::channel(64);
        let total_rows = self.total_rows;
        let cancel_flag = self.cancel_flag.clone();
        tokio::spawn(async move {
            Self::pump_rows(tx, total_rows, cancel_flag).await;
        });
        Ok(QueryHandle {
            task_id: "fake-transfer".into(),
            events: rx,
        })
    }

    async fn cancel(&self, _task_id: &str) -> StudioResult<()> {
        self.cancel_flag.store(true, Ordering::SeqCst);
        Ok(())
    }
}

fn test_profile() -> ConnectionProfile {
    ConnectionProfile::sql_login(
        "transfer-test",
        "localhost",
        "sa",
        SecretRef {
            provider: SecretProvider::InMemory,
            key: String::new(),
        },
    )
}

fn three_col_table(name: &str) -> TransferTable {
    TransferTable {
        schema: Some("dbo".into()),
        name: name.into(),
        columns: vec![
            TransferColumn {
                name: "c1".into(),
                source_type: "int".into(),
                nullable: false,
                is_identity: false,
                pk_ordinal: Some(1),
            },
            TransferColumn {
                name: "c2".into(),
                source_type: "nvarchar(50)".into(),
                nullable: true,
                is_identity: false,
                pk_ordinal: None,
            },
            TransferColumn {
                name: "c3".into(),
                source_type: "int".into(),
                nullable: false,
                is_identity: false,
                pk_ordinal: None,
            },
        ],
        depends_on: Vec::new(),
    }
}

fn services(executor: Arc<dyn QueryExecutor>) -> Services {
    let metadata_executor = executor.clone();
    Services::from_parts(
        Arc::new(sqlly_services::connection::DefaultConnectionManager::new()),
        Arc::new(DefaultIntellisense),
        executor,
        Arc::new(sqlly_services::catalog::DefaultCatalogService::new()),
        Arc::new(sqlly_services::metadata::DefaultMetadataService::new(
            metadata_executor,
        )),
        Arc::new(sqlly_services::admin_tools::DefaultAdminToolsService),
        Arc::new(sqlly_services::row_editing::DefaultRowEditingService::new(
            sqlly_services::tds_pool::TdsPool::new(),
        )),
    )
}

fn append_plan(target: DatabaseType, table: TransferTable) -> TransferPlan {
    TransferPlan {
        source: DatabaseType::SqlServer,
        target,
        target_schema: Some("dbo".into()),
        mode: TransferMode::Append,
        casing: NameCasing::AsIs,
        tables: vec![table],
    }
}

async fn drain_progress(rx: &mut mpsc::Receiver<TransferProgress>) -> Vec<TransferProgress> {
    let mut events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        events.push(event);
    }
    events
}

#[tokio::test]
async fn sql_server_append_batches() {
    let cancel_flag = Arc::new(AtomicBool::new(false));
    let executor = Arc::new(FakeQueryExecutor {
        total_rows: 2350,
        cancel_flag,
    });
    let services = services(executor);
    let plan = append_plan(DatabaseType::SqlServer, three_col_table("t"));
    let mut sink = RecordingSink {
        db: DatabaseType::SqlServer,
        ..Default::default()
    };
    let (tx, mut rx) = mpsc::channel(64);
    let outcome = run_transfer(
        &services,
        &test_profile(),
        &mut sink,
        &plan,
        tx,
        TransferCancel::default(),
    )
    .await;
    assert_eq!(outcome.tables, vec![("dbo.t".to_string(), 2350)]);
    let param_counts: Vec<usize> = sink.statements.iter().map(|(_, n)| *n).collect();
    assert_eq!(param_counts, vec![1998, 1998, 1998, 1056]);
    assert!(sink.tx_events.contains(&"begin"));
    assert!(sink.tx_events.contains(&"commit"));
    let events = drain_progress(&mut rx).await;
    assert!(
        events
            .iter()
            .any(|e| matches!(e, TransferProgress::Finished(_)))
    );
}

#[tokio::test]
async fn postgres_append_batches() {
    let executor = Arc::new(FakeQueryExecutor {
        total_rows: 2350,
        cancel_flag: Arc::new(AtomicBool::new(false)),
    });
    let services = services(executor);
    let plan = append_plan(DatabaseType::Postgres, three_col_table("t"));
    let mut sink = RecordingSink {
        db: DatabaseType::Postgres,
        ..Default::default()
    };
    let (tx, _rx) = mpsc::channel(64);
    let outcome = run_transfer(
        &services,
        &test_profile(),
        &mut sink,
        &plan,
        tx,
        TransferCancel::default(),
    )
    .await;
    assert_eq!(outcome.tables[0].1, 2350);
    let param_counts: Vec<usize> = sink.statements.iter().map(|(_, n)| *n).collect();
    assert_eq!(param_counts, vec![3000, 3000, 1050]);
}

#[tokio::test]
async fn create_table_precedes_inserts() {
    let executor = Arc::new(FakeQueryExecutor {
        total_rows: 10,
        cancel_flag: Arc::new(AtomicBool::new(false)),
    });
    let services = services(executor);
    let plan = TransferPlan {
        source: DatabaseType::SqlServer,
        target: DatabaseType::SqlServer,
        target_schema: Some("dbo".into()),
        mode: TransferMode::CreateTable,
        casing: NameCasing::AsIs,
        tables: vec![three_col_table("t")],
    };
    let mut sink = RecordingSink {
        db: DatabaseType::SqlServer,
        ..Default::default()
    };
    let (tx, _rx) = mpsc::channel(8);
    run_transfer(
        &services,
        &test_profile(),
        &mut sink,
        &plan,
        tx,
        TransferCancel::default(),
    )
    .await;
    assert!(sink.statements[0].0.starts_with("CREATE TABLE"));
    assert_eq!(sink.statements[0].1, 0);
}

#[tokio::test]
async fn sqlite_truncate_uses_delete() {
    let executor = Arc::new(FakeQueryExecutor {
        total_rows: 1,
        cancel_flag: Arc::new(AtomicBool::new(false)),
    });
    let services = services(executor);
    let mut table = three_col_table("t");
    table.schema = None;
    let plan = TransferPlan {
        source: DatabaseType::Postgres,
        target: DatabaseType::Sqlite,
        target_schema: None,
        mode: TransferMode::TruncateThenInsert,
        casing: NameCasing::AsIs,
        tables: vec![table],
    };
    let mut sink = RecordingSink {
        db: DatabaseType::Sqlite,
        ..Default::default()
    };
    let (tx, _rx) = mpsc::channel(8);
    run_transfer(
        &services,
        &test_profile(),
        &mut sink,
        &plan,
        tx,
        TransferCancel::default(),
    )
    .await;
    assert_eq!(sink.statements[0].0, r#"DELETE FROM "t""#);
}

#[tokio::test]
async fn a_source_that_stops_early_is_not_committed() {
    // The flag makes the fake end its stream after the first 500 rows, which
    // is how a producer that died looks. Nobody pressed Cancel.
    let services = services(Arc::new(FakeQueryExecutor {
        total_rows: 2350,
        cancel_flag: Arc::new(AtomicBool::new(true)),
    }));
    let plan = append_plan(DatabaseType::SqlServer, three_col_table("t"));
    let mut sink = RecordingSink {
        db: DatabaseType::SqlServer,
        ..Default::default()
    };
    let (tx, _rx) = mpsc::channel(64);
    let outcome = run_transfer(
        &services,
        &test_profile(),
        &mut sink,
        &plan,
        tx,
        TransferCancel::default(),
    )
    .await;
    assert!(outcome.error.is_some());
    assert!(!outcome.cancelled);
    assert!(outcome.tables.is_empty());
    assert!(sink.tx_events.contains(&"rollback"));
    assert!(!sink.tx_events.contains(&"commit"));
}

#[tokio::test]
async fn cancel_before_second_batch() {
    let cancel_flag = Arc::new(AtomicBool::new(false));
    let executor = Arc::new(FakeQueryExecutor {
        total_rows: 2350,
        cancel_flag: cancel_flag.clone(),
    });
    let services = services(executor);
    let plan = append_plan(DatabaseType::SqlServer, three_col_table("t"));
    let cancel = TransferCancel::default();
    let mut sink = CancelAfterFirstBatchSink {
        inner: RecordingSink {
            db: DatabaseType::SqlServer,
            ..Default::default()
        },
        cancel: cancel.clone(),
    };
    let (tx, _rx) = mpsc::channel(64);
    let outcome = run_transfer(&services, &test_profile(), &mut sink, &plan, tx, cancel).await;
    assert!(outcome.cancelled);
    assert!(sink.inner.tx_events.contains(&"rollback"));
    assert!(!sink.inner.tx_events.contains(&"commit"));
    assert!(cancel_flag.load(Ordering::SeqCst));
}

/// Stopped while the checks still ran: nothing is emptied.
#[tokio::test]
async fn stop_before_the_first_table_empties_nothing() {
    let executor = Arc::new(FakeQueryExecutor {
        total_rows: 10,
        cancel_flag: Arc::new(AtomicBool::new(false)),
    });
    let services = services(executor);
    let mut plan = append_plan(DatabaseType::SqlServer, three_col_table("t"));
    plan.source = DatabaseType::Postgres;
    plan.mode = TransferMode::TruncateThenInsert;
    let cancel = TransferCancel::default();
    cancel.request();
    let mut sink = RecordingSink {
        db: DatabaseType::SqlServer,
        ..Default::default()
    };
    let (tx, mut rx) = mpsc::channel(64);
    let outcome = run_transfer(&services, &test_profile(), &mut sink, &plan, tx, cancel).await;
    assert!(outcome.cancelled);
    assert_eq!(outcome.error, None);
    assert!(sink.statements.is_empty(), "{:?}", sink.statements);
    let mut finished = false;
    while let Ok(event) = rx.try_recv() {
        finished |= matches!(event, TransferProgress::Finished(_));
    }
    assert!(finished);
}

struct CancelAfterFirstBatchSink {
    inner: RecordingSink,
    cancel: TransferCancel,
}

#[async_trait]
impl sqlly_services::transfer::sink::TransferSink for CancelAfterFirstBatchSink {
    fn database_type(&self) -> DatabaseType {
        self.inner.database_type()
    }

    async fn execute(&mut self, sql: &str, params: &[sqlly_core::SqlParam]) -> StudioResult<u64> {
        let inserts_before = self
            .inner
            .statements
            .iter()
            .filter(|(_, param_count)| *param_count > 0)
            .count();
        let result =
            sqlly_services::transfer::sink::TransferSink::execute(&mut self.inner, sql, params)
                .await?;
        let inserts_after = self
            .inner
            .statements
            .iter()
            .filter(|(_, param_count)| *param_count > 0)
            .count();
        if inserts_before == 0 && inserts_after == 1 {
            self.cancel.request();
        }
        Ok(result)
    }

    async fn query(&mut self, sql: &str) -> StudioResult<Vec<Vec<CellValue>>> {
        self.inner.query(sql).await
    }

    async fn begin(&mut self) -> StudioResult<()> {
        self.inner.begin().await
    }

    async fn commit(&mut self) -> StudioResult<()> {
        self.inner.commit().await
    }

    async fn rollback(&mut self) -> StudioResult<()> {
        self.inner.rollback().await
    }
}

#[tokio::test]
async fn sink_failure_rolls_back() {
    let executor = Arc::new(FakeQueryExecutor {
        total_rows: 2350,
        cancel_flag: Arc::new(AtomicBool::new(false)),
    });
    let services = services(executor);
    let plan = append_plan(DatabaseType::SqlServer, three_col_table("t"));
    let mut sink = RecordingSink {
        db: DatabaseType::SqlServer,
        fail_on_statement: Some(2),
        ..Default::default()
    };
    let (tx, _rx) = mpsc::channel(64);
    let outcome = run_transfer(
        &services,
        &test_profile(),
        &mut sink,
        &plan,
        tx,
        TransferCancel::default(),
    )
    .await;
    assert!(outcome.error.is_some());
    assert!(sink.tx_events.contains(&"rollback"));
    assert!(!sink.tx_events.contains(&"commit"));
}

#[tokio::test]
async fn fk_tables_run_parent_first() {
    let batches = Arc::new(AtomicUsize::new(0));
    let cancel_flag = Arc::new(AtomicBool::new(false));
    let executor = Arc::new(FakeQueryExecutor {
        total_rows: 1,
        cancel_flag,
    });
    let services = services(executor);
    let parent = TransferTable {
        schema: Some("dbo".into()),
        name: "parent".into(),
        columns: vec![TransferColumn {
            name: "id".into(),
            source_type: "int".into(),
            nullable: false,
            is_identity: false,
            pk_ordinal: Some(1),
        }],
        depends_on: Vec::new(),
    };
    let child = TransferTable {
        schema: Some("dbo".into()),
        name: "child".into(),
        columns: vec![TransferColumn {
            name: "id".into(),
            source_type: "int".into(),
            nullable: false,
            is_identity: false,
            pk_ordinal: Some(1),
        }],
        depends_on: vec!["dbo.parent".into()],
    };
    let plan = TransferPlan {
        source: DatabaseType::SqlServer,
        target: DatabaseType::SqlServer,
        target_schema: Some("dbo".into()),
        mode: TransferMode::Append,
        casing: NameCasing::AsIs,
        tables: vec![child, parent],
    };
    let (tx, mut rx) = mpsc::channel(32);
    let mut sink = RecordingSink {
        db: DatabaseType::SqlServer,
        ..Default::default()
    };
    let _ = run_transfer(
        &services,
        &test_profile(),
        &mut sink,
        &plan,
        tx,
        TransferCancel::default(),
    )
    .await;
    let mut started = Vec::new();
    while let Ok(event) = rx.try_recv() {
        if let TransferProgress::TableStarted { table, .. } = event {
            started.push(table);
        }
    }
    assert_eq!(started, vec!["dbo.parent", "dbo.child"]);
    let _ = batches;
}

#[tokio::test]
async fn progress_emits_rows_and_finished() {
    let executor = Arc::new(FakeQueryExecutor {
        total_rows: 1500,
        cancel_flag: Arc::new(AtomicBool::new(false)),
    });
    let services = services(executor);
    let plan = append_plan(DatabaseType::SqlServer, three_col_table("t"));
    let mut sink = RecordingSink {
        db: DatabaseType::SqlServer,
        ..Default::default()
    };
    let (tx, mut rx) = mpsc::channel(64);
    run_transfer(
        &services,
        &test_profile(),
        &mut sink,
        &plan,
        tx,
        TransferCancel::default(),
    )
    .await;
    let mut row_events = 0usize;
    let mut finished = 0usize;
    while let Ok(event) = rx.try_recv() {
        match event {
            TransferProgress::Rows { .. } => row_events += 1,
            TransferProgress::Finished(_) => finished += 1,
            _ => {}
        }
    }
    assert!(row_events >= 2);
    assert_eq!(finished, 1);
}

/// What the runner does with a MySQL table in the truncate mode, by what the
/// server says about it.
async fn mysql_truncate(
    answers: Vec<(&'static str, Vec<Vec<CellValue>>)>,
) -> (RecordingSink, TransferOutcome) {
    let services = services(Arc::new(FakeQueryExecutor {
        total_rows: 1,
        cancel_flag: Arc::new(AtomicBool::new(false)),
    }));
    let plan = TransferPlan {
        source: DatabaseType::Postgres,
        target: DatabaseType::MySql,
        target_schema: None,
        mode: TransferMode::TruncateThenInsert,
        casing: NameCasing::AsIs,
        tables: vec![three_col_table("t")],
    };
    let mut sink = RecordingSink {
        db: DatabaseType::MySql,
        answers,
        ..Default::default()
    };
    let (tx, _rx) = mpsc::channel(64);
    let cancel = TransferCancel::default();
    let outcome = run_transfer(&services, &test_profile(), &mut sink, &plan, tx, cancel).await;
    (sink, outcome)
}

#[tokio::test]
async fn mysql_deletes_in_the_transaction_of_the_copy() {
    let yes = vec![("ENGINES", vec![vec![CellValue::I64(1)]])];
    let (sink, outcome) = mysql_truncate(yes).await;
    assert_eq!(outcome.error, None);
    assert_eq!(sink.statements[1].0, "SET SESSION foreign_key_checks = 1");
    assert_eq!(sink.statements[2].0, "DELETE FROM `t`");
    assert_eq!(sink.tx_events, ["begin", "commit"]);
}

#[tokio::test]
async fn mysql_truncates_and_says_so_when_a_delete_could_reach_further() {
    let (sink, outcome) = mysql_truncate(Vec::new()).await;
    assert_eq!(outcome.error, None);
    assert_eq!(sink.statements[1].0, "SET SESSION foreign_key_checks = 1");
    assert_eq!(sink.statements[2].0, "TRUNCATE TABLE `t`");
    // TRUNCATE ended the first transaction.
    assert_eq!(sink.tx_events, ["begin", "begin", "commit"]);
    let warned = outcome
        .warnings
        .iter()
        .any(|w| w.contains("emptied with TRUNCATE"));
    assert!(warned, "{:?}", outcome.warnings);
}

#[tokio::test]
async fn mysql_refuses_when_a_foreign_key_would_follow() {
    let child = vec![vec![CellValue::String("shop.lines".into())]];
    let (sink, outcome) = mysql_truncate(vec![("REFERENTIAL_CONSTRAINTS", child)]).await;
    assert!(outcome.error.unwrap().contains("shop.lines"));
    assert!(sink.statements.is_empty() && sink.tx_events.is_empty());
}

#[tokio::test]
async fn a_failed_commit_may_have_saved_the_rows() {
    let services = services(Arc::new(FakeQueryExecutor {
        total_rows: 1,
        cancel_flag: Arc::new(AtomicBool::new(false)),
    }));
    let plan = append_plan(DatabaseType::SqlServer, three_col_table("t"));
    let mut sink = RecordingSink {
        db: DatabaseType::SqlServer,
        fail_on_commit: true,
        ..Default::default()
    };
    let (tx, _rx) = mpsc::channel(64);
    let cancel = TransferCancel::default();
    let outcome = run_transfer(&services, &test_profile(), &mut sink, &plan, tx, cancel).await;
    assert!(
        outcome
            .error
            .unwrap()
            .contains("may have been saved or not")
    );
    assert!(outcome.tables.is_empty());
}

/// The second would empty what the first has just copied.
#[tokio::test]
async fn two_sources_for_one_target_are_refused() {
    let services = services(Arc::new(FakeQueryExecutor {
        total_rows: 1,
        cancel_flag: Arc::new(AtomicBool::new(false)),
    }));
    let mut plan = append_plan(DatabaseType::Postgres, three_col_table("orders"));
    let mut other = plan.tables[0].clone();
    plan.tables[0].schema = Some("a".into());
    other.schema = Some("b".into());
    plan.tables.push(other);
    plan.source = DatabaseType::SqlServer;
    plan.target_schema = Some("public".into());
    for (mode, refused) in [
        (TransferMode::TruncateThenInsert, true),
        (TransferMode::CreateTable, true),
        (TransferMode::Append, false),
    ] {
        plan.mode = mode;
        let mut sink = RecordingSink {
            db: DatabaseType::Postgres,
            ..Default::default()
        };
        let (tx, _rx) = mpsc::channel(64);
        let cancel = TransferCancel::default();
        let outcome = run_transfer(&services, &test_profile(), &mut sink, &plan, tx, cancel).await;
        let error = outcome.error.map(|e| e.to_string()).unwrap_or_default();
        assert_eq!(
            error.contains("a.orders and b.orders"),
            refused,
            "{mode:?} {error}"
        );
        assert_eq!(sink.statements.is_empty(), refused, "{mode:?}");
    }
}

#[tokio::test]
async fn a_source_that_may_be_the_target_is_not_emptied() {
    let services = services(Arc::new(FakeQueryExecutor {
        total_rows: 1,
        cancel_flag: Arc::new(AtomicBool::new(false)),
    }));
    let mut plan = append_plan(DatabaseType::SqlServer, three_col_table("t"));
    plan.source = DatabaseType::SqlServer;
    plan.target_schema = plan.tables[0].schema.clone();
    plan.mode = TransferMode::TruncateThenInsert;
    let mut sink = RecordingSink {
        db: DatabaseType::SqlServer,
        ..Default::default()
    };
    let (tx, _rx) = mpsc::channel(64);
    let cancel = TransferCancel::default();
    let outcome = run_transfer(&services, &test_profile(), &mut sink, &plan, tx, cancel).await;
    assert!(outcome.error.unwrap().contains("cannot tell"));
    assert!(sink.statements.is_empty());

    plan.mode = TransferMode::Append;
    let (tx, _rx) = mpsc::channel(64);
    let cancel = TransferCancel::default();
    let outcome = run_transfer(&services, &test_profile(), &mut sink, &plan, tx, cancel).await;
    assert_eq!(outcome.error, None);
    assert_eq!(sink.tx_events, ["begin", "commit"]);
}

/// Holds the number of rows per table as a server would: what a rollback
/// brings back depends on the engine and on the statements before it. Stop is
/// pressed while a statement that starts with `stop_at` runs on `tb_stop`.
struct FakeTarget {
    db: DatabaseType,
    /// The answer to what the runner asks about the storage engine.
    transactions: bool,
    /// The tables have a delete trigger, so that MySQL gets a TRUNCATE.
    trigger: bool,
    rollback_fails: bool,
    /// The insert writes one row and fails, as a server without transactions
    /// can do.
    insert_breaks: bool,
    /// The answer to `SELECT version()`, none if empty.
    version: &'static str,
    /// Whether a transaction is open. Creating and emptying ends it on MySQL,
    /// CockroachDB and YugabyteDB, and then every statement is saved at once.
    open: bool,
    stop_at: &'static str,
    cancel: TransferCancel,
    saved: Vec<(&'static str, u64)>,
    now: Vec<(&'static str, u64)>,
}

#[async_trait]
impl sqlly_services::transfer::sink::TransferSink for FakeTarget {
    fn database_type(&self) -> DatabaseType {
        self.db
    }

    async fn execute(&mut self, sql: &str, params: &[sqlly_core::SqlParam]) -> StudioResult<u64> {
        if sql.starts_with(self.stop_at) && sql.contains("tb_stop") {
            self.cancel.request();
        }
        if let Some((_, rows)) = self.now.iter_mut().find(|(name, _)| sql.contains(name)) {
            match sql.split(' ').next() {
                Some("INSERT" | "MERGE") => *rows += params.len() as u64 / 3,
                Some("CREATE" | "DELETE" | "TRUNCATE") => *rows = 0,
                _ => {}
            }
        }
        if self.insert_breaks && sql.starts_with("INSERT") {
            if !self.transactions || !self.open {
                self.saved = self.now.clone();
            }
            return Err(sqlly_core::StudioError::QueryExecution(
                "injected insert failure".into(),
            ));
        }
        let ddl = sql.starts_with("CREATE") || sql.starts_with("TRUNCATE");
        let ends = matches!(self.db, DatabaseType::MySql | DatabaseType::YugabyteDb);
        if ddl && (ends || !self.version.is_empty()) {
            self.open = false;
        }
        let commits = ddl && self.db == DatabaseType::Oracle;
        if commits || !self.open || !self.transactions {
            self.saved = self.now.clone();
        }
        Ok(0)
    }

    async fn query(&mut self, sql: &str) -> StudioResult<Vec<Vec<CellValue>>> {
        if sql == "SELECT version()" && !self.version.is_empty() {
            return Ok(vec![vec![CellValue::String(self.version.into())]]);
        }
        if !sql.contains("ENGINES") {
            return Ok(Vec::new());
        }
        let yes = self.transactions && !(self.trigger && sql.contains("TRIGGERS"));
        Ok(vec![vec![CellValue::I64(yes.into())]])
    }

    async fn begin(&mut self) -> StudioResult<()> {
        self.open = true;
        Ok(())
    }

    async fn commit(&mut self) -> StudioResult<()> {
        self.saved = self.now.clone();
        self.open = false;
        Ok(())
    }

    async fn rollback(&mut self) -> StudioResult<()> {
        if self.rollback_fails {
            return Err(sqlly_core::StudioError::QueryExecution(
                "connection lost".into(),
            ));
        }
        self.now = self.saved.clone();
        self.open = false;
        Ok(())
    }
}

impl FakeTarget {
    /// Every table starts with two rows.
    fn new(db: DatabaseType, transactions: bool, trigger: bool, stop_at: &'static str) -> Self {
        let tables = ["ta_done", "tb_stop", "tc_later"].map(|name| (name, 2));
        Self {
            db,
            transactions,
            trigger,
            rollback_fails: false,
            insert_breaks: false,
            version: "",
            open: false,
            stop_at,
            cancel: TransferCancel::default(),
            saved: tables.to_vec(),
            now: tables.to_vec(),
        }
    }

    async fn run(&mut self, mode: TransferMode, tables: &[&str], rows: usize) -> TransferOutcome {
        let services = services(Arc::new(FakeQueryExecutor {
            total_rows: rows,
            cancel_flag: Arc::new(AtomicBool::new(false)),
        }));
        let plan = TransferPlan {
            // Never taken for the target itself.
            source: DatabaseType::Sqlite,
            target: self.db,
            target_schema: None,
            mode,
            casing: NameCasing::AsIs,
            tables: tables.iter().map(|name| three_col_table(name)).collect(),
        };
        let (tx, mut events) = mpsc::channel(64);
        let drain = tokio::spawn(async move { while events.recv().await.is_some() {} });
        let cancel = self.cancel.clone();
        let outcome = run_transfer(&services, &test_profile(), self, &plan, tx, cancel).await;
        drain.await.unwrap();
        assert_eq!(self.cancel.is_requested(), !self.insert_breaks);
        assert_eq!(outcome.error.is_some(), self.insert_breaks, "{outcome:?}");
        outcome
    }

    fn rows(&self, table: &str) -> u64 {
        let found = self.saved.iter().find(|(name, _)| *name == table);
        found.expect("a table").1
    }
}

fn warns(outcome: &TransferOutcome, text: &str) -> bool {
    outcome.warnings.iter().any(|w| w.contains(text))
}

/// Stop just before a table is saved takes the table back only where that
/// brings back what was there. Elsewhere the table is finished and listed,
/// and the transfer stops before the next one.
#[tokio::test]
async fn stop_before_saving_never_loses_more_than_finishing_would() {
    use DatabaseType::{ClickHouse, MySql, Oracle, SqlServer, YugabyteDb};
    use TransferMode::{Append, CreateTable, TruncateThenInsert, UpsertOnPrimaryKey};
    const NO_TRIGGER: bool = false;
    // Engine, its transactions, delete trigger, mode, rows of the source,
    // when Stop comes, and the rows of a table that is finished all the same.
    let cases = [
        (
            SqlServer,
            true,
            NO_TRIGGER,
            TruncateThenInsert,
            1,
            "INSERT",
            None,
        ),
        (
            SqlServer,
            true,
            NO_TRIGGER,
            TruncateThenInsert,
            0,
            "TRUNCATE",
            None,
        ),
        (
            MySql,
            true,
            NO_TRIGGER,
            TruncateThenInsert,
            1,
            "INSERT",
            None,
        ),
        (
            MySql,
            true,
            NO_TRIGGER,
            TruncateThenInsert,
            0,
            "DELETE",
            None,
        ),
        (MySql, true, NO_TRIGGER, Append, 1, "INSERT", None),
        (Oracle, true, NO_TRIGGER, Append, 1, "INSERT", None),
        // Emptying or creating can't be undone.
        (
            Oracle,
            true,
            NO_TRIGGER,
            TruncateThenInsert,
            1,
            "INSERT",
            Some(1),
        ),
        (
            Oracle,
            true,
            NO_TRIGGER,
            TruncateThenInsert,
            0,
            "TRUNCATE",
            Some(0),
        ),
        (Oracle, true, NO_TRIGGER, CreateTable, 1, "INSERT", Some(1)),
        (MySql, true, true, TruncateThenInsert, 1, "INSERT", Some(1)),
        (
            MySql,
            true,
            true,
            TruncateThenInsert,
            0,
            "TRUNCATE",
            Some(0),
        ),
        (MySql, true, NO_TRIGGER, CreateTable, 1, "INSERT", Some(1)),
        (
            YugabyteDb,
            true,
            NO_TRIGGER,
            TruncateThenInsert,
            1,
            "INSERT",
            Some(1),
        ),
        (YugabyteDb, true, NO_TRIGGER, Append, 1, "INSERT", None),
        (
            YugabyteDb,
            true,
            NO_TRIGGER,
            CreateTable,
            1,
            "INSERT",
            Some(1),
        ),
        (
            SqlServer,
            true,
            NO_TRIGGER,
            UpsertOnPrimaryKey,
            1,
            "MERGE",
            None,
        ),
        (
            Oracle,
            true,
            NO_TRIGGER,
            UpsertOnPrimaryKey,
            1,
            "MERGE",
            None,
        ),
        (
            MySql,
            true,
            NO_TRIGGER,
            UpsertOnPrimaryKey,
            1,
            "INSERT",
            None,
        ),
        (
            MySql,
            false,
            NO_TRIGGER,
            UpsertOnPrimaryKey,
            1,
            "INSERT",
            Some(3),
        ),
        // Nothing can.
        (
            MySql,
            false,
            NO_TRIGGER,
            TruncateThenInsert,
            1,
            "INSERT",
            Some(1),
        ),
        (MySql, false, NO_TRIGGER, Append, 1, "INSERT", Some(3)),
        (
            ClickHouse,
            false,
            NO_TRIGGER,
            TruncateThenInsert,
            1,
            "INSERT",
            Some(1),
        ),
        (ClickHouse, false, NO_TRIGGER, Append, 1, "INSERT", Some(3)),
        (
            ClickHouse,
            false,
            NO_TRIGGER,
            CreateTable,
            1,
            "INSERT",
            Some(1),
        ),
    ];
    for (db, transactions, trigger, mode, rows, stop_at, finished) in cases {
        for tables in [&["tb_stop"][..], &["ta_done", "tb_stop", "tc_later"][..]] {
            let mut target = FakeTarget::new(db, transactions, trigger, stop_at);
            let outcome = target.run(mode, tables, rows).await;
            let case = format!("{db:?}, {mode:?}, {stop_at}, {tables:?}: {outcome:?}");

            let listed: Vec<_> = outcome.tables.iter().map(|(name, _)| &**name).collect();
            let mut expected = Vec::new();
            if tables.len() > 1 {
                expected.push("dbo.ta_done");
                assert_eq!(target.rows("tc_later"), 2, "{case}");
            }
            if finished.is_some() {
                expected.push("dbo.tb_stop");
            }
            assert_eq!(listed, expected, "{case}");
            assert_eq!(target.rows("tb_stop"), finished.unwrap_or(2), "{case}");
            // With every table copied nothing was stopped, and it says why.
            let all = listed.len() == tables.len();
            assert_eq!(outcome.cancelled, !all, "{case}");
            assert_eq!(warns(&outcome, "Stop came"), finished.is_some(), "{case}");
            assert!(!warns(&outcome, "already written ("), "{case}");
            let unsure = warns(&outcome, "can't count on a rollback");
            let nothing = !transactions || db == YugabyteDb && finished.is_some();
            assert_eq!(unsure, nothing, "{case}");
        }
    }
}

/// In the middle of a long table Stop does not wait for the rest, and rows
/// that stay are not kept quiet.
#[tokio::test]
async fn stop_within_a_table_says_which_rows_stay() {
    for (db, transactions) in [
        (DatabaseType::ClickHouse, false),
        (DatabaseType::MySql, false),
        (DatabaseType::MySql, true),
        (DatabaseType::SqlServer, true),
    ] {
        let mut target = FakeTarget::new(db, transactions, false, "INSERT");
        let outcome = target.run(TransferMode::Append, &["tb_stop"], 2350).await;
        let case = format!("{db:?}, transactions: {transactions}: {outcome:?}");
        assert!(outcome.cancelled, "{case}");
        assert!(outcome.tables.is_empty(), "{case}");
        let written = target.rows("tb_stop") - 2;
        assert!(written < 2350, "{case}");
        assert_eq!(written > 0, !transactions, "{case}");
        let text = format!("already written (at least {written})");
        assert_eq!(warns(&outcome, &text), !transactions, "{case}");
    }
}

#[tokio::test]
async fn a_failed_rollback_after_stop_is_not_kept_quiet() {
    let mut target = FakeTarget::new(DatabaseType::SqlServer, true, false, "INSERT");
    target.rollback_fails = true;
    let outcome = target
        .run(TransferMode::TruncateThenInsert, &["tb_stop"], 1)
        .await;
    assert!(outcome.cancelled && outcome.tables.is_empty());
    assert!(warns(&outcome, "could not confirm"), "{outcome:?}");
    assert!(warns(&outcome, "connection lost"), "{outcome:?}");
}

/// Stop while the table is made: whether it stays is not known everywhere.
#[tokio::test]
async fn an_uncertain_new_table_is_not_promised() {
    for (db, firm) in [
        (DatabaseType::ClickHouse, false),
        (DatabaseType::Oracle, true),
    ] {
        let mut target = FakeTarget::new(db, db == DatabaseType::Oracle, false, "CREATE");
        let mode = TransferMode::CreateTable;
        let outcome = target.run(mode, &["tb_stop"], 1).await;
        assert!(outcome.cancelled, "{outcome:?}");
        let maybe = warns(&outcome, "the new table may stay in the target");
        let sure = warns(&outcome, "the new table stays in the target");
        assert_eq!((maybe, sure), (!firm, firm), "{outcome:?}");
    }
}

/// The first insert may have been written in part before it failed.
#[tokio::test]
async fn a_failed_first_insert_says_that_rows_may_stay() {
    for (db, transactions) in [
        (DatabaseType::ClickHouse, false),
        (DatabaseType::SqlServer, true),
    ] {
        let mut target = FakeTarget::new(db, transactions, false, "never");
        target.insert_breaks = true;
        let outcome = target.run(TransferMode::Append, &["tb_stop"], 1).await;
        let said = warns(&outcome, "some rows may already have been written");
        assert_eq!(said, !transactions, "{db:?}: {outcome:?}");
        assert!(!warns(&outcome, "at least"), "{db:?}: {outcome:?}");
    }
}

/// Saved as PostgreSQL, but by its version text a server where TRUNCATE ends
/// the transaction.
#[tokio::test]
async fn a_server_behind_a_postgres_connection_is_recognised() {
    for version in [
        "CockroachDB CCL v25.2.0 (x86_64-pc-linux-gnu, built 2025/05/09, go1.23.7)",
        "PostgreSQL 15.2-YB-2025.1.0.0-b0 on x86_64-pc-linux-gnu, 64-bit",
    ] {
        let mut target = FakeTarget::new(DatabaseType::Postgres, true, false, "INSERT");
        target.version = version;
        let mode = TransferMode::TruncateThenInsert;
        let outcome = target.run(mode, &["tb_stop", "tc_later"], 1).await;
        assert!(outcome.cancelled, "{outcome:?}");
        assert_eq!(outcome.tables, [("dbo.tb_stop".to_string(), 1)]);
        assert_eq!(target.rows("tb_stop"), 1);
        assert_eq!(target.rows("tc_later"), 2);
        assert!(warns(&outcome, "emptied with TRUNCATE"), "{outcome:?}");
        assert!(warns(&outcome, "can't count on a rollback"), "{outcome:?}");
    }
}

/// Creating the table can't be undone there, only its rows.
#[tokio::test]
async fn stop_within_a_new_table_says_that_it_stays() {
    for (db, stays) in [
        (DatabaseType::Oracle, true),
        (DatabaseType::MySql, true),
        (DatabaseType::SqlServer, false),
    ] {
        let mut target = FakeTarget::new(db, true, false, "INSERT");
        let mode = TransferMode::CreateTable;
        let outcome = target.run(mode, &["tb_stop"], 2350).await;
        assert!(outcome.cancelled && outcome.tables.is_empty());
        let said = warns(&outcome, "the new table stays in the target, without rows");
        assert_eq!(said, stays, "{db:?}: {outcome:?}");
        if stays {
            assert_eq!(target.rows("tb_stop"), 0, "{db:?}");
        }
    }
}

#[tokio::test]
async fn a_failed_rollback_after_an_error_is_not_kept_quiet() {
    let mut target = FakeTarget::new(DatabaseType::SqlServer, true, false, "never");
    target.insert_breaks = true;
    target.rollback_fails = true;
    let outcome = target.run(TransferMode::Append, &["tb_stop"], 1).await;
    assert!(warns(&outcome, "could not confirm"), "{outcome:?}");
}
