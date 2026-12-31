use super::super::{open_client, profile_for};
use super::*;

const ID: &str = "11111111-2222-3333-4444-555555555555";

async fn client(address: &str, database: Option<&str>) -> KustoClient {
    open_client(&profile_for("t", address, database, Some("minted")))
        .await
        .unwrap()
}

fn workspace() -> String {
    format!("https://api.loganalytics.azure.com/v1/workspaces/{ID}?dialect=sentinel")
}

fn cluster() -> String {
    format!(
        "https://ade.loganalytics.io/subscriptions/{ID}/resourcegroups/rg/providers/microsoft.operationalinsights/workspaces/contoso"
    )
}

/// The refusal `text` meets before anything is sent.
async fn refusal(client: &KustoClient, text: &str) -> String {
    collect(client, text).await.unwrap_err().to_string()
}

/// The logs query API has no field for them: sent anyway, the query would run
/// with its defaults and look right.
#[tokio::test]
async fn parameter_values_and_tsql_are_refused_where_they_cannot_be_sent() {
    let kql = "declare query_parameters(n:long = 5);\nT | take n";
    let logs = client(&workspace(), None).await;
    assert!(refuse_unsupported(&logs, kql, true).is_err());
    assert!(refuse_unsupported(&logs, kql, false).is_ok());
    assert!(refuse_unsupported(&logs, "--\nSELECT 1", false).is_err());
    let cluster = client(&cluster(), None).await;
    assert!(refuse_unsupported(&cluster, kql, true).is_ok());
    assert!(refuse_unsupported(&cluster, "--\nSELECT 1", false).is_ok());
}

#[test]
fn a_reply_becomes_results_chart_and_statistics() {
    let reply = parse_reply(
        br#"{"tables":[{"name":"PrimaryResult","columns":[{"name":"TimeGenerated","type":"datetime"},{"name":"count_","type":"long"}],"rows":[["2026-01-01T00:00:00Z","255"],["2026-01-01T01:00:00Z",9007199254740993]]}],
        "render":{"visualization":"barchart","title":"By hour","xColumn":null,"yColumns":["count_"],"kind":"stacked"},
        "statistics":{"query":{"executionTime":0.5,"resourceUsage":{"cpu":{"totalCpu":"00:00:01"},"memory":{"peakPerNode":1024}},"inputDatasetStatistics":{"rows":{"total":10,"scanned":4}},"datasetStatistics":[{"tableRowCount":2,"tableSize":32}],"newField":1}}}"#,
    )
    .unwrap();
    let (columns, rows) = &reply.tables[0];
    assert_eq!(columns[1].kind, "long");
    assert_eq!(rows[0][1], CellValue::I64(255));
    assert_eq!(rows[1][1], CellValue::I64(9_007_199_254_740_993));
    let chart = reply.visualization.unwrap();
    assert_eq!(chart.kind, "barchart");
    assert_eq!(chart.title.as_deref(), Some("By hour"));
    assert_eq!(chart.y_columns, ["count_"]);
    assert_eq!(chart.mode.as_deref(), Some("stacked"));
    let statistics = reply.statistics.unwrap();
    assert_eq!(statistics.server_duration_ms, Some(500.0));
    assert_eq!(statistics.total_cpu_ms, Some(1000.0));
    assert_eq!(statistics.peak_memory_bytes, Some(1024));
    assert_eq!(statistics.rows_scanned, Some(4));
    assert_eq!(statistics.result_rows, Some(2));
    assert!(statistics.raw_json.contains("newField"));
    assert_eq!(reply.incomplete, None);
}

#[test]
fn a_partial_error_is_never_a_complete_answer() {
    let reply = parse_reply(
        br#"{"tables":[{"columns":[{"name":"a","type":"string"}],"rows":[["x"]]}],"error":{"code":"PartialError","message":"There were some errors when processing your query.","details":[{"code":"EngineError","message":"Something went wrong processing your query on the server.","innererror":{"code":"-2133196797","message":"The results of this query exceed the set limit of 500000 records."}}]}}"#,
    )
    .unwrap();
    assert_eq!(reply.tables[0].1.len(), 1);
    assert!(reply.incomplete.unwrap().contains("500000 records"));
}

