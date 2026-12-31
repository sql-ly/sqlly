//! Log Analytics, Application Insights and Azure Resource Graph behind a
//! Kusto connection.
//!
//! The driver asks this module first whenever the connection's address is an
//! Azure Monitor one ([`sqlly_core::kusto_monitor`]):
//!
//! - On a virtual cluster a query goes on through the ordinary Kusto
//!   protocol; only the catalog questions its `.show` commands cannot answer
//!   are answered here.
//! - On a query API everything is answered here: the REST reply becomes the
//!   same result sets, statistics, chart request and partial-error message
//!   the Azure Data Explorer path produces.
//!
//! The query APIs return one JSON document (at most about 100 MB and 500,000
//! rows, by the service's own limits), so a reply is read whole.
//!
//! None of these services has a request that cancels a query: Cancel stops
//! reading, and says so.

mod catalog;

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlly_core::kusto_monitor::{
    MonitorAddress, MonitorApi, MonitorOptions, MonitorScope, scope_from_database,
};
use sqlly_core::{CellValue, ResultVisualization, ServerStatistics, StudioError, StudioResult};
use sqlly_intel::metadata::kusto_dialect::kql_name;

use self::catalog::{Catalog, Rows, Table};
use super::format::{
    KustoColumn, normalize_type, parse_resource_consumption, parse_v1_response,
    parse_visualizations, row_cells,
};
use super::{
    Collected, KustoClient, MAX_BUFFERED_BODY_BYTES, PROBE_QUERY, error_body,
    is_management_command, new_request_id, read_capped, response_error, transport_error,
};
use crate::driver::QueryStreamer;

/// Said when Cancel is pressed: only SQLLY stopped.
pub(super) const NO_CANCEL: &str = "Azure Monitor has no request that cancels a running query";

/// The longest the query APIs let a query run.
const MAX_WAIT: Duration = Duration::from_secs(600);

/// How long a schema document is reused. Opening one explorer node asks
/// several questions at once; a refresh a minute later reads it again.
const SCHEMA_TTL: Duration = Duration::from_secs(60);
const MAX_CACHED_SCHEMAS: usize = 32;

/// Rows of one Resource Graph page, the most the service allows.
const GRAPH_PAGE: usize = 1_000;
/// Rows after which SQLLY stops asking Resource Graph for more pages.
const GRAPH_MAX_ROWS: usize = 100_000;
const GRAPH_DATABASE: &str = "Resource Graph";

/// learn.microsoft.com/azure/governance/resource-graph/concepts/query-language
const GRAPH_TABLES: &[&str] = &[
    "AdvisorResources",
    "AlertsManagementResources",
    "AppServiceResources",
    "AuthorizationResources",
    "AWSResources",
    "AzureBusinessContinuityResources",
    "ChaosResources",
    "CommunityGalleryResources",
    "ComputeResources",
    "DesktopVirtualizationResources",
    "DnsResources",
    "EdgeOrderResources",
    "ElasticsanResources",
    "ExtendedLocationResources",
    "FeatureResources",
    "GuestConfigurationResources",
    "HealthResourceChanges",
    "HealthResources",
    "InsightsResources",
    "IoTSecurityResources",
    "KubernetesConfigurationResources",
    "KustoResources",
    "MaintenanceResources",
    "ManagedServicesResources",
    "MigrateResources",
    "NetworkResources",
    "PatchAssessmentResources",
    "PatchInstallationResources",
    "PolicyResources",
    "RecoveryServicesResources",
    "ResourceChanges",
    "ResourceContainerChanges",
    "ResourceContainers",
    "Resources",
    "SecurityResources",
    "ServiceFabricResources",
    "ServiceHealthResources",
    "SpotResources",
    "SupportResources",
    "TagsResources",
];

/// One answered request.
#[derive(Debug, Default, PartialEq)]
struct Reply {
    tables: Vec<Rows>,
    /// The chart `render` asked for, on the first table.
    visualization: Option<ResultVisualization>,
    statistics: Option<ServerStatistics>,
    notes: Vec<String>,
    /// Why rows are missing, when the service said so.
    incomplete: Option<String>,
}

