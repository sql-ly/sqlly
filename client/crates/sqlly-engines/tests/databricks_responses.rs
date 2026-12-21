//! Databricks driver against replies in the documented shapes, through a
//! loopback HTTP server. No live workspace was ever used: these tests show
//! that the driver follows the documentation, not that the service does.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use arrow::array::{Int64Array, RecordBatch, StringArray};
use arrow::datatypes::{DataType, Field, Schema};
use arrow::ipc::writer::StreamWriter;
use futures::FutureExt;
use serde_json::Value;
use sqlly_core::warehouse::{DatabricksSettings, WarehouseSettings};
use sqlly_core::{
    AuthenticationType, CellValue, ConnectionProfile, DatabaseType, EventBus, EventPayload,
    SecretProvider, SecretRef, StudioError,
};
use sqlly_engines::databricks::{self, CancelOutcome, DatabricksClient};
use sqlly_intel::metadata::databricks_dialect::CatalogRequest;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const TOKEN: &str = "dapi-test-token";

fn fixture(name: &str) -> String {
    let path = format!(
        "{}/tests/fixtures/databricks/{name}",
        env!("CARGO_MANIFEST_DIR")
    );
    std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("{path}: {e}"))
        .replace("\r\n", "\n")
}

#[derive(Debug, Clone)]
struct Seen {
    /// `GET /path?query`.
    line: String,
    headers: String,
    body: Value,
}

enum Reply {
    Text(u16, String),
    Bytes(Vec<u8>),
    /// Hold the request without answering.
    Hang,
    /// Close the connection without answering.
    Drop,
}

/// Answers a fixture, with the server's own address filled in.
fn ok(name: &str) -> Reply {
    Reply::Text(200, fixture(name))
}

type Route = Arc<dyn Fn(&str, &[Seen]) -> Reply + Send + Sync>;
type Log = Arc<Mutex<Vec<Seen>>>;

/// The route gets `METHOD /path?query` and the requests before this one.
async fn serve(route: impl Fn(&str, &[Seen]) -> Reply + Send + Sync + 'static) -> (String, Log) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let log = Log::default();
    let route: Route = Arc::new(route);
    let (server_log, server_base) = (log.clone(), base.clone());
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            tokio::spawn(answer(
                socket,
                route.clone(),
                server_log.clone(),
                server_base.clone(),
            ));
        }
    });
    (base, log)
}

async fn answer(mut socket: tokio::net::TcpStream, route: Route, log: Log, base: String) {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        let n = socket.read(&mut chunk).await.unwrap_or(0);
        if n == 0 {
            return;
        }
        buffer.extend_from_slice(&chunk[..n]);
        if let Some(i) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
    };
    let headers = String::from_utf8_lossy(&buffer[..header_end]).to_string();
    let length: usize = headers
        .lines()
        .filter_map(|l| l.split_once(':'))
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .map_or(0, |(_, length)| length.trim().parse().unwrap());
    while buffer.len() < header_end + length {
        let n = socket.read(&mut chunk).await.unwrap_or(0);
        if n == 0 {
            return;
        }
        buffer.extend_from_slice(&chunk[..n]);
    }
    let line = headers
        .lines()
        .next()
        .and_then(|l| l.strip_suffix(" HTTP/1.1"))
        .unwrap_or_default()
        .to_string();
    let reply = {
        let mut log = log.lock().unwrap();
        let reply = route(&line, &log);
        log.push(Seen {
            line,
            headers,
            body: serde_json::from_slice(&buffer[header_end..]).unwrap_or(Value::Null),
        });
        reply
    };
    let (status, body) = match reply {
        Reply::Text(status, text) => (status, text.replace("__BASE__", &base).into_bytes()),
        Reply::Bytes(bytes) => (200, bytes),
        Reply::Hang => {
            tokio::time::sleep(Duration::from_secs(60)).await;
            return;
        }
        Reply::Drop => return,
    };
    let head = format!(
        "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = socket.write_all(head.as_bytes()).await;
    let _ = socket.write_all(&body).await;
    let _ = socket.shutdown().await;
}

fn lines(log: &Log) -> Vec<String> {
    log.lock().unwrap().iter().map(|s| s.line.clone()).collect()
}

fn submits(log: &Log) -> Vec<Value> {
    log.lock()
        .unwrap()
        .iter()
        .filter(|s| s.line == SUBMIT)
        .map(|s| s.body.clone())
        .collect()
}

const SUBMIT: &str = "POST /api/2.0/sql/statements";
const STATUS: &str = "GET /api/2.0/sql/statements/01ef-a";
const CANCEL: &str = "POST /api/2.0/sql/statements/01ef-a/cancel";
const WAREHOUSE: &str = "GET /api/2.0/sql/warehouses/wh1";

