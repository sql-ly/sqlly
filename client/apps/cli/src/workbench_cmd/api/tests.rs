//! The API over a real socket: a SQLite file behind it where a database is
//! needed, a fake executor where a query has to hang.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use parking_lot::Mutex;
use serde_json::{Value, json};
use sqlly_core::{
    CellValue, ConnectionProfile, DatabaseType, MaskRule, ResultColumn, RuleScope, SecretProvider,
    SecretRef, StudioResult,
};
use sqlly_services::mcp::audit::AuditRecord;
use sqlly_services::mcp::host::{AuditSink, McpHost, PolicySource, StoreSource};
use sqlly_services::mcp::policy::McpPolicy;
use sqlly_services::mcp::store_view::StoreView;
use sqlly_services::query::{QueryEvent, QueryExecutor, QueryHandle};
use sqlly_services::{DefaultMetadataService, Services};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::state::Api;
use super::{OPENAPI, serve_on};

const TOKEN: &str = "0123456789abcdef0123456789abcdef";
const HIDDEN: &str = "marker-value-nobody-may-see";

struct Saved(Vec<ConnectionProfile>);
impl StoreSource for Saved {
    fn load(&self) -> Result<StoreView, String> {
        Ok(StoreView {
            profiles: self.0.clone(),
            ..Default::default()
        })
    }
}

struct Rules(McpPolicy);
impl PolicySource for Rules {
    fn load(&self) -> McpPolicy {
        self.0.clone()
    }
}

struct Log(Arc<Mutex<Vec<AuditRecord>>>);
impl AuditSink for Log {
    fn record(&self, record: AuditRecord) {
        self.0.lock().push(record);
    }
}

fn sqlite(name: &str, file: &Path) -> ConnectionProfile {
    let mut profile = ConnectionProfile::sql_login(
        name,
        file.to_string_lossy().as_ref(),
        "",
        SecretRef {
            provider: SecretProvider::InMemory,
            key: HIDDEN.into(),
        },
    );
    profile.name = name.into();
    profile.database_type = DatabaseType::Sqlite;
    profile.database = Some("main".into());
    profile
}

struct Server {
    port: u16,
    log: Arc<Mutex<Vec<AuditRecord>>>,
    stop: CancellationToken,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

struct Answer {
    status: u16,
    head: String,
    text: String,
    json: Value,
}

impl Server {
    async fn start(
        services: Services,
        profiles: Vec<ConnectionProfile>,
        policy: McpPolicy,
    ) -> Self {
        let log = Arc::new(Mutex::new(Vec::new()));
        let host = Arc::new(McpHost::with_audit(
            services,
            Arc::new(Saved(profiles)),
            Arc::new(Rules(policy)),
            Arc::new(Log(log.clone())),
        ));
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = CancellationToken::new();
        let api = Api::new(host, TOKEN.into(), port);
        let stopped = stop.clone();
        tokio::spawn(async move { serve_on(listener, api, stopped).await.map_err(|_| ()) });
        Self { port, log, stop }
    }