impl From<Rows> for Reply {
    fn from(rows: Rows) -> Self {
        Self {
            tables: vec![rows],
            ..Self::default()
        }
    }
}

/// Refuse what the service has no way to receive, before anything is sent.
/// Dropping a parameter value would run the query with its default instead,
/// which looks like a right answer.
pub(super) fn refuse_unsupported(
    client: &KustoClient,
    text: &str,
    has_parameter_values: bool,
) -> StudioResult<()> {
    let Some(address) = client.endpoint.monitor.as_ref() else {
        return Ok(());
    };
    let api = address.host.api;
    if api == MonitorApi::VirtualCluster {
        return Ok(());
    }
    if has_parameter_values {
        return Err(StudioError::CapabilityNotSupported(format!(
            "{} takes no query parameters. Use a let statement for the value instead.",
            service_name(api, address)
        )));
    }
    if sqlly_lang::kql::request::is_tsql(text) {
        return Err(StudioError::CapabilityNotSupported(format!(
            "{} runs KQL only, not T-SQL.",
            service_name(api, address)
        )));
    }
    Ok(())
}

/// Run `text` for the results pane. `None` when the ordinary Kusto protocol
/// should.
pub(super) async fn run(
    client: &KustoClient,
    text: &str,
    request_id: &str,
    streamer: &mut QueryStreamer<'_>,
) -> Option<StudioResult<Option<ServerStatistics>>> {
    let address = client.endpoint.monitor.as_ref()?;
    match reply(client, address, text, request_id).await {
        Ok(Some(reply)) => Some(stream(reply, streamer).await),
        Ok(None) => None,
        Err(error) => Some(Err(error)),
    }
}

/// Run `text` for a catalog read or a probe. An incomplete answer is an
/// error, as it is on the Azure Data Explorer path.
pub(super) async fn collect(client: &KustoClient, text: &str) -> StudioResult<Option<Collected>> {
    let Some(address) = client.endpoint.monitor.as_ref() else {
        return Ok(None);
    };
    let request_id = new_request_id("Query");
    let Some(reply) = reply(client, address, text, &request_id).await? else {
        return Ok(None);
    };
    if let Some(reason) = reply.incomplete {
        return Err(StudioError::QueryExecution(reason));
    }
    Ok(Some(Collected {
        tables: reply.tables,
        warnings: reply.notes,
        statistics: reply.statistics.map(|mut statistics| {
            statistics.request_id = Some(request_id);
            statistics
        }),
    }))
}

async fn stream(
    reply: Reply,
    streamer: &mut QueryStreamer<'_>,
) -> StudioResult<Option<ServerStatistics>> {
    if reply.tables.is_empty() {
        if let Some(reason) = reply.incomplete {
            return Err(StudioError::QueryExecution(reason));
        }
        streamer.statement_completed(0)?;
    }
    for note in reply.notes {
        streamer.message(note)?;
    }
    let mut visualization = reply.visualization;
    for (columns, rows) in reply.tables {
        let index = streamer.next_result_set_index();
        streamer
            .begin_result_set(columns.iter().map(KustoColumn::to_result_column).collect())
            .await?;
        if let Some(visualization) = visualization.take() {
            streamer.result_visualization(index, visualization)?;
        }
        for row in rows {
            if !streamer.push_row(row).await? {
                return Ok(None);
            }
        }
    }
    if let Some(reason) = reply.incomplete {
        streamer.message(format!(
            "Partial results: the service returned only some of the rows, so the results above are incomplete.\n{reason}"
        ))?;
    }
    Ok(Some(reply.statistics.unwrap_or_default()))
}