fn profile(start_without_asking: bool) -> ConnectionProfile {
    let mut profile = ConnectionProfile::sql_login(
        "Databricks",
        "dbc-1.cloud.databricks.com",
        "",
        SecretRef::empty_in_memory(),
    );
    profile.database_type = DatabaseType::Databricks;
    profile.database = Some("main".to_string());
    profile.authentication = AuthenticationType::AuthToken {
        secret_ref: SecretRef {
            provider: SecretProvider::InMemory,
            key: TOKEN.to_string(),
        },
    };
    profile.warehouse = Some(WarehouseSettings::Databricks(DatabricksSettings {
        warehouse_id: "wh1".to_string(),
        schema: Some("sales".to_string()),
        start_without_asking,
    }));
    profile
}

async fn client(profile: &ConnectionProfile, url: &str) -> DatabricksClient {
    databricks::open_client_for_tests(profile, url)
        .await
        .unwrap_or_else(|e| panic!("{e}"))
}

/// Run `sql` and return its outcome with every event.
async fn run(
    client: &DatabricksClient,
    profile: &ConnectionProfile,
    sql: &str,
) -> (Result<(), StudioError>, Vec<EventPayload>) {
    let bus = EventBus::new(4096);
    let mut sub = bus.subscribe();
    let outcome = databricks::execute_on_client(client, profile, sql, &bus, None).await;
    let mut events = Vec::new();
    while let Ok(event) = sub.try_recv() {
        events.push(event.payload);
    }
    (outcome, events)
}

fn rows(events: &[EventPayload]) -> Vec<Vec<CellValue>> {
    events
        .iter()
        .filter_map(|e| match e {
            EventPayload::Rows { rows, .. } => Some(rows.clone()),
            _ => None,
        })
        .flatten()
        .collect()
}

fn s(text: &str) -> CellValue {
    CellValue::String(text.to_string())
}

fn arrow_file(ids: Vec<i64>, names: Vec<Option<&str>>) -> Vec<u8> {
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, true),
        Field::new("name", DataType::Utf8, true),
    ]));
    let batch = RecordBatch::try_new(
        schema.clone(),
        vec![
            Arc::new(Int64Array::from(ids)),
            Arc::new(StringArray::from(names)),
        ],
    )
    .unwrap();
    let mut file = Vec::new();
    let mut writer = StreamWriter::try_new(&mut file, &schema).unwrap();
    writer.write(&batch).unwrap();
    writer.finish().unwrap();
    drop(writer);
    file
}

/// A workspace whose statement succeeds with two linked result files.
fn happy(line: &str, seen: &[Seen]) -> Reply {
    match line {
        WAREHOUSE => ok("warehouse_running.json"),
        SUBMIT => ok("submit_pending.json"),
        STATUS if !seen.iter().any(|s| s.line == STATUS) => ok("status_running.json"),
        STATUS => ok("status_links.json"),
        "GET /api/2.0/sql/statements/01ef-a/result/chunks/1" => ok("chunk_1.json"),
        _ if line.starts_with("GET /storage/chunk0") => {
            Reply::Bytes(arrow_file(vec![1, i64::MAX], vec![Some("a"), None]))
        }
        _ if line.starts_with("GET /storage/chunk1") => {
            Reply::Bytes(arrow_file(vec![3], vec![Some("c")]))
        }
        _ if line.starts_with("GET /api/2.0/sql/history/queries") => ok("history.json"),
        _ => Reply::Text(404, "{}".to_string()),
    }
}

#[tokio::test]
async fn a_large_result_streams_from_links_that_never_see_the_token() {
    let (url, log) = serve(happy).await;
    let profile = profile(false);
    let client = client(&profile, &url).await;
    let (outcome, events) = run(&client, &profile, "SELECT id, name FROM orders").await;
    outcome.unwrap();
    assert_eq!(
        rows(&events),
        [
            vec![CellValue::I64(1), s("a")],
            vec![CellValue::I64(i64::MAX), CellValue::Null],
            vec![CellValue::I64(3), s("c")],
        ]
    );
    let stats = events
        .iter()
        .find_map(|e| match e {
            EventPayload::ServerStatistics { statistics, .. } => Some(statistics.clone()),
            _ => None,
        })
        .expect("statistics");
    assert_eq!(stats.request_id.as_deref(), Some("01ef-a"));
    assert_eq!(stats.server_duration_ms, Some(840.0));
    assert_eq!(stats.bytes_scanned, Some(4096));
    assert_eq!(stats.compute_name.as_deref(), Some("Shared"));
    assert_eq!(stats.cache_hit, Some(false));
    assert_eq!(stats.bytes_written, None, "not reported is not zero");
    assert!(stats.client_duration_ms.is_some());
    assert!(matches!(
        events.last(),
        Some(EventPayload::QueryCompleted { .. })
    ));

    let body = &submits(&log)[0];
    assert_eq!(body["warehouse_id"], "wh1");
    assert_eq!(body["catalog"], "main");
    assert_eq!(body["schema"], "sales");
    for seen in log.lock().unwrap().iter() {
        assert_eq!(
            seen.headers.contains(TOKEN),
            !seen.line.contains("/storage/"),
            "{}",
            seen.line
        );
    }
    assert!(!lines(&log).contains(&CANCEL.to_string()));
}

