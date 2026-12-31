use std::sync::{Arc, Mutex};

use sqlly_core::{
    CellValue, ConnectionProfile, DatabaseType, SecretProvider, SecretRef, StudioResult,
};
use sqlly_engines::tds::TdsClient;
use sqlly_engines::tds::test_server::{Seen, connected};

use super::{Ended, after_commit, commit, is_not_saved, open};
use crate::RowEditingService;
use crate::row_editing::{
    BatchOutcome, BatchRequest, DefaultRowEditingService, DeleteRowOutcome, DeleteRowRequest,
    InsertRowOutcome, InsertRowRequest, StagedBatch, StagedOp, TableTarget, UpdateRowOutcome,
    UpdateRowRequest,
};
use crate::tds_pool::{ROW_EDIT_LANE, TdsPool};
use crate::transfer::plan::{
    NameCasing, TransferColumn, TransferMode, TransferPlan, TransferTable,
};
use crate::transfer::run::{TransferCancel, run_transfer};
use crate::transfer::sink::open_sink;

/// The connections that [`open`] hands out here, by profile.
static PREPARED: Mutex<Vec<(ConnectionProfile, TdsClient)>> = Mutex::new(Vec::new());

pub(super) fn prepared(profile: &ConnectionProfile) -> Option<TdsClient> {
    let mut all = PREPARED.lock().unwrap();
    let at = all.iter().position(|(of, _)| of.id == profile.id)?;
    Some(all.remove(at).1)
}

/// A profile whose next connection has run `startup`.
async fn started_with(startup: &str) -> (ConnectionProfile, Arc<Mutex<Seen>>) {
    let mut profile = ConnectionProfile::sql_login("t", "127.0.0.1", "sa", secret());
    profile.auto_wrap_rollback = false;
    let (mut client, seen) = connected().await;
    super::execute_batch_on_client(&mut client, startup)
        .await
        .unwrap();
    let mut all = PREPARED.lock().unwrap();
    all.push((profile.clone(), client));
    (profile, seen)
}

/// On this connection every statement begins a transaction.
async fn implicit() -> (ConnectionProfile, Arc<Mutex<Seen>>) {
    started_with("SET IMPLICIT_TRANSACTIONS ON").await
}

fn secret() -> SecretRef {
    SecretRef {
        provider: SecretProvider::InMemory,
        key: String::new(),
    }
}

fn target() -> TableTarget {
    TableTarget {
        schema: "dbo".into(),
        table: "t".into(),
    }
}

fn one(column: &str) -> Vec<(String, CellValue)> {
    vec![(column.into(), CellValue::I64(1))]
}

fn update() -> UpdateRowRequest {
    UpdateRowRequest {
        target: target(),
        key: one("id"),
        rowversion: None,
        changes: one("n"),
        original_values: one("n"),
        expressions: Vec::new(),
    }
}

fn delete() -> DeleteRowRequest {
    DeleteRowRequest {
        target: target(),
        key: one("id"),
        rowversion: None,
        original_values: Vec::new(),
    }
}

/// How often the server saved something, and what is still open.
fn state(seen: &Mutex<Seen>) -> (usize, i32) {
    let seen = seen.lock().unwrap();
    (seen.committed, seen.open)
}

