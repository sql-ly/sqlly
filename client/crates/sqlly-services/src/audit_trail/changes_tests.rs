use std::sync::Mutex;

use sqlly_core::CellValue;
use tokio::sync::mpsc;

use super::*;
use crate::audit_trail::Trail;
use crate::audit_trail::export::{Filter, newest};
use crate::query::{QueryEvent, recorded_by_caller};
use crate::row_editing::StagedBatch;

/// Takes everything and notes what arrived.
#[derive(Default)]
struct Server {
    sent: Mutex<Vec<String>>,
    /// How every change ends, if not well.
    ends: Option<&'static str>,
    /// Scripts get one connection of their own.
    pins: bool,
    /// What the server is known to have done with a change that failed.
    failure: Option<RunFailure>,
    /// The answer to a COMMIT or ROLLBACK, and to a batch of rows, is lost.
    loses_ends: bool,
}

fn lost_commit<T>() -> StudioResult<T> {
    Err(StudioError::QueryExecutionMessage(
        DisplayMessage::new("services.query.errors.commit_unknown", "not known")
            .with_arg("detail", "gone"),
    ))
}

impl Server {
    fn note(&self, what: impl Into<String>) {
        self.sent.lock().unwrap().push(what.into());
    }

    fn sent(&self) -> Vec<String> {
        self.sent.lock().unwrap().clone()
    }
}

#[async_trait]
impl QueryExecutor for Server {
    fn run_failure(&self, _: &str) -> Option<RunFailure> {
        self.failure
    }

    async fn execute(
        &self,
        _: &ConnectionProfile,
        sql: &str,
        _: usize,
    ) -> StudioResult<QueryHandle> {
        self.note(sql);
        let (tx, events) = mpsc::channel(1);
        let end = match self.ends {
            Some("refused") => return unused(),
            Some("cancelled") => QueryEvent::Cancelled,
            Some("unseen") => QueryEvent::Started,
            Some(message) => QueryEvent::Error {
                message: message.into(),
            },
            None => QueryEvent::Completed { elapsed_ms: 1 },
        };
        let _ = tx.send(end).await;
        Ok(QueryHandle {
            task_id: "task".into(),
            events,
        })
    }

    async fn end_manual_transaction(
        &self,
        _: &ConnectionProfile,
        _: &str,
        end: TransactionEnd,
    ) -> StudioResult<TransactionEnded> {
        self.note(format!("{end:?}"));
        if self.loses_ends {
            return lost_commit();
        }
        Ok(TransactionEnded::Whole)
    }

    async fn open_script_session(
        &self,
        _: &ConnectionProfile,
        _: &str,
        _: bool,
    ) -> StudioResult<bool> {
        Ok(self.pins)
    }

    async fn close_script_session(
        &self,
        _: &ConnectionProfile,
        _: &str,
        commit: Option<bool>,
    ) -> StudioResult<bool> {
        self.note(format!("close {commit:?}"));
        if self.loses_ends {
            return Err(StudioError::Connection("gone".into()));
        }
        Ok(false)
    }

    async fn cancel(&self, _: &str) -> StudioResult<()> {
        Ok(())
    }
}

fn unused<T>() -> StudioResult<T> {
    Err(StudioError::NotImplemented("not part of this test"))
}

#[async_trait]
impl RowEditingService for Server {
    async fn open_session(
        &self,
        _: &ConnectionProfile,
        _: RowEditOpenRequest,
    ) -> StudioResult<RowEditOpenOutcome> {
        unused()
    }

    async fn open_insert_session(
        &self,
        _: &ConnectionProfile,
        _: RowEditOpenRequest,
    ) -> StudioResult<RowEditOpenOutcome> {
        unused()
    }

    async fn fetch_row(
        &self,
        _: &ConnectionProfile,
        _: &TableTarget,
        _: &[(String, CellValue)],
    ) -> StudioResult<Option<(Vec<String>, Vec<CellValue>)>> {
        unused()
    }

    async fn update_row(
        &self,
        _: &ConnectionProfile,
        _: UpdateRowRequest,
    ) -> StudioResult<UpdateRowOutcome> {
        self.note("update");
        Ok(UpdateRowOutcome::NoChanges)
    }

    async fn fk_search(
        &self,
        _: &ConnectionProfile,
        _: FkSearchRequest,
    ) -> StudioResult<FkSearchResult> {
        unused()
    }

