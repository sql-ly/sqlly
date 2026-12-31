//! Kusto driver against recorded REST responses: the v2 frame decoder, the
//! v1 management parser, statistics normalization, and the whole streaming
//! path through a loopback HTTP server (the driver reaches `localhost`
//! without a token, as it does a local emulator). No external service is
//! contacted.

use std::sync::{Arc, Mutex};

use serde_json::Value;
use sqlly_core::{CellValue, EventBus, EventPayload, StudioError};
use sqlly_engines::kusto::{self, decode::Decoded, format};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn fixture(name: &str) -> String {
    let path = format!("{}/tests/fixtures/kusto/{name}", env!("CARGO_MANIFEST_DIR"));
    std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("{path}: {e}"))
        .replace("\r\n", "\n")
}

#[test]
fn multi_table_response_decodes_every_type() {
    let events = kusto::decode::decode_all(fixture("v2_multi_table.json").as_bytes()).unwrap();
    let primaries: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            Decoded::BeginPrimary {
                table_id, columns, ..
            } => Some((*table_id, columns.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(primaries.len(), 2);
    let kinds: Vec<&str> = primaries[0].1.iter().map(|c| c.kind.as_str()).collect();
    assert_eq!(
        kinds,
        [
            "bool", "int", "long", "real", "decimal", "string", "datetime", "timespan", "guid",
            "dynamic"
        ]
    );
    let rows: Vec<&Vec<CellValue>> = events
        .iter()
        .filter_map(|e| match e {
            Decoded::Row(cells) => Some(cells),
            _ => None,
        })
        .collect();
    assert_eq!(rows.len(), 5);
    let first = rows[0];
    assert_eq!(first[0], CellValue::Bool(true));
    assert_eq!(first[1], CellValue::I64(7));
    assert_eq!(first[2], CellValue::I64(9_007_199_254_740_993));
    assert_eq!(first[3], CellValue::F64(1.5));
    assert_eq!(
        first[4],
        CellValue::String("12345678901234567890.123456789012".into())
    );
    assert_eq!(
        first[6],
        CellValue::String("2007-01-01T00:00:00.1234567Z".into())
    );
    assert_eq!(first[7], CellValue::String("1.02:03:04.5000000".into()));
    assert_eq!(
        first[9],
        CellValue::String(r#"{"state":"WA","tags":["a","b"],"n":null}"#.into())
    );
    let second = rows[1];
    assert_eq!(second[3], CellValue::String("NaN".into()));
    assert_eq!(
        second[5],
        CellValue::String("line\nbreak \"quoted\" ] [ ,".into())
    );
    assert_eq!(second[9], CellValue::String(r#"[1,2.5,"x",true]"#.into()));
    assert!(rows[2].iter().all(|c| *c == CellValue::Null));
    assert_eq!(rows[3][3], CellValue::String("Infinity".into()));
    assert_eq!(rows[3][9], CellValue::String("plain text".into()));
    assert_eq!(rows[4][1], CellValue::String("-Infinity".into()));

    let visualization = events
        .iter()
        .find_map(|e| match e {
            Decoded::Visualization {
                table_id,
                visualization,
            } => Some((*table_id, visualization.clone())),
            _ => None,
        })
        .unwrap();
    assert_eq!(visualization.0, 1);
    assert_eq!(visualization.1.kind, "timechart");
    assert_eq!(visualization.1.title.as_deref(), Some("Storms by day"));
    assert_eq!(visualization.1.x_column.as_deref(), Some("Day"));
    assert_eq!(visualization.1.y_columns, ["Count", "Damage"]);
    assert_eq!(visualization.1.mode.as_deref(), Some("stacked"));
    // The second table's `Visualization: null` is not a render request.
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, Decoded::Visualization { .. }))
            .count(),
        1
    );
    assert!(events.iter().any(
        |e| matches!(e, Decoded::Warning(w) if w.starts_with("Warning:") && w.contains("E_QUERY_RESULT_SET_TOO_LARGE"))
    ));
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Decoded::ResourceConsumption(_)))
    );
    assert!(matches!(
        events.last(),
        Some(Decoded::Completion {
            has_errors: false,
            cancelled: false,
            error: None
        })
    ));
}

