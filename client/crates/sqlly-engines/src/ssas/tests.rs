//! The driver against a local server that answers with responses built from
//! the published documentation: [MS-SSAS] for XML for Analysis, the Power BI
//! REST reference for JSON and Arrow. Nothing here has met a live service.

use std::collections::HashMap;
use std::sync::Arc;

use arrow::array::{ArrayRef, Float64Array, Int64Array, RecordBatch, StringArray};
use arrow::datatypes::{DataType, Field, Schema};
use arrow::ipc::writer::{IpcWriteOptions, StreamWriter};
use sqlly_core::{CellValue, SecretRef};
use sqlly_intel::semantic_model::CatalogSource;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::*;

/// One request as the server saw it.
#[derive(Debug, Clone)]
struct Seen {
    path: String,
    headers: HashMap<String, String>,
    body: String,
}

type Answer = (u16, Vec<(&'static str, String)>, Vec<u8>);

struct Server {
    address: String,
    seen: Arc<parking_lot::Mutex<Vec<Seen>>>,
}

impl Server {
    async fn start(answer: impl Fn(&Seen) -> Answer + Send + Sync + 'static) -> Server {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let seen = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        let answer = Arc::new(answer);
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let (log, answer) = (Arc::clone(&log), Arc::clone(&answer));
                tokio::spawn(async move {
                    let mut raw = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let (head, length) = loop {
                        let n = socket.read(&mut chunk).await.unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        raw.extend_from_slice(&chunk[..n]);
                        let text = String::from_utf8_lossy(&raw).into_owned();
                        if let Some(end) = text.find("\r\n\r\n") {
                            let length = text[..end]
                                .lines()
                                .find_map(|l| {
                                    l.to_lowercase()
                                        .strip_prefix("content-length:")
                                        .map(|v| v.trim().parse::<usize>().unwrap())
                                })
                                .unwrap_or(0);
                            break (end, length);
                        }
                    };
                    while raw.len() < head + 4 + length {
                        let n = socket.read(&mut chunk).await.unwrap();
                        raw.extend_from_slice(&chunk[..n]);
                    }
                    let text = String::from_utf8_lossy(&raw[..head]).into_owned();
                    let mut lines = text.lines();
                    let request = Seen {
                        path: lines.next().unwrap().to_string(),
                        headers: lines
                            .filter_map(|l| l.split_once(": "))
                            .map(|(k, v)| (k.to_lowercase(), v.to_string()))
                            .collect(),
                        body: String::from_utf8_lossy(&raw[head + 4..]).into_owned(),
                    };
                    log.lock().push(request.clone());
                    let (status, headers, body) = answer(&request);
                    if status == 0 {
                        // Never answers.
                        std::future::pending::<()>().await;
                    }
                    let mut out = format!(
                        "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n",
                        body.len()
                    );
                    for (name, value) in headers {
                        out.push_str(&format!("{name}: {value}\r\n"));
                    }
                    out.push_str("\r\n");
                    let _ = socket.write_all(out.as_bytes()).await;
                    let _ = socket.write_all(&body).await;
                });
            }
        });
        Server { address, seen }
    }

    fn bodies(&self) -> Vec<String> {
        self.seen.lock().iter().map(|s| s.body.clone()).collect()
    }
}

fn ok(body: impl Into<Vec<u8>>) -> Answer {
    (200, Vec::new(), body.into())
}

const ROWSET: &str = "urn:schemas-microsoft-com:xml-analysis:rowset";

fn soap(inner: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?><soap:Envelope xmlns:soap="http://schemas.xmlsoap.org/soap/envelope/"><soap:Header><Session xmlns="urn:schemas-microsoft-com:xml-analysis" SessionId="S-1"/></soap:Header><soap:Body>{inner}</soap:Body></soap:Envelope>"#
    )
}

