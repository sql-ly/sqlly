//! Streamable HTTP / SSE transport for `sqlly-cli mcp --http <ADDR>`.
//!
//! Enforces loopback-only binding unless `--allow-remote` is set, and requires
//! constant-time `Authorization: Bearer <token>` on `/mcp` endpoints.

use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header},
    response::{
        IntoResponse, Response,
        sse::{Event, KeepAlive, Sse},
    },
    routing::{get, post},
};
use chrono::Utc;
use parking_lot::Mutex;
use rand::RngExt;
use rmcp::model::{
    GetPromptRequestParams, InitializeRequestParams, ListPromptsResult,
    ListResourceTemplatesResult, ListResourcesResult,
};
use serde_json::{Value, json};
use sqlly_services::mcp::host::{McpExecControl, ProgressCallback};
use sqlly_services::mcp::proposals::sweep_expired;
use tokio::sync::{broadcast, mpsc};
use tokio_stream::StreamExt;
use tokio_stream::wrappers::{BroadcastStream, ReceiverStream};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::server::{SqllyMcp, build_host_and_idle};
use axum::extract::ConnectInfo;
use sqlly_services::mcp::host::{FilePolicy, PolicySource};

const MCP_SESSION_HEADER: &str = "mcp-session-id";
const PROTOCOL_VERSION: &str = "2025-06-18";

#[derive(Clone)]
struct HttpState {
    server: SqllyMcp,
    bearer_token: String,
    sessions: Arc<Mutex<HashSet<String>>>,
    in_flight: Arc<Mutex<HashMap<String, CancellationToken>>>,
    resource_tx: broadcast::Sender<String>,
}

fn generate_bearer_token() -> String {
    let bytes: [u8; 32] = rand::rng().random();
    let mut out = String::with_capacity(64);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn verify_bearer_auth(headers: &HeaderMap, expected: &str) -> bool {
    let Some(raw) = headers.get(header::AUTHORIZATION) else {
        return false;
    };
    let Ok(val) = raw.to_str() else {
        return false;
    };
    let Some(token) = val
        .strip_prefix("Bearer ")
        .or_else(|| val.strip_prefix("bearer "))
    else {
        return false;
    };
    constant_time_eq(token.as_bytes(), expected.as_bytes())
}

fn accepts_sse(headers: &HeaderMap) -> bool {
    headers
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.to_ascii_lowercase().contains("text/event-stream"))
}

fn request_id_key(id: &Value) -> String {
    match id {
        Value::String(s) => format!("s:{s}"),
        Value::Number(n) => format!("n:{n}"),
        other => other.to_string(),
    }
}

fn jsonrpc_ok(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
}

fn jsonrpc_err(id: Value, code: i32, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message.into(),
        }
    })
}

fn with_session_header(mut response: Response, session_id: Option<&str>) -> Response {
    if let Some(sid) = session_id
        && let Ok(val) = HeaderValue::from_str(sid)
    {
        response
            .headers_mut()
            .insert(HeaderName::from_static(MCP_SESSION_HEADER), val);
    }
    response
}

fn is_local(ip: std::net::IpAddr) -> bool {
    ip.to_canonical().is_loopback()
}

/// Turns away other machines while the policy is local-only. Checked on every
/// request so the switch also applies to a server that is already running.
async fn enforce_local_only(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    if !is_local(peer.ip()) && FilePolicy.load().http_local_only {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "only connections from this computer are allowed" })),
        )
            .into_response();
    }
    next.run(request).await
}

async fn handle_health() -> impl IntoResponse {
    (StatusCode::OK, Json(json!({ "status": "ok" })))
}

async fn handle_mcp_delete(State(state): State<HttpState>, headers: HeaderMap) -> Response {
    if !verify_bearer_auth(&headers, &state.bearer_token) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "unauthorized" })),
        )
            .into_response();
    }
    state.server.touch();
    if let Some(sid) = headers
        .get(MCP_SESSION_HEADER)
        .and_then(|v| v.to_str().ok())
    {
        state.sessions.lock().remove(sid);
    }
    StatusCode::NO_CONTENT.into_response()
}