async fn reply(
    client: &KustoClient,
    address: &MonitorAddress,
    text: &str,
    request_id: &str,
) -> StudioResult<Option<Reply>> {
    if let Some(rows) = catalog_answer(client, address, text).await? {
        return Ok(Some(rows.into()));
    }
    let options =
        MonitorOptions::read(text).map_err(|e| StudioError::InvalidInput(e.to_string()))?;
    let api = address.host.api;
    if api != MonitorApi::VirtualCluster && is_management_command(text) {
        return Err(StudioError::CapabilityNotSupported(format!(
            "{} has no management commands. SQLLY answers .show databases, .show tables and .show functions itself.",
            service_name(api, address)
        )));
    }
    match api {
        MonitorApi::VirtualCluster | MonitorApi::ResourceGraph
            if options != MonitorOptions::default() =>
        {
            // Running it without the time span it states would read far more
            // than the user asked for.
            Err(StudioError::InvalidInput(format!(
                "{} takes no separate time span or endpoint. Remove the '// sqlly timespan' and '// sqlly endpoint' lines and filter on time in the query, or connect through api.loganalytics.azure.com.",
                service_name(api, address)
            )))
        }
        MonitorApi::VirtualCluster => Ok(None),
        MonitorApi::LogsQuery | MonitorApi::AppInsightsQuery => {
            query_logs(client, address, text, &options, request_id)
                .await
                .map(Some)
        }
        MonitorApi::ResourceGraph => {
            // Resource Graph has no `print`.
            let text = if text == PROBE_QUERY {
                "ResourceContainers | project id | limit 1"
            } else {
                text
            };
            query_graph(client, address, text, request_id)
                .await
                .map(Some)
        }
    }
}

fn service_name(api: MonitorApi, address: &MonitorAddress) -> &'static str {
    use sqlly_lang::kql::dialect::KqlDialect;
    match (api, address.dialect()) {
        (MonitorApi::ResourceGraph, _) => "Azure Resource Graph",
        (MonitorApi::AppInsightsQuery, _) | (_, KqlDialect::ApplicationInsights) => {
            "Application Insights"
        }
        _ => "Log Analytics",
    }
}

/// Wait for `work`, or stop at once when the run is cancelled.
async fn cancellable<T>(
    client: &KustoClient,
    work: impl Future<Output = StudioResult<T>>,
) -> StudioResult<T> {
    tokio::select! {
        biased;
        _ = client.cancel.cancelled() => Err(StudioError::QueryCancelled),
        outcome = work => outcome,
    }
}

/// Send a request and read its whole reply: the status, `Retry-After` and
/// the body (an error's is cut, never refused for its size).
///
/// A `repeatable` request is sent again when its connection is lost. A log
/// query is not one: some tables are billed by the data each query reads.
async fn send(
    client: &KustoClient,
    request: reqwest::RequestBuilder,
    request_id: &str,
    repeatable: bool,
) -> StudioResult<(u16, Option<String>, Vec<u8>)> {
    let mut request = request
        .header("Accept", "application/json")
        .header("x-ms-client-request-id", request_id)
        .header("x-ms-app", "SQLLY");
    // The same check the Kusto path repeats: a token only ever goes to a
    // host on the list.
    if let Some(token) = client.token.as_deref()
        && client.endpoint.accepts_token()
    {
        request = request.bearer_auth(token);
    }
    cancellable(client, async {
        let response = super::send_retrying(request, repeatable)
            .await
            .map_err(|e| transport_error(client, e))?;
        let status = response.status().as_u16();
        let retry_after = response
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let body = if (200..300).contains(&status) {
            read_capped(client, response, MAX_BUFFERED_BODY_BYTES).await?
        } else {
            error_body(response).await.into_bytes()
        };
        Ok((status, retry_after, body))
    })
    .await
}

/// The address requests go below. On a bare host the connection's Database
/// names the workspace or app.
fn logs_base(address: &MonitorAddress, database: Option<&str>) -> StudioResult<String> {
    if address.scope != MonitorScope::Host {
        return Ok(address.request_base());
    }
    let what = if address.host.api == MonitorApi::AppInsightsQuery {
        "application ID"
    } else {
        "workspace ID"
    };
    let Some(database) = database else {
        return Err(StudioError::InvalidProfile(format!(
            "enter the {what} in Database, or add it to the address"
        )));
    };
    let scope = scope_from_database(address.host.api, database)
        .map_err(|e| StudioError::InvalidProfile(format!("Database must be the {what}: {e}")))?;
    Ok(MonitorAddress {
        scope,
        ..address.clone()
    }
    .request_base())
}

