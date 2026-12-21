//! Redshift driver against a scripted server on loopback that speaks the
//! PostgreSQL wire protocol with Redshift's types, errors and authentication
//! requests, taken from the AWS documentation. No AWS service is contacted.

use std::sync::{Arc, Mutex};

use serde_json::Value;
use sqlly_core::{
    CellValue, ConnectionProfile, DatabaseType, EventBus, EventPayload, SecretProvider, SecretRef,
    StudioError, TlsMode, row_channel,
};
use sqlly_engines::redshift::{self, CancelOutcome};
use sqlly_intel::metadata::MetadataQuery;
use sqlly_intel::metadata::redshift_dialect::redshift_sql;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;

const PROCESS_ID: i32 = 1073815670;
const CANCEL_REQUEST: i32 = 80877102;

// ---- wire messages ------------------------------------------------------

fn message(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut out = vec![tag];
    out.extend_from_slice(&(4 + body.len() as i32).to_be_bytes());
    out.extend_from_slice(body);
    out
}

fn auth(code: i32, payload: &[u8]) -> Vec<u8> {
    message(b'R', &[&code.to_be_bytes()[..], payload].concat())
}

fn ready() -> Vec<u8> {
    message(b'Z', b"I")
}

fn complete(tag: &str) -> Vec<u8> {
    message(b'C', &[tag.as_bytes(), b"\0"].concat())
}

fn error(code: &str, text: &str, more: &[(u8, &str)]) -> Vec<u8> {
    let mut body = Vec::new();
    for (field, value) in [(b'S', "ERROR"), (b'C', code), (b'M', text)]
        .iter()
        .chain(more)
    {
        body.push(*field);
        body.extend_from_slice(value.as_bytes());
        body.push(0);
    }
    body.push(0);
    message(b'E', &body)
}

fn describe(columns: &[(&str, u32, i32)]) -> Vec<u8> {
    let mut body = (columns.len() as i16).to_be_bytes().to_vec();
    for (name, oid, modifier) in columns {
        body.extend_from_slice(name.as_bytes());
        body.push(0);
        body.extend_from_slice(&0i32.to_be_bytes());
        body.extend_from_slice(&0i16.to_be_bytes());
        body.extend_from_slice(&oid.to_be_bytes());
        body.extend_from_slice(&(-1i16).to_be_bytes());
        body.extend_from_slice(&modifier.to_be_bytes());
        body.extend_from_slice(&0i16.to_be_bytes());
    }
    message(b'T', &body)
}

fn row(values: &[Option<&str>]) -> Vec<u8> {
    let mut body = (values.len() as i16).to_be_bytes().to_vec();
    for value in values {
        match value {
            Some(text) => {
                body.extend_from_slice(&(text.len() as i32).to_be_bytes());
                body.extend_from_slice(text.as_bytes());
            }
            None => body.extend_from_slice(&(-1i32).to_be_bytes()),
        }
    }
    message(b'D', &body)
}

/// One text column `c` with these values.
fn table(values: &[&str]) -> Vec<u8> {
    let mut out = describe(&[("c", 25, -1)]);
    for value in values {
        out.extend(row(&[Some(value)]));
    }
    out.extend(complete("SELECT"));
    out
}

fn fixture(name: &str) -> Vec<u8> {
    let path = format!(
        "{}/tests/fixtures/redshift/{name}",
        env!("CARGO_MANIFEST_DIR")
    );
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
    let value: Value = serde_json::from_str(&text).unwrap();
    let columns: Vec<(&str, u32, i32)> = value["columns"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| {
            (
                c[0].as_str().unwrap(),
                c[1].as_u64().unwrap() as u32,
                c[2].as_i64().unwrap() as i32,
            )
        })
        .collect();
    let mut out = describe(&columns);
    for values in value["rows"].as_array().unwrap() {
        let values: Vec<_> = values
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str())
            .collect();
        out.extend(row(&values));
    }
    out.extend(complete("SELECT"));
    out
}

// ---- scripted server ----------------------------------------------------