async fn handle_mcp_get(State(state): State<HttpState>, headers: HeaderMap) -> Response {
    if !verify_bearer_auth(&headers, &state.bearer_token) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "unauthorized" })),
        )
            .into_response();
    }
    state.server.touch();
    let rx = state.resource_tx.subscribe();
    let stream = BroadcastStream::new(rx).filter_map(|item| match item {
        Ok(payload) => Some(Ok::<Event, Infallible>(
            Event::default().event("message").data(payload),
        )),
        Err(_) => None,
    });
    Sse::new(stream)
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
        .into_response()
}

async fn handle_mcp_post(
    State(state): State<HttpState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !verify_bearer_auth(&headers, &state.bearer_token) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "unauthorized" })),
        )
            .into_response();
    }
    state.server.touch();

    let method = match body.get("method").and_then(|v| v.as_str()) {
        Some(m) => m.to_string(),
        None => {
            let id = body.get("id").cloned().unwrap_or(Value::Null);
            return (
                StatusCode::BAD_REQUEST,
                Json(jsonrpc_err(id, -32600, "missing JSON-RPC `method`")),
            )
                .into_response();
        }
    };
    let id_opt = body.get("id").cloned();
    let params = body.get("params").cloned().unwrap_or_else(|| json!({}));

    let mut session_id = headers
        .get(MCP_SESSION_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(ToString::to_string);

    // Handle notifications and cancellation requests immediately.
    if method == "notifications/initialized" {
        return with_session_header(StatusCode::ACCEPTED.into_response(), session_id.as_deref());
    }
    if method == "notifications/cancelled" || method == "$/cancelRequest" {
        if let Some(target_id) = params.get("requestId").or_else(|| params.get("id")) {
            let key = request_id_key(target_id);
            if let Some(token) = state.in_flight.lock().remove(&key) {
                token.cancel();
            }
        }
        return with_session_header(StatusCode::ACCEPTED.into_response(), session_id.as_deref());
    }

    let id = id_opt.unwrap_or(Value::Null);

    // Special-case `tools/call` when the client requests SSE streaming (`Accept: text/event-stream`).
    if method == "tools/call" && accepts_sse(&headers) {
        let sid_clone = session_id.clone();
        let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(64);
        let state_clone = state.clone();
        let id_clone = id.clone();
        let progress_token = params.pointer("/_meta/progressToken").cloned();

        tokio::spawn(async move {
            let cancel = CancellationToken::new();
            let req_key = request_id_key(&id_clone);
            state_clone
                .in_flight
                .lock()
                .insert(req_key.clone(), cancel.clone());

            let progress: Option<ProgressCallback> = progress_token.map(|pt| {
                let tx = tx.clone();
                let cb: ProgressCallback = Arc::new(move |done, total, message| {
                    let tx = tx.clone();
                    let pt = pt.clone();
                    let mut p = json!({
                        "progressToken": pt,
                        "progress": done as f64,
                        "message": message,
                    });
                    if let Some(t) = total {
                        p["total"] = json!(t as f64);
                    }
                    let notif = json!({
                        "jsonrpc": "2.0",
                        "method": "notifications/progress",
                        "params": p,
                    });
                    tokio::spawn(async move {
                        let _ = tx
                            .send(Ok(Event::default()
                                .event("message")
                                .data(notif.to_string())))
                            .await;
                    });
                });
                cb
            });

            let control = McpExecControl { cancel, progress };
            let response_json = dispatch_tool_call(&state_clone, id_clone, params, control).await;
            state_clone.in_flight.lock().remove(&req_key);
            let _ = tx
                .send(Ok(Event::default()
                    .event("message")
                    .data(response_json.to_string())))
                .await;
        });

        let stream = ReceiverStream::new(rx);
        let resp = Sse::new(stream)
            .keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
            .into_response();
        return with_session_header(resp, sid_clone.as_deref());
    }

    let response_json = match method.as_str() {
        "initialize" => {
            if let Ok(init_req) = serde_json::from_value::<InitializeRequestParams>(params.clone())
            {
                state.server.set_client_name(&init_req.client_info.name);
            } else if let Some(name) = params.pointer("/clientInfo/name").and_then(|v| v.as_str()) {
                state.server.set_client_name(name);
            }
            let sid = session_id.get_or_insert_with(|| Uuid::new_v4().to_string());
            state.sessions.lock().insert(sid.clone());
            let info = state.server.server_info();
            let mut val = serde_json::to_value(&info).unwrap_or_else(|_| json!({}));
            if let Some(obj) = val.as_object_mut() {
                obj.entry("protocolVersion".to_string())
                    .or_insert_with(|| json!(PROTOCOL_VERSION));
            }
            jsonrpc_ok(id, val)
        }
        "ping" => jsonrpc_ok(id, json!({})),
        "tools/list" => {
            let tools = state.server.list_tool_definitions();
            jsonrpc_ok(id, json!({ "tools": tools }))
        }
        "tools/call" => {
            let cancel = CancellationToken::new();
            let req_key = request_id_key(&id);
            state
                .in_flight
                .lock()
                .insert(req_key.clone(), cancel.clone());
            let control = McpExecControl {
                cancel,
                progress: None,
            };
            let out = dispatch_tool_call(&state, id, params, control).await;
            state.in_flight.lock().remove(&req_key);
            out
        }
        "resources/list" => match state.server.list_resources_items() {
            Ok(items) => {
                let result = ListResourcesResult::with_all_items(items);
                jsonrpc_ok(
                    id,
                    serde_json::to_value(&result).unwrap_or_else(|_| json!({})),
                )
            }
            Err(err) => jsonrpc_err(id, err.code.0, err.message),
        },
        "resources/templates/list" => {
            let result = ListResourceTemplatesResult::with_all_items(
                state.server.list_resource_template_items(),
            );
            jsonrpc_ok(
                id,
                serde_json::to_value(&result).unwrap_or_else(|_| json!({})),
            )
        }
        "resources/read" => match params.get("uri").and_then(|v| v.as_str()) {
            Some(uri) => match state.server.read_resource_uri(uri).await {
                Ok(result) => jsonrpc_ok(
                    id,
                    serde_json::to_value(&result).unwrap_or_else(|_| json!({})),
                ),
                Err(err) => jsonrpc_err(id, err.code.0, err.message),
            },
            None => jsonrpc_err(id, -32602, "missing required parameter `uri`"),
        },
        "resources/subscribe" => match params.get("uri").and_then(|v| v.as_str()) {
            Some(uri) => {
                state.server.subscribe_uri(uri.to_string());
                jsonrpc_ok(id, json!({}))
            }
            None => jsonrpc_err(id, -32602, "missing required parameter `uri`"),
        },
        "resources/unsubscribe" => match params.get("uri").and_then(|v| v.as_str()) {
            Some(uri) => {
                state.server.unsubscribe_uri(uri);
                jsonrpc_ok(id, json!({}))
            }
            None => jsonrpc_err(id, -32602, "missing required parameter `uri`"),
        },
        "prompts/list" => {
            let result = ListPromptsResult::with_all_items(state.server.list_prompt_items());
            jsonrpc_ok(
                id,
                serde_json::to_value(&result).unwrap_or_else(|_| json!({})),
            )
        }
        "prompts/get" => match serde_json::from_value::<GetPromptRequestParams>(params) {
            Ok(req) => match state.server.get_prompt_result(req) {
                Ok(result) => jsonrpc_ok(
                    id,
                    serde_json::to_value(&result).unwrap_or_else(|_| json!({})),
                ),
                Err(err) => jsonrpc_err(id, err.code.0, err.message),
            },
            Err(err) => jsonrpc_err(id, -32602, err.to_string()),
        },
        other => jsonrpc_err(id, -32601, format!("method not found: `{other}`")),
    };

    with_session_header(
        (StatusCode::OK, Json(response_json)).into_response(),
        session_id.as_deref(),
    )
}