async fn query_logs(
    client: &KustoClient,
    address: &MonitorAddress,
    text: &str,
    options: &MonitorOptions,
    request_id: &str,
) -> StudioResult<Reply> {
    let base = logs_base(address, client.database.as_deref())?;
    let mut body = json!({ "query": text });
    let request = if options.search {
        let Some(timespan) = &options.timespan else {
            return Err(StudioError::InvalidInput(
                "Basic and Auxiliary tables need a time span, because every query on them is billed by the data in it. Add a line such as '// sqlly timespan: P1D' above the query.".to_string(),
            ));
        };
        if !base.contains("/v1/workspaces/") {
            return Err(StudioError::InvalidInput(
                "Basic and Auxiliary tables can only be queried on a workspace. Connect to api.loganalytics.azure.com with the workspace ID.".to_string(),
            ));
        }
        client
            .http
            .post(format!("{base}/search"))
            .query(&[("timespan", timespan.as_str())])
    } else {
        if let Some(timespan) = &options.timespan {
            body["timespan"] = json!(timespan);
        }
        client.http.post(format!("{base}/query"))
    };
    let mut prefer = String::from("include-statistics=true,include-render=true");
    if let Some(timeout) = client.server_timeout {
        let seconds = timeout.min(MAX_WAIT).as_secs().max(1);
        prefer.push_str(&format!(",wait={seconds}"));
    }
    let request = request
        .header("Content-Type", "application/json")
        .header("Prefer", prefer)
        .body(body.to_string());
    let (status, retry_after, body) = send(client, request, request_id, false).await?;
    let mut reply = match status {
        200 => parse_reply(&body)?,
        // The service's answer for a workspace that never received data.
        204 => Reply {
            notes: vec!["The workspace holds no data yet.".to_string()],
            ..Reply::default()
        },
        _ => return Err(failure(status, retry_after.as_deref(), &body)),
    };
    if let Some(timespan) = &options.timespan {
        reply.notes.insert(
            0,
            format!(
                "Time span {timespan}: only rows inside it were read, on top of any time filter in the query."
            ),
        );
    }
    Ok(reply)
}

fn unreadable(detail: impl std::fmt::Display) -> StudioError {
    StudioError::QueryExecution(format!(
        "the service sent a reply SQLLY could not read: {detail}"
    ))
}

/// Read a query API's 200 reply.
fn parse_reply(body: &[u8]) -> StudioResult<Reply> {
    let mut value: Value = serde_json::from_slice(body).map_err(unreadable)?;
    let incomplete = value
        .get("error")
        .filter(|error| !error.is_null())
        .map(|error| error_text(error).unwrap_or_else(|| error.to_string()));
    let visualization = value.get("render").and_then(visualization);
    let statistics = value.get("statistics").and_then(statistics);
    let tables = match value.get_mut("tables").map(Value::take) {
        Some(Value::Array(tables)) => tables,
        _ if incomplete.is_some() => Vec::new(),
        _ => return Err(unreadable("it has no result tables")),
    };
    Ok(Reply {
        tables: tables.into_iter().map(table).collect(),
        visualization,
        statistics,
        notes: Vec::new(),
        incomplete,
    })
}

/// `{"columns": [{"name", "type"}], "rows": [[…]]}`, the shape both the
/// query APIs and Resource Graph's table format use.
fn table(mut value: Value) -> Rows {
    let columns: Vec<KustoColumn> = value
        .get("columns")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|column| KustoColumn {
            name: column
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            kind: column_kind(column.get("type").and_then(Value::as_str)),
        })
        .collect();
    let rows = match value.get_mut("rows").map(Value::take) {
        Some(Value::Array(rows)) => rows,
        _ => Vec::new(),
    };
    let rows = rows
        .into_iter()
        .filter_map(|row| match row {
            Value::Array(cells) => Some(row_cells(&columns, &cells)),
            _ => None,
        })
        .collect();
    (columns, rows)
}