    async fn fk_labels(
        &self,
        _: &ConnectionProfile,
        _: FkLabelRequest,
    ) -> StudioResult<FkLabelResult> {
        unused()
    }

    async fn related_rows(
        &self,
        _: &ConnectionProfile,
        _: RelatedRowsRequest,
    ) -> StudioResult<RelatedRowsResult> {
        unused()
    }

    async fn insert_row(
        &self,
        _: &ConnectionProfile,
        _: InsertRowRequest,
    ) -> StudioResult<InsertRowOutcome> {
        self.note("insert");
        unused()
    }

    async fn delete_row(
        &self,
        _: &ConnectionProfile,
        _: DeleteRowRequest,
    ) -> StudioResult<DeleteRowOutcome> {
        self.note("delete");
        Ok(DeleteRowOutcome::Deleted)
    }

    async fn apply_batch(
        &self,
        _: &ConnectionProfile,
        request: BatchRequest,
    ) -> StudioResult<BatchOutcome> {
        self.note("batch");
        if self.loses_ends {
            return lost_commit();
        }
        Ok(BatchOutcome::Committed {
            statements: request.batch.ops.len(),
        })
    }
}

/// A connection, its server and its log.
struct Desk {
    server: Arc<Server>,
    services: Services,
    profile: ConnectionProfile,
    trail: Trail,
    _dir: tempfile::TempDir,
}

fn desk_with(production: bool, writable: bool, server: Server) -> Desk {
    let dir = tempfile::tempdir().unwrap();
    let place = dir.path().join("log");
    if !writable {
        // A file where the folder should be.
        std::fs::write(&place, "x").unwrap();
    }
    let trail = Trail::new(&place);
    let log = trail.clone();
    let gate = Gate {
        is_production: Arc::new(move |_: &ConnectionProfile| production),
        write: Arc::new(move |entry: AuditEntry| log.append(entry).map(|_| ())),
    };
    let server = Arc::new(server);
    let mut services = Services::new();
    services.queries = server.clone();
    services.row_editing = server.clone();
    let mut profile = ConnectionProfile::sql_login(
        "shop",
        "localhost",
        "sa",
        sqlly_core::SecretRef {
            provider: sqlly_core::SecretProvider::InMemory,
            key: "pw".into(),
        },
    );
    profile.database_type = DatabaseType::Postgres;
    Desk {
        server,
        services: gate.around(services),
        profile,
        trail,
        _dir: dir,
    }
}

fn desk(production: bool, writable: bool) -> Desk {
    desk_with(production, writable, Server::default())
}

impl Desk {
    /// The entries, oldest first.
    fn log(&self) -> Vec<AuditEntry> {
        let page = newest(&self.trail, &Filter::default(), 100).unwrap();
        page.entries.into_iter().rev().map(|e| e.entry).collect()
    }

    async fn run(&self, sql: &str) -> Result<(), StudioError> {
        let queries = &self.services.queries;
        let mut handle = queries.execute(&self.profile, sql, 8).await?;
        while handle.events.recv().await.is_some() {}
        Ok(())
    }
}

fn is_refusal(error: &StudioError) -> bool {
    error.message().key() == Some("workbench.audit_trail.not_run")
}

fn target() -> TableTarget {
    TableTarget {
        schema: "public".into(),
        table: "people".into(),
    }
}

fn batch() -> BatchRequest {
    BatchRequest {
        batch: StagedBatch {
            target: Some(target()),
            key_columns: vec!["id".into()],
            ops: vec![
                StagedOp::Update(UpdateRowRequest {
                    target: target(),
                    key: vec![("id".into(), CellValue::I64(4711))],
                    rowversion: None,
                    changes: vec![("name".into(), CellValue::String("Ann Example".into()))],
                    original_values: Vec::new(),
                    expressions: Vec::new(),
                }),
                StagedOp::Insert(InsertRowRequest {
                    target: target(),
                    values: vec![("name".into(), CellValue::String("Bob Example".into()))],
                    expressions: Vec::new(),
                }),
            ],
        },
    }
}

#[tokio::test]
async fn a_change_on_production_is_on_record_before_it_is_sent() {
    let desk = desk(true, true);
    desk.run("UPDATE people SET name = 'Ann Example' WHERE id = 4711")
        .await
        .unwrap();
    let log = desk.log();
    assert_eq!(log.len(), 1);
    assert_eq!(log[0].action, AuditAction::Query);
    assert_eq!(log[0].connection_id, Some(desk.profile.id.0));
    let line = serde_json::to_string(&log[0]).unwrap();
    assert!(line.contains("UPDATE people"), "{line}");
    assert!(!line.contains("Ann") && !line.contains("4711"), "{line}");
    assert_eq!(desk.server.sent().len(), 1);
}

