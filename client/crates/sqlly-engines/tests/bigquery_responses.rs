//! BigQuery driver against scripted REST responses in the documented shapes,
//! served by a loopback HTTP server. No Google service is contacted and no
//! response here was captured from a live project, except the form of the
//! error envelope.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use sqlly_core::{
    BigQuerySettings, CellValue, ConnectionProfile, EventBus, EventPayload, SecretRef,
    ServerStatistics, StudioError, StudioResult, WarehouseSettings,
};
use sqlly_engines::bigquery::{
    self, BigQueryClient, CancelOutcome, TokenSource, api::SqlPosition, job::Accuracy,
};
use sqlly_intel::metadata::{MetadataQuery, bigquery_dialect::bigquery_sql};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn fixture(name: &str) -> String {
    let path = format!(
        "{}/tests/fixtures/bigquery/{name}",
        env!("CARGO_MANIFEST_DIR")
    );
    std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("{path}: {e}"))
        .replace("\r\n", "\n")
}

// ---------------------------------------------------------------------------
// Loopback server
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct Seen {
    method: String,
    /// Without the `/bigquery/v2/` prefix and the query string.
    path: String,
    query: String,
    headers: String,
    body: Value,
}

impl Seen {
    fn is_insert(&self) -> bool {
        self.method == "POST" && self.path.ends_with("/jobs")
    }

    fn is_dry_run(&self) -> bool {
        self.is_insert() && self.body["configuration"]["dryRun"] == true
    }

    fn is_run(&self) -> bool {
        self.is_insert() && !self.is_dry_run()
    }
}

/// Never answer.
const HANG: &str = "__hang__";
/// Promise a body and close before sending all of it.
const CUT: &str = "__cut__";

type Route = Arc<dyn Fn(&Seen) -> (u16, String) + Send + Sync>;
type Log = Arc<Mutex<Vec<Seen>>>;

async fn read_request(socket: &mut tokio::net::TcpStream) -> Option<Seen> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        let n = socket.read(&mut chunk).await.unwrap_or(0);
        if n == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..n]);
        if let Some(i) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
    };
    let headers = String::from_utf8_lossy(&buffer[..header_end]).to_ascii_lowercase();
    let length = headers
        .lines()
        .find_map(|l| l.strip_prefix("content-length:")?.trim().parse().ok())
        .unwrap_or(0usize);
    while buffer.len() < header_end + length {
        let n = socket.read(&mut chunk).await.unwrap_or(0);
        if n == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..n]);
    }
    let text = String::from_utf8_lossy(&buffer[..header_end]).into_owned();
    let mut first = text.lines().next()?.split_whitespace();
    let method = first.next()?.to_string();
    let target = first.next()?.strip_prefix("/bigquery/v2/")?.to_string();
    let (path, query) = target.split_once('?').unwrap_or((&target, ""));
    Some(Seen {
        method,
        path: path.to_string(),
        query: query.to_string(),
        headers,
        body: serde_json::from_slice(&buffer[header_end..]).unwrap_or(Value::Null),
    })
}

async fn serve(route: impl Fn(&Seen) -> (u16, String) + Send + Sync + 'static) -> (u16, Log) {
    let route: Route = Arc::new(route);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let log: Log = Arc::default();
    let seen_log = log.clone();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let route = route.clone();
            let log = seen_log.clone();
            tokio::spawn(async move {
                let Some(seen) = read_request(&mut socket).await else {
                    return;
                };
                log.lock().unwrap().push(seen.clone());
                let (status, response) = route(&seen);
                if response == HANG {
                    tokio::time::sleep(Duration::from_secs(30)).await;
                    return;
                }
                let length = if response == CUT {
                    5_000
                } else {
                    response.len()
                };
                let head = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n"
                );
                let _ = socket.write_all(head.as_bytes()).await;
                for part in response.as_bytes().chunks(97) {
                    if socket.write_all(part).await.is_err() {
                        return;
                    }
                }
                let _ = socket.shutdown().await;
            });
        }
    });
    (port, log)
}

fn profile() -> ConnectionProfile {
    let mut profile = ConnectionProfile::sql_login(
        "bq",
        "bigquery.googleapis.com",
        "",
        SecretRef::empty_in_memory(),
    );
    profile.database_type = sqlly_core::DatabaseType::BigQuery;
    profile.database = Some("data".into());
    profile.runtime_cloud_iam_token = Some("token-1".into());
    profile.auto_wrap_rollback = false;
    profile.block_all_but_select = false;
    profile.enforce_read_only = false;
    profile.warehouse = Some(WarehouseSettings::BigQuery(BigQuerySettings {
        billing_project: "bill".into(),
        location: Some("EU".into()),
        maximum_bytes_billed: Some(1_000_000_000),
        ..BigQuerySettings::default()
    }));
    profile
}

fn read_only_profile() -> ConnectionProfile {
    let mut profile = profile();
    profile.enforce_read_only = true;
    profile
}