#[tokio::test]
async fn a_stopped_warehouse_is_a_question_and_nothing_is_sent() {
    for (reply, state) in [(200, "STOPPED"), (403, "UNKNOWN")] {
        let (url, log) = serve(move |line, _| match line {
            WAREHOUSE if reply == 200 => ok("warehouse_stopped.json"),
            WAREHOUSE => Reply::Text(403, fixture("error_permission.json")),
            _ => Reply::Text(500, "{}".to_string()),
        })
        .await;
        let profile = profile(false);
        let client = client(&profile, &url).await;
        let (outcome, _) = run(&client, &profile, "SELECT 1").await;
        let question = databricks::warehouse_start_required(&outcome.unwrap_err()).unwrap();
        assert_eq!(question.warehouse_id, "wh1");
        assert_eq!(question.state, state);
        assert_eq!(lines(&log), [WAREHOUSE]);
        let error = databricks::query_rows_on_client(&client, "SELECT 1")
            .await
            .unwrap_err();
        assert!(databricks::warehouse_start_required(&error).is_some());
        assert!(submits(&log).is_empty());
    }
}

#[tokio::test]
async fn after_a_yes_the_stopped_warehouse_is_used() {
    let (url, log) = serve(|line, seen| match line {
        WAREHOUSE => ok("warehouse_stopped.json"),
        _ => happy(line, seen),
    })
    .await;
    let profile = databricks::allow_warehouse_start(&profile(false));
    let client = client(&profile, &url).await;
    run(&client, &profile, "SELECT 1").await.0.unwrap();
    assert_eq!(submits(&log).len(), 1);
}

#[tokio::test]
async fn a_script_runs_in_order_and_use_is_applied_here() {
    let (url, log) = serve(|line, seen| match line {
        STATUS => ok("status_no_rows.json"),
        "GET /api/2.1/unity-catalog/schemas/dev.raw" => Reply::Text(200, "{}".to_string()),
        _ => happy(line, seen),
    })
    .await;
    let profile = profile(false);
    let client = client(&profile, &url).await;
    let (outcome, events) = run(
        &client,
        &profile,
        "INSERT INTO t VALUES (1);\nUSE dev.raw;\nINSERT INTO t VALUES (2)",
    )
    .await;
    outcome.unwrap();
    let submits = submits(&log);
    assert_eq!(submits.len(), 2);
    assert_eq!(submits[0]["catalog"], "main");
    assert_eq!(submits[0]["schema"], "sales");
    assert_eq!(submits[1]["catalog"], "dev");
    assert_eq!(submits[1]["schema"], "raw");
    assert!(
        events
            .iter()
            .any(|e| matches!(e, EventPayload::DatabaseChanged { name, .. } if name == "dev"))
    );
}

#[tokio::test]
async fn an_unknown_schema_in_use_is_an_error() {
    let (url, log) = serve(happy).await;
    let profile = profile(false);
    let client = client(&profile, &url).await;
    let (outcome, _) = run(&client, &profile, "USE nowhere; SELECT 1").await;
    assert!(matches!(
        outcome.unwrap_err(),
        StudioError::ObjectNotFound(name) if name == "main.nowhere"
    ));
    assert!(submits(&log).is_empty());
}

#[tokio::test]
async fn a_transaction_is_refused_before_anything_is_sent() {
    let (url, log) = serve(happy).await;
    let profile = profile(true);
    let client = client(&profile, &url).await;
    let (outcome, _) = run(
        &client,
        &profile,
        "BEGIN TRANSACTION; DELETE FROM t; ROLLBACK",
    )
    .await;
    assert!(matches!(
        outcome.unwrap_err(),
        StudioError::CapabilityNotSupportedMessage(_)
    ));
    assert!(lines(&log).is_empty());
}