/// One entry for a change that worked, and a second one for any other, without
/// what the server said: that can hold a value.
#[tokio::test]
async fn a_change_that_does_not_end_well_gets_a_second_entry() {
    for (ends, second) in [
        (None, None),
        (Some("duplicate key (4711)"), Some("change failed")),
        (Some("refused"), Some("change failed")),
        (Some("cancelled"), Some("change cancelled")),
        (Some("unseen"), Some("change ended, outcome not known")),
    ] {
        let server = Server {
            ends,
            failure: Some(RunFailure::Answered),
            ..Server::default()
        };
        let desk = desk_with(true, true, server);
        let _ = desk
            .run("UPDATE people SET name = 'Ann' WHERE id = 1")
            .await;
        let mut log = desk.log();
        // The last one has nobody to wait for it.
        for _ in 0..400 {
            if log.len() > usize::from(second.is_some()) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            log = desk.log();
        }
        let subjects: Vec<_> = log.iter().filter_map(|e| e.subject.as_deref()).collect();
        let mut wanted = vec!["change sent"];
        wanted.extend(second);
        assert_eq!(subjects, wanted, "{ends:?}");
        assert_eq!(log[0].sql_sha256, log[log.len() - 1].sql_sha256);
        assert!(!serde_json::to_string(&log).unwrap().contains("4711"));
        // Reads have no entry, however they end.
        let _ = desk.run("SELECT name FROM people").await;
        assert_eq!(desk.log().len(), log.len());
    }
}

/// "Failed" is only for what the server refused.
#[tokio::test]
async fn a_lost_answer_is_not_recorded_as_a_failure() {
    const UNKNOWN: &str = "change ended, outcome not known";
    for failure in [Some(RunFailure::Unknown), None] {
        let server = Server {
            ends: Some("the connection was closed"),
            failure,
            ..Server::default()
        };
        let desk = desk_with(true, true, server);
        desk.run("DELETE FROM people").await.unwrap();
        let last = desk.log().pop().unwrap();
        assert_eq!(last.subject.as_deref(), Some(UNKNOWN), "{failure:?}");
    }

    let desk = desk_with(
        true,
        true,
        Server {
            loses_ends: true,
            ..Server::default()
        },
    );
    let (queries, on) = (&desk.services.queries, &desk.profile);
    for end in [TransactionEnd::Commit, TransactionEnd::Rollback] {
        assert!(
            queries
                .end_manual_transaction(on, "tab", end)
                .await
                .is_err()
        );
        let last = desk.log().pop().unwrap();
        assert_eq!(last.subject.as_deref(), Some(UNKNOWN));
    }
    let closed = queries.close_script_session(on, "script", Some(true)).await;
    assert!(closed.is_err());
    let last = desk.log().pop().unwrap();
    assert_eq!(last.subject.as_deref(), Some(UNKNOWN));

    let saved = desk.services.row_editing.apply_batch(on, batch()).await;
    assert!(saved.is_err());
    let last = desk.log().pop().unwrap().subject.unwrap();
    assert!(last.starts_with(UNKNOWN), "{last}");
}

#[tokio::test]
async fn a_row_that_was_not_changed_is_told_apart() {
    let desk = desk(true, true);
    let StagedOp::Update(request) = batch().batch.ops.remove(0) else {
        panic!("an update");
    };
    let rows = &desk.services.row_editing;
    rows.update_row(&desk.profile, request).await.unwrap();
    let last = desk.log().pop().unwrap();
    assert_eq!(
        last.subject.as_deref(),
        Some("nothing changed in \"public\".\"people\": update")
    );
}

#[tokio::test]
async fn a_change_that_cannot_be_recorded_is_not_sent() {
    let desk = desk(true, false);
    let queries = &desk.services.queries;
    let (on, sql) = (&desk.profile, "DELETE FROM people");
    for result in [
        queries.execute(on, sql, 8).await,
        queries.execute_in_session(on, None, sql, 8).await,
        queries.execute_full_values(on, None, sql, 8).await,
        queries.execute_exact_values(on, None, sql, 8).await,
        queries.execute_for_grid(on, None, sql, 8).await,
    ] {
        let Err(error) = result else {
            panic!("it was sent");
        };
        assert!(is_refusal(&error), "{error}");
        let kind = desk.profile.database_type.connection_kind();
        assert_eq!(RunFailure::of(&error, kind), RunFailure::NotSent);
    }
    assert!(desk.server.sent().is_empty());
}

