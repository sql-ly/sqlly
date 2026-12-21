//! The Snowflake driver against a scripted server on this machine. Replies
//! follow the shapes in Snowflake's SQL API documentation; none were captured
//! from an account, and no external service is contacted.

use std::collections::HashMap;
use std::io::Write;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use sqlly_core::warehouse::{SnowflakeSettings, WarehouseAuth, WarehouseSettings};
use sqlly_core::{
    AuthenticationType, CellValue, ConnectionProfile, DatabaseType, EventBus, EventPayload,
    SecretRef, ServerStatistics, StudioError, StudioResult,
};
use sqlly_engines::snowflake::{self, CancelOutcome, SnowflakeClient, TokenSource};
use sqlly_intel::metadata::snowflake_dialect::CatalogRequest;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn fixture(name: &str) -> String {
    let path = format!(
        "{}/tests/fixtures/snowflake/{name}",
        env!("CARGO_MANIFEST_DIR")
    );
    std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("{path}: {e}"))
        .replace("\r\n", "\n")
}

// ---------------------------------------------------------------------------
// Scripted server
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct Seen {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: Value,
}

impl Seen {
    fn is_submit(&self) -> bool {
        self.method == "POST" && self.path.starts_with("/api/v2/statements?")
    }

    fn is_cancel(&self) -> bool {
        self.method == "POST" && self.path.ends_with("/cancel")
    }

    fn statement(&self) -> &str {
        self.body["statement"].as_str().unwrap_or("")
    }

    fn request_id(&self) -> &str {
        let (_, rest) = self.path.split_once("requestId=").unwrap();
        rest.split('&').next().unwrap()
    }
}

enum Answer {
    Reply(u16, Vec<u8>),
    /// Close the connection without answering.
    Drop,
    /// Answer after a while.
    Late(Duration, u16, Vec<u8>),
}

fn reply(status: u16, body: impl Into<String>) -> Answer {
    Answer::Reply(status, body.into().into_bytes())
}

fn gzip(body: &str) -> Vec<u8> {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(body.as_bytes()).unwrap();
    encoder.finish().unwrap()
}

struct Server {
    port: u16,
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl Server {
    /// `route` gets each request and how many came before it.
    async fn start(route: impl Fn(&Seen, usize) -> Answer + Send + Sync + 'static) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen: Arc<Mutex<Vec<Seen>>> = Arc::default();
        let route = Arc::new(route);
        let log = Arc::clone(&seen);
        tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let (route, log) = (Arc::clone(&route), Arc::clone(&log));
                tokio::spawn(async move {
                    let mut socket = socket;
                    let Some(request) = read_request(&mut socket).await else {
                        return;
                    };
                    let index = {
                        let mut log = log.lock().unwrap();
                        log.push(request.clone());
                        log.len() - 1
                    };
                    let (status, body) = match route(&request, index) {
                        Answer::Reply(status, body) => (status, body),
                        Answer::Drop => return,
                        Answer::Late(wait, status, body) => {
                            tokio::time::sleep(wait).await;
                            (status, body)
                        }
                    };
                    let head = format!(
                        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = socket.write_all(head.as_bytes()).await;
                    let _ = socket.write_all(&body).await;
                    let _ = socket.shutdown().await;
                });
            }
        });
        Self { port, seen }
    }

    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }

    /// Wait until a request the test expects has arrived.
    async fn wait_for(&self, what: impl Fn(&Seen) -> bool) -> Seen {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(found) = self.seen().into_iter().find(|s| what(s)) {
                return found;
            }
            assert!(
                Instant::now() < deadline,
                "the request never came: {:?}",
                self.seen()
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

async fn read_request(socket: &mut tokio::net::TcpStream) -> Option<Seen> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let n = socket.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..n]);
        let Some(end) = buffer.windows(4).position(|w| w == b"\r\n\r\n") else {
            continue;
        };
        let head = String::from_utf8_lossy(&buffer[..end]).to_string();
        let mut lines = head.lines();
        let mut first = lines.next()?.split(' ');
        let headers: HashMap<String, String> = lines
            .filter_map(|l| l.split_once(':'))
            .map(|(k, v)| (k.to_ascii_lowercase(), v.trim().to_string()))
            .collect();
        let length: usize = headers
            .get("content-length")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        if buffer.len() < end + 4 + length {
            continue;
        }
        return Some(Seen {
            method: first.next()?.to_string(),
            path: first.next()?.to_string(),
            headers,
            body: serde_json::from_slice(&buffer[end + 4..]).unwrap_or(Value::Null),
        });
    }
}

// ---------------------------------------------------------------------------
// Driving the client
// ---------------------------------------------------------------------------

fn profile() -> ConnectionProfile {
    let mut profile = ConnectionProfile::sql_login(
        "t",
        "myorg-acct.snowflakecomputing.com",
        "",
        SecretRef::empty_in_memory(),
    );
    profile.database_type = DatabaseType::Snowflake;
    profile.database = Some("DB".into());
    profile.authentication = AuthenticationType::Warehouse(WarehouseAuth::BrowserOAuth {
        client_id: String::new(),
        redirect_port: None,
        client_secret_ref: SecretRef::empty_in_memory(),
        impersonate: None,
    });
    profile.runtime_cloud_iam_token = Some("token-1".into());
    profile.warehouse = Some(WarehouseSettings::Snowflake(SnowflakeSettings {
        warehouse: Some("WH".into()),
        role: Some("ANALYST".into()),
        schema: Some("PUBLIC".into()),
        query_tag: None,
    }));
    profile
}

fn client(server: &Server, profile: &ConnectionProfile) -> SnowflakeClient {
    snowflake::open_loopback_client_for_tests(profile, server.port, None, None).unwrap()
}

struct Ran {
    result: StudioResult<()>,
    events: Vec<EventPayload>,
}

impl Ran {
    fn rows(&self, index: usize) -> Vec<Vec<CellValue>> {
        self.events
            .iter()
            .filter_map(|e| match e {
                EventPayload::Rows {
                    result_set_index,
                    rows,
                    ..
                } if *result_set_index == index => Some(rows.clone()),
                _ => None,
            })
            .flatten()
            .collect()
    }

    fn types(&self) -> Vec<String> {
        self.events
            .iter()
            .find_map(|e| match e {
                EventPayload::ResultSetStarted { columns, .. } => {
                    Some(columns.iter().map(|c| c.data_type.clone()).collect())
                }
                _ => None,
            })
            .unwrap_or_default()
    }