/// Resource Graph names types as JSON schema does.
fn column_kind(kind: Option<&str>) -> String {
    match kind {
        Some("integer") => "long".to_string(),
        Some("number") => "real".to_string(),
        Some("object" | "array") => "dynamic".to_string(),
        other => normalize_type(other, None),
    }
}

/// The `render` property, whose keys are those of the Kusto protocol with a
/// small first letter.
fn visualization(render: &Value) -> Option<ResultVisualization> {
    let keys: serde_json::Map<String, Value> = render
        .as_object()?
        .iter()
        .map(|(key, value)| {
            let mut chars = key.chars();
            let first = chars.next().map(|c| c.to_ascii_uppercase());
            (first.into_iter().chain(chars).collect(), value.clone())
        })
        .collect();
    let columns = ["TableId", "Key", "Value"].map(|name| KustoColumn {
        name: name.to_string(),
        kind: "string".to_string(),
    });
    let row = json!([0, "Visualization", Value::Object(keys).to_string()]);
    parse_visualizations(&columns, &[row])
        .into_iter()
        .next()
        .map(|(_, visualization)| visualization)
}

/// The `statistics` property: the Kusto protocol's resource consumption
/// with other spellings. Unknown names are kept, so the raw view loses
/// nothing.
fn statistics(value: &Value) -> Option<ServerStatistics> {
    fn respell(value: &Value) -> Value {
        match value {
            Value::Object(map) => Value::Object(
                map.iter()
                    .map(|(key, value)| {
                        let key = match key.as_str() {
                            "executionTime" => "ExecutionTime",
                            "resourceUsage" => "resource_usage",
                            "inputDatasetStatistics" => "input_dataset_statistics",
                            "datasetStatistics" => "dataset_statistics",
                            "totalCpu" => "total cpu",
                            "peakPerNode" => "peak_per_node",
                            "tableRowCount" => "table_row_count",
                            "tableSize" => "table_size",
                            "hitBytes" => "hitbytes",
                            "missBytes" => "missbytes",
                            other => other,
                        };
                        (key.to_string(), respell(value))
                    })
                    .collect(),
            ),
            Value::Array(items) => Value::Array(items.iter().map(respell).collect()),
            other => other.clone(),
        }
    }
    let query = value.get("query").unwrap_or(value);
    query
        .as_object()
        .filter(|map| !map.is_empty())
        .map(|_| parse_resource_consumption(&respell(query).to_string()))
}

/// The messages of a OneAPI error, outermost first: the outer one is often
/// only "The request had some invalid properties".
fn error_text(error: &Value) -> Option<String> {
    fn gather(error: &Value, depth: usize, out: &mut Vec<String>) {
        if depth > 8 {
            return;
        }
        if let Some(message) = error.get("message").and_then(Value::as_str) {
            let message = message.trim();
            if !message.is_empty() && !out.iter().any(|m| m == message) {
                out.push(message.to_string());
            }
        }
        if let Some(inner) = error.get("innererror") {
            gather(inner, depth + 1, out);
        }
        for detail in error
            .get("details")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            gather(detail, depth + 1, out);
        }
    }
    let mut out = Vec::new();
    gather(error, 0, &mut out);
    (!out.is_empty()).then(|| out.join("\n"))
}

fn failure(status: u16, retry_after: Option<&str>, body: &[u8]) -> StudioError {
    let value: Value = serde_json::from_slice(body).unwrap_or_default();
    let error = value.get("error").unwrap_or(&Value::Null);
    let code = error.get("code").and_then(Value::as_str).unwrap_or("");
    let Some(text) = error_text(error) else {
        return response_error(status, &String::from_utf8_lossy(body));
    };
    match status {
        // A token of the wrong audience or a damaged one is a 403 here.
        403 if code.starts_with("InvalidAuthenticationToken") => StudioError::Authentication(
            format!("the service refused the sign-in (HTTP 403): {text}"),
        ),
        401 => StudioError::Authentication(format!(
            "the service refused the sign-in (HTTP 401): {text}"
        )),
        403 => StudioError::PermissionDenied(text),
        429 => StudioError::QueryExecution(match retry_after {
            Some(seconds) => {
                format!("Too many queries. The service asks to wait {seconds} seconds.\n{text}")
            }
            None => format!("Too many queries. Wait a little and run it again.\n{text}"),
        }),
        504 => StudioError::QueryExecution(format!(
            "The query ran longer than its time limit. Shorten the time span or raise the statement timeout; the service allows at most 10 minutes.\n{text}"
        )),
        _ => StudioError::QueryExecution(text),
    }
}

