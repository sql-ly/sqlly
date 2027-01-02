use async_trait::async_trait;
use sqlly_core::{DatabaseType, StudioResult};
use tokio::sync::mpsc;

use super::*;
use crate::notebook_security::workspace_keys::MemoryWorkspaceKeys;
use crate::query::QueryHandle;

/// Sends `events` and closes the connection.
struct Canned(Vec<QueryEvent>);

#[async_trait]
impl QueryExecutor for Canned {
    async fn execute(&self, _: &ConnectionProfile, _: &str, _: usize) -> StudioResult<QueryHandle> {
        let (tx, events) = mpsc::channel(16);
        let list = self.0.clone();
        tokio::spawn(async move {
            for event in list {
                if tx.send(event).await.is_err() {
                    return;
                }
            }
        });
        Ok(QueryHandle {
            task_id: "pull".into(),
            events,
        })
    }

    async fn cancel(&self, _: &str) -> StudioResult<()> {
        Ok(())
    }
}

fn columns() -> QueryEvent {
    let column = |name: &str, data_type: &str| ResultColumn {
        name: name.into(),
        data_type: data_type.into(),
        nullable: true,
    };
    QueryEvent::ResultSet {
        index: 0,
        columns: vec![column("id", "int4"), column("password", "int4")],
    }
}

fn rows(ids: std::ops::Range<i64>) -> QueryEvent {
    QueryEvent::Rows {
        index: 0,
        rows: ids
            .map(|id| vec![CellValue::I64(id), CellValue::I64(4711)])
            .collect(),
    }
}

fn profile() -> ConnectionProfile {
    let mut profile = ConnectionProfile::sql_login(
        "Warehouse",
        "host",
        "me",
        sqlly_core::SecretRef {
            provider: sqlly_core::SecretProvider::InMemory,
            key: String::new(),
        },
    );
    profile.database_type = DatabaseType::Postgres;
    profile
}

fn request(sql: &str, max_rows: u64) -> PullRequest {
    PullRequest {
        profile: profile(),
        production: false,
        name: "people".into(),
        sql: sql.into(),
        max_rows,
    }
}

async fn open(root: &std::path::Path) -> Session {
    Session::open_with(
        root.to_path_buf(),
        true,
        Arc::new(MemoryWorkspaceKeys::default()),
    )
    .await
    .unwrap()
}

const SQL: &str = "SELECT id, password FROM people";