    fn messages(&self) -> String {
        let texts: Vec<&str> = self
            .events
            .iter()
            .filter_map(|e| match e {
                EventPayload::Message { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        texts.join("\n")
    }

    fn counts(&self) -> Vec<u64> {
        self.events
            .iter()
            .filter_map(|e| match e {
                EventPayload::RowCount { rows_affected, .. } => Some(*rows_affected),
                _ => None,
            })
            .collect()
    }

    fn statistics(&self) -> ServerStatistics {
        self.events
            .iter()
            .find_map(|e| match e {
                EventPayload::ServerStatistics { statistics, .. } => Some(statistics.clone()),
                _ => None,
            })
            .expect("statistics published")
    }

    fn error(self) -> String {
        self.result.expect_err("the run should fail").to_string()
    }
}

async fn run(client: &SnowflakeClient, profile: &ConnectionProfile, sql: &str) -> Ran {
    let bus = EventBus::new(4096);
    let mut subscription = bus.subscribe();
    let result = snowflake::execute_on_client(client, profile, sql, &bus, None).await;
    let mut events = Vec::new();
    while let Ok(event) = subscription.try_recv() {
        events.push(event.payload);
    }
    Ran { result, events }
}

fn text(value: &str) -> CellValue {
    CellValue::String(value.to_string())
}

// ---------------------------------------------------------------------------
// Running statements
// ---------------------------------------------------------------------------

#[tokio::test]
async fn every_type_arrives_exactly_with_context_and_statistics() {
    let server = Server::start(|_, _| reply(200, fixture("all_types.json"))).await;
    let profile = profile();
    let ran = run(&client(&server, &profile), &profile, "SELECT * FROM t").await;
    ran.result.as_ref().unwrap();
    let rows = ran.rows(0);
    assert_eq!(
        rows[0],
        vec![
            CellValue::I64(9_007_199_254_740_993),
            text("99999999999999999999999999999999999999"),
            text("1234567890123456789.0123456789"),
            CellValue::F64(1.5),
            text("héllo"),
            CellValue::Bool(true),
            CellValue::Bytes(b"Hel".to_vec()),
            text("2020-01-01"),
            text("23:01:59.123"),
            text("2021-03-19 17:06:59.123456789"),
            text("2021-03-19 17:06:59.000 +00:00"),
            text("2021-03-19 18:06:59.000 +01:00"),
            text("{\n  \"a\": 1\n}"),
            text("1.23E+50"),
        ]
    );
    assert!(rows[1].iter().all(|c| *c == CellValue::Null));
    assert_eq!(
        ran.types()[..3],
        ["NUMBER(38,0)", "NUMBER(38,0)", "NUMBER(38,10)"]
    );

    let stats = ran.statistics();
    assert_eq!(stats.request_id.as_deref(), Some("019c-types"));
    assert_eq!(stats.result_rows, Some(2));
    assert_eq!(stats.result_bytes, Some(100));
    assert_eq!(stats.compute_name.as_deref(), Some("WH"));
    assert_eq!(stats.bytes_billed, None);
    assert_eq!(stats.cache_hit, None);
    assert!(!stats.raw_json.is_empty());

    let seen = server.seen();
    assert_eq!(seen.len(), 1);
    let sent = &seen[0];
    assert_eq!(
        sent.body,
        json!({
            "statement": "SELECT * FROM t",
            "database": "DB", "schema": "PUBLIC", "warehouse": "WH", "role": "ANALYST"
        })
    );
    assert!(sent.path.contains("async=true") && !sent.path.contains("retry"));
    assert_eq!(sent.headers["authorization"], "Bearer token-1");
    assert_eq!(
        sent.headers["x-snowflake-authorization-token-type"],
        "OAUTH"
    );
    assert!(sent.headers["user-agent"].starts_with("SQLLY/"));
}

#[tokio::test]
async fn a_running_statement_is_followed_and_its_parts_are_fetched() {
    let server = Server::start(|seen, index| match (seen.path.as_str(), index) {
        (_, 0) => reply(202, fixture("running.json")),
        ("/api/v2/statements/019c-run", 1) => reply(202, fixture("running.json")),
        ("/api/v2/statements/019c-run", 2) => reply(429, "{}"),
        ("/api/v2/statements/019c-run", 3) => reply(503, "<html>"),
        ("/api/v2/statements/019c-run", _) => reply(200, fixture("partitioned.json")),
        ("/api/v2/statements/019c-parts?partition=1", _) => {
            Answer::Reply(200, gzip(&fixture("partition_1.json")))
        }
        (path, _) => panic!("unexpected request {path}"),
    })
    .await;
    let profile = profile();
    let ran = run(&client(&server, &profile), &profile, "SELECT 1").await;
    ran.result.as_ref().unwrap();
    let ids: Vec<CellValue> = ran.rows(0).into_iter().map(|r| r[0].clone()).collect();
    assert_eq!(ids, (1..=5).map(CellValue::I64).collect::<Vec<_>>());
    assert_eq!(ran.statistics().result_bytes, Some(50));
    assert!(!server.seen().iter().any(Seen::is_cancel));
}

#[tokio::test]
async fn a_truncated_part_is_fetched_again_and_a_short_one_is_refused() {
    let whole = gzip(&fixture("partition_1.json"));
    let server = Server::start(move |seen, index| {
        if seen.is_submit() {
            reply(200, fixture("partitioned.json"))
        } else if index == 1 {
            Answer::Reply(200, whole[..whole.len() - 9].to_vec())
        } else {
            Answer::Reply(200, whole.clone())
        }
    })
    .await;
    let profile = profile();
    let ran = run(&client(&server, &profile), &profile, "SELECT 1").await;
    ran.result.as_ref().unwrap();
    assert_eq!(ran.rows(0).len(), 5);

    let server = Server::start(|seen, _| {
        if seen.is_submit() {
            reply(200, fixture("partitioned.json"))
        } else {
            reply(200, r#"{"data":[["3","c"]]}"#)
        }
    })
    .await;
    let error = run(&client(&server, &profile), &profile, "SELECT 1")
        .await
        .error();
    assert!(error.contains("holds 1 rows instead of 3"), "{error}");
}

#[tokio::test]
async fn dml_and_ddl_report_counts_and_status() {
    let server = Server::start(|seen, _| {
        if seen.statement().starts_with("INSERT") {
            reply(200, fixture("dml.json"))
        } else {
            reply(200, fixture("status.json"))
        }
    })
    .await;
    let profile = profile();
    let client = client(&server, &profile);
    let ran = run(&client, &profile, "INSERT INTO t VALUES (1), (2), (3)").await;
    ran.result.as_ref().unwrap();
    assert_eq!(ran.counts(), [3]);
    assert_eq!(ran.statistics().rows_written, Some(3));
    assert_eq!(ran.statistics().result_rows, None);

    let ran = run(&client, &profile, "CREATE TABLE t (a INT)").await;
    ran.result.as_ref().unwrap();
    assert!(ran.messages().contains("Statement executed successfully."));
    assert!(ran.rows(0).is_empty());
}

#[tokio::test]
async fn several_statements_go_as_one_counted_batch() {
    let server = Server::start(|seen, _| match seen.path.as_str() {
        "/api/v2/statements/019c-c1" => reply(200, fixture("dml.json")),
        "/api/v2/statements/019c-c2" => reply(200, fixture("all_types.json")),
        _ => reply(200, fixture("batch.json")),
    })
    .await;
    let profile = profile();
    let ran = run(
        &client(&server, &profile),
        &profile,
        "INSERT INTO t VALUES (1);\nSELECT * FROM t;\n",
    )
    .await;
    ran.result.as_ref().unwrap();
    assert_eq!(ran.counts(), [3, 2]);
    assert_eq!(ran.rows(0).len(), 2);
    assert_eq!(ran.statistics().request_id.as_deref(), Some("019c-batch"));
    let seen = server.seen();
    assert_eq!(seen.iter().filter(|s| s.is_submit()).count(), 1);
    assert_eq!(
        seen[0].body["parameters"],
        json!({ "MULTI_STATEMENT_COUNT": "2" })
    );
}

// ---------------------------------------------------------------------------
// Failures
// ---------------------------------------------------------------------------

#[tokio::test]
async fn errors_point_into_the_users_text() {
    let server = Server::start(|seen, _| {
        if seen.statement().contains(";\n") {
            reply(422, fixture("batch_error.json"))
        } else {
            reply(422, fixture("compile_error.json"))
        }
    })
    .await;
    let profile = profile();
    let client = client(&server, &profile);
    let error = run(&client, &profile, "\n  select afaf").await.error();
    assert!(error.contains("Line 2, column 10: "), "{error}");
    assert!(error.contains("invalid identifier 'AFAF'"), "{error}");
    assert!(
        error.contains("000904") && error.contains("019c-err"),
        "{error}"
    );

    let error = run(&client, &profile, "select 1;\n\ninsert into t values (1)")
        .await
        .error();
    assert!(error.contains("Line 3, column 1: DML operation"), "{error}");
    assert!(error.contains("Statement 2 of 2 failed"), "{error}");
    // A refused statement has ended, so there is nothing to cancel.
    assert!(!server.seen().iter().any(Seen::is_cancel));
}

#[tokio::test]
async fn a_lost_submit_is_asked_for_again_with_the_same_id() {
    let server = Server::start(|_, index| match index {
        0 => Answer::Drop,
        1 => reply(500, ""),
        2 => reply(200, r#"{"resultSetMetaData":{"#),
        _ => reply(200, fixture("dml.json")),
    })
    .await;
    let profile = profile();
    let ran = run(
        &client(&server, &profile),
        &profile,
        "INSERT INTO t VALUES (1)",
    )
    .await;
    ran.result.as_ref().unwrap();
    let seen = server.seen();
    assert_eq!(seen.len(), 4);
    assert!(!seen[0].path.contains("retry=true"));
    for again in &seen[1..] {
        assert_eq!(again.request_id(), seen[0].request_id());
        assert!(again.path.contains("retry=true"));
        assert_eq!(again.body, seen[0].body);
    }
}

#[tokio::test]
async fn a_submit_that_is_never_answered_is_reported_as_unknown() {
    let server = Server::start(|_, _| Answer::Drop).await;
    let profile = profile();
    let ran = run(&client(&server, &profile), &profile, "DELETE FROM t").await;
    // A connection error would invite the caller to run it again.
    assert!(matches!(
        ran.result,
        Err(StudioError::QueryExecutionMessage(_))
    ));
    let id = server.seen()[0].request_id().to_string();
    assert!(ran.error().contains(&id));
}

#[tokio::test]
async fn a_server_that_cannot_be_reached_did_not_run_anything() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let profile = profile();
    let client = snowflake::open_loopback_client_for_tests(&profile, port, None, None).unwrap();
    let ran = run(&client, &profile, "SELECT 1").await;
    assert!(matches!(ran.result, Err(StudioError::Connection(_))));
}

struct Refresher {
    calls: AtomicUsize,
    token: &'static str,
}

#[async_trait::async_trait]
impl TokenSource for Refresher {
    async fn refresh(&self, rejected: &str) -> StudioResult<String> {
        assert_eq!(rejected, "token-1");
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(self.token.to_string())
    }
}

#[tokio::test]
async fn an_expired_token_is_replaced_once_and_the_run_goes_on() {
    let server = Server::start(|seen, _| {
        if seen.headers["authorization"] == "Bearer token-2" {
            reply(200, fixture("dml.json"))
        } else {
            reply(401, fixture("expired_token.json"))
        }
    })
    .await;
    let profile = profile();
    for (token, works) in [("token-2", true), ("token-3", false)] {
        let source = Arc::new(Refresher {
            calls: AtomicUsize::new(0),
            token,
        });
        let client = snowflake::open_loopback_client_for_tests(
            &profile,
            server.port,
            None,
            Some(source.clone()),
        )
        .unwrap();
        let ran = run(&client, &profile, "INSERT INTO t VALUES (1)").await;
        assert_eq!(source.calls.load(Ordering::SeqCst), 1);
        if works {
            ran.result.unwrap();
        } else {
            assert!(matches!(
                ran.result,
                Err(StudioError::AuthenticationMessage(_))
            ));
        }
    }
}

#[tokio::test]
async fn read_only_connections_send_no_write() {
    let server = Server::start(|_, _| panic!("nothing should be sent")).await;
    let mut profile = profile();
    profile.enforce_read_only = true;
    let client = client(&server, &profile);
    for sql in ["DELETE FROM t", "SELECT 1; DROP TABLE t", "CALL p()"] {
        assert!(run(&client, &profile, sql).await.result.is_err(), "{sql}");
    }
    assert!(server.seen().is_empty());
}

// ---------------------------------------------------------------------------
// Cancel
// ---------------------------------------------------------------------------

/// Cancel a run once the server has seen `when`, and return what came of it.
async fn cancel_when(
    server: &Server,
    when: impl Fn(&Seen) -> bool,
) -> (StudioResult<()>, CancelOutcome) {
    let profile = profile();
    let client = client(server, &profile);
    let handle = snowflake::cancel_handle(&client);
    let running = run(&client, &profile, "SELECT 1");
    let cancelling = async {
        server.wait_for(when).await;
        handle.cancel().await
    };
    let (ran, outcome) = tokio::join!(running, cancelling);
    (ran.result, outcome)
}

#[tokio::test]
async fn cancel_reaches_the_server() {
    let server = Server::start(|seen, _| {
        if seen.is_cancel() {
            reply(200, fixture("cancelled.json"))
        } else {
            reply(202, fixture("running.json"))
        }
    })
    .await;
    let (result, outcome) = cancel_when(&server, |s| s.method == "GET").await;
    assert!(matches!(result, Err(StudioError::QueryCancelled)));
    assert_eq!(
        outcome,
        CancelOutcome::ServerConfirmed {
            request_id: "019c-run".into()
        }
    );
    let cancels: Vec<_> = server.seen().into_iter().filter(Seen::is_cancel).collect();
    assert_eq!(cancels.len(), 1);
    assert_eq!(cancels[0].path, "/api/v2/statements/019c-run/cancel");
}

#[tokio::test]
async fn cancel_during_the_submit_waits_for_the_handle() {
    let server = Server::start(|seen, _| {
        if seen.is_cancel() {
            reply(200, fixture("cancelled.json"))
        } else {
            Answer::Late(
                Duration::from_millis(300),
                202,
                fixture("running.json").into_bytes(),
            )
        }
    })
    .await;
    let (result, outcome) = cancel_when(&server, Seen::is_submit).await;
    assert!(matches!(result, Err(StudioError::QueryCancelled)));
    assert!(matches!(outcome, CancelOutcome::ServerConfirmed { .. }));
}

#[tokio::test]
async fn an_unconfirmed_cancel_says_so() {
    let server = Server::start(|seen, _| {
        if seen.is_cancel() {
            reply(422, r#"{"code":"000709","message":"Statement not found"}"#)
        } else {
            reply(202, fixture("running.json"))
        }
    })
    .await;
    let (_, outcome) = cancel_when(&server, |s| s.method == "GET").await;
    let message = outcome.message().unwrap();
    assert!(message.contains("did not confirm"), "{message}");
    assert!(message.contains("Statement not found"), "{message}");
}

#[tokio::test]
async fn an_abandoned_run_is_cancelled_on_the_server() {
    let server = Server::start(|seen, _| {
        if seen.is_cancel() {
            reply(200, fixture("cancelled.json"))
        } else {
            reply(202, fixture("running.json"))
        }
    })
    .await;
    let profile = profile();
    let client = client(&server, &profile);
    {
        let running = run(&client, &profile, "SELECT 1");
        tokio::pin!(running);
        tokio::select! {
            _ = &mut running => panic!("the statement never ends"),
            _ = server.wait_for(|s| s.method == "GET") => {}
        }
    }
    server.wait_for(Seen::is_cancel).await;
}

// ---------------------------------------------------------------------------
// USE
// ---------------------------------------------------------------------------

#[tokio::test]
async fn use_carries_over_to_the_next_run_of_the_same_tab() {
    let server = Server::start(|_, _| reply(200, fixture("status.json"))).await;
    let profile = profile();
    let open = |tab: &str| {
        snowflake::open_loopback_client_for_tests(&profile, server.port, Some(tab), None).unwrap()
    };
    let ran = run(&open("a"), &profile, "USE ROLE admin; USE \"other Db\".s").await;
    ran.result.as_ref().unwrap();
    assert!(
        ran.events
            .iter()
            .any(|e| matches!(e, EventPayload::DatabaseChanged { name, .. } if name == "other Db"))
    );
    run(&open("a"), &profile, "SELECT 1").await.result.unwrap();
    run(&open("b"), &profile, "SELECT 1").await.result.unwrap();

    let seen = server.seen();
    // `USE` alone needs no warehouse, so it is not sent as a batch.
    assert_eq!(seen.len(), 4);
    assert_eq!(seen[1].body["role"], "ADMIN");
    assert_eq!(
        (
            &seen[2].body["role"],
            &seen[2].body["database"],
            &seen[2].body["schema"],
            &seen[2].body["warehouse"]
        ),
        (
            &json!("ADMIN"),
            &json!("other Db"),
            &json!("S"),
            &json!("WH")
        )
    );
    assert_eq!(seen[3].body["role"], "ANALYST");
    assert_eq!(seen[3].body["database"], "DB");
}

#[tokio::test]
async fn a_refused_use_changes_nothing() {
    let server = Server::start(|seen, _| {
        if seen.statement().starts_with("USE") {
            reply(
                422,
                r#"{"code":"002043","message":"Object does not exist"}"#,
            )
        } else {
            reply(200, fixture("status.json"))
        }
    })
    .await;
    let profile = profile();
    let open = || {
        snowflake::open_loopback_client_for_tests(&profile, server.port, Some("a"), None).unwrap()
    };
    assert!(
        run(&open(), &profile, "USE ROLE nobody")
            .await
            .result
            .is_err()
    );
    run(&open(), &profile, "SELECT 1").await.result.unwrap();
    assert_eq!(server.seen()[1].body["role"], "ANALYST");
}

// ---------------------------------------------------------------------------
// Catalog and connection test
// ---------------------------------------------------------------------------

fn listing(columns: &[&str], rows: Vec<Vec<Value>>) -> Answer {
    let types: Vec<Value> = columns
        .iter()
        .map(|c| json!({ "name": c, "type": "text" }))
        .collect();
    let body = json!({
        "code": "090001",
        "statementHandle": "019c-show",
        "resultSetMetaData": {
            "numRows": rows.len(),
            "rowType": types,
            "partitionInfo": [{ "rowCount": rows.len() }]
        },
        "data": rows,
    });
    reply(200, body.to_string())
}

#[tokio::test]
async fn databases_are_listed_in_pages_without_a_warehouse() {
    let server = Server::start(|seen, _| {
        let columns = ["created_on", "name"];
        match seen.statement() {
            "SHOW DATABASES LIMIT 10000" => listing(
                &columns,
                (0..10_000)
                    .map(|n| vec![json!("x"), json!(format!("D{n:05}"))])
                    .collect(),
            ),
            "SHOW DATABASES LIMIT 10000 FROM 'D09999'" => {
                listing(&columns, vec![vec![json!("x"), json!("Z")]])
            }
            other => panic!("unexpected {other}"),
        }
    })
    .await;
    let found = snowflake::list_databases_on_client(&client(&server, &profile()))
        .await
        .unwrap();
    assert_eq!(found.len(), 10_001);
    assert_eq!(found.last().unwrap().name, "Z");
    for seen in server.seen() {
        assert_eq!(seen.body.get("warehouse"), None);
        assert_eq!(seen.body["role"], "ANALYST");
    }
}

#[tokio::test]
async fn catalog_requests_return_rows_in_the_readers_order() {
    let server = Server::start(|seen, _| match seen.statement() {
        "SHOW TABLES IN SCHEMA \"DB\".\"my S\" LIMIT 10000" => listing(
            &["name", "schema_name", "created_on", "is_external"],
            vec![
                vec![json!("T"), json!("my S"), json!("c"), json!("N")],
                vec![json!("E"), json!("my S"), json!("c"), json!("Y")],
            ],
        ),
        "SHOW COLUMNS IN TABLE \"DB\".\"S\".\"V\"" => {
            reply(422, r#"{"code":"002003","message":"not a table"}"#)
        }
        "SHOW COLUMNS IN VIEW \"DB\".\"S\".\"V\"" => listing(
            &[
                "table_name",
                "schema_name",
                "column_name",
                "data_type",
                "autoincrement",
            ],
            vec![vec![
                json!("V"),
                json!("S"),
                json!("ID"),
                json!(r#"{"type":"FIXED","precision":38,"scale":0,"nullable":false}"#),
                json!(""),
            ]],
        ),
        other => panic!("unexpected {other}"),
    })
    .await;
    let profile = profile();
    let client = client(&server, &profile);
    let tables = CatalogRequest::Tables {
        schema: Some("my S".into()),
    };
    // Through the user path, as the metadata service runs it.
    let ran = run(&client, &profile, &tables.to_text()).await;
    ran.result.as_ref().unwrap();
    assert_eq!(
        ran.rows(0),
        vec![vec![text("my S"), text("T"), text("c"), CellValue::Null]]
    );
    let columns = CatalogRequest::Columns {
        schema: "S".into(),
        object: "V".into(),
    };
    let set = snowflake::query_rows_on_client(&client, &columns.to_text())
        .await
        .unwrap();
    assert_eq!(set.columns.len(), set.rows[0].len());
    assert_eq!(set.rows[0][0], text("ID"));
    assert_eq!(set.rows[0][1], text("NUMBER(38,0)"));
    assert_eq!(set.rows[0][5], CellValue::Bool(false));
}

#[tokio::test]
async fn the_connection_test_checks_the_warehouse_without_starting_it() {
    let server = Server::start(|seen, _| match seen.statement() {
        "SHOW DATABASES LIMIT 1" => listing(&["name"], vec![]),
        "SHOW WAREHOUSES" => listing(&["name"], vec![vec![json!("WH")]]),
        other => panic!("unexpected {other}"),
    })
    .await;
    let mut profile = profile();
    snowflake::test_on_client(&client(&server, &profile))
        .await
        .unwrap();
    profile.warehouse = Some(WarehouseSettings::Snowflake(SnowflakeSettings {
        warehouse: Some("wh".into()),
        ..SnowflakeSettings::default()
    }));
    let error = snowflake::test_on_client(&client(&server, &profile))
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("\"wh\""), "{error}");
    assert!(
        server
            .seen()
            .iter()
            .all(|s| s.body.get("warehouse").is_none())
    );
}

#[tokio::test]
async fn a_token_never_leaves_for_another_host() {
    for host in [
        "localhost",
        "evil.test",
        "a.snowflakecomputing.com.evil.test",
    ] {
        let mut profile = profile();
        profile.server = host.into();
        assert!(snowflake::open_client(&profile).await.is_err(), "{host}");
    }
}

#[tokio::test]
async fn query_tag_and_secondary_roles_are_sent_in_parameters() {
    let server = Server::start(|_, _| reply(200, fixture("status.json"))).await;
    let mut profile = profile();
    profile.warehouse = Some(WarehouseSettings::Snowflake(SnowflakeSettings {
        warehouse: Some("WH".into()),
        role: Some("ANALYST".into()),
        schema: Some("PUBLIC".into()),
        query_tag: Some("finops-team-a".into()),
    }));
    let open = || {
        snowflake::open_loopback_client_for_tests(&profile, server.port, Some("sec-tab"), None)
            .unwrap()
    };

    let ran = run(&open(), &profile, "USE SECONDARY ROLES ALL").await;
    ran.result.as_ref().unwrap();
    assert!(!ran.messages().contains("cannot tell where this USE"));

    run(&open(), &profile, "SELECT 1").await.result.unwrap();
    run(&open(), &profile, "USE SECONDARY ROLES NONE")
        .await
        .result
        .unwrap();
    run(&open(), &profile, "SELECT 2").await.result.unwrap();

    let seen = server.seen();
    assert_eq!(seen.len(), 4);
    assert_eq!(
        seen[0].body["parameters"],
        json!({ "QUERY_TAG": "finops-team-a" })
    );
    assert_eq!(
        seen[1].body["parameters"],
        json!({
            "QUERY_TAG": "finops-team-a",
            "USE_SECONDARY_ROLES": "ALL",
        })
    );
    assert_eq!(
        seen[3].body["parameters"],
        json!({
            "QUERY_TAG": "finops-team-a",
            "USE_SECONDARY_ROLES": "NONE",
        })
    );
}

#[tokio::test]
async fn external_oauth_jwt_uses_oauth_token_type_and_pat_uses_pat() {
    let server = Server::start(|_, _| reply(200, fixture("status.json"))).await;
    for (token, expected_type) in [
        (
            "eyJhbGciOiJSUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiJ1c2VyIn0.sig_abc",
            "OAUTH",
        ),
        ("ver:1-hint:xyz", "OAUTH"),
        ("pat_opaque_secret_12345", "PROGRAMMATIC_ACCESS_TOKEN"),
    ] {
        let mut profile = profile();
        profile.authentication = AuthenticationType::AuthToken {
            secret_ref: SecretRef {
                provider: sqlly_core::SecretProvider::InMemory,
                key: token.to_string(),
            },
        };
        profile.runtime_cloud_iam_token = None;
        let ran = run(&client(&server, &profile), &profile, "SELECT 1").await;
        ran.result.unwrap();
        let last = server.seen().pop().unwrap();
        assert_eq!(
            last.headers["x-snowflake-authorization-token-type"], expected_type,
            "token={token}"
        );
    }
}

#[tokio::test]
async fn remote_partitions_download_concurrently_and_stream_in_order() {
    let part1_started = Arc::new(AtomicUsize::new(0));
    let part2_arrived_during_part1 = Arc::new(AtomicUsize::new(0));
    let p1 = Arc::clone(&part1_started);
    let p2 = Arc::clone(&part2_arrived_during_part1);

    let server = Server::start(move |seen, _| match seen.path.as_str() {
        path if path.starts_with("/api/v2/statements?") => {
            let body = json!({
                "code": "090001",
                "statementHandle": "019c-conc",
                "resultSetMetaData": {
                    "numRows": 4,
                    "rowType": [{ "name": "ID", "type": "fixed", "scale": 0, "precision": 38 }],
                    "partitionInfo": [
                        { "rowCount": 1, "uncompressedSize": 10 },
                        { "rowCount": 1, "uncompressedSize": 10 },
                        { "rowCount": 1, "uncompressedSize": 10 },
                        { "rowCount": 1, "uncompressedSize": 10 }
                    ]
                },
                "data": [["0"]]
            });
            reply(200, body.to_string())
        }
        "/api/v2/statements/019c-conc?partition=1" => {
            p1.store(1, Ordering::SeqCst);
            Answer::Late(
                Duration::from_millis(120),
                200,
                r#"{"data":[["1"]]}"#.as_bytes().to_vec(),
            )
        }
        "/api/v2/statements/019c-conc?partition=2" => {
            if p1.load(Ordering::SeqCst) == 1 {
                p2.store(1, Ordering::SeqCst);
            }
            reply(200, r#"{"data":[["2"]]}"#)
        }
        "/api/v2/statements/019c-conc?partition=3" => reply(200, r#"{"data":[["3"]]}"#),
        other => panic!("unexpected {other}"),
    })
    .await;

    let profile = profile();
    let ran = run(&client(&server, &profile), &profile, "SELECT id FROM t").await;
    ran.result.as_ref().unwrap();
    let ids: Vec<CellValue> = ran.rows(0).into_iter().map(|r| r[0].clone()).collect();
    assert_eq!(
        ids,
        vec![
            CellValue::I64(0),
            CellValue::I64(1),
            CellValue::I64(2),
            CellValue::I64(3)
        ]
    );
    assert_eq!(
        part2_arrived_during_part1.load(Ordering::SeqCst),
        1,
        "partition 2 should be prefetched concurrently while partition 1 is in flight"
    );
}

#[tokio::test]
async fn object_definition_uses_get_ddl_and_falls_back_to_show_views() {
    let server = Server::start(|seen, _| match seen.statement() {
        "SHOW TABLES LIKE 'ORDERS' IN SCHEMA \"DB\".\"PUBLIC\"" => listing(
            &["name", "schema_name", "is_dynamic"],
            vec![vec![json!("ORDERS"), json!("PUBLIC"), json!("N")]],
        ),
        "SELECT GET_DDL('TABLE', '\"DB\".\"PUBLIC\".\"ORDERS\"', TRUE)" => listing(
            &["GET_DDL"],
            vec![vec![json!("CREATE OR REPLACE TABLE ORDERS (ID NUMBER);")]],
        ),
        "SHOW TABLES LIKE 'V_DENIED' IN SCHEMA \"DB\".\"PUBLIC\"" => listing(&["name"], vec![]),
        "SHOW VIEWS LIKE 'V_DENIED' IN SCHEMA \"DB\".\"PUBLIC\"" => listing(
            &["name", "schema_name", "text"],
            vec![vec![
                json!("V_DENIED"),
                json!("PUBLIC"),
                json!("CREATE VIEW V_DENIED AS SELECT 1"),
            ]],
        ),
        "SELECT GET_DDL('VIEW', '\"DB\".\"PUBLIC\".\"V_DENIED\"', TRUE)" => reply(
            422,
            r#"{"code":"003001","message":"Insufficient privileges to operate on view"}"#,
        ),
        "SHOW TABLES LIKE 'CALC' IN SCHEMA \"DB\".\"PUBLIC\""
        | "SHOW VIEWS LIKE 'CALC' IN SCHEMA \"DB\".\"PUBLIC\""
        | "SHOW DYNAMIC TABLES LIKE 'CALC' IN SCHEMA \"DB\".\"PUBLIC\"" => {
            listing(&["name"], vec![])
        }
        "SHOW PROCEDURES LIKE 'CALC' IN SCHEMA \"DB\".\"PUBLIC\"" => listing(
            &["name", "schema_name", "arguments"],
            vec![vec![
                json!("CALC"),
                json!("PUBLIC"),
                json!("CALC(NUMBER, VARCHAR) RETURN NUMBER"),
            ]],
        ),
        "SELECT GET_DDL('PROCEDURE', '\"DB\".\"PUBLIC\".\"CALC\"(NUMBER, VARCHAR)', TRUE)" => {
            listing(
                &["GET_DDL"],
                vec![vec![json!(
                    "CREATE OR REPLACE PROCEDURE CALC(A NUMBER, B VARCHAR) RETURNS NUMBER AS $$1$$;"
                )]],
            )
        }
        other => panic!("unexpected {other}"),
    })
    .await;

    let profile = profile();
    let client = client(&server, &profile);

    let table_ddl = snowflake::query_rows_on_client(
        &client,
        &CatalogRequest::ObjectDefinition {
            schema: "PUBLIC".into(),
            object: "ORDERS".into(),
        }
        .to_text(),
    )
    .await
    .unwrap();
    assert_eq!(
        table_ddl.rows,
        vec![vec![text("CREATE OR REPLACE TABLE ORDERS (ID NUMBER);")]]
    );

    let view_ddl = snowflake::query_rows_on_client(
        &client,
        &CatalogRequest::ObjectDefinition {
            schema: "PUBLIC".into(),
            object: "V_DENIED".into(),
        }
        .to_text(),
    )
    .await
    .unwrap();
    assert_eq!(
        view_ddl.rows,
        vec![vec![text("CREATE VIEW V_DENIED AS SELECT 1")]]
    );

    let proc_ddl = snowflake::query_rows_on_client(
        &client,
        &CatalogRequest::ObjectDefinition {
            schema: "PUBLIC".into(),
            object: "CALC".into(),
        }
        .to_text(),
    )
    .await
    .unwrap();
    assert_eq!(
        proc_ddl.rows,
        vec![vec![text(
            "CREATE OR REPLACE PROCEDURE CALC(A NUMBER, B VARCHAR) RETURNS NUMBER AS $$1$$;"
        )]]
    );
}

#[tokio::test]
async fn all_columns_scopes_to_active_schema_and_caps_multi_schema_scan() {
    // 1. With an active schema, AllColumns only scans that schema.
    let server = Server::start(|seen, _| match seen.statement() {
        "SHOW COLUMNS IN SCHEMA \"DB\".\"PUBLIC\"" => listing(
            &[
                "schema_name",
                "table_name",
                "column_name",
                "data_type",
                "autoincrement",
            ],
            vec![vec![
                json!("PUBLIC"),
                json!("T"),
                json!("ID"),
                json!(r#"{"type":"FIXED","precision":38,"scale":0,"nullable":false}"#),
                json!(""),
            ]],
        ),
        other => panic!("unexpected {other}"),
    })
    .await;
    let profile_with_schema = profile();
    let set = snowflake::query_rows_on_client(
        &client(&server, &profile_with_schema),
        &CatalogRequest::AllColumns.to_text(),
    )
    .await
    .unwrap();
    assert_eq!(set.rows.len(), 1);
    assert_eq!(set.rows[0][2], text("ID"));

    // 2. Without an active schema, when SHOW COLUMNS IN DATABASE hits SHOW_LIMIT,
    //    it skips INFORMATION_SCHEMA and caps the schema fan-out at 32.
    let schema_queries = Arc::new(AtomicUsize::new(0));
    let sq = Arc::clone(&schema_queries);
    let server2 = Server::start(move |seen, _| match seen.statement() {
        "SHOW COLUMNS IN DATABASE \"DB\"" => listing(
            &["schema_name", "table_name", "column_name", "data_type"],
            (0..10_000)
                .map(|i| {
                    vec![
                        json!("S0"),
                        json!("T"),
                        json!(format!("C{i}")),
                        json!(r#"{"type":"TEXT"}"#),
                    ]
                })
                .collect(),
        ),
        "SHOW SCHEMAS IN DATABASE \"DB\" LIMIT 10000" => {
            let mut rows = vec![vec![json!("INFORMATION_SCHEMA")]];
            for i in 0..40 {
                rows.push(vec![json!(format!("S{i:02}"))]);
            }
            listing(&["name"], rows)
        }
        stmt if stmt.starts_with("SHOW COLUMNS IN SCHEMA \"DB\".\"S") => {
            sq.fetch_add(1, Ordering::SeqCst);
            listing(
                &["schema_name", "table_name", "column_name", "data_type"],
                vec![vec![
                    json!("S"),
                    json!("T"),
                    json!("COL"),
                    json!(r#"{"type":"TEXT"}"#),
                ]],
            )
        }
        other => panic!("unexpected {other}"),
    })
    .await;
    let mut profile_no_schema = profile();
    profile_no_schema.warehouse = Some(WarehouseSettings::Snowflake(SnowflakeSettings {
        warehouse: Some("WH".into()),
        role: Some("ANALYST".into()),
        schema: None,
        query_tag: None,
    }));
    let set2 = snowflake::query_rows_on_client(
        &client(&server2, &profile_no_schema),
        &CatalogRequest::AllColumns.to_text(),
    )
    .await
    .unwrap();
    assert_eq!(schema_queries.load(Ordering::SeqCst), 32);
    assert_eq!(set2.rows.len(), 32);
}

#[tokio::test]
async fn warehouse_and_role_live_controls_work_without_starting_compute() {
    let server = Server::start(|seen, _| match seen.statement() {
        "SHOW WAREHOUSES" => listing(
            &["name", "state", "size", "auto_suspend", "running", "queued"],
            vec![
                vec![
                    json!("COMPUTE_WH"),
                    json!("STARTED"),
                    json!("X-Small"),
                    json!("600"),
                    json!("2"),
                    json!("1"),
                ],
                vec![
                    json!("ETL_WH"),
                    json!("SUSPENDED"),
                    json!("Large"),
                    Value::Null,
                    json!("0"),
                    json!("0"),
                ],
            ],
        ),
        "SHOW ROLES" => listing(
            &["created_on", "name"],
            vec![
                vec![json!("2025-01-01"), json!("ACCOUNTADMIN")],
                vec![json!("2025-01-01"), json!("ANALYST")],
            ],
        ),
        "ALTER WAREHOUSE \"COMPUTE_WH\" RESUME IF SUSPENDED"
        | "ALTER WAREHOUSE \"COMPUTE_WH\" SUSPEND"
        | "ALTER WAREHOUSE \"COMPUTE_WH\" SET WAREHOUSE_SIZE = 'LARGE'" => {
            reply(200, fixture("status.json"))
        }
        other => panic!("unexpected {other}"),
    })
    .await;

    let profile = profile();
    let client = client(&server, &profile);

    let warehouses = snowflake::list_warehouses_on_client(&client).await.unwrap();
    assert_eq!(
        warehouses,
        vec![
            snowflake::SnowflakeWarehouseInfo {
                name: "COMPUTE_WH".into(),
                state: "STARTED".into(),
                size: "X-Small".into(),
                auto_suspend: Some(600),
                running: 2,
                queued: 1,
            },
            snowflake::SnowflakeWarehouseInfo {
                name: "ETL_WH".into(),
                state: "SUSPENDED".into(),
                size: "Large".into(),
                auto_suspend: None,
                running: 0,
                queued: 0,
            },
        ]
    );

    let roles = snowflake::list_roles_on_client(&client).await.unwrap();
    assert_eq!(roles, vec!["ACCOUNTADMIN", "ANALYST"]);

    snowflake::alter_warehouse_state_on_client(
        &client,
        "COMPUTE_WH",
        snowflake::SnowflakeWarehouseAction::Resume,
    )
    .await
    .unwrap();
    snowflake::alter_warehouse_state_on_client(
        &client,
        "COMPUTE_WH",
        snowflake::SnowflakeWarehouseAction::Suspend,
    )
    .await
    .unwrap();
    snowflake::alter_warehouse_state_on_client(
        &client,
        "COMPUTE_WH",
        snowflake::SnowflakeWarehouseAction::Resize("LARGE".into()),
    )
    .await
    .unwrap();

    assert!(
        server
            .seen()
            .iter()
            .all(|s| s.body.get("warehouse").is_none()),
        "control commands must not attach a warehouse"
    );
}

#[tokio::test]
async fn expanded_zero_compute_catalog_lists_modern_objects_and_falls_back_when_unsupported() {
    let server = Server::start(|seen, _| match seen.statement() {
        "SHOW DYNAMIC TABLES IN SCHEMA \"DB\".\"PUBLIC\"" => listing(
            &[
                "schema_name",
                "name",
                "created_on",
                "target_lag",
                "warehouse",
                "scheduling_state",
                "comment",
            ],
            vec![vec![
                json!("PUBLIC"),
                json!("DT_ORDERS"),
                json!("2025-01-01"),
                json!("5 minutes"),
                json!("WH"),
                json!("ACTIVE"),
                json!("live rollup"),
            ]],
        ),
        "SHOW ICEBERG TABLES IN SCHEMA \"DB\".\"PUBLIC\"" => reply(
            422,
            r#"{"code":"003001","message":"Iceberg tables are not enabled for this account"}"#,
        ),
        "SHOW STAGES IN SCHEMA \"DB\".\"PUBLIC\"" => listing(
            &[
                "schema_name",
                "name",
                "created_on",
                "type",
                "url",
                "comment",
            ],
            vec![vec![
                json!("PUBLIC"),
                json!("RAW_S3"),
                json!("2025-01-02"),
                json!("EXTERNAL"),
                json!("s3://bucket/raw/"),
                json!("landing"),
            ]],
        ),
        "SHOW STREAMS IN SCHEMA \"DB\".\"PUBLIC\"" => listing(
            &[
                "schema_name",
                "name",
                "created_on",
                "table_name",
                "source_type",
                "mode",
                "stale",
                "comment",
            ],
            vec![vec![
                json!("PUBLIC"),
                json!("ORDERS_CDC"),
                json!("2025-01-03"),
                json!("ORDERS"),
                json!("Table"),
                json!("DEFAULT"),
                json!("false"),
                json!("cdc stream"),
            ]],
        ),
        "SHOW PIPES IN SCHEMA \"DB\".\"PUBLIC\"" => listing(
            &[
                "schema_name",
                "name",
                "created_on",
                "definition",
                "notification_channel",
                "comment",
            ],
            vec![vec![
                json!("PUBLIC"),
                json!("INGEST_PIPE"),
                json!("2025-01-04"),
                json!("COPY INTO ORDERS FROM @RAW_S3"),
                json!("arn:aws:sqs:us-east-1:123:pipe"),
                json!("snowpipe"),
            ]],
        ),
        other => panic!("unexpected {other}"),
    })
    .await;

    let profile = profile();
    let client = client(&server, &profile);

    let dt = snowflake::query_rows_on_client(
        &client,
        &CatalogRequest::DynamicTables {
            schema: Some("PUBLIC".into()),
        }
        .to_text(),
    )
    .await
    .unwrap();
    assert_eq!(dt.rows.len(), 1);
    assert_eq!(dt.rows[0][1], text("DT_ORDERS"));
    assert_eq!(dt.rows[0][3], text("5 minutes"));

    // Unsupported/unprivileged SHOW falls back to empty without failing.
    let iceberg = snowflake::query_rows_on_client(
        &client,
        &CatalogRequest::IcebergTables {
            schema: Some("PUBLIC".into()),
        }
        .to_text(),
    )
    .await
    .unwrap();
    assert!(iceberg.rows.is_empty());

    let stages = snowflake::query_rows_on_client(
        &client,
        &CatalogRequest::Stages {
            schema: Some("PUBLIC".into()),
        }
        .to_text(),
    )
    .await
    .unwrap();
    assert_eq!(stages.rows[0][1], text("RAW_S3"));
    assert_eq!(stages.rows[0][4], text("s3://bucket/raw/"));

    let streams = snowflake::query_rows_on_client(
        &client,
        &CatalogRequest::Streams {
            schema: Some("PUBLIC".into()),
        }
        .to_text(),
    )
    .await
    .unwrap();
    assert_eq!(streams.rows[0][1], text("ORDERS_CDC"));
    assert_eq!(streams.rows[0][3], text("ORDERS"));

    let pipes = snowflake::query_rows_on_client(
        &client,
        &CatalogRequest::Pipes {
            schema: Some("PUBLIC".into()),
        }
        .to_text(),
    )
    .await
    .unwrap();
    assert_eq!(pipes.rows[0][1], text("INGEST_PIPE"));

    assert!(
        server
            .seen()
            .iter()
            .all(|s| s.body.get("warehouse").is_none()),
        "expanded SHOW catalog requests must not attach a warehouse"
    );
}

#[tokio::test]
async fn fetch_query_profile_parses_operator_stats_and_summary() {
    let server = Server::start(|seen, _| match seen.statement() {
        "SELECT * FROM TABLE(GET_QUERY_OPERATOR_STATS('019c-prof-1'))" => listing(
            &[
                "QUERY_ID",
                "STEP_ID",
                "OPERATOR_ID",
                "PARENT_OPERATORS",
                "OPERATOR_TYPE",
                "OPERATOR_STATISTICS",
                "EXECUTION_TIME_BREAKDOWN",
                "OPERATOR_ATTRIBUTES",
                "EXECUTION_TIME",
                "COMPILATION_TIME",
                "QUEUED_OVERLOAD_TIME",
            ],
            vec![
                vec![
                    json!("019c-prof-1"),
                    json!("1"),
                    json!("0"),
                    json!("[]"),
                    json!("Result"),
                    json!(r#"{"input_rows":10,"output_rows":10}"#),
                    json!(r#"{"overall_percentage":0.05}"#),
                    json!(r#"{"expressions":["COUNT(*)"]}"#),
                    json!("420"),
                    json!("35"),
                    json!("12"),
                ],
                vec![
                    json!("019c-prof-1"),
                    json!("1"),
                    json!("1"),
                    json!("[0]"),
                    json!("TableScan"),
                    json!(r#"{"input_rows":1000,"output_rows":1000,"io":{"bytes_scanned":2000,"percentage_scanned_from_cache":0.75},"pruning":{"partitions_scanned":3,"partitions_total":12},"spilling":{"bytes_spilled_local_storage":512,"bytes_spilled_remote_storage":128}}"#),
                    json!(r#"{"overall_percentage":0.95}"#),
                    json!(r#"{"table_name":"DB.PUBLIC.ORDERS"}"#),
                    json!("420"),
                    json!("35"),
                    json!("12"),
                ],
            ],
        ),
        other => panic!("unexpected {other}"),
    })
    .await;

    let profile = profile();
    let client = client(&server, &profile);

    assert!(
        snowflake::fetch_query_profile_on_client(&client, "bad'; DROP TABLE t;--")
            .await
            .is_err()
    );

    let qp = snowflake::fetch_query_profile_on_client(&client, "019c-prof-1")
        .await
        .unwrap();
    assert_eq!(qp.query_id, "019c-prof-1");
    assert_eq!(qp.operators.len(), 2);
    assert_eq!(qp.operators[1].operator_type, "TableScan");
    assert_eq!(qp.operators[1].parent_operators, vec![0]);
    assert_eq!(qp.operators[1].partitions_scanned, Some(3));
    assert_eq!(qp.operators[1].partitions_total, Some(12));
    assert_eq!(qp.summary.partitions_scanned, Some(3));
    assert_eq!(qp.summary.partitions_total, Some(12));
    assert_eq!(qp.summary.bytes_scanned, Some(2000));
    assert_eq!(qp.summary.bytes_spilled_local, Some(512));
    assert_eq!(qp.summary.bytes_spilled_remote, Some(128));
    assert_eq!(qp.summary.cache_hit_pct, Some(75.0));
    assert_eq!(qp.summary.execution_time_ms, Some(420));
    assert_eq!(qp.summary.compilation_time_ms, Some(35));
    assert_eq!(qp.summary.queued_time_ms, Some(12));
}