    async fn open(&self, method: &str, path: &str, headers: &str, body: &str) -> TcpStream {
        let mut stream = TcpStream::connect(("127.0.0.1", self.port)).await.unwrap();
        let request = format!(
            "{method} {path} HTTP/1.1\r\nConnection: close\r\n{headers}Content-Length: {}\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(request.as_bytes()).await.unwrap();
        stream
    }

    async fn raw(&self, method: &str, path: &str, headers: &str, body: &str) -> Answer {
        let mut stream = self.open(method, path, headers, body).await;
        let mut bytes = Vec::new();
        stream.read_to_end(&mut bytes).await.unwrap();
        let answer = String::from_utf8(bytes).unwrap();
        let (head, text) = answer.split_once("\r\n\r\n").unwrap();
        Answer {
            status: head.split(' ').nth(1).unwrap().parse().unwrap(),
            head: head.to_ascii_lowercase(),
            text: text.to_string(),
            json: serde_json::from_str(text).unwrap_or(Value::Null),
        }
    }

    fn headers(&self) -> String {
        format!(
            "Host: 127.0.0.1:{}\r\nAuthorization: Bearer {TOKEN}\r\nContent-Type: application/json\r\n",
            self.port
        )
    }

    async fn get(&self, path: &str) -> Answer {
        self.raw("GET", path, &self.headers(), "").await
    }

    async fn post(&self, path: &str, body: Value) -> Answer {
        self.raw("POST", path, &self.headers(), &body.to_string())
            .await
    }
}

/// A database with 250 numbers and one person whose password must stay hidden.
fn database() -> (tempfile::TempDir, std::path::PathBuf) {
    let folder = tempfile::tempdir().unwrap();
    let file = folder.path().join("shop.db");
    let db = rusqlite::Connection::open(&file).unwrap();
    db.execute_batch(&format!(
        "CREATE TABLE numbers (i INTEGER);
         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 250)
         INSERT INTO numbers SELECT i FROM n;
         CREATE TABLE people (id INTEGER, password TEXT);
         INSERT INTO people VALUES (1, '{HIDDEN}');
         CREATE TABLE payroll (id INTEGER);"
    ))
    .unwrap();
    (folder, file)
}

#[tokio::test]
async fn a_result_is_paged_from_one_run() {
    let (_folder, file) = database();
    let server = Server::start(
        Services::new(),
        vec![sqlite("shop", &file)],
        McpPolicy::default(),
    )
    .await;
    let first = server
        .post(
            "/v1/connections/shop/query",
            json!({ "sql": "SELECT i FROM numbers ORDER BY i", "page_size": 5000 }),
        )
        .await;
    assert_eq!(first.status, 200, "{}", first.text);
    let mut page = first.json["data"].clone();
    let id = page["query_id"].as_str().unwrap().to_string();
    assert_eq!(page["row_count"], 250);
    assert_eq!(page["truncated"], Value::Null);
    let mut seen: Vec<i64> = Vec::new();
    loop {
        let rows = page["rows"].as_array().unwrap();
        assert!(rows.len() <= 100, "a page keeps to the policy's row limit");
        seen.extend(rows.iter().map(|row| row[0].as_i64().unwrap()));
        let Some(next) = page["next_offset"].as_u64() else {
            break;
        };
        let more = server
            .get(&format!("/v1/queries/{id}/rows?offset={next}"))
            .await;
        page = more.json["data"].clone();
    }
    assert_eq!(seen, (1..=250).collect::<Vec<i64>>());
    let runs = |log: &[AuditRecord]| log.iter().filter(|r| r.tool == "api_query").count();
    assert_eq!(runs(&server.log.lock()), 1);

    let cut = server
        .post(
            "/v1/connections/shop/query",
            json!({ "sql": "SELECT i FROM numbers", "max_rows": 7 }),
        )
        .await;
    assert_eq!(cut.json["data"]["row_count"], 7);
    assert_eq!(cut.json["data"]["truncated"], "row_limit");
}

#[tokio::test]
async fn rules_hold_and_secrets_stay_inside() {
    let (_folder, file) = database();
    let mut production = sqlite("live", &file);
    production.id = sqlly_core::ConnectionId(Uuid::new_v4());
    production.production_override = Some(true);
    let mut policy = McpPolicy {
        allow_break_glass: false,
        ..Default::default()
    };
    policy.global_table_policy.deny = vec!["payroll".into()];
    let server = Server::start(
        Services::new(),
        vec![sqlite("shop", &file), production],
        policy,
    )
    .await;

    let list = server.get("/v1/connections").await;
    assert_eq!(list.json["data"]["connections"][0]["name"], "shop");
    assert!(!list.text.contains(HIDDEN));

    let people = server
        .post(
            "/v1/connections/shop/query",
            json!({ "sql": "SELECT id, password FROM people" }),
        )
        .await;
    assert_eq!(people.status, 200, "{}", people.text);
    assert_eq!(people.json["data"]["columns"][1]["masked"], true);
    assert!(!people.text.contains(HIDDEN), "{}", people.text);

    for (connection, sql) in [
        ("shop", "DELETE FROM numbers"),
        ("shop", "SELECT 1; DROP TABLE numbers"),
        ("shop", "SELECT * FROM payroll"),
        ("live", "SELECT 1"),
    ] {
        let answer = server
            .post(
                &format!("/v1/connections/{connection}/query"),
                json!({ "sql": sql }),
            )
            .await;
        assert_eq!(answer.status, 403, "{sql}: {}", answer.text);
        assert_eq!(answer.json["error"]["code"], "refused");
    }
    let left: i64 = rusqlite::Connection::open(&file)
        .unwrap()
        .query_row("SELECT count(*) FROM numbers", [], |row| row.get(0))
        .unwrap();
    assert_eq!(left, 250);

    let objects = server.get("/v1/connections/shop/objects").await;
    assert_eq!(objects.status, 200, "{}", objects.text);
    assert!(objects.text.contains("numbers"));
    assert!(!objects.text.contains("payroll"));
    let unknown = server.get("/v1/connections/nothing/objects").await;
    assert_eq!(unknown.status, 404);
}

#[tokio::test]
async fn completion_and_checks_know_the_schema() {
    let (_folder, file) = database();
    let server = Server::start(
        Services::new(),
        vec![sqlite("shop", &file)],
        McpPolicy::default(),
    )
    .await;
    let sql = "SELECT * FROM numb";
    let answer = server
        .post(
            "/v1/complete",
            json!({
                "sql": sql,
                "position": { "line": 0, "character": sql.len() },
                "connection": "shop",
                "manual": true,
            }),
        )
        .await;
    assert_eq!(answer.json["data"]["schema"]["state"], "loaded");
    let items = answer.json["data"]["items"].as_array().unwrap();
    assert!(
        items
            .iter()
            .any(|item| item["insert_text"].as_str().unwrap().contains("numbers")),
        "{}",
        answer.text
    );
    let missing = server.post("/v1/complete", json!({ "sql": "x" })).await;
    assert_eq!(missing.status, 400, "the position is missing");
    let nowhere = server.post("/v1/diagnose", json!({ "sql": "x" })).await;
    assert_eq!(nowhere.status, 400);
    for path in ["/v1/diagnose", "/v1/format"] {
        let body = json!({ "sql": "SELECT 1", "dialect": "postgres", "file": "reports/a.sql" });
        let relative = server.post(path, body).await;
        assert_eq!(relative.status, 400, "{path}: {}", relative.text);
    }
}

#[tokio::test]
async fn strangers_are_turned_away_and_never_get_cors_headers() {
    let server = Server::start(Services::new(), Vec::new(), McpPolicy::default()).await;
    let own = format!("Host: 127.0.0.1:{}\r\n", server.port);
    let auth = format!("Authorization: Bearer {TOKEN}\r\n");
    for (method, headers, status) in [
        ("GET", own.clone(), 401),
        (
            "GET",
            format!("Host: evil.example:{}\r\n{auth}", server.port),
            403,
        ),
        (
            "GET",
            format!("{own}{auth}Origin: https://evil.example\r\n"),
            403,
        ),
        (
            "OPTIONS",
            format!("{own}Origin: https://evil.example\r\nAccess-Control-Request-Method: POST\r\n"),
            403,
        ),
        ("GET", format!("{own}{auth}"), 200),
    ] {
        for path in ["/v1/connections", "/v1/openapi.json", "/nowhere"] {
            let answer = server.raw(method, path, &headers, "").await;
            let expected = if status == 200 && path == "/nowhere" {
                404
            } else {
                status
            };
            assert_eq!(answer.status, expected, "{method} {path} {headers}");
            assert!(!answer.head.contains("access-control-"), "{}", answer.head);
        }
    }
}

#[tokio::test]
async fn every_described_route_exists() {
    let server = Server::start(Services::new(), Vec::new(), McpPolicy::default()).await;
    let document: Value = serde_json::from_str(OPENAPI).unwrap();
    for (path, methods) in document["paths"].as_object().unwrap() {
        let address = path
            .replace("{connection}", "none")
            .replace("{query_id}", "none");
        for method in methods.as_object().unwrap().keys() {
            let answer = server
                .raw(
                    &method.to_ascii_uppercase(),
                    &address,
                    &server.headers(),
                    "{}",
                )
                .await;
            assert_ne!(answer.status, 405, "{method} {path}");
            assert_ne!(answer.json["error"]["code"], "no_route", "{method} {path}");
        }
    }
    // The other way round: each route the router adds is described.
    let routes = include_str!("routes.rs").matches(".route(").count();
    assert_eq!(routes, document["paths"].as_object().unwrap().len());
}

#[tokio::test]
async fn a_table_rule_holds_whatever_schema_or_spacing_is_named() {
    let (_folder, file) = database();
    let mut policy = McpPolicy::default();
    policy.global_table_policy.deny = vec!["main.payroll".into()];
    let server = Server::start(Services::new(), vec![sqlite("shop", &file)], policy).await;
    for query in [
        "object=payroll",
        "schema=other&object=payroll",
        "object=payroll%20",
    ] {
        let answer = server
            .get(&format!("/v1/connections/shop/columns?{query}"))
            .await;
        assert_eq!(answer.status, 403, "{query}: {}", answer.text);
    }
}

#[tokio::test]
async fn an_explain_cannot_carry_a_second_statement() {
    let (_folder, file) = database();
    let server = Server::start(
        Services::new(),
        vec![sqlite("shop", &file)],
        McpPolicy::default(),
    )
    .await;
    for raw in [false, true] {
        let answer = server
            .post(
                "/v1/connections/shop/explain",
                json!({ "sql": "SELECT 1; SELECT password FROM people", "raw": raw }),
            )
            .await;
        assert_eq!(answer.status, 403, "{}", answer.text);
        assert!(!answer.text.contains(HIDDEN), "{}", answer.text);
    }
}

/// Answers every query with the same events.
struct Scripted(Vec<QueryEvent>);

#[async_trait]
impl QueryExecutor for Scripted {
    async fn execute(
        &self,
        _profile: &ConnectionProfile,
        _sql: &str,
        _row_buffer: usize,
    ) -> StudioResult<QueryHandle> {
        let (send, events) = mpsc::channel(self.0.len().max(1));
        for event in &self.0 {
            send.try_send(event.clone()).unwrap();
        }
        Ok(QueryHandle {
            task_id: "scripted".into(),
            events,
        })
    }