fn client(profile: &ConnectionProfile, port: u16) -> BigQueryClient {
    bigquery::open_loopback_client(profile, port, None).unwrap()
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

    fn statistics(&self) -> Option<ServerStatistics> {
        self.events.iter().rev().find_map(|e| match e {
            EventPayload::ServerStatistics { statistics, .. } => Some(statistics.clone()),
            _ => None,
        })
    }

    fn all_statistics(&self) -> Vec<ServerStatistics> {
        self.events
            .iter()
            .filter_map(|e| match e {
                EventPayload::ServerStatistics { statistics, .. } => Some(statistics.clone()),
                _ => None,
            })
            .collect()
    }

    fn messages(&self) -> Vec<String> {
        self.events
            .iter()
            .filter_map(|e| match e {
                EventPayload::Message { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect()
    }
}

async fn run(client: &BigQueryClient, profile: &ConnectionProfile, sql: &str) -> Ran {
    let bus = EventBus::new(4096);
    let mut sub = bus.subscribe();
    let result = bigquery::execute_on_client(client, profile, sql, &bus, None).await;
    let mut events = Vec::new();
    while let Ok(event) = sub.try_recv() {
        events.push(event.payload);
    }
    Ran { result, events }
}

fn text(value: &str) -> CellValue {
    CellValue::String(value.into())
}

fn one_column_page(rows: &[&str], total: usize, token: Option<&str>) -> String {
    let rows: Vec<Value> = rows.iter().map(|r| json!({ "f": [{ "v": r }] })).collect();
    let mut page = json!({
        "jobComplete": true,
        "totalRows": total.to_string(),
        "schema": { "fields": [{ "name": "a", "type": "STRING" }] },
        "rows": rows,
    });
    if let Some(token) = token {
        page["pageToken"] = json!(token);
    }
    page.to_string()
}

/// A server on which every run finishes at once as a `SELECT` and returns
/// `page` for the result request.
fn finished_select(seen: &Seen, page: impl Fn(&Seen) -> (u16, String)) -> (u16, String) {
    if seen.is_dry_run() {
        (200, fixture("dry_run_select.json"))
    } else if seen.is_insert() || seen.path.contains("/jobs/") {
        (200, fixture("job_done_select.json"))
    } else {
        page(seen)
    }
}

// ---------------------------------------------------------------------------
// Running
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_query_runs_waits_and_decodes_every_type() {
    let waits = AtomicUsize::new(0);
    let (port, log) = serve(move |seen| {
        if seen.is_insert() {
            (200, fixture("job_running.json"))
        } else if seen.path == "projects/bill/jobs/job_x" {
            (200, fixture("job_done_select.json"))
        } else if seen.query.contains("maxResults=0") {
            // The first long poll returns before the job is done.
            let done = waits.fetch_add(1, Ordering::SeqCst) > 0;
            (200, json!({ "jobComplete": done }).to_string())
        } else {
            (200, fixture("results_types.json"))
        }
    })
    .await;
    let profile = profile();
    let ran = run(&client(&profile, port), &profile, "SELECT * FROM sales.x").await;
    ran.result.as_ref().unwrap();

    let columns = ran
        .events
        .iter()
        .find_map(|e| match e {
            EventPayload::ResultSetStarted { columns, .. } => Some(columns.clone()),
            _ => None,
        })
        .unwrap();
    let types: Vec<&str> = columns.iter().map(|c| c.data_type.as_str()).collect();
    assert_eq!(
        types,
        [
            "INT64",
            "BIGNUMERIC",
            "NUMERIC(10, 2)",
            "BOOL",
            "FLOAT64",
            "TIMESTAMP",
            "BYTES",
            "ARRAY<STRING>",
            "STRUCT<city STRING, zip STRING>"
        ]
    );
    assert!(!columns[0].nullable && columns[1].nullable);
    let rows = ran.rows(0);
    assert_eq!(
        rows[0],
        [
            CellValue::I64(i64::MAX),
            text("0.12345678901234567890123456789012345678"),
            text("1.5"),
            CellValue::Bool(true),
            CellValue::F64(3.25),
            text("2024-05-01T12:30:00.123456Z"),
            CellValue::Bytes(vec![0, 255]),
            text(r#"["a","b"]"#),
            text(r#"{"city":null,"zip":"0150"}"#),
        ]
    );
    assert_eq!(rows[1][4], text("NaN"));
    assert_eq!(rows[1][7], text("[]"));
    assert_eq!(rows[1][8], CellValue::Null);

    let stats = ran.statistics().unwrap();
    assert_eq!(stats.request_id.as_deref(), Some("job_x"));
    assert_eq!(stats.bytes_billed, Some(10_485_760));
    assert_eq!(stats.slot_ms, Some(42));
    assert_eq!(stats.queued_ms, Some(100.0));
    assert_eq!(stats.result_rows, Some(2));
    assert_eq!(stats.bytes_spilled, None);
    assert!(
        ran.messages()
            .iter()
            .any(|m| m.contains("One row was skipped"))
    );

    let log = log.lock().unwrap();
    let insert = log.iter().find(|s| s.is_run()).unwrap();
    assert!(insert.headers.contains("authorization: bearer token-1"));
    let reference = &insert.body["jobReference"];
    assert!(reference["jobId"].as_str().unwrap().starts_with("sqlly_"));
    assert_eq!(reference["location"], "EU");
    assert_eq!(
        insert.body["configuration"]["query"]["maximumBytesBilled"],
        "1000000000"
    );
    for later in log.iter().filter(|s| !s.is_insert()) {
        assert!(later.query.contains("location=EU"), "{later:?}");
    }
    assert_eq!(log.iter().filter(|s| s.is_run()).count(), 1);
}

#[tokio::test]
async fn pages_are_followed_until_there_is_no_token() {
    let (port, _) = serve(|seen| {
        finished_select(seen, |seen| {
            (
                200,
                if seen.query.contains("pageToken=p2") {
                    // A short, even empty, page is not the end.
                    one_column_page(&[], 3, Some("p3"))
                } else if seen.query.contains("pageToken=p3") {
                    one_column_page(&["c"], 3, None)
                } else {
                    one_column_page(&["a", "b"], 3, Some("p2"))
                },
            )
        })
    })
    .await;
    let profile = profile();
    let ran = run(&client(&profile, port), &profile, "SELECT 1").await;
    ran.result.as_ref().unwrap();
    assert_eq!(
        ran.rows(0),
        [vec![text("a")], vec![text("b")], vec![text("c")]]
    );
}

#[tokio::test]
async fn an_incomplete_result_is_an_error_not_a_short_one() {
    for (rows, token) in [(vec!["a"], None), (vec!["a"], Some("same"))] {
        let (port, _) =
            serve(move |seen| finished_select(seen, |_| (200, one_column_page(&rows, 9, token))))
                .await;
        let profile = profile();
        let ran = run(&client(&profile, port), &profile, "SELECT 1").await;
        let error = ran.result.unwrap_err().to_string();
        assert!(error.contains("incomplete"), "{error}");
    }
}

#[tokio::test]
async fn a_malformed_or_cut_off_result_is_never_run_again() {
    for body in [
        CUT.to_string(),
        "{\"jobComplete\":tru".to_string(),
        "[]".to_string(),
        json!({ "jobComplete": true, "schema": { "fields": [{ "name": "a", "type": "STRING" }] },
                "rows": [{ "f": [] }] })
        .to_string(),
    ] {
        let shown = body.clone();
        let (port, log) = serve(move |seen| finished_select(seen, |_| (200, body.clone()))).await;
        let profile = profile();
        let ran = run(&client(&profile, port), &profile, "SELECT 1").await;
        assert!(
            matches!(ran.result, Err(StudioError::QueryExecution(_))),
            "{shown}: {:?}",
            ran.result
        );
        let runs = log.lock().unwrap().iter().filter(|s| s.is_run()).count();
        assert_eq!(runs, 1, "{shown}");
    }
}

#[tokio::test]
async fn a_failed_job_reports_the_servers_text_position_and_cost() {
    let (port, _) = serve(|seen| {
        if seen.is_insert() {
            (200, fixture("job_running.json"))
        } else if seen.path.contains("/queries/") {
            (400, fixture("error_syntax.json"))
        } else {
            (200, fixture("job_failed.json"))
        }
    })
    .await;
    let profile = profile();
    let ran = run(&client(&profile, port), &profile, "SELECT 1/0").await;
    let error = ran.result.as_ref().unwrap_err().to_string();
    assert!(error.contains("Division by zero"), "{error}");
    assert_eq!(
        bigquery::api::error_position(&error),
        Some(SqlPosition { line: 3, column: 8 })
    );
    assert_eq!(ran.statistics().unwrap().bytes_billed, Some(10_485_760));
}

#[tokio::test]
async fn a_script_shows_each_statement_in_order() {
    let (port, _) = serve(|seen| {
        if seen.is_insert() {
            (200, fixture("job_script_done.json"))
        } else if seen.query.contains("parentJobId=job_x") {
            (200, fixture("jobs_children.json"))
        } else if seen.path.ends_with("/queries/c1") {
            (200, one_column_page(&["first"], 1, None))
        } else if seen.path.ends_with("/queries/c4") {
            (200, one_column_page(&["last"], 1, None))
        } else {
            (404, "{}".to_string())
        }
    })
    .await;
    let profile = profile();
    let sql = "SELECT 1; UPDATE t SET a = 1 WHERE true; SELECT 2";
    let ran = run(&client(&profile, port), &profile, sql).await;
    ran.result.as_ref().unwrap();
    assert_eq!(ran.rows(0), [vec![text("first")]]);
    assert_eq!(ran.rows(1), [vec![text("last")]]);
    assert_eq!(
        ran.statistics().unwrap().statement_type.as_deref(),
        Some("SCRIPT")
    );
}

// ---------------------------------------------------------------------------
// Lost answers, tokens, cancel
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_lost_submit_answer_is_sent_again_under_the_same_id() {
    let sends = AtomicUsize::new(0);
    let (port, log) = serve(move |seen| {
        if seen.is_run() {
            return if sends.fetch_add(1, Ordering::SeqCst) == 0 {
                (200, CUT.to_string())
            } else {
                (
                    409,
                    json!({ "error": { "code": 409, "message": "Already Exists: Job",
                        "errors": [{ "reason": "duplicate" }] } })
                    .to_string(),
                )
            };
        }
        finished_select(seen, |_| (200, one_column_page(&["a"], 1, None)))
    })
    .await;
    let profile = profile();
    let ran = run(
        &client(&profile, port),
        &profile,
        "INSERT INTO t VALUES (1)",
    )
    .await;
    ran.result.as_ref().unwrap();
    let log = log.lock().unwrap();
    let ids: Vec<&Value> = log
        .iter()
        .filter(|s| s.is_run())
        .map(|s| &s.body["jobReference"]["jobId"])
        .collect();
    assert_eq!(ids.len(), 2);
    assert_eq!(ids[0], ids[1]);
}

#[tokio::test]
async fn losing_track_of_a_job_says_so_and_asks_for_it_to_stop() {
    let (port, log) = serve(|seen| {
        if seen.is_insert() {
            (200, fixture("job_running.json"))
        } else if seen.path.ends_with("/cancel") {
            (200, json!({ "job": {} }).to_string())
        } else {
            (200, CUT.to_string())
        }
    })
    .await;
    let profile = profile();
    let ran = run(&client(&profile, port), &profile, "SELECT 1").await;
    let Err(StudioError::QueryExecutionMessage(message)) = ran.result else {
        panic!("expected the unknown-job error: {:?}", ran.result);
    };
    assert_eq!(message.key(), Some("services.errors.bigquery_job_unknown"));
    let asked = async {
        while !log
            .lock()
            .unwrap()
            .iter()
            .any(|s| s.path.ends_with("/job_x/cancel"))
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(5), asked)
        .await
        .expect("the abandoned job was not cancelled");
}

struct OneRefresh(AtomicUsize);

#[async_trait::async_trait]
impl TokenSource for OneRefresh {
    async fn refresh(&self, rejected: &str) -> StudioResult<String> {
        assert_eq!(rejected, "token-1");
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok("token-2".into())
    }
}

#[tokio::test]
async fn an_expired_token_is_refreshed_once() {
    let accept = |good: &'static str| {
        move |seen: &Seen| {
            if !seen.headers.contains(&format!("bearer {good}\r")) {
                return (401, fixture("error_401.json"));
            }
            finished_select(seen, |_| (200, one_column_page(&["a"], 1, None)))
        }
    };
    let profile = profile();

    let (port, _) = serve(accept("token-2")).await;
    let source = Arc::new(OneRefresh(AtomicUsize::new(0)));
    let client = bigquery::open_loopback_client(&profile, port, Some(source.clone())).unwrap();
    let ran = run(&client, &profile, "SELECT 1").await;
    ran.result.as_ref().unwrap();
    assert_eq!(source.0.load(Ordering::SeqCst), 1);

    // A refreshed token that is refused as well ends it.
    let (port, _) = serve(accept("token-3")).await;
    let source = Arc::new(OneRefresh(AtomicUsize::new(0)));
    let client = bigquery::open_loopback_client(&profile, port, Some(source.clone())).unwrap();
    let error = run(&client, &profile, "SELECT 1").await.result.unwrap_err();
    assert!(matches!(error, StudioError::Authentication(_)), "{error:?}");
    assert!(!error.to_string().contains("token-"), "{error}");
    assert_eq!(source.0.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn cancel_stops_the_job_on_the_server() {
    let (port, log) = serve(|seen| {
        if seen.is_insert() {
            (200, fixture("job_running.json"))
        } else if seen.path.ends_with("/cancel") {
            let mut job: Value = serde_json::from_str(&fixture("job_failed.json")).unwrap();
            job["status"]["errorResult"]["reason"] = json!("stopped");
            (200, json!({ "job": job }).to_string())
        } else {
            (200, HANG.to_string())
        }
    })
    .await;
    let profile = profile();
    let client = client(&profile, port);
    let handle = bigquery::cancel_handle(&client);
    let waiting = async {
        while !log
            .lock()
            .unwrap()
            .iter()
            .any(|s| s.path.contains("/queries/"))
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(handle.running_session().is_some());
        handle.clone().cancel().await
    };
    let (ran, outcome) = tokio::join!(run(&client, &profile, "SELECT 1"), waiting);
    assert!(matches!(ran.result, Err(StudioError::QueryCancelled)));
    assert_eq!(
        outcome,
        CancelOutcome::ServerConfirmed {
            job_id: "job_x".into()
        }
    );
    let log = log.lock().unwrap();
    let cancels: Vec<_> = log.iter().filter(|s| s.path.ends_with("/cancel")).collect();
    assert_eq!(cancels.len(), 1);
    assert_eq!(cancels[0].method, "POST");
    assert!(cancels[0].query.contains("location=EU"));
}

#[tokio::test]
async fn cancel_with_nothing_running_is_idle() {
    let client = client(&profile(), 9);
    let outcome = bigquery::cancel_handle(&client).cancel().await;
    assert_eq!(outcome, CancelOutcome::Idle);
}

// ---------------------------------------------------------------------------
// Policy
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_read_only_connection_also_asks_the_server() {
    let (port, log) = serve(|seen| {
        if seen.is_dry_run() {
            let mut dry: Value = serde_json::from_str(&fixture("dry_run_select.json")).unwrap();
            dry["statistics"]["query"]["statementType"] = json!("CREATE_TABLE");
            return (200, dry.to_string());
        }
        (500, String::new())
    })
    .await;
    let profile = read_only_profile();
    let client = client(&profile, port);
    let error = run(&client, &profile, "SELECT 1").await.result.unwrap_err();
    let StudioError::PermissionDeniedMessage(message) = error else {
        panic!("{error:?}");
    };
    assert_eq!(message.key(), Some("services.errors.bigquery_not_a_read"));
    // Refused locally: the server is not even asked.
    let asked = log.lock().unwrap().len();
    assert!(
        run(&client, &profile, "DROP TABLE sales.orders")
            .await
            .result
            .is_err()
    );
    let log = log.lock().unwrap();
    assert_eq!(log.len(), asked);
    assert!(!log.iter().any(Seen::is_run));
}

#[tokio::test]
async fn a_read_only_connection_refuses_routines_that_run_elsewhere() {
    for (routine, allowed) in [
        (
            json!({ "routineType": "SCALAR_FUNCTION", "language": "SQL" }),
            true,
        ),
        (
            json!({ "routineType": "SCALAR_FUNCTION", "language": "SQL",
                    "remoteFunctionOptions": { "endpoint": "https://x" } }),
            false,
        ),
        (
            json!({ "routineType": "SCALAR_FUNCTION", "language": "PYTHON" }),
            false,
        ),
        (json!({}), false),
    ] {
        let shown = routine.to_string();
        let (port, log) = serve(move |seen| {
            if seen.is_dry_run() {
                let mut dry: Value = serde_json::from_str(&fixture("dry_run_select.json")).unwrap();
                dry["statistics"]["query"]["referencedRoutines"] =
                    json!([{ "projectId": "data", "datasetId": "sales", "routineId": "f" }]);
                return (200, dry.to_string());
            }
            if seen.path.contains("/routines/") {
                return (200, routine.to_string());
            }
            finished_select(seen, |_| (200, one_column_page(&["a"], 1, None)))
        })
        .await;
        let profile = read_only_profile();
        let ran = run(&client(&profile, port), &profile, "SELECT * FROM sales.v").await;
        assert_eq!(ran.result.is_ok(), allowed, "{shown}");
        assert_eq!(log.lock().unwrap().iter().any(Seen::is_run), allowed);
    }
}

#[tokio::test]
async fn no_billing_project_means_no_job() {
    let (port, log) = serve(|_| (500, String::new())).await;
    let mut profile = profile();
    profile.warehouse = None;
    let error = run(&client(&profile, port), &profile, "SELECT 1")
        .await
        .result
        .unwrap_err();
    assert!(
        matches!(error, StudioError::InvalidProfileMessage(_)),
        "{error:?}"
    );
    assert!(log.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_token_is_only_for_googles_host_and_is_required() {
    let mut elsewhere = profile();
    elsewhere.server = "bigquery.googleapis.com.example.net".into();
    assert!(matches!(
        bigquery::open_client(&elsewhere).await,
        Err(StudioError::InvalidProfileMessage(_))
    ));
    let mut loopback = profile();
    loopback.server = "127.0.0.1".into();
    assert!(bigquery::open_client(&loopback).await.is_err());
    let mut signed_out = profile();
    signed_out.runtime_cloud_iam_token = None;
    assert!(matches!(
        bigquery::open_client(&signed_out).await,
        Err(StudioError::AuthenticationMessage(_))
    ));
}

// ---------------------------------------------------------------------------
// Dry run, connection test, catalog
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_dry_run_estimates_or_explains_and_never_runs() {
    let (port, log) = serve(|seen| {
        let bad = seen.body["configuration"]["query"]["query"]
            .as_str()
            .is_some_and(|sql| sql.contains("FORM"));
        if bad {
            (400, fixture("error_syntax.json"))
        } else {
            (200, fixture("dry_run_select.json"))
        }
    })
    .await;
    let client = client(&profile(), port);
    let dry = bigquery::dry_run(&client, "SELECT id FROM sales.orders")
        .await
        .unwrap();
    assert_eq!(dry.bytes_processed, Some(5_242_880));
    assert_eq!(dry.accuracy, Accuracy::UpperBound);
    assert_eq!(dry.statement_type.as_deref(), Some("SELECT"));
    assert_eq!(dry.referenced_tables[0].name, "orders");
    assert_eq!(dry.schema[0].name, "id");
    let problem = bigquery::dry_run(&client, "SELECT id\n  FORM x")
        .await
        .unwrap()
        .error
        .unwrap();
    assert_eq!(problem.position, Some(SqlPosition { line: 2, column: 3 }));
    bigquery::test_client(&client, Duration::from_secs(5))
        .await
        .unwrap();
    assert!(log.lock().unwrap().iter().all(Seen::is_dry_run));
}

#[tokio::test]
async fn the_catalog_is_read_without_starting_a_job() {
    let (port, log) = serve(|seen| match seen.path.as_str() {
        "projects" => (
            200,
            json!({ "projects": [{ "projectReference": { "projectId": "other" } }] }).to_string(),
        ),
        "projects/data/datasets" if seen.query.contains("pageToken=2") => (
            200,
            json!({ "datasets": [{ "datasetReference": { "datasetId": "sales" } }] }).to_string(),
        ),
        "projects/data/datasets" => (
            200,
            json!({ "datasets": [{ "datasetReference": { "datasetId": "web" } }],
                    "unreachable": ["asia-south1"], "nextPageToken": "2" })
            .to_string(),
        ),
        "projects/data/datasets/sales/tables" => (200, fixture("tables_list.json")),
        path if path.starts_with("projects/data/datasets/sales/tables/") => {
            (200, fixture("table_orders.json"))
        }
        _ => (200, "{}".to_string()),
    })
    .await;
    // Even a read-only connection with no billing project can browse.
    let mut profile = read_only_profile();
    profile.warehouse = None;
    let client = client(&profile, port);
    let query = async |query: MetadataQuery| {
        bigquery::query_rows_on_client(&client, &bigquery_sql(&query))
            .await
            .unwrap()
            .rows
    };

    let projects = bigquery::list_databases_on_client(&client).await.unwrap();
    let names: Vec<&str> = projects.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(names, ["data", "other"]);

    let datasets = run(&client, &profile, &bigquery_sql(&MetadataQuery::Schemas)).await;
    datasets.result.as_ref().unwrap();
    assert_eq!(datasets.rows(0), [vec![text("sales")], vec![text("web")]]);
    assert!(
        datasets
            .messages()
            .iter()
            .any(|m| m.contains("asia-south1"))
    );

    let sales = || Some("sales".to_string());
    let tables = query(MetadataQuery::Tables { schema: sales() }).await;
    let names: Vec<&CellValue> = tables.iter().map(|row| &row[1]).collect();
    assert_eq!(names, [&text("events_*"), &text("orders")]);
    let views = query(MetadataQuery::Views { schema: sales() }).await;
    assert_eq!(views[0][1], text("recent"));

    let columns = query(MetadataQuery::Columns {
        schema: "sales".into(),
        object: "orders".into(),
    })
    .await;
    assert_eq!(columns[1][0], text("total"));
    assert_eq!(columns[1][1], text("NUMERIC(10, 2)"));
    assert_eq!(columns[0][5], CellValue::Bool(false));
    assert_eq!(columns[2][1], text("ARRAY<STRUCT<sku STRING>>"));

    // A date-sharded name is answered from its newest shard.
    query(MetadataQuery::Columns {
        schema: "sales".into(),
        object: "events_*".into(),
    })
    .await;
    let comments = query(MetadataQuery::ObjectComments {
        schema: sales(),
        table: Some("orders".into()),
        search: Some("EUROS".into()),
    })
    .await;
    assert_eq!(
        comments,
        [vec![
            text("sales"),
            text("orders"),
            text("total"),
            text("In euros")
        ]]
    );

    let log = log.lock().unwrap();
    assert!(log.iter().all(|s| s.method == "GET"), "{log:?}");
    assert!(
        log.iter()
            .any(|s| s.path.ends_with("/tables/events_20240102"))
    );
}

#[tokio::test]
async fn a_catalog_that_repeats_its_page_token_still_ends() {
    let (port, log) = serve(|_| {
        (
            200,
            json!({ "datasets": [{ "datasetReference": { "datasetId": "d" } }],
                    "nextPageToken": "again" })
            .to_string(),
        )
    })
    .await;
    let profile = profile();
    let sql = bigquery_sql(&MetadataQuery::Schemas);
    run(&client(&profile, port), &profile, &sql)
        .await
        .result
        .unwrap();
    assert_eq!(log.lock().unwrap().len(), 2);
}

// ---------------------------------------------------------------------------
// Query cache, custom labels, per-child script stats, BI Engine, preview, catalog
// ---------------------------------------------------------------------------

#[tokio::test]
async fn use_query_cache_and_custom_labels_flow_from_settings_to_jobs_insert() {
    let (port, log) =
        serve(|seen| finished_select(seen, |_| (200, one_column_page(&["ok"], 1, None)))).await;
    let mut profile = profile();
    profile.warehouse = Some(WarehouseSettings::BigQuery(BigQuerySettings {
        billing_project: "bill".into(),
        location: Some("EU".into()),
        use_query_cache: Some(false),
        labels: vec![
            ("team".into(), "finops".into()),
            ("cost_center".into(), "eng".into()),
        ],
        ..BigQuerySettings::default()
    }));
    let ran = run(&client(&profile, port), &profile, "SELECT 1").await;
    ran.result.as_ref().unwrap();

    let log = log.lock().unwrap();
    let insert = log.iter().find(|s| s.is_run()).unwrap();
    assert_eq!(
        insert.body["configuration"]["query"]["useQueryCache"],
        false
    );
    assert_eq!(
        insert.body["configuration"]["labels"],
        json!({
            "client": "sqlly",
            "team": "finops",
            "cost_center": "eng",
        })
    );
}

#[tokio::test]
async fn script_emits_per_child_job_statistics_with_bytes_slots_cache_and_query_plan() {
    let children_json = json!({
        "kind": "bigquery#jobList",
        "jobs": [
            {
                "id": "bill:EU.c2",
                "jobReference": { "projectId": "bill", "jobId": "c2", "location": "EU" },
                "status": { "state": "DONE" },
                "statistics": {
                    "parentJobId": "job_x",
                    "scriptStatistics": { "evaluationKind": "STATEMENT" },
                    "query": {
                        "statementType": "SELECT",
                        "totalBytesProcessed": "2048",
                        "totalBytesBilled": "10485760",
                        "totalSlotMs": "120",
                        "cacheHit": false,
                        "queryPlan": [{ "id": "0", "name": "S00: Input", "recordsRead": "10", "recordsWritten": "1" }]
                    }
                }
            },
            {
                "id": "bill:EU.c1",
                "jobReference": { "projectId": "bill", "jobId": "c1", "location": "EU" },
                "status": { "state": "DONE" },
                "statistics": {
                    "parentJobId": "job_x",
                    "scriptStatistics": { "evaluationKind": "STATEMENT" },
                    "query": {
                        "statementType": "SELECT",
                        "totalBytesProcessed": "0",
                        "totalBytesBilled": "0",
                        "totalSlotMs": "0",
                        "cacheHit": true
                    }
                }
            }
        ]
    })
    .to_string();

    let (port, _) = serve(move |seen| {
        if seen.is_insert() {
            (200, fixture("job_script_done.json"))
        } else if seen.query.contains("parentJobId=job_x") {
            (200, children_json.clone())
        } else if seen.path.ends_with("/queries/c1") {
            (200, one_column_page(&["cached"], 1, None))
        } else if seen.path.ends_with("/queries/c2") {
            (200, one_column_page(&["scanned"], 1, None))
        } else {
            (404, "{}".to_string())
        }
    })
    .await;

    let profile = profile();
    let ran = run(&client(&profile, port), &profile, "SELECT 1; SELECT 2").await;
    ran.result.as_ref().unwrap();

    let all = ran.all_statistics();
    // 2 child jobs + 1 parent script job.
    assert_eq!(all.len(), 3, "{all:?}");
    assert_eq!(all[0].request_id.as_deref(), Some("c1"));
    assert_eq!(all[0].cache_hit, Some(true));
    assert_eq!(all[0].bytes_billed, Some(0));
    assert_eq!(all[0].result_rows, Some(1));

    assert_eq!(all[1].request_id.as_deref(), Some("c2"));
    assert_eq!(all[1].cache_hit, Some(false));
    assert_eq!(all[1].bytes_scanned, Some(2048));
    assert_eq!(all[1].bytes_billed, Some(10_485_760));
    assert_eq!(all[1].slot_ms, Some(120));
    assert!(all[1].raw_json.contains("queryPlan"));

    assert_eq!(all[2].statement_type.as_deref(), Some("SCRIPT"));
}

#[tokio::test]
async fn zero_cost_table_preview_uses_tabledata_list_with_no_jobs_and_zero_billed_bytes() {
    let table_meta = json!({
        "tableReference": { "projectId": "data", "datasetId": "sales", "tableId": "orders" },
        "type": "TABLE",
        "requirePartitionFilter": true,
        "schema": {
            "fields": [
                { "name": "id", "type": "INTEGER", "mode": "REQUIRED" },
                { "name": "customer", "type": "STRING" },
                { "name": "created_at", "type": "TIMESTAMP" }
            ]
        }
    })
    .to_string();
    let table_data = json!({
        "kind": "bigquery#tableDataList",
        "totalRows": "2",
        "rows": [
            { "f": [{ "v": "101" }, { "v": "Alice" }, { "v": "1714566600123456" }] },
            { "f": [{ "v": "102" }, { "v": "Bob" }, { "v": null }] }
        ]
    })
    .to_string();

    let (port, log) = serve(move |seen| {
        if seen.path == "projects/data/datasets/sales/tables/orders" {
            (200, table_meta.clone())
        } else if seen.path == "projects/data/datasets/sales/tables/orders/data" {
            assert!(seen.query.contains("maxResults=25"), "{}", seen.query);
            (200, table_data.clone())
        } else {
            (404, "{}".to_string())
        }
    })
    .await;

    let profile = profile();
    let c = client(&profile, port);

    // Direct helper call
    let set = bigquery::preview_table_on_client(&c, "data", "sales", "orders", 25)
        .await
        .unwrap();
    assert_eq!(set.columns.len(), 3);
    assert_eq!(set.columns[0].name, "id");
    assert_eq!(set.rows.len(), 2);
    assert_eq!(
        set.rows[0],
        vec![
            CellValue::I64(101),
            text("Alice"),
            text("2024-05-01T12:30:00.123456Z")
        ]
    );

    // Standard query pipeline via preview marker
    let marker = "/* sqlly:bigquery-preview project=data dataset=sales table=orders limit=25 */";
    let ran = run(&c, &profile, marker).await;
    ran.result.as_ref().unwrap();
    assert_eq!(ran.rows(0).len(), 2);
    let stats = ran.statistics().unwrap();
    assert_eq!(stats.bytes_billed, Some(0));
    assert_eq!(stats.bytes_scanned, Some(0));
    assert_eq!(stats.result_rows, Some(2));
    assert_eq!(stats.statement_type.as_deref(), Some("TABLEDATA_LIST"));

    // No POST /jobs calls were ever sent!
    let log = log.lock().unwrap();
    assert!(log.iter().all(|s| s.method == "GET"), "{log:?}");
    assert!(!log.iter().any(|s| s.path.ends_with("/jobs")));
}

#[tokio::test]
async fn catalog_distinguishes_snapshots_clones_concrete_shard_ddl_and_rich_properties() {
    let tables_list = json!({
        "tables": [
            { "tableReference": { "tableId": "events_20240101" }, "type": "TABLE" },
            { "tableReference": { "tableId": "events_20240103" }, "type": "TABLE" },
            { "tableReference": { "tableId": "orders_snap" }, "type": "SNAPSHOT" },
            { "tableReference": { "tableId": "orders_clone" }, "type": "CLONE" }
        ]
    })
    .to_string();
    let newest_shard = json!({
        "tableReference": { "projectId": "data", "datasetId": "sales", "tableId": "events_20240103" },
        "type": "TABLE",
        "location": "EU",
        "creationTime": "1704240000000",
        "lastModifiedTime": "1704326400000",
        "numRows": "4200",
        "numBytes": "1048576",
        "numActiveLogicalBytes": "524288",
        "numLongTermLogicalBytes": "524288",
        "numActivePhysicalBytes": "262144",
        "numLongTermPhysicalBytes": "131072",
        "requirePartitionFilter": true,
        "timePartitioning": { "type": "DAY", "field": "event_date" },
        "clustering": { "fields": ["user_id", "country"] },
        "schema": {
            "fields": [
                { "name": "event_date", "type": "DATE" },
                { "name": "user_id", "type": "INT64" },
                { "name": "country", "type": "STRING" }
            ]
        }
    })
    .to_string();
    let dataset_info = json!({
        "datasetReference": { "projectId": "data", "datasetId": "sales" },
        "location": "EU",
        "description": "Sales data",
        "creationTime": "1700000000000",
        "lastModifiedTime": "1704000000000",
        "defaultTableExpirationMs": "86400000"
    })
    .to_string();

    let (port, _) = serve(move |seen| {
        if seen.path == "projects/data/datasets/sales/tables" {
            (200, tables_list.clone())
        } else if seen.path == "projects/data/datasets/sales/routines" {
            (200, json!({ "routines": [] }).to_string())
        } else if seen.path == "projects/data/datasets/sales/tables/events_20240103" {
            (200, newest_shard.clone())
        } else if seen.path == "projects/data/datasets/sales" {
            (200, dataset_info.clone())
        } else {
            (404, "{}".to_string())
        }
    })
    .await;

    let profile = profile();
    let c = client(&profile, port);

    // Inventory distinguishes SNAPSHOT and CLONE instead of lumping them into TABLE.
    let inv = bigquery::query_rows_on_client(
        &c,
        &bigquery_sql(&MetadataQuery::ObjectInventory {
            schema: Some("sales".into()),
        }),
    )
    .await
    .unwrap();
    let kinds: Vec<(&CellValue, &CellValue)> = inv.rows.iter().map(|r| (&r[2], &r[0])).collect();
    assert!(
        kinds.contains(&(&text("orders_snap"), &text("SNAPSHOT"))),
        "{kinds:?}"
    );
    assert!(
        kinds.contains(&(&text("orders_clone"), &text("CLONE"))),
        "{kinds:?}"
    );
    assert!(
        kinds.contains(&(&text("events_*"), &text("TABLE"))),
        "{kinds:?}"
    );

    // Date-shard DDL uses newest concrete shard name, not `events_*`.
    let ddl = bigquery::query_rows_on_client(
        &c,
        &bigquery_sql(&MetadataQuery::ObjectDefinition {
            schema: "sales".into(),
            object: "events_*".into(),
        }),
    )
    .await
    .unwrap();
    let CellValue::String(ddl_text) = &ddl.rows[0][0] else {
        panic!("expected DDL string");
    };
    assert!(
        ddl_text.contains("CREATE TABLE `data.sales.events_20240103`"),
        "{ddl_text}"
    );
    assert!(!ddl_text.contains("events_*"), "{ddl_text}");

    // TableGeneral exposes location, partitioning, clustering, storage bytes.
    let general = bigquery::query_rows_on_client(
        &c,
        &bigquery_sql(&MetadataQuery::TableGeneral {
            schema: "sales".into(),
            table: "events_*".into(),
        }),
    )
    .await
    .unwrap();
    let row = &general.rows[0];
    assert_eq!(row[4], CellValue::I64(4200));
    assert_eq!(row[5], text("TABLE"));
    assert_eq!(row[6], text("EU"));
    assert_eq!(row[7], text("`event_date`"));
    assert_eq!(row[8], text("user_id, country"));
    assert_eq!(row[9], CellValue::Bool(true));
    assert_eq!(row[10], CellValue::I64(1_048_576));
    assert_eq!(row[11], CellValue::I64(524_288));

    // DatasetGeneral exposes dataset location and expiration.
    let ds = bigquery::query_rows_on_client(
        &c,
        &sqlly_intel::metadata::bigquery_dialect::CatalogRequest::DatasetGeneral {
            dataset: "sales".into(),
        }
        .to_text(),
    )
    .await
    .unwrap();
    assert_eq!(ds.rows[0][0], text("sales"));
    assert_eq!(ds.rows[0][1], text("EU"));
    assert_eq!(ds.rows[0][2], text("Sales data"));
    assert_eq!(ds.rows[0][5], CellValue::I64(86_400_000));
}

#[tokio::test]
async fn catalog_cache_survives_token_refresh_and_does_not_collide_across_query_params() {
    let table_calls = Arc::new(AtomicUsize::new(0));
    let calls = table_calls.clone();
    let (port, _) = serve(move |seen| {
        if seen.path == "projects/data/datasets" {
            (
                200,
                json!({ "datasets": [{ "datasetReference": { "datasetId": "cache_ds" } }] })
                    .to_string(),
            )
        } else if seen.path == "projects/data/datasets/cache_ds/tables" {
            (
                200,
                json!({ "tables": [{ "tableReference": { "tableId": "t1" }, "type": "TABLE" }] })
                    .to_string(),
            )
        } else if seen.path == "projects/data/datasets/cache_ds/tables/t1" {
            calls.fetch_add(1, Ordering::SeqCst);
            (
                200,
                json!({
                    "tableReference": { "projectId": "data", "datasetId": "cache_ds", "tableId": "t1" },
                    "type": "TABLE",
                    "schema": { "fields": [{ "name": "id", "type": "INT64" }] }
                })
                .to_string(),
            )
        } else {
            (404, "{}".to_string())
        }
    })
    .await;

    let mut p1 = profile();
    p1.runtime_cloud_iam_token = Some("short-lived-token-A".into());
    let c1 = client(&p1, port);
    bigquery::query_rows_on_client(&c1, &bigquery_sql(&MetadataQuery::AllColumns))
        .await
        .unwrap();
    assert_eq!(table_calls.load(Ordering::SeqCst), 1);

    // Same profile after an hourly token refresh -> cache HIT, no extra GET /tables/t1.
    let mut p2 = p1.clone();
    p2.runtime_cloud_iam_token = Some("short-lived-token-B".into());
    let c2 = client(&p2, port);
    bigquery::query_rows_on_client(&c2, &bigquery_sql(&MetadataQuery::AllPrimaryKeys))
        .await
        .unwrap();
    assert_eq!(table_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn use_session_creates_session_once_and_reuses_session_id_on_next_run() {
    let (port, log) = serve(|seen| {
        if seen.is_run() {
            let id = seen.body["jobReference"]["jobId"].as_str().unwrap_or("j");
            (
                200,
                json!({
                    "jobReference": { "projectId": "bill", "jobId": id, "location": "EU" },
                    "status": { "state": "DONE" },
                    "statistics": {
                        "sessionInfo": { "sessionId": "bq-session-42" },
                        "query": { "statementType": "SELECT" }
                    }
                })
                .to_string(),
            )
        } else if seen.path.starts_with("projects/bill/queries/") {
            (200, one_column_page(&["1"], 1, None))
        } else {
            (404, "{}".to_string())
        }
    })
    .await;

    let mut profile = profile();
    profile.warehouse = Some(WarehouseSettings::BigQuery(BigQuerySettings {
        billing_project: "bill".into(),
        location: Some("EU".into()),
        use_session: true,
        ..BigQuerySettings::default()
    }));
    let c = client(&profile, port);
    assert_eq!(c.session_id(), None);

    run(&c, &profile, "CREATE TEMP TABLE t AS SELECT 1")
        .await
        .result
        .unwrap();
    assert_eq!(c.session_id().as_deref(), Some("bq-session-42"));

    run(&c, &profile, "SELECT * FROM t").await.result.unwrap();

    let log = log.lock().unwrap();
    let inserts: Vec<_> = log.iter().filter(|s| s.is_run()).collect();
    assert_eq!(inserts.len(), 2);
    assert_eq!(
        inserts[0].body["configuration"]["query"]["createSession"],
        true
    );
    assert!(
        inserts[1].body["configuration"]["query"]
            .get("createSession")
            .is_none()
    );
    let props = inserts[1].body["configuration"]["query"]["connectionProperties"]
        .as_array()
        .expect("connectionProperties on second run");
    assert!(
        props
            .iter()
            .any(|p| p["key"] == "session_id" && p["value"] == "bq-session-42"),
        "{props:?}"
    );
}

#[tokio::test]
async fn bigquery_models_catalog_uses_zero_job_models_list_endpoint() {
    let (port, log) = serve(|seen| {
        if seen.path == "projects/data/datasets/ml/models" {
            (
                200,
                json!({
                    "models": [{
                        "modelReference": {
                            "projectId": "data",
                            "datasetId": "ml",
                            "modelId": "churn_boosted"
                        },
                        "modelType": "BOOSTED_TREE_CLASSIFIER",
                        "creationTime": "1700000000000",
                        "lastModifiedTime": "1704000000000"
                    }]
                })
                .to_string(),
            )
        } else {
            (404, "{}".to_string())
        }
    })
    .await;

    let profile = profile();
    let c = client(&profile, port);
    let models = bigquery::query_rows_on_client(
        &c,
        &sqlly_intel::metadata::bigquery_dialect::CatalogRequest::Models {
            dataset: Some("ml".into()),
        }
        .to_text(),
    )
    .await
    .unwrap();
    assert_eq!(models.rows.len(), 1);
    assert_eq!(models.rows[0][0], text("ml"));
    assert_eq!(models.rows[0][1], text("churn_boosted"));
    assert_eq!(models.rows[0][2], text("BOOSTED_TREE_CLASSIFIER"));

    let log = log.lock().unwrap();
    assert!(
        log.iter().all(|s| !s.is_run()),
        "models.list must not start a BigQuery job"
    );
}