async fn dispatch_tool_call(
    state: &HttpState,
    id: Value,
    params: Value,
    control: McpExecControl,
) -> Value {
    let Some(name) = params.get("name").and_then(|v| v.as_str()) else {
        return jsonrpc_err(id, -32602, "missing required parameter `name`");
    };
    let arguments = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));
    match state
        .server
        .call_tool_with_control(name, arguments, control)
        .await
    {
        Ok(result) => jsonrpc_ok(
            id,
            serde_json::to_value(&result).unwrap_or_else(|_| json!({})),
        ),
        Err(err) => jsonrpc_err(id, err.code.0, err.message),
    }
}

pub async fn run_http(
    addr: &str,
    token: Option<String>,
    allow_remote: bool,
    idle_override: Option<u64>,
    workspace: Option<PathBuf>,
) -> anyhow::Result<()> {
    let socket_addr: SocketAddr = addr
        .parse()
        .map_err(|err| anyhow::anyhow!("invalid --http bind address `{addr}`: {err}"))?;
    let policy = FilePolicy.load();
    if !is_local(socket_addr.ip())
        && let Err(why) = policy.readable()
    {
        anyhow::bail!("refusing to listen on {socket_addr}: {why}");
    }
    if !is_local(socket_addr.ip()) && policy.http_local_only {
        anyhow::bail!(
            "refusing to listen on {socket_addr}: Settings ▸ AI ▸ MCP only allows HTTP connections from this computer"
        );
    }
    if !socket_addr.ip().is_loopback() && !allow_remote {
        anyhow::bail!(
            "refusing to bind MCP HTTP server to non-loopback address {socket_addr} without --allow-remote"
        );
    }

    let (bearer_token, generated) = match token.filter(|t| !t.trim().is_empty()) {
        Some(t) => (t, false),
        None => (generate_bearer_token(), true),
    };

    let (host, idle) = build_host_and_idle(idle_override, workspace);
    let last_activity = Arc::new(Mutex::new(Instant::now()));
    let server = SqllyMcp::new(host, last_activity.clone());
    let (resource_tx, _) = broadcast::channel::<String>(64);

    let state = HttpState {
        server: server.clone(),
        bearer_token: bearer_token.clone(),
        sessions: Arc::new(Mutex::new(HashSet::new())),
        in_flight: Arc::new(Mutex::new(HashMap::new())),
        resource_tx: resource_tx.clone(),
    };
    let sessions = state.sessions.clone();

    let app = Router::new()
        .route("/health", get(handle_health))
        .route(
            "/mcp",
            post(handle_mcp_post)
                .get(handle_mcp_get)
                .delete(handle_mcp_delete),
        )
        .layer(axum::middleware::from_fn(enforce_local_only))
        .with_state(state);

    let listener = tokio::net::TcpListener::bind(socket_addr).await?;
    let local_addr = listener.local_addr()?;
    if generated {
        eprintln!(
            "SQLLY MCP HTTP server listening on http://{local_addr}/mcp (Bearer token: {bearer_token})"
        );
    } else {
        eprintln!("SQLLY MCP HTTP server listening on http://{local_addr}/mcp");
    }

    let presence_server = server.clone();
    let shutdown = CancellationToken::new();
    let shutdown_task = shutdown.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(5)).await;
            let _ = sweep_expired(Utc::now());
            if sessions.lock().is_empty() {
                server.withdraw_client();
            } else {
                server.announce_client();
            }
            for uri in server.poll_updated_resource_uris() {
                let notif = json!({
                    "jsonrpc": "2.0",
                    "method": "notifications/resources/updated",
                    "params": { "uri": uri },
                });
                let _ = resource_tx.send(notif.to_string());
            }
            if last_activity.lock().elapsed() > Duration::from_secs(idle) {
                tracing::info!("HTTP MCP idle timeout; exiting");
                shutdown_task.cancel();
                break;
            }
        }
    });

    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        shutdown.cancelled().await;
    })
    .await?;
    presence_server.withdraw_client();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::is_local;

    #[test]
    fn only_loopback_addresses_are_local() {
        for ip in ["127.0.0.1", "127.8.0.1", "::1", "::ffff:127.0.0.1"] {
            assert!(is_local(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["0.0.0.0", "::", "192.168.1.5", "::ffff:10.0.0.1"] {
            assert!(!is_local(ip.parse().unwrap()), "{ip}");
        }
    }
}