enum Reply {
    /// These messages, then "ready".
    Send(Vec<u8>),
    /// These bytes, then the socket closes.
    SendAndClose(Vec<u8>),
    /// These messages, then nothing until a cancel request arrives.
    UntilCancelled(Vec<u8>),
}

#[derive(Clone, Copy)]
enum SignIn {
    Trust,
    Cleartext,
    Md5,
    /// Redshift's own methods, 13 and 14.
    Vendor(i32),
}

#[derive(Default)]
struct Seen {
    startups: Mutex<Vec<String>>,
    passwords: Mutex<Vec<String>>,
    queries: Mutex<Vec<String>>,
    cancels: Mutex<Vec<i32>>,
    cancelled: Notify,
}

impl Seen {
    fn queries(&self) -> Vec<String> {
        self.queries.lock().unwrap().clone()
    }
}

type Script = Arc<dyn Fn(&str) -> Reply + Send + Sync>;

async fn serve(
    sign_in: SignIn,
    script: impl Fn(&str) -> Reply + Send + Sync + 'static,
) -> (ConnectionProfile, Arc<Seen>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(Seen::default());
    let script: Script = Arc::new(script);
    let shared = seen.clone();
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            tokio::spawn(session(socket, sign_in, script.clone(), shared.clone()));
        }
    });
    let mut profile = ConnectionProfile::sql_login(
        "redshift",
        "127.0.0.1",
        "ann",
        SecretRef {
            provider: SecretProvider::InMemory,
            key: "Secret1".into(),
        },
    );
    profile.database_type = DatabaseType::Redshift;
    profile.port = port;
    profile.database = Some("dev".into());
    profile.tls_mode = TlsMode::Disable;
    (profile, seen)
}

async fn read_message(socket: &mut TcpStream) -> Option<(u8, String)> {
    let tag = socket.read_u8().await.ok()?;
    let length = socket.read_i32().await.ok()? as usize;
    let mut body = vec![0; length - 4];
    socket.read_exact(&mut body).await.ok()?;
    let text = String::from_utf8_lossy(&body);
    Some((tag, text.trim_end_matches('\0').to_string()))
}

async fn session(
    mut socket: TcpStream,
    sign_in: SignIn,
    script: Script,
    seen: Arc<Seen>,
) -> Option<()> {
    let length = socket.read_i32().await.ok()? as usize;
    let mut startup = vec![0; length - 4];
    socket.read_exact(&mut startup).await.ok()?;
    let code = i32::from_be_bytes(startup[..4].try_into().unwrap());
    if code == CANCEL_REQUEST {
        let pid = i32::from_be_bytes(startup[4..8].try_into().unwrap());
        seen.cancels.lock().unwrap().push(pid);
        seen.cancelled.notify_one();
        return None;
    }
    let text = String::from_utf8_lossy(&startup[4..]).replace('\0', " ");
    seen.startups.lock().unwrap().push(text);
    let ask = match sign_in {
        SignIn::Trust => None,
        SignIn::Cleartext => Some(auth(3, &[])),
        SignIn::Md5 => Some(auth(5, &[1, 2, 3, 4])),
        SignIn::Vendor(code) => Some(auth(code, &[0; 32])),
    };
    if let Some(ask) = ask {
        socket.write_all(&ask).await.ok()?;
        let (_, password) = read_message(&mut socket).await?;
        let refused = password == "wrong";
        seen.passwords.lock().unwrap().push(password);
        if refused {
            let text = "password authentication failed for user \"ann\"";
            socket.write_all(&error("28000", text, &[])).await.ok()?;
            return None;
        }
    }
    let key = [PROCESS_ID.to_be_bytes(), 9i32.to_be_bytes()].concat();
    let hello = [auth(0, &[]), message(b'K', &key), ready()].concat();
    socket.write_all(&hello).await.ok()?;

    while let Some((b'Q', sql)) = read_message(&mut socket).await {
        if sql.starts_with("SET extra_float_digits") {
            let done = [complete("SET"), ready()].concat();
            socket.write_all(&done).await.ok()?;
            continue;
        }
        let reply = script(&sql);
        seen.queries.lock().unwrap().push(sql);
        match reply {
            Reply::Send(bytes) => {
                socket.write_all(&[bytes, ready()].concat()).await.ok()?;
            }
            Reply::SendAndClose(bytes) => {
                socket.write_all(&bytes).await.ok()?;
                socket.shutdown().await.ok()?;
                return None;
            }
            Reply::UntilCancelled(bytes) => {
                socket.write_all(&bytes).await.ok()?;
                seen.cancelled.notified().await;
                let text = "Query (760705) cancelled on user's request";
                let ended = [error("57014", text, &[]), ready()].concat();
                socket.write_all(&ended).await.ok()?;
            }
        }
    }
    Some(())
}