#[test]
fn a_reply_without_tables_is_an_error_not_an_empty_result() {
    for body in [&b""[..], b"{}", b"[]", b"<html>", br#"{"tables":null}"#] {
        assert!(parse_reply(body).is_err(), "{body:?}");
        assert!(parse_graph_page(body).is_err(), "{body:?}");
    }
    let empty = parse_reply(
        br#"{"tables":[{"columns":[],"rows":[]}],"render":{"visualization":null},"statistics":{}}"#,
    )
    .unwrap();
    assert_eq!(empty.visualization, None);
    assert_eq!(empty.statistics, None);
}

#[test]
fn failures_say_what_is_wrong() {
    let syntax = failure(
        400,
        None,
        br#"{"error":{"message":"The request had some invalid properties","code":"BadArgumentError","innererror":{"code":"SyntaxError","message":"Syntax Error","innererror":{"message":"'wher' operator is not recognized"}}}}"#,
    );
    assert!(syntax.to_string().contains("'wher' operator"));
    let audience =
        br#"{"error":{"code":"InvalidAuthenticationTokenAudience","message":"wrong audience"}}"#;
    assert!(matches!(
        failure(403, None, audience),
        StudioError::Authentication(_)
    ));
    assert!(matches!(
        failure(
            403,
            None,
            br#"{"error":{"code":"InsufficientAccessError","message":"no access"}}"#
        ),
        StudioError::PermissionDenied(_)
    ));
    assert!(
        failure(429, Some("30"), br#"{"error":{"message":"slow down"}}"#)
            .to_string()
            .contains("30 seconds")
    );
    assert!(matches!(
        failure(401, None, b"not json"),
        StudioError::Authentication(_)
    ));
}

#[test]
fn a_resource_graph_page() {
    let page = parse_graph_page(
        br#"{"totalRecords":2000,"count":1,"resultTruncated":"true","$skipToken":"abc","data":{"columns":[{"name":"id","type":"string"},{"name":"n","type":"integer"},{"name":"tags","type":"object"}],"rows":[["/x",3,{"env":"prod"}]]}}"#,
    )
    .unwrap();
    assert_eq!(page.next.as_deref(), Some("abc"));
    assert!(page.truncated);
    let (columns, rows) = page.rows;
    assert_eq!(columns[1].kind, "long");
    assert_eq!(rows[0][2], CellValue::String(r#"{"env":"prod"}"#.into()));
}

#[tokio::test]
async fn requests_go_below_the_resource_path() {
    let api = client(&workspace(), None).await;
    assert_eq!(
        api.base_url(),
        format!("https://api.loganalytics.azure.com/v1/workspaces/{ID}")
    );
    let virtual_cluster = client(&cluster(), None).await;
    assert_eq!(virtual_cluster.base_url(), cluster());
    assert_eq!(virtual_cluster.database(), "contoso");
    assert!(virtual_cluster.endpoint.accepts_token());
}

#[tokio::test]
async fn a_bare_host_needs_the_workspace_in_database() {
    let bare = "https://api.loganalytics.azure.com";
    let address = |c: &KustoClient| c.endpoint.monitor.clone().unwrap();
    let c = client(bare, Some(ID)).await;
    assert_eq!(
        logs_base(&address(&c), c.database.as_deref()).unwrap(),
        format!("{bare}/v1/workspaces/{ID}")
    );
    for database in [None, Some("contoso"), Some("../../x")] {
        let c = client(bare, database).await;
        assert!(
            logs_base(&address(&c), c.database.as_deref()).is_err(),
            "{database:?}"
        );
    }
}

#[tokio::test]
async fn options_a_service_cannot_honour_stop_the_query() {
    let virtual_cluster = client(&cluster(), None).await;
    let text = "// sqlly timespan: P1D\nHeartbeat | count";
    assert!(
        refusal(&virtual_cluster, text)
            .await
            .contains("no separate time span")
    );
    let api = client(&workspace(), None).await;
    assert!(
        refusal(&api, "// sqlly endpoint: search\nBasic_CL")
            .await
            .contains("need a time span")
    );
    assert!(
        refusal(&api, "// sqlly timespan: today\nHeartbeat")
            .await
            .contains("not a time span")
    );
}

#[tokio::test]
async fn questions_about_the_connection_need_no_request() {
    let api = client(&workspace(), Some("contoso")).await;
    let answered = collect(&api, "print name = current_database()")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        answered.tables[0].1,
        vec![vec![CellValue::String("contoso".into())]]
    );
    // An ordinary query on a virtual cluster is the Kusto protocol's job.
    let virtual_cluster = client(&cluster(), None).await;
    assert!(
        collect(&virtual_cluster, "Heartbeat | count")
            .await
            .unwrap()
            .is_none()
    );
}