#[tokio::test]
async fn reads_and_other_connections_are_left_alone() {
    let production = desk(true, false);
    production.run("SELECT name FROM people").await.unwrap();
    assert_eq!(production.server.sent().len(), 1);

    let test = desk(false, false);
    test.run("DELETE FROM people").await.unwrap();
    test.services
        .row_editing
        .apply_batch(&test.profile, batch())
        .await
        .unwrap();
    test.services
        .queries
        .end_manual_transaction(&test.profile, "tab", TransactionEnd::Commit)
        .await
        .unwrap();
    assert_eq!(
        test.server.sent(),
        ["DELETE FROM people", "batch", "Commit"]
    );

    let test = desk(false, true);
    test.run("DELETE FROM people").await.unwrap();
    assert!(test.log().is_empty());
}

#[tokio::test]
async fn staged_rows_are_recorded_without_their_values_or_not_saved() {
    let good = desk(true, true);
    let rows = &good.services.row_editing;
    rows.apply_batch(&good.profile, batch()).await.unwrap();
    let log = good.log();
    assert_eq!(log.len(), 1);
    assert_eq!(log[0].rows, Some(2));
    let subject = log[0].subject.clone().unwrap();
    assert!(subject.contains("\"public\".\"people\""), "{subject}");
    assert!(
        subject.contains("1 update, 1 insert, 0 delete"),
        "{subject}"
    );
    let line = serde_json::to_string(&log[0]).unwrap();
    assert!(
        !line.contains("Example") && !line.contains("4711"),
        "{line}"
    );

    let bad = desk(true, false);
    let rows = &bad.services.row_editing;
    let refused = rows.apply_batch(&bad.profile, batch()).await;
    assert!(is_refusal(&refused.unwrap_err()));
    for op in batch().batch.ops {
        let refused = match op {
            StagedOp::Update(request) => {
                let update = rows.update_row(&bad.profile, request).await;
                update.map(|_| ()).unwrap_err()
            }
            StagedOp::Insert(request) => {
                let insert = rows.insert_row(&bad.profile, request).await;
                insert.map(|_| ()).unwrap_err()
            }
            StagedOp::Delete { .. } => continue,
        };
        assert!(is_refusal(&refused), "{refused}");
    }
    let delete = DeleteRowRequest {
        target: target(),
        key: Vec::new(),
        rowversion: None,
        original_values: Vec::new(),
    };
    let refused = rows.delete_row(&bad.profile, delete).await;
    assert!(is_refusal(&refused.map(|_| ()).unwrap_err()));
    assert!(bad.server.sent().is_empty());
}

#[tokio::test]
async fn a_commit_without_a_record_leaves_the_transaction_and_a_rollback_goes_out() {
    let desk = desk(true, false);
    let queries = &desk.services.queries;
    let end = |end| queries.end_manual_transaction(&desk.profile, "tab", end);
    assert!(is_refusal(&end(TransactionEnd::Commit).await.unwrap_err()));
    assert!(
        desk.server.sent().is_empty(),
        "the transaction is still open"
    );
    end(TransactionEnd::Rollback).await.unwrap();
    assert_eq!(desk.server.sent(), ["Rollback"]);
}

#[tokio::test]
async fn a_script_without_a_record_of_its_commit_is_rolled_back() {
    let desk = desk(true, false);
    let queries = &desk.services.queries;
    let closed = queries
        .close_script_session(&desk.profile, "script", Some(true))
        .await;
    assert!(is_refusal(&closed.unwrap_err()));
    assert_eq!(desk.server.sent(), ["close Some(false)"]);
}