/// No history, so a test sees only its own statements answered.
fn denied_history() -> Reply {
    Reply::Send(error("42501", "permission denied for relation", &[]))
}

async fn run(
    profile: &ConnectionProfile,
    sql: &str,
) -> (Result<(), StudioError>, Vec<EventPayload>) {
    let client = redshift::open_loopback_client(profile).await.unwrap();
    let bus = EventBus::new(256);
    let mut events = bus.subscribe();
    let result = redshift::execute_on_client(&client, profile, sql, &bus, None).await;
    let mut seen = Vec::new();
    while let Ok(event) = events.try_recv() {
        seen.push(event.payload);
    }
    (result, seen)
}

fn rows_of(events: &[EventPayload], index: usize) -> Vec<Vec<CellValue>> {
    events
        .iter()
        .filter_map(|event| match event {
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

fn text(value: &str) -> CellValue {
    CellValue::String(value.into())
}

// ---- sign-in ------------------------------------------------------------

#[tokio::test]
async fn both_password_methods_sign_in_without_a_client_protocol_version() {
    for (method, expected) in [(SignIn::Cleartext, "Secret1"), (SignIn::Md5, "md5")] {
        let (profile, seen) = serve(method, |_| denied_history()).await;
        redshift::open_loopback_client(&profile).await.unwrap();
        assert!(seen.passwords.lock().unwrap()[0].starts_with(expected));
        let startup = seen.startups.lock().unwrap()[0].clone();
        assert!(startup.contains("user ann") && startup.contains("database dev"));
        assert!(!startup.contains("client_protocol_version"), "{startup}");
    }
}

#[tokio::test]
async fn a_refused_password_is_tried_once() {
    let (mut profile, seen) = serve(SignIn::Cleartext, |_| denied_history()).await;
    profile.authentication = sqlly_core::AuthenticationType::SqlLogin {
        username: "ann".into(),
        secret_ref: SecretRef {
            provider: SecretProvider::InMemory,
            key: "wrong".into(),
        },
    };
    let error = redshift::open_loopback_client(&profile)
        .await
        .err()
        .unwrap()
        .to_string();
    assert!(error.contains("password authentication failed"), "{error}");
    assert_eq!(seen.passwords.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn vendor_sign_in_methods_are_named() {
    for (code, name) in [(13, "SHA-256"), (14, "identity provider")] {
        let (profile, _seen) = serve(SignIn::Vendor(code), |_| denied_history()).await;
        let error = redshift::open_loopback_client(&profile)
            .await
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains(name) && error.contains("IAM"), "{error}");
    }
}

// ---- results ------------------------------------------------------------

#[tokio::test]
async fn every_type_is_decoded_exactly() {
    let (profile, _seen) = serve(SignIn::Trust, |sql| {
        if sql == "select * from t" {
            Reply::Send(fixture("types.json"))
        } else {
            denied_history()
        }
    })
    .await;
    let (result, events) = run(&profile, "select * from t").await;
    result.unwrap();
    let types: Vec<String> = events
        .iter()
        .find_map(|event| match event {
            EventPayload::ResultSetStarted { columns, .. } => {
                Some(columns.iter().map(|c| c.data_type.clone()).collect())
            }
            _ => None,
        })
        .unwrap();
    assert_eq!(types[5], "numeric(38,8)");
    assert_eq!(types[6], "varchar(20)");
    assert_eq!(types[13], "oid 64123");
    let rows = rows_of(&events, 0);
    assert_eq!(
        rows[0],
        vec![
            CellValue::Bool(true),
            CellValue::I64(i64::MAX),
            CellValue::I64(-5),
            CellValue::F64(0.1),
            CellValue::F64(0.1),
            text("1234567890123456789012345678.12345678"),
            text("Zoë"),
            text("2026-01-02"),
            text("2026-01-02 03:04:05.123456"),
            text("2026-01-02 03:04:05.1+00"),
            text("{\"n\":12345678901234567890.5}"),
            text("c3a9"),
            text("010100000000"),
            text("x"),
        ]
    );
    assert_eq!(rows[1][0], CellValue::Null);
    assert_eq!(rows[1][3], text("NaN"));
    assert_eq!(rows[1][4], text("-Infinity"));
    assert_eq!(rows[1][6], text(""));
}

#[tokio::test]
async fn statements_run_one_by_one_and_report_their_statistics() {
    let (profile, seen) = serve(SignIn::Trust, |sql| match sql {
        "select 1" => Reply::Send(table(&["1"])),
        "select 2" => Reply::Send(table(&["2"])),
        "insert into t values (';')" => Reply::Send(complete("INSERT 0 3")),
        _ if sql.contains("sys_query_history") => Reply::Send(fixture("sys_query_history.json")),
        _ if sql.contains("sys_query_detail") => denied_history(),
        other => panic!("unexpected: {other}"),
    })
    .await;
    let (result, events) = run(&profile, "select 1; insert into t values (';');\nselect 2;").await;
    result.unwrap();
    let queries = seen.queries();
    assert_eq!(
        queries[..3],
        ["select 1", "insert into t values (';')", "select 2"]
    );
    assert_eq!(
        queries.len(),
        5,
        "the history and detail are each read once: {queries:?}"
    );
    assert_eq!(rows_of(&events, 0), [[text("1")]]);
    assert_eq!(rows_of(&events, 1), [[text("2")]]);
    assert!(events.iter().any(|event| matches!(
        event,
        EventPayload::RowCount {
            rows_affected: 3,
            ..
        }
    )));
    let statistics: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            EventPayload::ServerStatistics { statistics, .. } => Some(statistics.clone()),
            _ => None,
        })
        .collect();
    let ids: Vec<_> = statistics.iter().map(|s| s.request_id.as_deref()).collect();
    assert_eq!(ids, [Some("760705"), None, Some("760706")]);
    assert_eq!(statistics[0].server_duration_ms, Some(61.321));
    assert_eq!(statistics[0].queued_ms, Some(0.25));
    assert_eq!(statistics[2].cache_hit, Some(true));
    assert_eq!(statistics[1].result_bytes, None);
}

#[tokio::test]
async fn a_denied_history_does_not_fail_the_run() {
    let (profile, _seen) = serve(SignIn::Trust, |sql| match sql {
        "select 1" => Reply::Send(table(&["1"])),
        _ => denied_history(),
    })
    .await;
    let (result, events) = run(&profile, "select 1").await;
    result.unwrap();
    assert_eq!(rows_of(&events, 0), [[text("1")]]);
}

#[tokio::test]
async fn session_statements_do_not_read_the_history() {
    let (profile, seen) = serve(SignIn::Trust, |_| Reply::Send(complete("SET"))).await;
    let client = redshift::open_loopback_client(&profile).await.unwrap();
    let bus = EventBus::new(16);
    let mut events = bus.subscribe();
    redshift::execute_on_client(&client, &profile, "USE Sales", &bus, None)
        .await
        .unwrap();
    assert_eq!(seen.queries(), ["USE Sales"]);
    let mut changed = None;
    while let Ok(event) = events.try_recv() {
        if let EventPayload::DatabaseChanged { name, .. } = event.payload {
            changed = Some(name);
        }
    }
    assert_eq!(changed.as_deref(), Some("sales"));
    assert!(client.into_pooled().is_none());
}

#[tokio::test]
async fn an_error_keeps_the_server_text_and_points_into_the_typed_text() {
    let (profile, seen) = serve(SignIn::Trust, |sql| match sql {
        "select nope from t" => Reply::Send(error(
            "42703",
            "column \"nope\" does not exist in t",
            &[(b'D', "a detail"), (b'H', "a hint"), (b'P', "8")],
        )),
        _ => Reply::Send(table(&["1"])),
    })
    .await;
    let typed = "select 'é';\nselect nope from t;\nselect 3";
    let (result, _events) = run(&profile, typed).await;
    let error = result.unwrap_err();
    assert!(matches!(error, StudioError::QueryExecution(_)));
    let error = error.to_string();
    for part in [
        "column \"nope\" does not exist in t",
        "SQLSTATE 42703",
        "DETAIL: a detail",
        "HINT: a hint",
    ] {
        assert!(error.contains(part), "{error}");
    }
    let position: usize = error
        .lines()
        .find_map(|line| line.strip_prefix("POSITION: "))
        .unwrap()
        .parse()
        .unwrap();
    let at: String = typed.chars().skip(position - 1).take(4).collect();
    assert_eq!(at, "nope");
    assert!(!seen.queries().contains(&"select 3".to_string()));
}

#[tokio::test]
async fn a_text_that_stops_half_way_gives_up_its_session() {
    let (profile, _seen) = serve(SignIn::Trust, |sql| match sql {
        "begin" | "rollback" => Reply::Send(complete("BEGIN")),
        _ => Reply::Send(error("42601", "syntax error", &[])),
    })
    .await;
    let bus = EventBus::new(64);
    let _events = bus.subscribe();
    let client = redshift::open_loopback_client(&profile).await.unwrap();
    redshift::execute_on_client(&client, &profile, "begin; nope; rollback", &bus, None)
        .await
        .unwrap_err();
    assert!(!client.is_reusable(), "its transaction is still open");
    let client = redshift::open_loopback_client(&profile).await.unwrap();
    redshift::execute_on_client(&client, &profile, "begin; rollback", &bus, None)
        .await
        .unwrap();
    assert!(client.is_reusable());
}

// ---- catalog ------------------------------------------------------------

const CATALOG: &str = "SELECT /* sqlly:catalog */ a FROM svv_all_tables;\nSELECT /* sqlly:if-failed */ b FROM information_schema.tables;\nSELECT /* sqlly:if-empty */ c FROM svv_external_tables";

#[tokio::test]
async fn a_denied_catalog_view_falls_back() {
    let (profile, seen) = serve(SignIn::Trust, |sql| {
        if sql.contains("svv_all_tables") {
            Reply::Send(error("42501", "permission denied for svv_all_tables", &[]))
        } else {
            Reply::Send(table(&["t1"]))
        }
    })
    .await;
    let (result, events) = run(&profile, CATALOG).await;
    result.unwrap();
    assert_eq!(rows_of(&events, 0), [[text("t1")]]);
    let queries = seen.queries();
    assert_eq!(queries.len(), 2, "{queries:?}");
    assert!(queries[1].contains("information_schema"));
}

#[tokio::test]
async fn an_empty_catalog_answer_looks_once_more_and_survives_a_refusal() {
    let (profile, seen) = serve(SignIn::Trust, |sql| {
        if sql.contains("svv_external_tables") {
            Reply::Send(error("42501", "permission denied", &[]))
        } else {
            Reply::Send(table(&[]))
        }
    })
    .await;
    let (result, _events) = run(&profile, CATALOG).await;
    result.unwrap();
    assert_eq!(seen.queries().len(), 2);
}

#[tokio::test]
async fn when_every_catalog_query_is_refused_the_first_error_is_shown() {
    let (profile, _seen) = serve(SignIn::Trust, |sql| {
        let text = if sql.contains("svv_all_tables") {
            "first refusal"
        } else {
            "second refusal"
        };
        Reply::Send(error("42501", text, &[]))
    })
    .await;
    let (result, _events) = run(&profile, CATALOG).await;
    assert!(result.unwrap_err().to_string().contains("first refusal"));
}

#[tokio::test]
async fn databases_are_listed_through_the_fallback() {
    let (profile, _seen) = serve(SignIn::Trust, |sql| {
        if sql.contains("if-failed") {
            Reply::Send(table(&["dev", "sales"]))
        } else {
            Reply::Send(error("42501", "permission denied", &[]))
        }
    })
    .await;
    let client = redshift::open_loopback_client(&profile).await.unwrap();
    let databases = redshift::list_databases_on_client(&client).await.unwrap();
    let names: Vec<_> = databases.iter().map(|d| d.name.as_str()).collect();
    assert_eq!(names, ["dev", "sales"]);
}

// ---- broken connections -------------------------------------------------

#[tokio::test]
async fn a_connection_lost_mid_result_is_not_retried() {
    let cut = {
        let mut bytes = table(&["1", "2", "3"]);
        bytes.truncate(bytes.len() - 20);
        bytes
    };
    for reply in [Vec::new(), cut] {
        let (profile, seen) =
            serve(SignIn::Trust, move |_| Reply::SendAndClose(reply.clone())).await;
        let (result, _events) = run(&profile, "select c from big").await;
        // `Connection` is the error callers retry.
        let error = result.unwrap_err();
        assert!(matches!(error, StudioError::QueryExecution(_)), "{error}");
        assert!(error.to_string().contains("did not run it again"));
        assert_eq!(seen.queries().len(), 1);
    }
}

#[tokio::test]
async fn a_malformed_message_is_an_error() {
    let (profile, _seen) = serve(SignIn::Trust, |_| {
        Reply::SendAndClose(message(b'T', &[0, 5, b'x']))
    })
    .await;
    let (result, _events) = run(&profile, "select 1").await;
    assert!(matches!(result, Err(StudioError::QueryExecution(_))));
}

// ---- cancel -------------------------------------------------------------

#[tokio::test]
async fn cancel_reaches_the_server_and_stops_the_rest() {
    let (profile, seen) = serve(SignIn::Trust, |_| {
        let mut partial = describe(&[("c", 25, -1)]);
        partial.extend(row(&[Some("1")]));
        Reply::UntilCancelled(partial)
    })
    .await;
    let client = redshift::open_loopback_client(&profile).await.unwrap();
    let bus = EventBus::new(64);
    let _events = bus.subscribe();
    let handle = redshift::cancel_handle(&client);
    let run = redshift::execute_on_client(&client, &profile, "select 1; select 2", &bus, None);
    let cancel = async {
        while seen.queries().is_empty() {
            tokio::task::yield_now().await;
        }
        assert!(handle.running_session().is_some());
        handle.cancel().await
    };
    let (result, outcome) = tokio::join!(run, cancel);
    assert!(matches!(result, Err(StudioError::QueryCancelled)));
    assert_eq!(
        outcome,
        CancelOutcome::ServerConfirmed {
            request_id: PROCESS_ID.to_string()
        }
    );
    assert_eq!(*seen.cancels.lock().unwrap(), [PROCESS_ID]);
    assert_eq!(seen.queries().len(), 1);
    assert_eq!(
        redshift::cancel_handle(&client).cancel().await,
        CancelOutcome::Idle
    );
}

#[tokio::test]
async fn an_abandoned_run_is_cancelled_on_the_server() {
    let (profile, seen) = serve(SignIn::Trust, |_| Reply::UntilCancelled(Vec::new())).await;
    let client = redshift::open_loopback_client(&profile).await.unwrap();
    let bus = EventBus::new(64);
    let _events = bus.subscribe();
    {
        let run = redshift::execute_on_client(&client, &profile, "select 1", &bus, None);
        let started = async {
            while seen.queries().is_empty() {
                tokio::task::yield_now().await;
            }
        };
        tokio::select! {
            _ = run => panic!("the scripted statement does not end by itself"),
            _ = started => {}
        }
    }
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while seen.cancels.lock().unwrap().is_empty() {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("a cancel request");
    assert!(!client.is_reusable());
}

#[tokio::test]
async fn a_closed_grid_cancels_the_statement() {
    let (profile, seen) = serve(SignIn::Trust, |_| {
        let mut partial = describe(&[("c", 25, -1)]);
        for _ in 0..20_000 {
            partial.extend(row(&[Some("1")]));
        }
        Reply::UntilCancelled(partial)
    })
    .await;
    let client = redshift::open_loopback_client(&profile).await.unwrap();
    let bus = EventBus::new(64);
    let _events = bus.subscribe();
    let (rows_tx, rows_rx) = row_channel(1);
    drop(rows_rx);
    redshift::execute_on_client(&client, &profile, "select 1", &bus, Some(&rows_tx))
        .await
        .unwrap();
    assert_eq!(*seen.cancels.lock().unwrap(), [PROCESS_ID]);
    assert_eq!(seen.queries().len(), 1);
}

#[tokio::test]
async fn single_statement_uses_last_query_id_and_merges_sys_query_detail() {
    let (profile, seen) = serve(SignIn::Trust, |sql| match sql {
        "select 1" => Reply::Send(table(&["1"])),
        s if s.contains("LAST_USER_QUERY_ID()") => {
            let mut out = describe(&[("query_id", 20, -1)]);
            out.extend(row(&[Some("760705")]));
            out.extend(complete("SELECT 1"));
            Reply::Send(out)
        }
        s if s.contains("WHERE query_id = 760705") => {
            let mut out = describe(&[
                ("query_id", 20, -1),
                ("query_type", 25, -1),
                ("elapsed_time", 20, -1),
                ("query_text", 25, -1),
            ]);
            out.extend(row(&[
                Some("760705"),
                Some("SELECT"),
                Some("42000"),
                Some("select 1"),
            ]));
            out.extend(complete("SELECT 1"));
            Reply::Send(out)
        }
        s if s.contains("FROM sys_query_detail WHERE query_id IN (760705)") => {
            let mut out = describe(&[
                ("query_id", 20, -1),
                ("spilled_block_local_disk", 20, -1),
                ("io_read_bytes", 20, -1),
                ("input_rows", 20, -1),
            ]);
            out.extend(row(&[
                Some("760705"),
                Some("2"),
                Some("65536"),
                Some("1200"),
            ]));
            out.extend(complete("SELECT 1"));
            Reply::Send(out)
        }
        other => panic!("unexpected: {other}"),
    })
    .await;
    let (result, events) = run(&profile, "select 1").await;
    result.unwrap();
    let stats: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            EventPayload::ServerStatistics { statistics, .. } => Some(statistics.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(stats.len(), 1);
    assert_eq!(stats[0].request_id.as_deref(), Some("760705"));
    assert_eq!(stats[0].server_duration_ms, Some(42.0));
    assert_eq!(stats[0].bytes_spilled, Some(2 * 1024 * 1024));
    assert_eq!(stats[0].bytes_scanned, Some(65536));
    assert_eq!(stats[0].rows_scanned, Some(1200));
    assert!(
        seen.queries()
            .iter()
            .any(|q| q.contains("LAST_USER_QUERY_ID()"))
    );
}

#[tokio::test]
async fn object_definition_falls_back_from_show_table_to_show_view() {
    let (profile, seen) = serve(SignIn::Trust, |sql| {
        if sql.starts_with("SHOW /* sqlly:catalog */ TABLE") {
            return Reply::Send(error("42P01", "relation is not a table", &[]));
        }
        if sql.starts_with("SHOW /* sqlly:if-failed */ VIEW") {
            let mut out = describe(&[("Show View DDL", 25, -1)]);
            out.extend(row(&[Some("CREATE VIEW public.v AS SELECT 1;")]));
            out.extend(complete("SHOW"));
            return Reply::Send(out);
        }
        panic!("unexpected: {sql}");
    })
    .await;
    let sql = redshift_sql(&MetadataQuery::ObjectDefinition {
        schema: "public".into(),
        object: "v".into(),
    });
    let (result, events) = run(&profile, &sql).await;
    result.unwrap();
    assert_eq!(
        rows_of(&events, 0),
        [[text("CREATE VIEW public.v AS SELECT 1;")]]
    );
    assert_eq!(seen.queries().len(), 2);
}