async fn query_graph(
    client: &KustoClient,
    address: &MonitorAddress,
    text: &str,
    request_id: &str,
) -> StudioResult<Reply> {
    let mut found: Option<Rows> = None;
    let mut skip: Option<String> = None;
    let mut incomplete = None;
    loop {
        let mut options = json!({ "resultFormat": "table", "$top": GRAPH_PAGE });
        if let Some(token) = &skip {
            options["$skipToken"] = json!(token);
        }
        let mut body = json!({ "query": text, "options": options });
        if let MonitorScope::Arm(scope) = &address.scope {
            body["subscriptions"] = json!([scope.subscription]);
        }
        let request = client
            .http
            .post(format!(
                "{}/providers/Microsoft.ResourceGraph/resources?api-version=2024-04-01",
                address.origin
            ))
            .header("Content-Type", "application/json")
            .body(body.to_string());
        let (status, retry_after, body) = send(client, request, request_id, true).await?;
        if status != 200 {
            let error = failure(status, retry_after.as_deref(), &body);
            // Pages already read are worth showing, marked as incomplete.
            if found.is_some() {
                incomplete = Some(error.to_string());
                break;
            }
            return Err(error);
        }
        let page = parse_graph_page(&body)?;
        let rows = match &mut found {
            Some((_, rows)) => {
                rows.extend(page.rows.1);
                rows.len()
            }
            None => found.insert(page.rows).1.len(),
        };
        match page.next {
            Some(_) if rows >= GRAPH_MAX_ROWS => {
                incomplete = Some(format!(
                    "SQLLY stopped after {rows} rows. Filter the query to see the rest."
                ));
                break;
            }
            // A repeated token would never end.
            Some(next) if skip.as_ref() != Some(&next) => skip = Some(next),
            _ => {
                if page.truncated {
                    incomplete = Some(
                        "Resource Graph cut this result short and offers no further page. Keep the id column in the result, or filter the query."
                            .to_string(),
                    );
                }
                break;
            }
        }
    }
    Ok(Reply {
        tables: found.into_iter().collect(),
        incomplete,
        ..Reply::default()
    })
}

struct GraphPage {
    rows: Rows,
    next: Option<String>,
    truncated: bool,
}

fn parse_graph_page(body: &[u8]) -> StudioResult<GraphPage> {
    let mut value: Value = serde_json::from_slice(body).map_err(unreadable)?;
    let next = value
        .get("$skipToken")
        .and_then(Value::as_str)
        .filter(|token| !token.is_empty())
        .map(str::to_string);
    let truncated = match value.get("resultTruncated") {
        Some(Value::Bool(truncated)) => *truncated,
        Some(Value::String(truncated)) => truncated.eq_ignore_ascii_case("true"),
        _ => false,
    };
    let data = value
        .get_mut("data")
        .map(Value::take)
        .filter(Value::is_object)
        .ok_or_else(|| unreadable("it has no result table"))?;
    Ok(GraphPage {
        rows: table(data),
        next,
        truncated,
    })
}