#[tokio::test]
async fn a_failed_statement_shows_the_servers_text_and_its_place_in_the_script() {
    let (url, log) = serve(|line, seen| {
        let submitted = seen.iter().filter(|s| s.line == SUBMIT).count();
        match line {
            STATUS if submitted == 1 => ok("status_no_rows.json"),
            STATUS => ok("status_failed.json"),
            _ => happy(line, seen),
        }
    })
    .await;
    let profile = profile(false);
    let client = client(&profile, &url).await;
    let (outcome, _) = run(
        &client,
        &profile,
        "INSERT INTO t VALUES (1);\n\nSELECT nme FROM t;\nSELECT 3",
    )
    .await;
    let StudioError::QueryExecution(text) = outcome.unwrap_err() else {
        panic!("another kind of error");
    };
    assert!(
        text.contains("[UNRESOLVED_COLUMN.WITH_SUGGESTION]"),
        "{text}"
    );
    assert!(text.contains("line 3, column 8"), "{text}");
    assert_eq!(submits(&log).len(), 2, "the third statement must not run");
    assert!(!lines(&log).contains(&CANCEL.to_string()));
}

#[tokio::test]
async fn a_lost_submit_is_reported_as_unknown_and_not_repeated() {
    for reply in ["drop", "cut off", "server error"] {
        let (url, log) = serve(move |line, seen| match line {
            SUBMIT => match reply {
                "drop" => Reply::Drop,
                "cut off" => Reply::Text(200, r#"{"statement_id": "01"#.to_string()),
                _ => Reply::Text(502, "<html>Bad gateway</html>".to_string()),
            },
            _ => happy(line, seen),
        })
        .await;
        let profile = profile(false);
        let client = client(&profile, &url).await;
        let (outcome, _) = run(&client, &profile, "DELETE FROM t WHERE a = 1").await;
        let StudioError::QueryExecutionMessage(message) = outcome.unwrap_err() else {
            panic!("{reply}: another kind of error");
        };
        assert_eq!(message.key(), Some(databricks::RUN_UNKNOWN_KEY), "{reply}");
        assert_eq!(submits(&log).len(), 1, "{reply}");
    }
}

#[tokio::test]
async fn cancel_reaches_the_server_and_waits_for_its_word() {
    let (url, log) = serve(|line, seen| match line {
        STATUS if seen.iter().any(|s| s.line == CANCEL) => ok("status_canceled.json"),
        STATUS => ok("status_running.json"),
        CANCEL => Reply::Text(200, "{}".to_string()),
        _ => happy(line, seen),
    })
    .await;
    let profile = profile(false);
    let client = client(&profile, &url).await;
    let handle = databricks::cancel_handle(&client);
    let (run, outcome) = tokio::join!(run(&client, &profile, "SELECT 1"), async {
        wait_for(&log, STATUS).await;
        assert!(handle.running_session().is_some());
        handle.clone().cancel().await
    });
    assert!(matches!(run.0, Err(StudioError::QueryCancelled)));
    assert_eq!(
        outcome,
        CancelOutcome::ServerConfirmed {
            statement_id: "01ef-a".to_string()
        }
    );
    let cancels = lines(&log).iter().filter(|l| *l == CANCEL).count();
    assert_eq!(cancels, 1);
    assert_eq!(handle.cancel().await, CancelOutcome::Idle);
}

async fn wait_for(log: &Log, line: &str) {
    let seen = async {
        while !lines(log).iter().any(|l| l == line) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(10), seen)
        .await
        .unwrap_or_else(|_| panic!("{line} never came"));
}

#[tokio::test]
async fn an_abandoned_run_is_cancelled_on_the_server() {
    let (url, log) = serve(|line, seen| match line {
        STATUS => ok("status_running.json"),
        CANCEL => Reply::Text(200, "{}".to_string()),
        _ => happy(line, seen),
    })
    .await;
    let profile = profile(false);
    let client = client(&profile, &url).await;
    tokio::select! {
        _ = run(&client, &profile, "SELECT 1") => panic!("it cannot finish"),
        _ = wait_for(&log, STATUS) => {}
    }
    wait_for(&log, CANCEL).await;
}

#[tokio::test]
async fn an_expired_token_is_renewed_once_in_the_middle_of_a_run() {
    let (url, log) = serve(|line, seen| {
        // The token runs out after the submit.
        let refused = seen.iter().any(|s| s.line == STATUS);
        match line {
            STATUS if !refused => Reply::Text(
                401,
                r#"{"error_code": "UNAUTHENTICATED", "message": "Token is expired"}"#.to_string(),
            ),
            _ => happy(line, seen),
        }
    })
    .await;
    let profile = profile(false);
    let client = client(&profile, &url)
        .await
        .with_token_refresher(Arc::new(|| async { Ok("fresh".to_string()) }.boxed()));
    run(&client, &profile, "SELECT 1").await.0.unwrap();
    assert_eq!(submits(&log).len(), 1);
    let log = log.lock().unwrap();
    let last = log.iter().rfind(|s| s.line == STATUS).unwrap();
    assert!(last.headers.contains("Bearer fresh"));
}

#[tokio::test]
async fn an_expired_token_that_cannot_be_renewed_asks_for_a_sign_in() {
    let (url, _) = serve(|_, _| Reply::Text(401, r#"{"message": "expired"}"#.to_string())).await;
    let profile = profile(false);
    let client = client(&profile, &url).await;
    let (outcome, _) = run(&client, &profile, "SELECT 1").await;
    assert!(matches!(
        outcome.unwrap_err(),
        StudioError::AuthenticationMessage(_)
    ));
}

#[tokio::test]
async fn damaged_results_are_errors_and_keep_the_link_secret() {
    for damage in ["cut off file", "rows missing", "link refused"] {
        let (url, _) = serve(move |line, seen| {
            let second = line.starts_with("GET /storage/chunk1");
            match damage {
                "cut off file" if second => {
                    let file = arrow_file(vec![3], vec![Some("c")]);
                    Reply::Bytes(file[..file.len() / 2].to_vec())
                }
                "rows missing" if second => Reply::Bytes(arrow_file(vec![], vec![])),
                "link refused" if second => Reply::Text(403, "<Error/>".to_string()),
                _ => happy(line, seen),
            }
        })
        .await;
        let profile = profile(false);
        let client = client(&profile, &url).await;
        let (outcome, events) = run(&client, &profile, "SELECT 1").await;
        let error = outcome.expect_err(damage).to_string();
        assert!(!error.contains("secret-link"), "{error}");
        assert_eq!(rows(&events).len(), 2, "{damage}: the first part stays");
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, EventPayload::QueryCompleted { .. })),
            "{damage}"
        );
    }
}