#[tokio::test(flavor = "multi_thread")]
async fn an_extract_is_masked_before_it_is_stored() {
    let root = tempfile::tempdir().unwrap();
    let session = open(root.path()).await;
    let cancel = CancellationToken::new();
    let done = QueryEvent::Completed { elapsed_ms: 1 };
    let pulled = session
        .pull(
            Arc::new(Canned(vec![columns(), rows(0..3), done])),
            request(SQL, 100),
            MaskingRules::default(),
            &cancel,
        )
        .await
        .unwrap();
    assert_eq!((pulled.extract.rows, pulled.extract.limited), (3, false));
    assert_eq!(pulled.extract.masked, ["password"]);
    // Rules off: what is on disk is still masked.
    let off = MaskingRules {
        enabled: false,
        ..MaskingRules::default()
    };
    let shown = session
        .query(
            "SELECT id, password FROM people ORDER BY id".into(),
            off,
            &cancel,
        )
        .await
        .unwrap();
    assert_eq!(
        shown.table.rows[2],
        [CellValue::I64(2), CellValue::String(MASKED.into())]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pull_stops_at_its_limit_and_says_so() {
    let root = tempfile::tempdir().unwrap();
    let session = open(root.path()).await;
    let pulled = session
        .pull(
            Arc::new(Canned(vec![columns(), rows(0..3), rows(3..9)])),
            request(SQL, 5),
            MaskingRules::default(),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!((pulled.extract.rows, pulled.extract.limited), (5, true));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_broken_pull_leaves_nothing() {
    let root = tempfile::tempdir().unwrap();
    let session = open(root.path()).await;
    let cancel = CancellationToken::new();
    let error = QueryEvent::Error {
        message: "gone".into(),
    };
    for events in [
        vec![columns(), rows(0..3)],
        vec![columns(), rows(0..3), error],
    ] {
        let result = session
            .pull(
                Arc::new(Canned(events)),
                request(SQL, 100),
                MaskingRules::default(),
                &cancel,
            )
            .await;
        assert!(result.is_err());
        assert!(
            session
                .preview("people", MaskingRules::default(), &cancel)
                .await
                .is_err()
        );
    }
}

#[tokio::test]
async fn a_pull_never_writes() {
    let root = tempfile::tempdir().unwrap();
    let session = open(root.path()).await;
    let result = session
        .pull(
            Arc::new(Canned(vec![])),
            request("DELETE FROM people", 100),
            MaskingRules::default(),
            &CancellationToken::new(),
        )
        .await;
    assert!(
        matches!(result, Err(LakeError::Message(m)) if m.key() == Some("workbench.lakehouse.pull_not_read"))
    );
}

fn csv_source(root: &std::path::Path) -> Source {
    let file = root.join("staff.csv");
    std::fs::write(&file, "id,secret_note\n1,hello\n").unwrap();
    new_source(
        &State::default(),
        Location::Local { path: file },
        Format::Csv,
        SignIn::None,
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_is_attached_and_its_sensitive_columns_hidden() {
    let root = tempfile::tempdir().unwrap();
    let session = open(root.path()).await;
    let cancel = CancellationToken::new();
    let source = csv_source(root.path());
    assert_eq!(source.name, "staff");
    session.connect(&source, None, &cancel).await.unwrap();
    for sql in [
        "SELECT * FROM staff",
        "SELECT id, upper(secret_note) AS harmless FROM staff",
    ] {
        let shown = session
            .query(sql.into(), MaskingRules::default(), &cancel)
            .await
            .unwrap();
        assert_eq!(
            shown.table.rows[0][1],
            CellValue::String(MASKED.into()),
            "{sql}"
        );
        assert_eq!(shown.masked.len(), 1, "{sql}");
    }
}

/// The text of an error, in full.
fn said(result: Result<impl std::fmt::Debug, LakeError>) -> String {
    result.unwrap_err().message().into_fallback()
}

#[test]
fn an_error_of_a_read_of_whole_rows_quotes_no_value() {
    let (rules, own) = (MaskingRules::default(), MaskingOverrides::default());
    let clean = |sql: &str| {
        let error = LakeError::other("invalid input: 'hello'".to_string());
        said(Err::<(), _>(without_values(
            error,
            DatabaseType::DuckDb,
            &rules,
            &own,
            sql,
        )))
    };
    assert!(!clean("SELECT s FROM staff s").contains("hello"));
    assert!(clean("SELECT s.city FROM staff s").contains("hello"));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_error_does_not_quote_a_masked_value() {
    let root = tempfile::tempdir().unwrap();
    let session = open(root.path()).await;
    let cancel = CancellationToken::new();
    let source = csv_source(root.path());
    session.connect(&source, None, &cancel).await.unwrap();
    let sql = "SELECT CAST(secret_note AS INTEGER) FROM staff";
    let error = said(
        session
            .query(sql.into(), MaskingRules::default(), &cancel)
            .await,
    );
    assert!(!error.contains("hello"), "{error}");

    for events in [
        vec![QueryEvent::Error {
            message: "invalid input: 'hello'".into(),
        }],
        vec![
            columns(),
            QueryEvent::Error {
                message: "invalid input: 'hello'".into(),
            },
        ],
    ] {
        let error = said(
            session
                .pull(
                    Arc::new(Canned(events)),
                    request(SQL, 100),
                    MaskingRules::default(),
                    &cancel,
                )
                .await,
        );
        assert!(!error.contains("hello"), "{error}");
    }
}

#[test]
fn an_error_does_not_quote_a_csv_line() {
    let error = LakeError::other(
        "CSV Error on Line: 3\nOriginal Line: 2,\"hello\nhello again\",x\nExpected 2",
    );
    let rules = MaskingRules::default();
    let shown = without_values(
        error,
        DatabaseType::DuckDb,
        &rules,
        &MaskingOverrides::default(),
        "SELECT id FROM staff",
    );
    assert_eq!(shown, LakeError::other("CSV Error on Line: 3"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pull_with_a_cut_value_keeps_nothing() {
    let root = tempfile::tempdir().unwrap();
    let session = open(root.path()).await;
    let cut = QueryEvent::TruncatedCells {
        index: 0,
        cells: vec![crate::query::TruncatedCell {
            row: 0,
            column: 0,
            total_len: 9_000,
            kind: crate::query::TruncatedKind::Text,
        }],
    };
    let done = QueryEvent::Completed { elapsed_ms: 1 };
    let result = session
        .pull(
            Arc::new(Canned(vec![columns(), rows(0..3), cut, done])),
            request(SQL, 100),
            MaskingRules::default(),
            &CancellationToken::new(),
        )
        .await;
    assert!(
        matches!(result, Err(LakeError::Message(m)) if m.key() == Some("workbench.lakehouse.pull_cut_value"))
    );
}

#[tokio::test]
async fn a_pull_takes_one_query() {
    let root = tempfile::tempdir().unwrap();
    let session = open(root.path()).await;
    let result = session
        .pull(
            Arc::new(Canned(vec![])),
            request("SELECT id FROM a; SELECT id FROM b", 100),
            MaskingRules::default(),
            &CancellationToken::new(),
        )
        .await;
    assert!(
        matches!(result, Err(LakeError::Message(m)) if m.key() == Some("workbench.lakehouse.pull_one_query"))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_production_pull_is_recorded_first_and_held_to_the_row_limit() {
    use crate::audit_trail::export::{Filter, newest};

    let root = tempfile::tempdir().unwrap();
    let mut session = open(root.path()).await;
    let trail = Trail::new(root.path().join("trail"));
    let rules = Rules {
        row_limit: Some(2),
        ..Rules::default()
    };
    rules.save_to(&trail, "test").unwrap();
    session.trail = trail.clone();
    let done = || {
        Arc::new(Canned(vec![
            columns(),
            rows(0..5),
            QueryEvent::Completed { elapsed_ms: 1 },
        ]))
    };
    let pull = |session: Session, production| {
        let request = PullRequest {
            production,
            ..request("SELECT id, password FROM people WHERE id < 4711", 100)
        };
        let executor = done();
        async move {
            let cancel = CancellationToken::new();
            session
                .pull(executor, request, MaskingRules::default(), &cancel)
                .await
        }
    };
    let entries = |trail: &Trail| newest(trail, &Filter::default(), 10).unwrap().entries;

    let before = entries(&trail).len();
    let whole = pull(session.clone(), false).await.unwrap().extract;
    assert_eq!((whole.rows, whole.limited), (5, false));
    assert_eq!(entries(&trail).len(), before);

    let held = pull(session.clone(), true).await.unwrap().extract;
    assert_eq!((held.rows, held.limited), (2, true));
    let written = entries(&trail);
    assert_eq!(written.len(), before + 1);
    let entry = &written[0].entry;
    assert_eq!(entry.action, AuditAction::Query);
    assert_eq!(entry.connection_name.as_deref(), Some("Warehouse"));
    assert!(
        !entry
            .sql_redacted
            .as_deref()
            .unwrap_or_default()
            .contains("4711")
    );

    // No log, no pull, and the extract from before stays.
    let file = root.path().join("file");
    std::fs::write(&file, "x").unwrap();
    session.trail = Trail::new(&file);
    let refused = pull(session.clone(), true).await;
    assert!(
        matches!(refused, Err(LakeError::Message(m)) if m.key() == Some("workbench.audit_trail.not_run"))
    );
    let cancel = CancellationToken::new();
    let kept = session
        .preview("people", MaskingRules::default(), &cancel)
        .await
        .unwrap();
    assert_eq!(kept.table.rows.len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_removed_source_is_signed_out() {
    let root = tempfile::tempdir().unwrap();
    let session = open(root.path()).await;
    let cancel = CancellationToken::new();
    let source = csv_source(root.path());
    session.connect(&source, None, &cancel).await.unwrap();
    assert!(session.signed_in.lock().unwrap().contains_key(&source.id));
    session.remove(&source.name).await.unwrap();
    assert!(session.signed_in.lock().unwrap().is_empty());
}

#[test]
fn one_bucket_has_one_sign_in() {
    let at = |endpoint: &str| SignIn::AccessKey {
        key_id: "AKIA".into(),
        region: "us-east-1".into(),
        endpoint: endpoint.into(),
        tls: true,
    };
    let place = |uri: &str| Location::parse(uri).unwrap();
    let source = new_source(
        &State::default(),
        place("s3://data/a/"),
        Format::Parquet,
        at("minio.local:9000"),
    );
    let state = State {
        sources: vec![source],
        ..State::default()
    };
    assert!(other_sign_in(&state, &place("s3://data/b/"), &at("")).is_some());
    assert!(other_sign_in(&state, &place("s3://data/b/"), &at("minio.local:9000")).is_none());
    assert!(other_sign_in(&state, &place("s3://data2/b/"), &at("")).is_none());
}

#[tokio::test]
async fn cloud_data_asks_for_extensions_and_the_store_edition_says_no() {
    let root = tempfile::tempdir().unwrap();
    let mut session = open(root.path()).await;
    let cancel = CancellationToken::new();
    let source = new_source(
        &State::default(),
        Location::parse("s3://b/t/").unwrap(),
        Format::Delta,
        SignIn::None,
    );
    assert_eq!(
        session.connect(&source, None, &cancel).await,
        Err(LakeError::ExtensionsNeeded(vec![
            Extension::Httpfs,
            Extension::Delta
        ]))
    );
    session.extensions_allowed = false;
    assert!(matches!(
        session.connect(&source, None, &cancel).await,
        Err(LakeError::Message(_))
    ));
}

#[test]
fn only_named_sources_are_connected() {
    let root = tempfile::tempdir().unwrap();
    let state = State {
        sources: vec![csv_source(root.path())],
        ..State::default()
    };
    assert_eq!(sources_in(&state, "SELECT * FROM STAFF").len(), 1);
    assert!(sources_in(&state, "SELECT 'staff'").is_empty());
    assert_eq!(
        relations_for(&state, "p")[0].origin,
        Origin::Files(String::new())
    );
}

#[test]
fn direct_file_reads_are_noticed() {
    for sql in [
        "SELECT * FROM read_csv('x')",
        "FROM 'a.parquet'",
        "SELECT * FROM delta_scan('/t')",
    ] {
        assert!(reads_files_directly(sql), "{sql}");
    }
    assert!(!reads_files_directly("SELECT id FROM orders"));
}

/// Before a sign-in is resolved and before extensions are asked for.
#[tokio::test]
async fn offline_cloud_storage_is_neither_browsed_nor_connected() {
    let root = tempfile::tempdir().unwrap();
    let session = open(root.path()).await;
    let _offline = sqlly_ai::outbound::OfflineHere::start();
    let cancel = CancellationToken::new();
    let source = new_source(
        &State::default(),
        Location::parse("s3://b/t/").unwrap(),
        Format::Delta,
        SignIn::GoogleHmac { key_id: "k".into() },
    );
    let said = LakeError::other(NotSent::Offline);
    assert_eq!(
        session.connect(&source, None, &cancel).await,
        Err(said.clone())
    );
    let browsed = session
        .browse(&source.location, &source.id, &source.sign_in, None)
        .await;
    assert_eq!(browsed, Err(said));
}