    async fn cancel(&self, _task_id: &str) -> StudioResult<()> {
        Ok(())
    }
}

async fn scripted(events: Vec<QueryEvent>, max_rows: usize) -> Value {
    let body = json!({ "sql": "SELECT 1 AS a", "max_rows": max_rows });
    let answer = answered(events, body).await;
    assert_eq!(answer.status, 200, "{}", answer.text);
    answer.json["data"].clone()
}

/// What `/query` answers when the database sends `events`.
async fn answered(events: Vec<QueryEvent>, body: Value) -> Answer {
    let queries = Arc::new(Scripted(events));
    let mut services = Services::new();
    services.queries = queries.clone();
    services.metadata = Arc::new(DefaultMetadataService::new(queries));
    let profile = sqlite("script", Path::new("unused.db"));
    let server = Server::start(services, vec![profile], McpPolicy::default()).await;
    server.post("/v1/connections/script/query", body).await
}

fn set(index: usize) -> QueryEvent {
    QueryEvent::ResultSet {
        index,
        columns: vec![ResultColumn {
            name: "a".into(),
            data_type: "text".into(),
            nullable: true,
        }],
    }
}

#[tokio::test]
async fn a_second_result_set_does_not_cut_the_first() {
    let row = |value| vec![vec![CellValue::I64(value)]];
    let page = scripted(
        vec![
            set(0),
            set(1),
            QueryEvent::Rows {
                index: 0,
                rows: row(1),
            },
            QueryEvent::Rows {
                index: 0,
                rows: row(2),
            },
            QueryEvent::Rows {
                index: 1,
                rows: row(3),
            },
            QueryEvent::Completed { elapsed_ms: 1 },
        ],
        10,
    )
    .await;
    assert_eq!(page["row_count"], 2);
    assert_eq!(page["notes"][0], "Only the first result set is returned.");
}

#[tokio::test]
async fn a_cut_value_is_reported_when_reading_stops_inside_its_batch() {
    let long = || vec![CellValue::String("x".repeat(8 * 1024))];
    let page = scripted(
        vec![
            set(0),
            QueryEvent::Rows {
                index: 0,
                rows: vec![long(), long()],
            },
        ],
        1,
    )
    .await;
    assert_eq!(page["truncated"], "row_limit");
    assert_eq!(page["shortened_values"], 1);
}

#[tokio::test]
async fn an_error_does_not_show_a_value_the_statement_may_have_read() {
    // Nothing says what `pick` reads, so what the error quotes may be hidden.
    let message = format!("invalid input syntax for type integer: '{HIDDEN}'");
    let answer = answered(
        vec![QueryEvent::Error { message }],
        json!({ "sql": "SELECT pick(1)" }),
    )
    .await;
    assert_ne!(answer.status, 200);
    assert!(answer.text.contains("invalid input syntax"));
    assert!(!answer.text.contains(HIDDEN), "{}", answer.text);
}

#[tokio::test]
async fn a_column_is_marked_hidden_by_a_rule_that_names_its_schema() {
    let (_folder, file) = database();
    let mut profile = sqlite("shop", &file);
    let rule = |pattern: &str| MaskRule {
        pattern: pattern.into(),
        scope: RuleScope::TableDotColumn,
    };
    profile.masking.include = vec![rule("main.payroll.id"), rule("other.people.id")];
    let server = Server::start(Services::new(), vec![profile], McpPolicy::default()).await;
    for (table, masked) in [("payroll", true), ("people", false)] {
        let answer = server
            .get(&format!("/v1/connections/shop/columns?object={table}"))
            .await;
        let columns = answer.json["data"]["columns"].as_array().unwrap();
        let id = columns.iter().find(|column| column["name"] == "id");
        assert_eq!(id.unwrap()["masked"], masked, "{}", answer.text);
    }
}

/// Starts queries that never end by themselves.
#[derive(Default)]
struct Endless {
    open: Mutex<Vec<mpsc::Sender<QueryEvent>>>,
    cancelled: AtomicUsize,
}

#[async_trait]
impl QueryExecutor for Endless {
    async fn execute(
        &self,
        _profile: &ConnectionProfile,
        _sql: &str,
        _row_buffer: usize,
    ) -> StudioResult<QueryHandle> {
        let (send, events) = mpsc::channel(1);
        self.open.lock().push(send);
        Ok(QueryHandle {
            task_id: "endless".into(),
            events,
        })
    }