#[tokio::test]
async fn inline_values_stay_exact() {
    let (url, log) = serve(|line, seen| match line {
        STATUS => ok("status_inline.json"),
        _ => happy(line, seen),
    })
    .await;
    let profile = profile(false);
    let client = client(&profile, &url).await;
    let set = databricks::query_rows_on_client(&client, "SELECT * FROM t")
        .await
        .unwrap();
    assert_eq!(set.columns[1].data_type, "DECIMAL(38,10)");
    assert_eq!(
        set.rows[0],
        [
            CellValue::I64(9_007_199_254_740_993),
            s("1234567890123456789012345678.0123456789"),
            s("2024-02-29"),
            s(r#"["a","b"]"#),
        ]
    );
    assert!(set.rows[1].iter().all(|c| *c == CellValue::Null));
    assert_eq!(submits(&log)[0]["disposition"], "INLINE");
}

#[tokio::test]
async fn browsing_reads_the_catalog_without_touching_a_warehouse() {
    let (url, log) = serve(|line, _| {
        if !line.starts_with("GET /api/2.1/unity-catalog/") {
            return Reply::Text(500, "{}".to_string());
        }
        if line.contains("page_token=p2") {
            return Reply::Text(
                200,
                r#"{"tables": [{"full_name": "main.sales.items", "table_type": "EXTERNAL"}]}"#
                    .to_string(),
            );
        }
        if line.contains("/table-summaries") {
            return ok("table_summaries_1.json");
        }
        Reply::Text(
            200,
            r#"{"catalogs": [{"name": "samples"}, {"name": "main"}]}"#.to_string(),
        )
    })
    .await;
    let profile = profile(false);
    let client = client(&profile, &url).await;
    let catalogs = databricks::list_catalogs(&client).await.unwrap();
    let names: Vec<&str> = catalogs.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["main", "samples"]);

    let sql = CatalogRequest::Tables {
        schema: Some("sales".to_string()),
    }
    .to_text();
    let (outcome, events) = run(&client, &profile, &sql).await;
    outcome.unwrap();
    let found: Vec<CellValue> = rows(&events).into_iter().map(|r| r[1].clone()).collect();
    assert_eq!(found, [s("items"), s("orders")]);

    let sql = CatalogRequest::Views { schema: None }.to_text();
    let set = databricks::query_rows_on_client(&client, &sql)
        .await
        .unwrap();
    assert_eq!(set.rows.len(), 1);
    assert_eq!(set.rows[0][1], s("daily"));
    assert!(
        lines(&log)
            .iter()
            .all(|l| l.starts_with("GET /api/2.1/unity-catalog/"))
    );
}

#[tokio::test]
async fn a_refused_catalog_read_carries_the_servers_reason() {
    let (url, _) = serve(|_, _| Reply::Text(403, fixture("error_permission.json"))).await;
    let profile = profile(false);
    let client = client(&profile, &url).await;
    let error = databricks::query_rows_on_client(&client, &CatalogRequest::Schemas.to_text())
        .await
        .unwrap_err();
    let StudioError::PermissionDenied(text) = error else {
        panic!("{error}");
    };
    assert!(text.contains("USE CATALOG on Catalog 'main'"), "{text}");
    assert!(text.contains("req-77"), "{text}");
}