#[test]
fn resource_consumption_normalizes_and_keeps_the_raw_payload() {
    let raw = fixture("resource_consumption.json");
    let stats = format::parse_resource_consumption(raw.trim());
    assert_eq!(stats.raw_json, raw.trim());
    assert!((stats.server_duration_ms.unwrap() - 140.6253).abs() < 1e-6);
    assert_eq!(stats.total_cpu_ms, Some(218.75));
    assert_eq!(stats.peak_memory_bytes, Some(53_067_296));
    assert_eq!(stats.memory_cache_hits, Some(46));
    assert_eq!(stats.memory_cache_misses, Some(3));
    assert_eq!(stats.disk_cache_hits, Some(2));
    assert_eq!(stats.disk_cache_misses, Some(1));
    assert_eq!(stats.shards_hot_hit_bytes, Some(1_048_576));
    assert_eq!(stats.shards_hot_miss_bytes, Some(4096));
    assert_eq!(stats.shards_cold_hit_bytes, Some(0));
    assert_eq!(stats.extents_scanned, Some(3));
    assert_eq!(stats.extents_total, Some(12));
    assert_eq!(stats.rows_scanned, Some(14_821));
    assert_eq!(stats.rows_total, Some(59_066));
    assert_eq!(stats.result_rows, Some(5));
    assert_eq!(stats.result_bytes, Some(500));
    assert_eq!(stats.client_duration_ms, None);
}

#[test]
fn missing_statistics_stay_unavailable_not_zero() {
    let stats = format::parse_resource_consumption(r#"{"ExecutionTime":0.5}"#);
    assert_eq!(stats.server_duration_ms, Some(500.0));
    assert_eq!(stats.total_cpu_ms, None);
    assert_eq!(stats.peak_memory_bytes, None);
    assert_eq!(stats.extents_scanned, None);
    assert_eq!(stats.result_rows, None);
    let garbage = format::parse_resource_consumption("not json");
    assert_eq!(garbage.server_duration_ms, None);
    assert_eq!(garbage.raw_json, "not json");
}

#[test]
fn partial_failure_is_reported_not_silent() {
    let events = kusto::decode::decode_all(fixture("v2_partial_error.json").as_bytes()).unwrap();
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, Decoded::Row(_)))
            .count(),
        2
    );
    assert!(events.iter().any(
        |e| matches!(e, Decoded::InlineError(t) if t.contains("E_QUERY_RESULT_SET_TOO_LARGE"))
    ));
    assert!(matches!(
        events.last(),
        Some(Decoded::Completion {
            has_errors: true,
            error: Some(_),
            ..
        })
    ));
}

#[test]
fn management_response_parses_v1_tables() {
    let tables = format::parse_v1_response(fixture("v1_show_tables.json").as_bytes()).unwrap();
    let tables = format::v1_primary_tables(tables);
    assert_eq!(tables.len(), 1);
    let table = &tables[0];
    assert_eq!(table.columns[4].kind, "long");
    assert_eq!(table.columns[5].kind, "dynamic");
    assert_eq!(table.rows[0][0], CellValue::String("StormEvents".into()));
    assert_eq!(table.rows[0][4], CellValue::I64(59_066));
    assert_eq!(
        table.rows[0][5],
        CellValue::String(r#"{"SoftDeletePeriod":"365.00:00:00"}"#.into())
    );
    assert_eq!(table.rows[1][5], CellValue::Null);
    let error = format::parse_v1_response(fixture("v1_forbidden.json").as_bytes()).unwrap_err();
    assert!(error.contains("not authorized"), "{error}");
}

// ---------------------------------------------------------------------------
// Loopback server
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct Seen {
    path: String,
    headers: String,
    body: Value,
}

/// A route answer that makes the server hold the request without replying.
const HANG: &str = "__hang__";

type Route = Arc<dyn Fn(&str, &Value) -> (u16, String) + Send + Sync>;

async fn serve(route: Route) -> (String, Arc<Mutex<Vec<Seen>>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let route = route.clone();
            let log = log.clone();
            tokio::spawn(async move {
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
                let length = headers
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse::<usize>().ok())?
                    })
                    .unwrap_or(0);
                while buffer.len() < header_end + length {
                    let n = socket.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    buffer.extend_from_slice(&chunk[..n]);
                }
                let body: Value =
                    serde_json::from_slice(&buffer[header_end..]).unwrap_or(Value::Null);
                let path = headers
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("")
                    .to_string();
                let (status, response) = route(&path, &body);
                if response == HANG {
                    tokio::time::sleep(std::time::Duration::from_secs(10)).await;
                    return;
                }
                log.lock().unwrap().push(Seen {
                    path,
                    headers: headers.to_ascii_lowercase(),
                    body,
                });
                let head = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    response.len()
                );
                let _ = socket.write_all(head.as_bytes()).await;
                // Small writes so the driver decodes across chunk borders.
                for part in response.as_bytes().chunks(97) {
                    if socket.write_all(part).await.is_err() {
                        return;
                    }
                    let _ = socket.flush().await;
                }
                let _ = socket.shutdown().await;
            });
        }
    });
    (format!("http://127.0.0.1:{port}"), seen)
}