/// Answer a catalog question. `None` when `text` is not one.
async fn catalog_answer(
    client: &KustoClient,
    address: &MonitorAddress,
    text: &str,
) -> StudioResult<Option<Rows>> {
    let api = address.host.api;
    let database = client.database();
    if let Some(rows) = catalog::fixed(
        text,
        database,
        service_name(api, address),
        &client.endpoint.host,
    ) {
        return Ok(Some(rows));
    }
    if catalog::asks_databases(text) {
        return Ok(catalog::databases(text, &databases(client, address).await?));
    }
    // The commands a virtual cluster answers itself.
    let native = api == MonitorApi::VirtualCluster
        && (text.starts_with(".show database ") && text.ends_with(" schema as json")
            || text == ".show functions"
            || text.starts_with(".show function ") && !text.contains('|'));
    if native || !catalog::asks_schema(text) {
        return Ok(None);
    }
    let schema = schema(client, address).await?;
    if let Some(rows) = catalog::answer(text, &schema) {
        return Ok(Some(rows));
    }
    if api != MonitorApi::ResourceGraph {
        return Ok(None);
    }
    let Some(table) = schema
        .tables
        .iter()
        .find(|table| catalog::asks_columns(text, &table.name, &schema.database))
    else {
        return Ok(None);
    };
    let table = Table {
        columns: graph_columns(client, address, &table.name).await?,
        ..table.clone()
    };
    Ok(catalog::columns_of(text, &table, &schema.database))
}

/// Resource Graph describes no table; one row's columns do.
async fn graph_columns(
    client: &KustoClient,
    address: &MonitorAddress,
    table: &str,
) -> StudioResult<Vec<(String, String)>> {
    let request_id = new_request_id("Schema");
    let reply = query_graph(client, address, &format!("{table} | limit 1"), &request_id).await?;
    Ok(reply
        .tables
        .into_iter()
        .next()
        .map(|(columns, _)| columns.into_iter().map(|c| (c.name, c.kind)).collect())
        .unwrap_or_default())
}

/// Send a management command to a virtual cluster and read its first table.
async fn show(client: &KustoClient, command: &str, database: &str) -> StudioResult<Rows> {
    let request_id = new_request_id("Command");
    let request = client.request(
        "/v1/rest/mgmt",
        &request_id,
        client.body(command, database, json!({})),
    );
    let body = cancellable(client, async {
        let response = super::send_retrying(request, true)
            .await
            .map_err(|e| transport_error(client, e))?;
        let status = response.status().as_u16();
        if status != 200 {
            return Err(response_error(status, &error_body(response).await));
        }
        read_capped(client, response, MAX_BUFFERED_BODY_BYTES).await
    })
    .await?;
    let table = parse_v1_response(&body)
        .map_err(StudioError::QueryExecution)?
        .into_iter()
        .next()
        .ok_or_else(|| unreadable("it has no result tables"))?;
    Ok((table.columns, table.rows))
}

/// The databases of the connection: every workspace or app below a virtual
/// cluster's address, or the one a query API address names.
async fn databases(client: &KustoClient, address: &MonitorAddress) -> StudioResult<Vec<String>> {
    match address.host.api {
        MonitorApi::VirtualCluster => {
            let listed = show(client, ".show databases", client.database()).await;
            let names: Vec<String> = match listed {
                Ok((columns, rows)) => {
                    let at = columns
                        .iter()
                        .position(|c| c.name.eq_ignore_ascii_case("DatabaseName"))
                        .unwrap_or(0);
                    rows.into_iter()
                        .filter_map(|row| match row.into_iter().nth(at) {
                            Some(CellValue::String(name)) if !name.is_empty() => Some(name),
                            _ => None,
                        })
                        .collect()
                }
                // An address of one resource names its only database.
                Err(StudioError::QueryExecution(_)) if address.resource_name().is_some() => {
                    Vec::new()
                }
                Err(error) => return Err(error),
            };
            Ok(match address.resource_name() {
                Some(name) if names.is_empty() => vec![name.to_string()],
                _ => names,
            })
        }
        MonitorApi::ResourceGraph => Ok(vec![GRAPH_DATABASE.to_string()]),
        MonitorApi::LogsQuery | MonitorApi::AppInsightsQuery => {
            if address.scope == MonitorScope::Host {
                // The Database field is the address here, so its own text is
                // the only name that leads back to it.
                logs_base(address, client.database.as_deref())?;
                return Ok(vec![client.database().to_string()]);
            }
            let schema = schema(client, address).await?;
            Ok(match schema.sources.as_slice() {
                [only] => vec![only.clone()],
                // A resource's logs may live in several workspaces, but the
                // address is still one place to query.
                _ => vec![
                    address
                        .resource_name()
                        .unwrap_or_else(|| client.database())
                        .to_string(),
                ],
            })
        }
    }
}