#[tokio::test]
async fn the_connection_test_passes_on_a_stopped_warehouse_and_starts_nothing() {
    let (url, log) = serve(|line, _| match line {
        WAREHOUSE => ok("warehouse_stopped.json"),
        _ => Reply::Text(500, "{}".to_string()),
    })
    .await;
    let profile = profile(true);
    let client = client(&profile, &url).await;
    databricks::test_client(&profile, &client).await.unwrap();
    assert_eq!(lines(&log), [WAREHOUSE]);

    let (url, _) = serve(|_, _| Reply::Text(404, "{}".to_string())).await;
    let client = databricks::open_client_for_tests(&profile, &url)
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    assert!(matches!(
        databricks::test_client(&profile, &client).await,
        Err(StudioError::InvalidProfileMessage(_))
    ));
}

#[tokio::test]
async fn a_silent_server_does_not_hold_the_connection_test() {
    let (url, _) = serve(|_, _| Reply::Hang).await;
    let mut profile = profile(false);
    profile.timeout_seconds = 1;
    let client = client(&profile, &url).await;
    assert!(matches!(
        databricks::test_client(&profile, &client).await,
        Err(StudioError::Connection(_))
    ));
}

#[tokio::test]
async fn the_token_goes_to_databricks_hosts_only() {
    let mut profile = profile(false);
    for server in [
        "example.com",
        "http://dbc-1.cloud.databricks.com",
        "dbc-1.cloud.databricks.com@example.com",
        "dbc-1.cloud.databricks.com:8443",
    ] {
        profile.server = server.to_string();
        let error = databricks::open_client(&profile).await.err().unwrap();
        assert!(
            matches!(error, StudioError::InvalidProfileMessage(_)),
            "{server}: {error}"
        );
    }
    assert!(
        databricks::open_client_for_tests(&profile, "http://127.0.0.1:1@example.com")
            .await
            .is_err()
    );
}

#[tokio::test]
async fn per_statement_statistics_extract_photon_and_pruning_metrics() {
    let (url, _log) = serve(|line, seen| {
        if line == "GET /api/2.0/sql/warehouses/wh1" {
            return ok("warehouse_running.json");
        }
        if line == "POST /api/2.0/sql/statements" {
            let n = seen
                .iter()
                .filter(|s| s.line == "POST /api/2.0/sql/statements")
                .count()
                + 1;
            return Reply::Text(
                200,
                format!(
                    r#"{{"statement_id":"s-{n}","status":{{"state":"SUCCEEDED"}},"manifest":{{"format":"ARROW_STREAM","schema":{{"column_count":0,"columns":[]}},"total_row_count":0}}}}"#
                ),
            );
        }
        if line.starts_with("GET /api/2.0/sql/history/queries") {
            return Reply::Text(
                200,
                r#"{"res":[
                    {"query_id":"s-1","statement_type":"SELECT","metrics":{
                        "total_time_ms":100,"photon_total_time_ms":40,"compilation_time_ms":10,
                        "execution_time_ms":70,"result_fetch_time_ms":20,"pruned_files_count":15,
                        "read_files_count":5,"read_cache_bytes":512,"read_remote_bytes":1024,
                        "rows_produced_count":7
                    }},
                    {"query_id":"s-2","statement_type":"SELECT","metrics":{
                        "total_time_ms":250,"photon_total_time_ms":180,"pruned_files_count":3,
                        "read_files_count":2,"rows_produced_count":11
                    }}
                ]}"#
                .to_string(),
            );
        }
        Reply::Text(404, "{}".to_string())
    })
    .await;
    let profile = profile(false);
    let client = client(&profile, &url).await;
    let (outcome, events) = run(&client, &profile, "SELECT 1; SELECT 2;").await;
    outcome.unwrap();
    let stats: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            EventPayload::ServerStatistics { statistics, .. } => Some(statistics.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        stats.len(),
        2,
        "expected one ServerStatistics per statement"
    );
    assert_eq!(stats[0].request_id.as_deref(), Some("s-1"));
    assert_eq!(stats[0].result_rows, Some(7));
    assert_eq!(stats[0].extents_scanned, Some(5));
    assert_eq!(stats[0].extents_total, Some(20));
    assert_eq!(stats[0].shards_hot_hit_bytes, Some(512));
    assert_eq!(stats[0].shards_hot_miss_bytes, Some(1024));
    assert!(stats[0].raw_json.contains("\"photon_total_time_ms\":40"));
    assert!(stats[0].raw_json.contains("\"compilation_time_ms\":10"));
    assert!(stats[0].raw_json.contains("\"execution_time_ms\":70"));
    assert!(stats[0].raw_json.contains("\"result_fetch_time_ms\":20"));
    assert_eq!(stats[1].request_id.as_deref(), Some("s-2"));
    assert_eq!(stats[1].result_rows, Some(11));
    assert_eq!(stats[1].extents_total, Some(5));
}