    async fn cancel(&self, _task_id: &str) -> StudioResult<()> {
        self.cancelled.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

async fn until(what: &str, mut done: impl FnMut() -> bool) {
    for _ in 0..1_000 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("never happened: {what}");
}

#[tokio::test]
async fn a_query_ends_on_request_on_disconnect_and_on_time() {
    let queries = Arc::new(Endless::default());
    let mut services = Services::new();
    services.queries = queries.clone();
    services.metadata = Arc::new(DefaultMetadataService::new(queries.clone()));
    let profile = sqlite("slow", Path::new("unused.db"));
    let server = Server::start(services, vec![profile], McpPolicy::default()).await;
    let id = Uuid::new_v4();
    let path = "/v1/connections/slow/query";
    let body = json!({ "sql": "SELECT 1", "query_id": id });

    let end = async {
        until("the query starts", || queries.open.lock().len() == 1).await;
        let headers = server.headers();
        server
            .raw("DELETE", &format!("/v1/queries/{id}"), &headers, "")
            .await
    };
    let (answer, ended) = tokio::join!(server.post(path, body.clone()), end);
    assert_eq!(ended.json["data"]["state"], "cancelling");
    assert_eq!(answer.status, 409, "{}", answer.text);
    assert_eq!(answer.json["error"]["code"], "cancelled");
    assert_eq!(queries.cancelled.load(Ordering::SeqCst), 1);

    let stream = server
        .open("POST", path, &server.headers(), &body.to_string())
        .await;
    until("the second query starts", || queries.open.lock().len() == 2).await;
    drop(stream);
    until("the disconnect reaches the database", || {
        queries.cancelled.load(Ordering::SeqCst) == 2
    })
    .await;

    let late = server
        .post(path, json!({ "sql": "SELECT 1", "timeout_seconds": 1 }))
        .await;
    assert_eq!(late.status, 504, "{}", late.text);
    assert_eq!(queries.cancelled.load(Ordering::SeqCst), 3);

    let explain = server
        .open(
            "POST",
            "/v1/connections/slow/explain",
            &server.headers(),
            &json!({ "sql": "SELECT 1" }).to_string(),
        )
        .await;
    until("the plan is asked for", || queries.open.lock().len() == 4).await;
    drop(explain);
    until("the disconnect stops the plan too", || {
        queries.cancelled.load(Ordering::SeqCst) == 4
    })
    .await;
}