fn payloads(sub: &mut sqlly_core::EventSubscription) -> Vec<EventPayload> {
    let mut out = Vec::new();
    while let Ok(event) = sub.try_recv() {
        out.push(event.payload);
    }
    out
}

fn rows_of(events: &[EventPayload], index: usize) -> Vec<Vec<CellValue>> {
    events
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

#[tokio::test]
async fn query_streams_result_sets_statistics_and_visualization() {
    let body = fixture("v2_multi_table.json");
    let (url, seen) = serve(Arc::new(move |path, _| {
        assert_eq!(path, "/v2/rest/query");
        (200, body.clone())
    }))
    .await;
    let profile = kusto::profile_for("t", &url, Some("Samples"), None);
    let client = kusto::open_client(&profile).await.unwrap();
    let bus = EventBus::new(4096);
    let mut sub = bus.subscribe();
    kusto::execute_on_client(&client, &profile, "StormEvents | take 3", &bus, None)
        .await
        .unwrap();
    let events = payloads(&mut sub);

    let sets: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            EventPayload::ResultSetStarted {
                result_set_index,
                columns,
                ..
            } => Some((*result_set_index, columns.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(sets.len(), 2);
    assert_eq!(sets[0].1[9].data_type, "dynamic");
    assert_eq!(sets[0].1[6].data_type, "datetime");
    assert_eq!(rows_of(&events, 0).len(), 4);
    assert_eq!(
        rows_of(&events, 1),
        vec![vec![
            CellValue::I64(59_066),
            CellValue::String("-Infinity".into())
        ]]
    );
    assert!(events.iter().any(|e| matches!(
        e,
        EventPayload::ResultVisualization { result_set_index: 0, visualization, .. } if visualization.kind == "timechart"
    )));
    assert!(events.iter().any(
        |e| matches!(e, EventPayload::Message { text, .. } if text.contains("E_QUERY_RESULT_SET_TOO_LARGE"))
    ));
    let stats = events
        .iter()
        .find_map(|e| match e {
            EventPayload::ServerStatistics { statistics, .. } => Some(statistics.clone()),
            _ => None,
        })
        .expect("statistics published");
    assert!(
        stats
            .request_id
            .as_deref()
            .unwrap()
            .starts_with("SQLLY.Query;")
    );
    assert_eq!(stats.extents_scanned, Some(3));
    assert!(stats.client_duration_ms.is_some());
    assert!(!stats.raw_json.is_empty());
    assert!(matches!(
        events.last(),
        Some(EventPayload::QueryCompleted { .. })
    ));

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    let request = &seen[0];
    assert_eq!(request.body["db"], "Samples");
    assert_eq!(request.body["csl"], "StormEvents | take 3");
    assert!(request.headers.contains("x-ms-app: sqlly"));
    assert!(
        request
            .headers
            .contains("x-ms-client-request-id: sqlly.query;")
    );
    // The loopback emulator is never sent a credential.
    assert!(!request.headers.contains("authorization"));
}

#[tokio::test]
async fn partial_results_finish_with_the_error_in_messages() {
    let body = fixture("v2_partial_error.json");
    let (url, _) = serve(Arc::new(move |_, _| (200, body.clone()))).await;
    let profile = kusto::profile_for("t", &url, Some("Samples"), None);
    let client = kusto::open_client(&profile).await.unwrap();
    let bus = EventBus::new(4096);
    let mut sub = bus.subscribe();
    kusto::execute_on_client(&client, &profile, "range n from 1 to 10 step 1", &bus, None)
        .await
        .unwrap();
    let events = payloads(&mut sub);
    assert_eq!(rows_of(&events, 0).len(), 2);
    assert!(events.iter().any(
        |e| matches!(e, EventPayload::Message { text, .. } if text.starts_with("Partial results"))
    ));
}

#[tokio::test]
async fn a_failed_query_is_an_error_with_the_service_text() {
    let body = fixture("v2_error_only.json");
    let (url, _) = serve(Arc::new(move |_, _| (200, body.clone()))).await;
    let profile = kusto::profile_for("t", &url, Some("Samples"), None);
    let client = kusto::open_client(&profile).await.unwrap();
    let bus = EventBus::new(64);
    let _sub = bus.subscribe();
    let error = kusto::execute_on_client(&client, &profile, "T | where Stat == 1", &bus, None)
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("Failed to resolve column"),
        "{error}"
    );
}

#[tokio::test]
async fn management_commands_use_the_v1_endpoint() {
    let body = fixture("v1_show_tables.json");
    let (url, seen) = serve(Arc::new(move |path, _| {
        assert_eq!(path, "/v1/rest/mgmt");
        (200, body.clone())
    }))
    .await;
    let profile = kusto::profile_for("t", &url, Some("Samples"), None);
    let client = kusto::open_client(&profile).await.unwrap();
    let bus = EventBus::new(256);
    let mut sub = bus.subscribe();
    kusto::execute_on_client(&client, &profile, "  .show tables details", &bus, None)
        .await
        .unwrap();
    let events = payloads(&mut sub);
    assert_eq!(rows_of(&events, 0).len(), 2);
    let seen = seen.lock().unwrap();
    assert!(
        seen[0]
            .headers
            .contains("x-ms-client-request-id: sqlly.command;")
    );
    assert_eq!(seen[0].body["csl"], ".show tables details");
}

#[tokio::test]
async fn read_only_connections_refuse_mutating_commands_before_sending() {
    let (url, seen) = serve(Arc::new(|_, _| (200, String::new()))).await;
    let mut profile = kusto::profile_for("t", &url, Some("Samples"), None);
    profile.block_all_but_select = true;
    let client = kusto::open_client(&profile).await.unwrap();
    let bus = EventBus::new(64);
    for text in [
        ".drop table StormEvents",
        ".set-or-append T <| print 1",
        ".ingest into table T (h'https://x')",
        "// note\n.purge table T records <| where 1 == 1",
    ] {
        let error = kusto::execute_on_client(&client, &profile, text, &bus, None)
            .await
            .unwrap_err();
        assert!(
            matches!(error, StudioError::PermissionDenied(_)),
            "{text}: {error}"
        );
    }
    assert!(
        seen.lock().unwrap().is_empty(),
        "nothing may reach the cluster"
    );
}

#[tokio::test]
async fn catalog_placeholder_names_the_request_database() {
    let body = fixture("v1_show_tables.json");
    let (url, seen) = serve(Arc::new(move |_, _| (200, body.clone()))).await;
    let profile = kusto::profile_for("t", &url, Some("My DB"), None);
    let client = kusto::open_client(&profile).await.unwrap();
    let sql = sqlly_intel::metadata::sql_for_engine(
        &sqlly_intel::metadata::MetadataQuery::AllColumns,
        sqlly_core::DatabaseType::Kusto,
    )
    .unwrap();
    kusto::query_rows_on_client(&client, &sql).await.unwrap();
    let csl = seen.lock().unwrap()[0].body["csl"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(csl.starts_with(".show database ['My DB'] schema"), "{csl}");
}

#[tokio::test]
async fn capability_probe_reports_a_denied_management_read_without_failing() {
    let query = fixture("v2_multi_table.json");
    let tables = fixture("v1_show_tables.json");
    let forbidden = fixture("v1_forbidden.json");
    let (url, _) = serve(Arc::new(move |path, body| {
        let csl = body["csl"].as_str().unwrap_or_default();
        match path {
            "/v2/rest/query" => (200, query.clone()),
            _ if csl.starts_with(".show databases") => (403, forbidden.clone()),
            _ => (200, tables.clone()),
        }
    }))
    .await;
    let profile = kusto::profile_for("t", &url, Some("Samples"), None);
    let client = kusto::open_client(&profile).await.unwrap();
    let report = kusto::probe_capabilities(&client).await.unwrap();
    assert_eq!(report.query, kusto::CapabilityState::Ok);
    assert_eq!(report.schema_discovery, kusto::CapabilityState::Ok);
    assert!(matches!(
        report.management_read,
        kusto::CapabilityState::Denied(_)
    ));
    assert_eq!(report.statistics, kusto::CapabilityState::Ok);

    // The same checklist as a result set, for the server-details probe.
    let bus = EventBus::new(256);
    let mut sub = bus.subscribe();
    kusto::execute_on_client(&client, &profile, kusto::CAPABILITY_PROBE, &bus, None)
        .await
        .unwrap();
    let rows = rows_of(&payloads(&mut sub), 0);
    assert_eq!(rows.len(), 4);
    assert_eq!(rows[2][0], CellValue::String("management_read".into()));
    assert_eq!(rows[2][1], CellValue::String("denied".into()));
}

#[tokio::test]
async fn sign_in_failures_are_authentication_errors() {
    let (url, _) = serve(Arc::new(|_, _| {
        (
            401,
            r#"{"error":{"code":"Unauthorized","message":"The token is expired."}}"#.to_string(),
        )
    }))
    .await;
    let profile = kusto::profile_for("t", &url, Some("Samples"), None);
    let client = kusto::open_client(&profile).await.unwrap();
    let error = kusto::collect_on_client(&client, "print 1")
        .await
        .unwrap_err();
    assert!(matches!(error, StudioError::Authentication(_)), "{error}");
    assert!(kusto::probe_capabilities(&client).await.is_err());
}

#[tokio::test]
async fn cancel_asks_the_cluster_and_says_whether_it_confirmed() {
    // The query endpoint never answers; the cancel command is accepted.
    let (url, seen) = serve(Arc::new(|path, _| {
        if path == "/v2/rest/query" {
            return (200, HANG.to_string());
        }
        (200, r#"{"Tables":[]}"#.to_string())
    }))
    .await;
    let profile = kusto::profile_for("t", &url, Some("Samples"), None);
    let client = kusto::open_client(&profile).await.unwrap();
    let handle = kusto::cancel_handle(&client);
    let bus = EventBus::new(64);
    let _sub = bus.subscribe();
    let run = kusto::execute_on_client(&client, &profile, "T | take 1", &bus, None);
    let cancel = async {
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        handle.cancel().await
    };
    let (result, outcome) = tokio::join!(run, cancel);
    assert!(matches!(result, Err(StudioError::QueryCancelled)));
    let kusto::CancelOutcome::ServerConfirmed { request_id } = outcome else {
        panic!("expected a confirmed cancel, got {outcome:?}");
    };
    assert!(request_id.starts_with("SQLLY.Query;"));
    let seen = seen.lock().unwrap();
    let cancel_request = seen
        .iter()
        .find(|s| s.path == "/v1/rest/mgmt")
        .expect("cancel command sent");
    assert_eq!(
        cancel_request.body["csl"],
        format!(".cancel query '{request_id}'")
    );
}

/// `.cancel query` does not reach a command that changes data, so finding no
/// query says nothing about whether the command stopped.
#[tokio::test]
async fn a_cancelled_change_is_not_reported_as_stopped() {
    let sent = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = Arc::clone(&sent);
    let (url, _) = serve(Arc::new(move |_, body: &Value| {
        if body["csl"].as_str().is_some_and(|csl| csl.starts_with(".set")) {
            count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            return (200, HANG.to_string());
        }
        (
            200,
            r#"{"Tables":[{"TableName":"Table_0","Columns":[{"ColumnName":"RunningQueryCanceled","DataType":"Boolean","ColumnType":"bool"}],"Rows":[[false]]}]}"#.to_string(),
        )
    }))
    .await;
    let profile = kusto::profile_for("t", &url, Some("Samples"), None);
    let client = kusto::open_client(&profile).await.unwrap();
    let handle = kusto::cancel_handle(&client);
    let bus = EventBus::new(64);
    let _sub = bus.subscribe();
    let run = kusto::execute_on_client(&client, &profile, ".set-or-append T <| U", &bus, None);
    let cancel = async {
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        handle.cancel().await
    };
    let (_, outcome) = tokio::join!(run, cancel);
    assert_eq!(sent.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert!(
        matches!(outcome, kusto::CancelOutcome::ClientOnly { .. }),
        "{outcome:?}"
    );
    assert!(outcome.message().unwrap().contains("may still finish"));
}

/// Closing the connection stops a query before the cancel command arrives, so
/// the command finds none. The service lists a new query a moment late, so
/// one such answer is not believed.
#[tokio::test]
async fn a_cancel_that_finds_no_query_asks_again() {
    for found_later in [true, false] {
        let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = Arc::clone(&asked);
        let (url, _) = serve(Arc::new(move |path, _| {
            if path == "/v2/rest/query" {
                return (200, HANG.to_string());
            }
            let first = count.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0;
            let flag = !first && found_later;
            (
                200,
                format!(
                    r#"{{"Tables":[{{"TableName":"Table_0","Columns":[{{"ColumnName":"RunningQueryCanceled","DataType":"Boolean","ColumnType":"bool"}}],"Rows":[[{flag}]]}}]}}"#
                ),
            )
        }))
        .await;
        let profile = kusto::profile_for("t", &url, Some("Samples"), None);
        let client = kusto::open_client(&profile).await.unwrap();
        let handle = kusto::cancel_handle(&client);
        let bus = EventBus::new(64);
        let _sub = bus.subscribe();
        let run = kusto::execute_on_client(&client, &profile, "T | take 1", &bus, None);
        let cancel = async {
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            handle.cancel().await
        };
        let (_, outcome) = tokio::join!(run, cancel);
        assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert_eq!(
            matches!(outcome, kusto::CancelOutcome::ServerConfirmed { .. }),
            found_later,
            "{outcome:?}"
        );
        assert_eq!(
            matches!(outcome, kusto::CancelOutcome::NotRunning { .. }),
            !found_later,
            "{outcome:?}"
        );
    }
}

// Regression: a materialized read ignored the cancel token, so a cluster
// that accepted the request and then went quiet held catalog reads and the
// capability probe until the process ended.
#[tokio::test]
async fn cancel_releases_a_materialized_read() {
    let (url, _) = serve(Arc::new(|_, _| (200, HANG.to_string()))).await;
    let profile = kusto::profile_for("t", &url, Some("Samples"), None);
    let client = kusto::open_client(&profile).await.unwrap();
    let handle = kusto::cancel_handle(&client);
    let read = kusto::collect_on_client(&client, ".show databases");
    let cancel = async {
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        handle.cancel().await
    };
    let started = std::time::Instant::now();
    let (result, _) = tokio::join!(read, cancel);
    assert!(matches!(result, Err(StudioError::QueryCancelled)));
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
}

// Regression: the read-only policy and the routing read the raw text while
// the body had its `-- sqlly` lines rewritten, so a command under a directive
// line went to the query endpoint unjudged. One normalized text now serves
// the policy, the routing and the request.
#[tokio::test]
async fn a_command_under_a_directive_line_goes_to_the_management_endpoint() {
    let (url, seen) = serve(Arc::new(|_, _| (200, r#"{"Tables":[]}"#.to_string()))).await;
    let mut profile = kusto::profile_for("t", &url, Some("Samples"), None);
    let client = kusto::open_client(&profile).await.unwrap();
    let bus = EventBus::new(64);
    let _sub = bus.subscribe();
    kusto::execute_on_client(
        &client,
        &profile,
        "-- sqlly grid: lock\n.show tables",
        &bus,
        None,
    )
    .await
    .unwrap();
    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].path, "/v1/rest/mgmt");
        assert_eq!(seen[0].body["csl"], "\n.show tables");
    }
    // On a read-only connection a mutating command under a directive line is
    // refused before anything is sent.
    profile.enforce_read_only = true;
    let refused = kusto::execute_on_client(
        &client,
        &profile,
        "-- sqlly grid: lock\n.drop table T",
        &bus,
        None,
    )
    .await;
    assert!(refused.is_err(), "the drop is refused");
    assert_eq!(seen.lock().unwrap().len(), 1, "nothing more was sent");
}

/// Live check against a real cluster, opt-in through `SQLLY_KUSTO_URL`
/// (plus `SQLLY_KUSTO_TOKEN` and `SQLLY_KUSTO_DB`); skipped otherwise.
#[tokio::test]
async fn live_cluster_round_trip() {
    let Some(profile) = kusto::live_profile_from_env("kusto-live") else {
        eprintln!("SQLLY_KUSTO_URL not set; skipping the live Kusto test");
        return;
    };
    let client = kusto::open_client(&profile).await.expect("open client");
    let report = kusto::probe_capabilities(&client)
        .await
        .expect("capabilities");
    assert_eq!(report.query, kusto::CapabilityState::Ok);
    let bus = EventBus::new(4096);
    let mut sub = bus.subscribe();
    kusto::execute_on_client(
        &client,
        &profile,
        "print b = true, i = int(1), l = long(2), r = real(nan), d = decimal(1.5), s = 'x', t = datetime(2024-01-01), ts = 1d, g = guid(74be27de-1e4e-49d9-b579-fe0b331d3642), dyn = dynamic({\"a\":1})",
        &bus,
        None,
    )
    .await
    .expect("query");
    let events = payloads(&mut sub);
    assert_eq!(rows_of(&events, 0).len(), 1);
    assert!(
        events
            .iter()
            .any(|e| matches!(e, EventPayload::ServerStatistics { .. }))
    );
}