#[tokio::test]
async fn an_edited_row_is_saved_with_implicit_transactions_on() {
    let (profile, seen) = implicit().await;
    let service = DefaultRowEditingService::new(TdsPool::new());
    // On one connection, so that a leftover of one edit would meet the next.
    let updated = service.update_row(&profile, update()).await.unwrap();
    assert!(matches!(updated, UpdateRowOutcome::Updated { .. }));
    assert_eq!(state(&seen), (1, 0));

    let insert = InsertRowRequest {
        target: target(),
        values: one("n"),
        expressions: Vec::new(),
    };
    let inserted = service.insert_row(&profile, insert).await.unwrap();
    assert!(matches!(inserted, InsertRowOutcome::Inserted { .. }));
    assert_eq!(state(&seen), (2, 0));

    let deleted = service.delete_row(&profile, delete()).await.unwrap();
    assert!(matches!(deleted, DeleteRowOutcome::Deleted));
    assert_eq!(state(&seen), (3, 0));

    let batch = StagedBatch {
        ops: vec![StagedOp::Delete {
            request: delete(),
            original_row: one("id"),
        }],
        ..Default::default()
    };
    let saved = service
        .apply_batch(&profile, BatchRequest { batch })
        .await
        .unwrap();
    assert!(matches!(saved, BatchOutcome::Committed { statements: 1 }));
    assert_eq!(state(&seen), (4, 0));
}

#[tokio::test]
async fn an_edit_that_stays_open_is_rolled_back_and_not_reported_as_saved() {
    let (profile, seen) = implicit().await;
    seen.lock().unwrap().keeps_implicit = true;
    let pool = TdsPool::new();
    let lane = TdsPool::pool_key(Some(ROW_EDIT_LANE), &profile);
    let service = DefaultRowEditingService::new(pool.clone());
    let error = service.update_row(&profile, update()).await.unwrap_err();
    assert!(is_not_saved(&error), "{error}");
    assert_eq!(state(&seen), (0, 0));
    // The connection was not kept for the next edit.
    assert!(pool.checkout(&lane).is_none());
}

/// The connection ends in place of the answer to the COMMIT, or the server
/// refuses it.
#[tokio::test]
async fn an_edit_whose_commit_got_no_answer_may_be_saved() {
    use sqlly_engines::tds::test_server::OnCommit;
    for (on_commit, may_be_saved) in [(OnCommit::Cut, true), (OnCommit::Refuse, false)] {
        let (profile, seen) = started_with("SET NOCOUNT ON").await;
        seen.lock().unwrap().on_commit = on_commit;
        let pool = TdsPool::new();
        let lane = TdsPool::pool_key(Some(ROW_EDIT_LANE), &profile);
        let service = DefaultRowEditingService::new(pool.clone());
        let batch = StagedBatch {
            ops: vec![StagedOp::Delete {
                request: delete(),
                original_row: one("id"),
            }],
            ..Default::default()
        };
        let error = service
            .apply_batch(&profile, BatchRequest { batch })
            .await
            .unwrap_err();
        assert_eq!(
            crate::row_editing::may_be_saved(&error),
            may_be_saved,
            "{error}"
        );
        assert_eq!(state(&seen).0, usize::from(may_be_saved));
        assert!(pool.checkout(&lane).is_none());
    }
}

/// Transfers two tables with one row each from a SQLite file. Everything the
/// target was sent, and what it saved.
async fn transfer(mode: TransferMode) -> (Vec<String>, (usize, i32)) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("source.db");
    let file = rusqlite::Connection::open(&path).unwrap();
    let mut source = ConnectionProfile::sql_login("s", path.to_string_lossy(), "", secret());
    source.database_type = DatabaseType::Sqlite;
    let mut plan = TransferPlan {
        source: DatabaseType::Sqlite,
        target: DatabaseType::SqlServer,
        target_schema: Some("dbo".into()),
        mode,
        casing: NameCasing::AsIs,
        tables: Vec::new(),
    };
    for name in ["first", "second"] {
        let sql =
            format!("CREATE TABLE {name} (id INTEGER PRIMARY KEY); INSERT INTO {name} VALUES (1)");
        file.execute_batch(&sql).unwrap();
        plan.tables.push(TransferTable {
            schema: None,
            name: name.into(),
            columns: vec![TransferColumn {
                name: "id".into(),
                source_type: "INTEGER".into(),
                nullable: false,
                is_identity: true,
                pk_ordinal: Some(1),
            }],
            depends_on: Vec::new(),
        });
    }
    let (profile, seen) = implicit().await;
    let mut sink = open_sink(&profile).await.unwrap();
    let services = crate::services::Services::new();
    let (progress, _events) = tokio::sync::mpsc::channel(64);
    let stop = TransferCancel::default();
    let outcome = run_transfer(&services, &source, &mut sink, &plan, progress, stop).await;
    assert_eq!(outcome.error, None, "{outcome:?}");
    assert_eq!(outcome.tables, [("first".into(), 1), ("second".into(), 1)]);
    let texts = seen.lock().unwrap().texts.clone();
    (texts, state(&seen))
}