#[tokio::test]
async fn use_schema_with_trailing_comment_persists_across_runs_in_same_tab() {
    let (url, log) = serve(|line, _| {
        if line == "GET /api/2.0/sql/warehouses/wh1" {
            return ok("warehouse_running.json");
        }
        if line.starts_with("GET /api/2.1/unity-catalog/schemas/main.analytics") {
            return Reply::Text(200, r#"{"name":"analytics"}"#.to_string());
        }
        if line == "POST /api/2.0/sql/statements" {
            return Reply::Text(
                200,
                r#"{"statement_id":"s-1","status":{"state":"SUCCEEDED"},"manifest":{"format":"ARROW_STREAM","schema":{"column_count":0,"columns":[]},"total_row_count":0}}"#
                    .to_string(),
            );
        }
        Reply::Text(404, "{}".to_string())
    })
    .await;
    let profile = profile(false);
    let client = client(&profile, &url).await;

    let (outcome, _) = run(&client, &profile, "USE main.analytics -- dev").await;
    outcome.unwrap();
    assert_eq!(client.current_catalog().as_deref(), Some("main"));
    assert_eq!(client.current_schema().as_deref(), Some("analytics"));

    // Subsequent run in the same tab keeps the schema.
    let (outcome, _) = run(&client, &profile, "SELECT 1").await;
    outcome.unwrap();
    let submitted = submits(&log);
    assert_eq!(submitted.len(), 1);
    assert_eq!(submitted[0]["catalog"], "main");
    assert_eq!(submitted[0]["schema"], "analytics");
}

#[tokio::test]
async fn statement_timeout_does_not_fire_while_warehouse_is_pending() {
    let (url, _log) = serve(|line, seen| {
        if line == "GET /api/2.0/sql/warehouses/wh1" {
            return ok("warehouse_running.json");
        }
        if line == "POST /api/2.0/sql/statements" {
            return Reply::Text(
                200,
                r#"{"statement_id":"s-cold","status":{"state":"PENDING"}}"#.to_string(),
            );
        }
        if line == "GET /api/2.0/sql/statements/s-cold" {
            let polls = seen
                .iter()
                .filter(|s| s.line == "GET /api/2.0/sql/statements/s-cold")
                .count();
            // Stay PENDING for 2 polls (~500ms total, well past 1s? Let's stay
            // PENDING for 3 polls -> >900ms, then succeed immediately on poll 3).
            if polls <= 2 {
                return Reply::Text(
                    200,
                    r#"{"statement_id":"s-cold","status":{"state":"PENDING"}}"#.to_string(),
                );
            }
            return Reply::Text(
                200,
                r#"{"statement_id":"s-cold","status":{"state":"SUCCEEDED"},"manifest":{"format":"ARROW_STREAM","schema":{"column_count":0,"columns":[]},"total_row_count":0}}"#
                    .to_string(),
            );
        }
        Reply::Text(404, "{}".to_string())
    })
    .await;
    let mut p = profile(false);
    // 1 second statement timeout; stay PENDING for ~0.5s then succeed.
    p.statement_timeout_seconds = Some(1);
    let client = client(&p, &url).await;
    let (outcome, _) = run(&client, &p, "SELECT 1").await;
    outcome.unwrap();
}

#[tokio::test]
async fn keyed_tables_work_without_default_schema_and_uc_lists_volumes_models_and_streaming_tables()
{
    let (url, _log) = serve(|line, _| {
        if line.starts_with("GET /api/2.1/unity-catalog/schemas") {
            return Reply::Text(
                200,
                r#"{"schemas":[{"name":"sales"},{"name":"information_schema"}]}"#.to_string(),
            );
        }
        if line.starts_with("GET /api/2.1/unity-catalog/table-summaries") {
            return Reply::Text(
                200,
                r#"{"tables":[
                    {"full_name":"main.sales.orders","table_type":"MANAGED"},
                    {"full_name":"main.sales.events_stream","table_type":"STREAMING_TABLE"}
                ]}"#
                .to_string(),
            );
        }
        if line == "GET /api/2.1/unity-catalog/tables/main.sales.orders" {
            return Reply::Text(
                200,
                r#"{"name":"orders","schema_name":"sales","catalog_name":"main","table_type":"MANAGED",
                    "columns":[{"name":"id","type_text":"bigint","position":0,"nullable":false}],
                    "table_constraints":[{"primary_key_constraint":{"name":"orders_pk","child_columns":["id"]}}]}"#
                    .to_string(),
            );
        }
        if line == "GET /api/2.1/unity-catalog/tables/main.sales.events_stream" {
            return Reply::Text(
                200,
                r#"{"name":"events_stream","schema_name":"sales","catalog_name":"main","table_type":"STREAMING_TABLE","columns":[]}"#
                    .to_string(),
            );
        }
        if line.starts_with("GET /api/2.1/unity-catalog/functions") {
            return Reply::Text(200, r#"{"functions":[]}"#.to_string());
        }
        if line.starts_with("GET /api/2.1/unity-catalog/volumes") {
            return Reply::Text(
                200,
                r#"{"volumes":[{"name":"raw_files","schema_name":"sales","volume_type":"EXTERNAL","storage_location":"s3://bucket/raw","comment":"landing zone"}]}"#
                    .to_string(),
            );
        }
        if line.starts_with("GET /api/2.1/unity-catalog/models") {
            return Reply::Text(
                200,
                r#"{"registered_models":[{"name":"churn_v1","schema_name":"sales","comment":"churn classifier"}]}"#
                    .to_string(),
            );
        }
        Reply::Text(404, "{}".to_string())
    })
    .await;
    // Default schema is None: PK lookup must still scan across schemas.
    let mut p = profile(false);
    p.warehouse = Some(WarehouseSettings::Databricks(DatabricksSettings {
        warehouse_id: "w1".to_string(),
        schema: None,
        start_without_asking: false,
    }));
    let client = client(&p, &url).await;

    let pks = databricks::query_rows_on_client(&client, &CatalogRequest::AllPrimaryKeys.to_text())
        .await
        .unwrap();
    assert_eq!(pks.rows.len(), 1);
    assert_eq!(pks.rows[0][0], s("sales"));
    assert_eq!(pks.rows[0][1], s("orders"));
    assert_eq!(pks.rows[0][2], s("id"));

    let volumes = databricks::query_rows_on_client(
        &client,
        &CatalogRequest::Volumes {
            schema: Some("sales".to_string()),
        }
        .to_text(),
    )
    .await
    .unwrap();
    assert_eq!(volumes.rows.len(), 1);
    assert_eq!(volumes.rows[0][1], s("raw_files"));
    assert_eq!(volumes.rows[0][2], s("EXTERNAL"));

    let models = databricks::query_rows_on_client(
        &client,
        &CatalogRequest::Models {
            schema: Some("sales".to_string()),
        }
        .to_text(),
    )
    .await
    .unwrap();
    assert_eq!(models.rows.len(), 1);
    assert_eq!(models.rows[0][1], s("churn_v1"));

    let inventory = databricks::query_rows_on_client(
        &client,
        &CatalogRequest::Inventory { schema: None }.to_text(),
    )
    .await
    .unwrap();
    let kinds: Vec<(&CellValue, &CellValue)> =
        inventory.rows.iter().map(|r| (&r[0], &r[2])).collect();
    assert!(kinds.contains(&(&s("TABLE"), &s("orders"))));
    assert!(kinds.contains(&(&s("STREAMING TABLE"), &s("events_stream"))));
    assert!(kinds.contains(&(&s("VOLUME"), &s("raw_files"))));
    assert!(kinds.contains(&(&s("MODEL"), &s("churn_v1"))));
}