/// Whose schema it is: the address, the database, and the identity that
/// read it (as a digest; the token itself is not kept here).
#[derive(Clone, PartialEq, Eq, Hash)]
struct SchemaKey {
    base_url: String,
    database: String,
    identity: [u8; 32],
}

type SchemaSlot = Arc<tokio::sync::Mutex<Option<(Instant, Arc<Catalog>)>>>;

fn schema_slot(key: SchemaKey) -> SchemaSlot {
    static SLOTS: OnceLock<parking_lot::Mutex<HashMap<SchemaKey, SchemaSlot>>> = OnceLock::new();
    let mut slots = SLOTS.get_or_init(Default::default).lock();
    if slots.len() >= MAX_CACHED_SCHEMAS && !slots.contains_key(&key) {
        slots.clear();
    }
    slots.entry(key).or_default().clone()
}

/// The schema of the connection's database, read at most once at a time and
/// kept for [`SCHEMA_TTL`].
async fn schema(client: &KustoClient, address: &MonitorAddress) -> StudioResult<Arc<Catalog>> {
    let slot = schema_slot(SchemaKey {
        base_url: client.endpoint.base_url.clone(),
        database: client.database().to_string(),
        identity: Sha256::digest(client.token.as_deref().unwrap_or_default()).into(),
    });
    let mut held = cancellable(client, async { Ok(slot.lock().await) }).await?;
    if let Some((read_at, schema)) = held.as_ref()
        && read_at.elapsed() < SCHEMA_TTL
    {
        return Ok(Arc::clone(schema));
    }
    let schema = Arc::new(read_schema(client, address).await?);
    *held = Some((Instant::now(), Arc::clone(&schema)));
    Ok(schema)
}

async fn read_schema(client: &KustoClient, address: &MonitorAddress) -> StudioResult<Catalog> {
    let database = client.database();
    match address.host.api {
        MonitorApi::VirtualCluster => {
            let command = format!(".show database {} schema as json", kql_name(database));
            let (_, rows) = show(client, &command, database).await?;
            let text = match rows.into_iter().next().and_then(|r| r.into_iter().next()) {
                Some(CellValue::String(text)) => text,
                _ => return Err(unreadable("it has no schema")),
            };
            let value: Value = serde_json::from_str(&text).map_err(unreadable)?;
            Catalog::from_schema_json(&value, database)
                .ok_or_else(|| unreadable("it has no database in it"))
        }
        MonitorApi::LogsQuery | MonitorApi::AppInsightsQuery => {
            let base = logs_base(address, client.database.as_deref())?;
            let request = client.http.get(format!("{base}/metadata"));
            let (status, retry_after, body) =
                send(client, request, &new_request_id("Schema"), true).await?;
            match status {
                200 => {
                    let value: Value = serde_json::from_slice(&body).map_err(unreadable)?;
                    Ok(Catalog::from_metadata(&value, database))
                }
                204 => Ok(Catalog {
                    database: database.to_string(),
                    ..Catalog::default()
                }),
                _ => Err(failure(status, retry_after.as_deref(), &body)),
            }
        }
        MonitorApi::ResourceGraph => {
            let mut tables: Vec<Table> = GRAPH_TABLES
                .iter()
                .map(|name| Table {
                    name: (*name).to_string(),
                    ..Table::default()
                })
                .collect();
            // The two most queries use, so completion has columns without
            // asking for all forty.
            for name in ["Resources", "ResourceContainers"] {
                let columns = graph_columns(client, address, name).await?;
                if let Some(table) = tables.iter_mut().find(|t| t.name == name) {
                    table.columns = columns;
                }
            }
            Ok(Catalog {
                database: database.to_string(),
                tables,
                ..Catalog::default()
            })
        }
    }
}

#[cfg(test)]
mod tests;