/// Two tables are two transactions, and nothing is left for the end of the
/// connection to undo.
async fn saves_both_tables(mode: TransferMode, before_the_rows: &str) {
    let (texts, state) = transfer(mode).await;
    assert_eq!(state, (2, 0), "{texts:#?}");
    let sent = texts.iter().filter(|sql| sql.contains(before_the_rows));
    assert_eq!(sent.count(), 2, "{texts:#?}");
}

#[tokio::test]
async fn a_transfer_that_creates_its_tables_saves_them_with_their_rows() {
    saves_both_tables(TransferMode::CreateTable, "CREATE TABLE").await;
}

#[tokio::test]
async fn a_transfer_that_appends_saves_its_rows() {
    saves_both_tables(TransferMode::Append, "INSERT INTO").await;
}

#[tokio::test]
async fn a_transfer_that_replaces_the_rows_saves_the_new_ones() {
    saves_both_tables(TransferMode::TruncateThenInsert, "INSERT INTO").await;
}

#[tokio::test]
async fn a_masked_copy_is_saved_with_implicit_transactions_on() {
    let (profile, seen) = implicit().await;
    let mut session = crate::masked_copy::session::Session::open(&profile)
        .await
        .unwrap();
    session.execute("CREATE TABLE t (n int)").await.unwrap();
    assert_eq!(state(&seen).1, 0);
    session.execute("BEGIN TRANSACTION").await.unwrap();
    session.execute("INSERT INTO t VALUES (1)").await.unwrap();
    session.commit("COMMIT TRANSACTION").await.unwrap();
    assert_eq!(state(&seen), (1, 0));
}

#[tokio::test]
async fn a_new_connection_has_nothing_open() {
    let (profile, seen) = started_with("BEGIN TRANSACTION").await;
    let client = open(&profile).await.unwrap();
    assert!(!client.transaction_open());
    assert_eq!(state(&seen), (0, 0));
}

/// One change with a second level open around it.
async fn nested(
    seen: &Mutex<Seen>,
    profile: &ConnectionProfile,
    keeps_open: bool,
) -> StudioResult<()> {
    let mut client = open(profile).await.unwrap();
    for sql in [
        "BEGIN TRANSACTION",
        "BEGIN TRANSACTION",
        "UPDATE t SET n = 1",
    ] {
        super::execute_batch_on_client(&mut client, sql)
            .await
            .unwrap();
    }
    seen.lock().unwrap().keeps_open = keeps_open;
    commit(&mut client).await
}

#[tokio::test]
async fn not_saved_is_only_said_after_a_confirmed_rollback() {
    let (profile, seen) = started_with("SET NOCOUNT ON").await;
    let error = nested(&seen, &profile, false).await.unwrap_err();
    assert!(is_not_saved(&error), "{error}");
    assert_eq!(state(&seen), (0, 0));

    let (profile, seen) = started_with("SET NOCOUNT ON").await;
    let error = nested(&seen, &profile, true).await.unwrap_err();
    assert!(!is_not_saved(&error), "{error}");
    assert_eq!(
        error.message().key(),
        Some("services.query.errors.commit_not_confirmed")
    );
}

#[tokio::test]
async fn nothing_open_after_the_commit_is_saved() {
    let (profile, _seen) = started_with("SET NOCOUNT ON").await;
    let mut client = open(&profile).await.unwrap();
    assert_eq!(after_commit(&mut client).await, Ended::Saved);
}