#[tokio::test]
async fn use_catalog_and_schema_persist_per_tab_across_reconnects() {
    let (url, _) = serve(|line, _| {
        if line == "GET /api/2.1/unity-catalog/catalogs/analytics"
            || line == "GET /api/2.1/unity-catalog/schemas/analytics.mart"
        {
            return Reply::Text(200, "{}".to_string());
        }
        Reply::Text(404, "{}".to_string())
    })
    .await;

    let profile = profile(false);
    let tab_a_first = databricks::open_client_for_tests_with_session(&profile, &url, Some("tab-a"))
        .await
        .unwrap();
    let events = EventBus::new(64);
    let _sub = events.subscribe();
    databricks::execute_on_client(
        &tab_a_first,
        &profile,
        "USE CATALOG analytics; USE SCHEMA mart",
        &events,
        None,
    )
    .await
    .unwrap();
    assert_eq!(tab_a_first.current_catalog().as_deref(), Some("analytics"));
    assert_eq!(tab_a_first.current_schema().as_deref(), Some("mart"));

    // Reconnecting tab-a recalls the persisted catalog and schema.
    let tab_a_reconnected =
        databricks::open_client_for_tests_with_session(&profile, &url, Some("tab-a"))
            .await
            .unwrap();
    assert_eq!(
        tab_a_reconnected.current_catalog().as_deref(),
        Some("analytics")
    );
    assert_eq!(tab_a_reconnected.current_schema().as_deref(), Some("mart"));

    // Another tab on the same connection starts at the profile default.
    let tab_b = databricks::open_client_for_tests_with_session(&profile, &url, Some("tab-b"))
        .await
        .unwrap();
    assert_eq!(tab_b.current_catalog().as_deref(), Some("main"));
    assert_eq!(tab_b.current_schema().as_deref(), Some("sales"));
}