/// On an executor that cannot pin a connection the runner sends the COMMIT
/// itself, and the transaction must not stay open in the pool.
#[tokio::test]
async fn a_refused_commit_of_a_script_is_followed_by_a_rollback() {
    use crate::script_runner::run::{OnError, ScriptCancel, ScriptRunOptions, TransactionMode};
    let server = Arc::new(Server::default());
    let queries = RecordedQueries {
        inner: server.clone(),
        gate: Gate {
            is_production: Arc::new(|_: &ConnectionProfile| true),
            write: Arc::new(|entry: AuditEntry| match entry.sql_redacted.as_deref() {
                Some("COMMIT") => Err(AuditError::Busy),
                _ => Ok(()),
            }),
        },
    };
    let sql = "DELETE FROM people;";
    let options = ScriptRunOptions {
        dialect: sqlly_lang::sqlmodel::Dialect::Postgres,
        on_error: OnError::Stop,
        transaction: TransactionMode::Single,
        coalesce_inserts: false,
        session_key: "script".into(),
        coalesce_max_rows: 500,
        coalesce_max_bytes: 1024,
        definer: None,
    };
    let (progress, _seen) = mpsc::channel(32);
    let outcome = crate::run_script(
        &queries,
        &desk(true, true).profile,
        crate::ChunkReader::new(std::io::Cursor::new(sql.as_bytes().to_vec())),
        sql.len() as u64,
        &options,
        progress,
        ScriptCancel::new(),
        |_| Box::pin(async { crate::ErrorDecision::Stop }),
    )
    .await
    .unwrap();
    assert_eq!(
        outcome.transaction,
        crate::script_runner::run::ScriptTransaction::RolledBack
    );
    let sent = server.sent();
    assert!(!sent.iter().any(|sql| sql == "COMMIT"), "{sent:?}");
    assert_eq!(sent.last().map(String::as_str), Some("ROLLBACK"));
}

#[test]
fn only_statements_that_end_something_are_never_held_up() {
    use crate::admin::query_profiler::{ProfilerScope, drop_session_sql, new_session_name};
    for sql in [
        "ROLLBACK",
        "rollback;",
        "ROLLBACK TRANSACTION;",
        "ROLLBACK TRAN before_it",
        "ROLLBACK TO SAVEPOINT sqlly_script_run",
        "ROLLBACK WORK TO s1",
        "IF @@TRANCOUNT > 0 ROLLBACK TRANSACTION;",
        "REVERT",
        "RESET ROLE; ROLLBACK;",
        "UNLOCK TABLES",
        "SET SHOWPLAN_XML OFF",
        "SET IDENTITY_INSERT [dbo].[t] OFF",
    ] {
        assert!(only_ends(DatabaseType::SqlServer, sql), "{sql}");
    }
    for sql in [
        "",
        ";",
        "COMMIT",
        "ROLLBACK; DELETE FROM t",
        "ROLLBACK DELETE FROM t",
        "ROLLBACK -- x\nDELETE FROM t",
        "ROLLBACK PREPARED 'x'",
        "ROLLBACK AND CHAIN",
        "REVERT DELETE FROM t",
        "SET SHOWPLAN_XML ON",
        "SET IDENTITY_INSERT t ON",
        "DROP EVENT SESSION [audit] ON SERVER",
    ] {
        assert!(!only_ends(DatabaseType::SqlServer, sql), "{sql}");
    }
    assert!(only_ends(DatabaseType::Redis, "DISCARD"));
    assert!(!only_ends(DatabaseType::Redis, "DEL k"));
    for scope in [ProfilerScope::Server, ProfilerScope::Database] {
        let drop = drop_session_sql(scope, &new_session_name());
        assert!(only_ends(DatabaseType::SqlServer, &drop), "{drop}");
        let more = format!("{drop}\nDROP TABLE t;");
        assert!(!only_ends(DatabaseType::SqlServer, &more), "{more}");
    }
}

#[tokio::test]
async fn a_rollback_is_sent_without_waiting_for_its_record() {
    let desk = desk(true, false);
    desk.run("ROLLBACK").await.unwrap();
    assert_eq!(desk.server.sent(), ["ROLLBACK"]);
}

#[tokio::test]
async fn a_caller_that_records_for_itself_leaves_one_entry() {
    let desk = desk(true, true);
    let direct = recorded_by_caller(&desk.services.queries);
    let sql = "DELETE FROM people";
    direct.execute(&desk.profile, sql, 8).await.unwrap();
    assert!(desk.log().is_empty());
    assert_eq!(desk.server.sent(), [sql]);
    // Without a recording executor it is the same one.
    let plain: Arc<dyn QueryExecutor> = desk.server.clone();
    assert!(Arc::ptr_eq(&plain, &recorded_by_caller(&plain)));
}

#[test]
fn services_are_wrapped_once() {
    let wrap = |services| recorded(services, Arc::new(|_: &ConnectionProfile| true));
    let once = wrap(Services::new());
    assert!(once.queries.recorded_by_caller().is_some());
    let twice = wrap(once.clone());
    assert!(Arc::ptr_eq(&once.queries, &twice.queries));
}