/// A `root` with the inline schema [MS-SSAS] shows for every rowset.
fn rowset(columns: &[(&str, &str, &str)], rows: &str) -> String {
    let fields: String = columns
        .iter()
        .map(|(element, field, kind)| {
            let kind = if kind.is_empty() {
                String::new()
            } else {
                format!(r#" type="xsd:{kind}""#)
            };
            format!(r#"<xsd:element sql:field="{field}" name="{element}"{kind} minOccurs="0"/>"#)
        })
        .collect();
    format!(
        r#"<root xmlns="{ROWSET}" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xmlns:xsd="http://www.w3.org/2001/XMLSchema"><xsd:schema targetNamespace="{ROWSET}" xmlns:sql="urn:schemas-microsoft-com:xml-sql"><xsd:element name="root"><xsd:complexType><xsd:sequence minOccurs="0" maxOccurs="unbounded"><xsd:element name="row" type="row"/></xsd:sequence></xsd:complexType></xsd:element><xsd:simpleType name="uuid"><xsd:restriction base="xsd:string"/></xsd:simpleType><xsd:complexType name="row"><xsd:sequence>{fields}</xsd:sequence></xsd:complexType></xsd:schema>{rows}</root>"#
    )
}

fn executed(inner: &str) -> String {
    soap(&format!(
        r#"<ExecuteResponse xmlns="urn:schemas-microsoft-com:xml-analysis"><return>{inner}</return></ExecuteResponse>"#
    ))
}

async fn read(
    xml: &str,
) -> (
    StudioResult<xmla::Reply>,
    Vec<MaterializedResultSet>,
    Vec<String>,
) {
    let (mut sets, mut notes) = (Vec::new(), Vec::new());
    let mut sink = Sink::collect(&mut sets, &mut notes);
    let reply = xmla::read_response(xml.as_bytes(), &mut sink, &CancellationToken::new()).await;
    (reply, sets, notes)
}

fn names(set: &MaterializedResultSet) -> Vec<&str> {
    set.columns.iter().map(|c| c.name.as_str()).collect()
}

fn s(text: &str) -> CellValue {
    CellValue::String(text.to_string())
}

fn profile(server: &str, model: Option<&str>) -> ConnectionProfile {
    let mut profile = ConnectionProfile::sql_login("m", server, "", SecretRef::empty_in_memory());
    profile.database_type = sqlly_core::DatabaseType::AnalysisServices;
    profile.database = model.map(str::to_string);
    profile
}

async fn xmla_client(server: &Server) -> SemanticModelClient {
    let url = format!("http://{}/olap/msmdpump.dll", server.address);
    open_client(&profile(&url, Some("Sample Model")))
        .await
        .unwrap()
}

/// A REST client pointed at the local server, which no profile can do.
async fn rest_client(server: &Server, settings: SemanticModelSettings) -> SemanticModelClient {
    let mut profile = profile("powerbi://api.powerbi.com/v1.0/myorg/Team's", Some("Sales"));
    profile.authentication = AuthenticationType::EntraBrowser;
    profile.runtime_entra_access_token = Some("TOKEN".to_string());
    profile.semantic_model = Some(settings);
    let mut client = open_client(&profile).await.unwrap();
    client.http = reqwest_plain(&profile, server);
    if let Service::PowerBi(service) = &mut client.service {
        service.base = format!("http://{}", server.address);
    }
    client
}

fn reqwest_plain(profile: &ConnectionProfile, server: &Server) -> reqwest::Client {
    crate::kusto::shared_http_client(profile, &server.address, true, None).unwrap()
}

#[tokio::test]
async fn a_rowset_becomes_typed_rows() {
    let columns = [
        ("Sales_x005B_Product_x005D_", "Sales[Product]", "string"),
        ("C1", "[Qty]", "long"),
        ("C2", "[Price]", "double"),
        ("C3", "[Exact]", "decimal"),
        ("C4", "[When]", "dateTime"),
        ("C5", "[Ok]", "boolean"),
        ("C6", "[Any]", ""),
        ("C7", "[Blob]", "base64Binary"),
    ];
    let rows = r#"<row><Sales_x005B_Product_x005D_>Nuts &amp; &#66;olts &lt;M4&gt;</Sales_x005B_Product_x005D_><C1>12</C1><C2>1.5E3</C2><C3>12345678901234567.89</C3><C4>2024-02-03T04:05:06</C4><C5>true</C5><C6 xsi:type="xsd:long">7</C6><C7>aGk=</C7></row><row><Sales_x005B_Product_x005D_></Sales_x005B_Product_x005D_><C1 xsi:nil="true"/></row>"#;
    let (reply, sets, _) = read(&executed(&rowset(&columns, rows))).await;
    let reply = reply.unwrap();
    assert_eq!((reply.rows, reply.session_id.as_deref()), (2, Some("S-1")));
    assert_eq!(
        names(&sets[0]),
        [
            "Sales[Product]",
            "Qty",
            "Price",
            "Exact",
            "When",
            "Ok",
            "Any",
            "Blob"
        ]
    );
    assert_eq!(
        sets[0].rows[0],
        [
            s("Nuts & Bolts <M4>"),
            CellValue::I64(12),
            CellValue::F64(1500.0),
            s("12345678901234567.89"),
            s("2024-02-03 04:05:06"),
            CellValue::Bool(true),
            CellValue::I64(7),
            CellValue::Bytes(b"hi".to_vec()),
        ]
    );
    // An empty element is empty text; a missing or nil one is blank.
    assert_eq!(sets[0].rows[1][..2], [s(""), CellValue::Null]);
    assert_eq!(sets[0].rows[1][7], CellValue::Null);
}

#[tokio::test]
async fn several_results_and_empty_ones_are_kept_apart() {
    let one = rowset(&[("A", "[A]", "long")], "<row><A>1</A></row>");
    let none = rowset(&[("B", "[B]", "string")], "");
    let (reply, sets, _) = read(&executed(&format!(
        r#"<results xmlns="http://schemas.microsoft.com/analysisservices/2003/xmla-multipleresults">{one}{none}</results>"#
    )))
    .await;
    assert_eq!(reply.unwrap().result_sets, 2);
    assert_eq!(names(&sets[1]), ["B"]);
    assert!(sets[1].rows.is_empty());
    let empty = r#"<root xmlns="urn:schemas-microsoft-com:xml-analysis:empty"/>"#;
    let (reply, sets, _) = read(&executed(empty)).await;
    assert_eq!(reply.unwrap().result_sets, 0);
    assert!(sets.is_empty());
}

#[tokio::test]
async fn errors_are_reported_wherever_they_arrive() {
    let fault = soap(
        r#"<soap:Fault><faultcode>XMLAnalysisError.0xc10a0006</faultcode><faultstring>Failed.</faultstring><detail><Error ErrorCode="3238658054" Description="Query (1, 10) The syntax for 'X' is incorrect." Source="Microsoft SQL Server Analysis Services"/></detail></soap:Fault>"#,
    );
    let (reply, ..) = read(&fault).await;
    assert!(
        reply
            .unwrap_err()
            .to_string()
            .ends_with("The syntax for 'X' is incorrect.")
    );
    // After rows were already sent.
    let late = executed(&rowset(
        &[("A", "[A]", "long")],
        r#"<row><A>1</A></row><Exception xmlns="urn:schemas-microsoft-com:xml-analysis:exception"/><Messages xmlns="urn:schemas-microsoft-com:xml-analysis:exception"><Warning WarningCode="1" Description="Slow."/><Error ErrorCode="2" Description="Out of memory."><Location><Start><Line>3</Line><Column>9</Column></Start></Location></Error></Messages>"#,
    ));
    let (reply, sets, notes) = read(&late).await;
    assert!(
        reply
            .unwrap_err()
            .to_string()
            .ends_with("Out of memory. (line 3, column 9)")
    );
    assert_eq!(sets[0].rows.len(), 1);
    assert!(notes[0] == "Slow." && notes[1].contains("incomplete"));
    // Failures with nothing to say are still failures.
    let silent = executed(
        r#"<root xmlns="urn:schemas-microsoft-com:xml-analysis:empty"><Exception xmlns="urn:schemas-microsoft-com:xml-analysis:exception"/></root>"#,
    );
    assert!(read(&silent).await.0.is_err());
}

#[tokio::test]
async fn replies_that_cannot_be_trusted_fail() {
    let good = executed(&rowset(&[("A", "[A]", "long")], "<row><A>1</A></row>"));
    let cut = good.len() - 40;
    for bad in [
        good[..cut].to_string(),
        "<html><p>hello</html>".to_string(),
        r#"<!DOCTYPE a [<!ENTITY b "c">]><a>&b;</a>"#.to_string(),
        executed(&format!(
            "<root xmlns=\"{ROWSET}\"><row><A>1</A></row></root>"
        )),
        executed(r#"<root xmlns="urn:schemas-microsoft-com:xml-analysis:mddataset"/>"#),
    ] {
        assert!(read(&bad).await.0.is_err(), "{bad}");
    }
}

#[test]
fn what_the_user_typed_cannot_leave_its_element() {
    let body = xmla::execute(
        "EVALUATE {\"</Statement><Delete/>\"} // &\u{1}",
        &[("Roles", "a</Roles><x>".to_string())],
        Session::In("\"/><x"),
    );
    assert!(!body.contains("<Delete") && !body.contains('\u{1}'));
    assert!(body.contains("&lt;/Statement&gt;&lt;Delete/&gt;"));
    assert!(body.contains("SessionId=\"&quot;/&gt;&lt;x\""));
}

fn arrow_stream(schema: Schema, columns: Vec<ArrayRef>) -> Vec<u8> {
    let schema = Arc::new(schema);
    let options = IpcWriteOptions::default()
        .try_with_compression(Some(arrow::ipc::CompressionType::LZ4_FRAME))
        .unwrap();
    let mut out = Vec::new();
    let mut writer = StreamWriter::try_new_with_options(&mut out, &schema, options).unwrap();
    writer
        .write(&RecordBatch::try_new(schema, columns).unwrap())
        .unwrap();
    writer.finish().unwrap();
    drop(writer);
    out
}

fn table_stream(name: &str, values: Vec<i64>) -> Vec<u8> {
    let labels: Vec<Option<String>> = values
        .iter()
        .map(|v| (v % 2 == 0).then(|| format!("even {v}")))
        .collect();
    arrow_stream(
        Schema::new(vec![
            Field::new(name, DataType::Int64, true),
            Field::new("T[Label]", DataType::Utf8, true),
            Field::new("[Half]", DataType::Float64, true),
        ]),
        vec![
            Arc::new(Int64Array::from(values.clone())),
            Arc::new(StringArray::from(labels)),
            Arc::new(Float64Array::from_iter_values(
                values.iter().map(|v| *v as f64 / 2.0),
            )),
        ],
    )
}

const WORKSPACE: &str = "11111111-2222-3333-4444-555555555555";
const MODEL: &str = "aaaaaaaa-2222-3333-4444-555555555555";

/// Answers the lookups; `query` answers the two query endpoints.
fn power_bi(
    query: impl Fn(&Seen) -> Answer + Send + Sync,
) -> impl Fn(&Seen) -> Answer + Send + Sync {
    move |seen| {
        if seen.path.starts_with("GET /groups?") {
            ok(format!(
                r#"{{"value":[{{"id":"{WORKSPACE}","name":"Team's"}}]}}"#
            ))
        } else if seen.path.starts_with("GET ") {
            ok(format!(
                r#"{{"value":[{{"id":"{MODEL}","name":"Sales"}},{{"id":"../admin","name":"Bad"}}]}}"#
            ))
        } else {
            query(seen)
        }
    }
}

#[tokio::test]
async fn arrow_answers_carry_every_result() {
    let server = Server::start(power_bi(|_| {
        let mut body = table_stream("T[N]", vec![1, 2]);
        body.extend(table_stream("[M]", vec![]));
        ok(body)
    }))
    .await;
    let settings = SemanticModelSettings::from_text("Europe, Asia", "ann@example.com").unwrap();
    let client = rest_client(&server, settings).await;
    let sets = client.collect("EVALUATE T EVALUATE U").await.unwrap();
    assert_eq!(names(&sets[0]), ["T[N]", "T[Label]", "Half"]);
    assert_eq!(
        sets[0].rows,
        [
            vec![CellValue::I64(1), CellValue::Null, CellValue::F64(0.5)],
            vec![CellValue::I64(2), s("even 2"), CellValue::F64(1.0)],
        ]
    );
    assert_eq!(names(&sets[1])[0], "M");
    assert!(sets[1].rows.is_empty());
    let seen = server.seen.lock().clone();
    assert!(seen[0].path.contains("Team%27%27s"), "{}", seen[0].path);
    let last = seen.last().unwrap();
    assert!(last.path.starts_with(&format!(
        "POST /groups/{WORKSPACE}/datasets/{MODEL}/executeDaxQueries "
    )));
    assert_eq!(last.headers["authorization"], "Bearer TOKEN");
    let body: Value = serde_json::from_str(&last.body).unwrap();
    assert_eq!(body["roles"], json!(["Europe", "Asia"]));
    assert_eq!(body["effectiveUsername"], "ann@example.com");
}

#[tokio::test]
async fn an_arrow_error_stream_is_an_error() {
    let body = {
        let schema = Schema::new(vec![
            Field::new("ErrorCode", DataType::Int64, true),
            Field::new("ErrorDescription", DataType::Utf8, true),
        ])
        .with_metadata(HashMap::from([
            ("IsError".to_string(), "true".to_string()),
            ("FaultString".to_string(), "Failed".to_string()),
        ]));
        arrow_stream(
            schema,
            vec![
                Arc::new(Int64Array::from(vec![1])),
                Arc::new(StringArray::from(vec!["Cannot find table 'X'."])),
            ],
        )
    };
    let server = Server::start(power_bi(move |_| ok(body.clone()))).await;
    let client = rest_client(&server, SemanticModelSettings::default()).await;
    let error = client.collect("EVALUATE X").await.unwrap_err().to_string();
    assert!(error.ends_with("Cannot find table 'X'."), "{error}");
    let cut = table_stream("T[N]", vec![1, 2]);
    let (mut sets, mut notes) = (Vec::new(), Vec::new());
    let mut sink = Sink::collect(&mut sets, &mut notes);
    // The last 8 bytes are the end marker, which the format lets a writer leave out.
    for end in [3, cut.len() / 2, cut.len() - 16] {
        assert!(
            rest::read_arrow(&cut[..end], &mut sink).await.is_err(),
            "{end}"
        );
    }
}

#[tokio::test]
async fn models_off_a_capacity_are_read_as_json() {
    let server = Server::start(power_bi(|seen| {
        if seen.path.contains("executeDaxQueries") {
            (400, Vec::new(), br#"{"error":{"code":"NotSupported"}}"#.to_vec())
        } else {
            ok(r#"{"results":[{"tables":[{"rows":[{"Z[Year]":2010,"[A]":1.5},{"Z[Year]":null,"[A]":2}]}]}]}"#)
        }
    }))
    .await;
    let client = rest_client(&server, SemanticModelSettings::default()).await;
    let sets = client.collect("EVALUATE Z").await.unwrap();
    assert_eq!(names(&sets[0]), ["Z[Year]", "A"]);
    assert_eq!(sets[0].columns[1].data_type, "double");
    assert_eq!(sets[0].rows[1], [CellValue::Null, CellValue::I64(2)]);
    client.collect("EVALUATE Z").await.unwrap();
    let arrow = |seen: &Server| {
        seen.seen
            .lock()
            .iter()
            .filter(|s| s.path.contains("executeDaxQueries"))
            .count()
    };
    assert_eq!(arrow(&server), 1, "the refusal is remembered");
    // Testing a role must never quietly become a query without it.
    let settings = SemanticModelSettings::from_text("Europe", "").unwrap();
    let client = rest_client(&server, settings).await;
    assert!(client.collect("EVALUATE Z").await.is_err());
    assert!(
        !server
            .seen
            .lock()
            .last()
            .unwrap()
            .path
            .contains("executeQueries"),
    );
}

#[tokio::test]
async fn throttling_and_outages_are_not_retried_on_the_other_endpoint() {
    for status in [429, 500, 503] {
        let server = Server::start(power_bi(move |_| (status, Vec::new(), Vec::new()))).await;
        let client = rest_client(&server, SemanticModelSettings::default()).await;
        assert!(client.collect("EVALUATE Z").await.is_err());
        assert!(
            !server
                .seen
                .lock()
                .iter()
                .any(|s| s.path.contains("executeQueries")),
            "{status}"
        );
    }
}

/// What a role hides must not come back through a schema rowset.
#[tokio::test]
async fn every_request_for_a_model_names_the_role_and_user() {
    let server = Server::start(|_: &Seen| {
        ok(soap(&format!(
            r#"<DiscoverResponse xmlns="urn:schemas-microsoft-com:xml-analysis"><return>{}</return></DiscoverResponse>"#,
            rowset(&[("CATALOG_NAME", "CATALOG_NAME", "string")], "")
        )))
    })
    .await;
    let mut client = xmla_client(&server).await;
    client.settings = SemanticModelSettings::from_text("Reader", "ann@example.com").unwrap();
    for rowset in ["MDSCHEMA_MEASURES", "DBSCHEMA_CATALOGS"] {
        client.discover(rowset, &[]).await.unwrap();
    }
    let bodies = server.bodies();
    assert!(bodies[0].contains("<Roles>Reader</Roles>"), "{}", bodies[0]);
    // Roles belong to a database, and this one lists the databases.
    assert!(!bodies[1].contains("<Roles>"), "{}", bodies[1]);
    for body in &bodies {
        assert!(body.contains("<EffectiveUserName>ann@example.com</EffectiveUserName>"));
    }
}

#[tokio::test]
async fn a_result_cut_short_by_a_limit_is_not_a_success() {
    let body = br#"{"results":[{"tables":[{"rows":[{"[A]":1}]}],"error":{"code":"DaxRowCountLimit","message":"More than 1 rows in a query result"}}]}"#;
    let (mut sets, mut notes) = (Vec::new(), Vec::new());
    let mut sink = Sink::collect(&mut sets, &mut notes);
    let error = rest::read_json(body, &mut sink).await.unwrap_err();
    assert!(error.to_string().contains("More than 1 rows"));
    assert_eq!(sets[0].rows.len(), 1);
    assert!(notes[0].contains("incomplete"));
}

#[test]
fn nested_service_errors_are_dug_out() {
    let error = json!({"error":{"code":"DatasetExecuteQueriesError","pbi.error":{"code":"x","details":[{"code":"DetailsMessage","detail":{"type":1,"value":"Query (1, 1) is wrong."}},{"code":"AnalysisServicesErrorCode","detail":{"type":1,"value":"3241803789"}}]}}});
    assert_eq!(
        rest::json_error(&error).as_deref(),
        Some("Query (1, 1) is wrong.")
    );
    assert_eq!(
        rest::json_error(&json!({"error":{"code":"Nope"}})).as_deref(),
        Some("Nope")
    );
}

#[tokio::test]
async fn http_refusals_say_what_to_do() {
    for (status, header, expect) in [
        (
            401,
            Some(("WWW-Authenticate", "Negotiate")),
            "Windows sign-in",
        ),
        (
            401,
            Some(("WWW-Authenticate", "Basic realm=x")),
            "Check the user name and password",
        ),
        (403, None, "refused the request"),
        (404, None, "msmdpump.dll"),
        (302, Some(("Location", "http://127.0.0.1:1/")), "HTTP 302"),
    ] {
        let server = Server::start(move |_| {
            let headers = header
                .map(|(k, v)| (k, v.to_string()))
                .into_iter()
                .collect();
            (status, headers, Vec::new())
        })
        .await;
        let client = xmla_client(&server).await;
        let error = client.models().await.unwrap_err().to_string();
        assert!(error.contains(expect), "{status}: {error}");
        // The connection's saved status shows this text after secrets are removed.
        assert_eq!(sqlly_core::redact_secrets(&error), error);
    }
}

#[tokio::test]
async fn a_script_runs_in_one_session_query_by_query() {
    let server = Server::start(|seen| {
        ok(if seen.body.contains("EVALUATE") {
            executed(&rowset(&[("A", "[A]", "long")], "<row><A>1</A></row>"))
        } else {
            executed(r#"<root xmlns="urn:schemas-microsoft-com:xml-analysis:empty"/>"#)
        })
    })
    .await;
    let client = xmla_client(&server).await;
    let profile = profile("http://x/olap/msmdpump.dll", Some("Sample Model"));
    let events = EventBus::new(256);
    let _keep = events.subscribe();
    let script = "DEFINE VAR a = 1 EVALUATE {a};\nEVALUATE {2}";
    execute_on_client(&client, &profile, script, &events, None)
        .await
        .unwrap();
    let bodies = server.bodies();
    assert!(bodies[0].contains("<BeginSession "));
    let runs: Vec<_> = bodies.iter().filter(|b| b.contains("EVALUATE")).collect();
    assert_eq!(runs.len(), sqlly_lang::dax::queries(script).len());
    for body in runs {
        assert!(body.contains(r#"SessionId="S-1""#));
        assert!(body.contains("<Format>Tabular</Format>"));
        assert!(body.contains("<Catalog>Sample Model</Catalog>"));
    }
    let before = server.bodies().len();
    for write in [
        "{\"refresh\": {}}",
        "<Batch/>",
        "EVALUATE {1}; ALTER CUBE x",
        "CREATE SESSION MEMBER x AS 1",
    ] {
        let refused = execute_on_client(&client, &profile, write, &events, None).await;
        assert!(refused.is_err(), "{write}");
    }
    let sent = server.bodies()[before..].to_vec();
    assert!(sent.iter().all(|b| b.contains("<EndSession ")), "{sent:?}");
}

#[tokio::test]
async fn cancel_stops_reading_and_tells_the_server() {
    let server = Server::start(|seen| {
        if seen.body.contains("EVALUATE") {
            (0, Vec::new(), Vec::new())
        } else {
            ok(executed(
                r#"<root xmlns="urn:schemas-microsoft-com:xml-analysis:empty"/>"#,
            ))
        }
    })
    .await;
    let client = Arc::new(xmla_client(&server).await);
    let handle = cancel_handle(&client);
    let run = {
        let client = Arc::clone(&client);
        tokio::spawn(async move {
            let profile = profile("http://x/olap/msmdpump.dll", Some("Sample Model"));
            let events = EventBus::new(256);
            let _keep = events.subscribe();
            execute_on_client(&client, &profile, "EVALUATE {1}", &events, None).await
        })
    };
    while !server.bodies().iter().any(|b| b.contains("EVALUATE")) {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(handle.running_session().is_some());
    assert_eq!(handle.cancel().await, CancelOutcome::ServerConfirmed);
    assert!(matches!(
        run.await.unwrap(),
        Err(StudioError::QueryCancelled)
    ));
    assert!(
        server
            .bodies()
            .iter()
            .any(|b| b.contains("<SessionID>S-1</SessionID>"))
    );
}

#[tokio::test]
async fn readers_without_metadata_rights_get_what_they_may_see() {
    let denied = || {
        soap(r#"<soap:Fault><faultstring>You do not have permission.</faultstring></soap:Fault>"#)
    };
    let server = Server::start(move |seen| {
        if seen.body.contains("COLUMNSTATISTICS") {
            ok(executed(&rowset(
                &[
                    ("T", "[Table Name]", "string"),
                    ("C", "[Column Name]", "string"),
                    ("K", "[Cardinality]", "long"),
                ],
                "<row><T>Sales</T><C>Amount</C><K>9</K></row>",
            )))
        } else {
            (500, Vec::new(), denied().into_bytes())
        }
    })
    .await;
    let client = xmla_client(&server).await;
    let catalog = catalog::definition(&client, false).await.unwrap();
    assert_eq!(catalog.source, CatalogSource::Statistics);
    assert_eq!(catalog.tables[0].name, "Sales");
    let asked = server.bodies().len();
    catalog::definition(&client, false).await.unwrap();
    assert_eq!(server.bodies().len(), asked, "the definition is reused");
    catalog::definition(&client, true).await.unwrap();
    assert!(server.bodies().len() > asked, "a refresh reads again");
    let storage = CatalogRequest::Section {
        section: sqlly_intel::semantic_model::ModelSection::Storage,
        refresh: false,
    };
    let error = catalog::answer(&client, &storage).await.unwrap_err();
    assert!(error.to_string().contains("admin permission"));
}

#[tokio::test]
async fn a_credential_goes_only_where_its_address_kind_allows() {
    // A token profile on an HTTP address is refused before anything is sent.
    let mut entra = profile("https://ssas.example/olap/msmdpump.dll", None);
    entra.authentication = AuthenticationType::EntraBrowser;
    entra.runtime_entra_access_token = Some("TOKEN".into());
    assert!(open_client(&entra).await.is_err());
    // And a password never goes to Power BI.
    let mut login = profile("powerbi://api.powerbi.com/v1.0/myorg/W", None);
    login.authentication = AuthenticationType::SqlLogin {
        username: "ann".into(),
        secret_ref: SecretRef::empty_in_memory(),
    };
    assert!(open_client(&login).await.is_err());
}

#[tokio::test]
async fn a_model_behind_a_tunnel_or_proxy_is_refused_and_not_reached_directly() {
    use sqlly_core::connection::{ProxyHop, ProxyKind, SshAuth, SshHop, SshTunnelConfig};
    let plain = || profile("https://bi.example/olap/msmdpump.dll", Some("Sales"));
    assert!(open_client(&plain()).await.is_ok());
    let mut tunnel = plain();
    tunnel.transport.ssh = Some(SshTunnelConfig {
        target: SshHop {
            host: "bastion".into(),
            port: 22,
            username: "u".into(),
            auth: SshAuth::Agent,
        },
        jump: None,
        keepalive: Default::default(),
    });
    let mut proxied = plain();
    proxied.transport.proxy = Some(ProxyHop {
        kind: ProxyKind::HttpConnect,
        host: "proxy".into(),
        port: 8080,
        username: None,
        password: None,
    });
    for profile in [tunnel, proxied] {
        assert!(matches!(
            open_client(&profile).await,
            Err(StudioError::InvalidProfileMessage(_))
        ));
    }
}

#[test]
fn only_generated_names_lose_their_brackets() {
    for (name, label) in [
        ("[Total]", "Total"),
        ("Sales[Amount]", "Sales[Amount]"),
        ("[Measures].[Total]", "[Measures].[Total]"),
        ("[a]]b]", "a]b"),
        ("[]", "[]"),
    ] {
        assert_eq!(sink::column_label(name), label);
    }
}

/// A reply that says nothing is not a result with no rows.
#[tokio::test]
async fn an_answer_that_is_not_xmla_is_an_error() {
    let root = format!(r#"<root xmlns="{ROWSET}"/>"#);
    for bad in [
        "",
        "   \n",
        "Please sign in",
        "<html><body>Please sign in</body></html>",
        "<html><head/><body><form/></body></html>",
        "<?xml version=\"1.0\"?>",
        "<Envelope/>",
        "<Envelope><Body/></Envelope>",
        "<Envelope><Body><ExecuteResponse/></Body></Envelope>",
        "<Envelope><Body><ExecuteResponse><return/></ExecuteResponse></Body></Envelope>",
        &root,
        &soap(&root),
        &format!("<html>{}</html>", executed(&root)),
    ] {
        let (reply, sets, _) = read(bad).await;
        let error = reply.expect_err(bad).to_string();
        assert!(
            error.contains("not an Analysis Services response"),
            "{error}"
        );
        assert!(sets.is_empty());
    }
    // Starting and ending a session and cancelling answer with an empty root.
    let (reply, sets, _) = read(&executed(&root)).await;
    assert_eq!(reply.unwrap().result_sets, 0);
    assert!(sets.is_empty());

    for page in ["", "<html><body>Please sign in</body></html>"] {
        let server = Server::start(move |_| ok(page)).await;
        let client = xmla_client(&server).await;
        let error = client.collect("EVALUATE A").await.unwrap_err().to_string();
        assert!(
            error.contains("not an Analysis Services response"),
            "{error}"
        );
    }
}

/// A query always describes its columns, even when no row follows.
#[tokio::test]
async fn a_query_answered_without_a_result_is_an_error() {
    let empty = executed(&format!(r#"<root xmlns="{ROWSET}"/>"#));
    let server = Server::start(move |_| ok(empty.clone())).await;
    let client = xmla_client(&server).await;
    let error = client.collect("EVALUATE A").await.unwrap_err().to_string();
    assert!(error.contains("no result"), "{error}");
}

#[tokio::test]
async fn a_hostile_reply_cannot_take_the_memory() {
    let error = async |xml: String| {
        let (reply, _, _) = read(&xml).await;
        reply.expect_err(&xml[..200.min(xml.len())]).to_string()
    };
    // Columns nobody could read, with rows that cost six bytes each.
    let names: Vec<String> = (0..20_000).map(|i| format!("c{i}")).collect();
    let columns: Vec<_> = names
        .iter()
        .map(|n| (n.as_str(), n.as_str(), "string"))
        .collect();
    let said = error(executed(&rowset(&columns, &"<row/>".repeat(10)))).await;
    assert!(said.contains("columns"), "{said}");
    // Wide enough to be allowed, but blank rows still take memory.
    let said = error(executed(&rowset(
        &columns[..4_000],
        &"<row/>".repeat(20_000),
    )))
    .await;
    assert!(said.contains("MB"), "{said}");
    // One value, in one piece and in many.
    let huge = "x".repeat(70 * 1024 * 1024);
    let cell = |text: &str| {
        executed(&rowset(
            &[("a", "a", "string")],
            &format!("<row><a>{text}</a></row>"),
        ))
    };
    let said = error(cell(&huge)).await;
    assert!(said.contains("MB"), "{said}");
    let said = error(cell(
        &"xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx&amp;".repeat(1_200_000),
    ))
    .await;
    assert!(said.contains("MB"), "{said}");
    // One tag.
    let said = error(cell(&format!("<b x=\"{huge}\"/>"))).await;
    assert!(said.contains("MB"), "{said}");
    // Elements inside elements, inside a cell and outside one.
    let deep = "<a>".repeat(100_000);
    let said = error(cell(&deep)).await;
    assert!(said.contains("nested"), "{said}");
    let said = error(executed(&deep)).await;
    assert!(said.contains("nested"), "{said}");
    // Messages without end.
    let notices = (0..100_000)
        .map(|i| format!("<Error Description=\"no {i}\"/>"))
        .collect::<String>();
    let said = error(executed(&format!(
        "<root xmlns=\"{ROWSET}\"><Messages>{notices}</Messages></root>"
    )))
    .await;
    assert!(said.len() < 100_000, "{}", said.len());
}

/// The limits leave room for what real models hold.
#[tokio::test]
async fn large_ordinary_results_still_read() {
    let names: Vec<String> = (0..1_500).map(|i| format!("c{i}")).collect();
    let columns: Vec<_> = names
        .iter()
        .map(|n| (n.as_str(), n.as_str(), "string"))
        .collect();
    let text = "x".repeat(5 * 1024 * 1024);
    let (reply, sets, _) = read(&executed(&rowset(
        &columns,
        &format!("<row><c0>{text}</c0></row><row/>"),
    )))
    .await;
    assert_eq!(reply.unwrap().rows, 2);
    assert_eq!(sets[0].rows[0][0], CellValue::String(text));
}
