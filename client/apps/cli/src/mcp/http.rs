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
use sqlly_services::agent_hub::key::KEY_PREFIX;
use sqlly_services::agent_hub::{AgentGate, HubStore, KEY_ENV, endpoint};
use sqlly_services::mcp::host::{McpExecControl, ProgressCallback};
use sqlly_services::mcp::proposals::sweep_expired;
use tokio::sync::{broadcast, mpsc};
use tokio_stream::StreamExt;
use tokio_stream::wrappers::{BroadcastStream, ReceiverStream};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::server::{SqllyMcp, build_host, keyed_enough, prune_and_idle};
use axum::extract::ConnectInfo;
use sqlly_services::mcp::host::{FilePolicy, PolicySource};

const MCP_SESSION_HEADER: &str = "mcp-session-id";
const PROTOCOL_VERSION: &str = "2025-06-18";

/// What one identity has open: the holder of the plain token, or one agent
/// key. Nothing in it is shared with another.
#[derive(Clone)]
struct Session {
    server: SqllyMcp,
    gate: Option<Arc<AgentGate>>,
    sessions: Arc<Mutex<HashSet<String>>>,
    in_flight: Arc<Mutex<HashMap<String, CancellationToken>>>,
    resource_tx: broadcast::Sender<String>,
}

impl Session {
    fn new(
        workspace: Option<&PathBuf>,
        gate: Option<Arc<AgentGate>>,
        last_activity: Arc<Mutex<Instant>>,
    ) -> Self {
        Self {
            server: SqllyMcp::new(build_host(workspace, gate.clone()), last_activity),
            gate,
            sessions: Arc::new(Mutex::new(HashSet::new())),
            in_flight: Arc::new(Mutex::new(HashMap::new())),
            resource_tx: broadcast::channel(64).0,
        }
    }

    /// Stop what is running. Open event streams end once the last copy of
    /// the session is gone.
    fn close(&self) {
        for (_, call) in self.in_flight.lock().drain() {
            call.cancel();
        }
        self.sessions.lock().clear();
        self.server.withdraw_client();
    }
}

#[derive(Clone)]
struct HttpState {
    /// The plain token and its session; `None` when only keys are served.
    open: Option<(String, Session)>,
    agents: Arc<Mutex<HashMap<Uuid, Session>>>,
    hub: HubStore,
    workspace: Option<PathBuf>,
    last_activity: Arc<Mutex<Instant>>,
}

impl HttpState {
    /// Whose request this is. Asked for every request, so a revoked key is
    /// turned away at once.
    fn session(&self, headers: &HeaderMap) -> Result<Session, String> {
        let token = bearer(headers).ok_or("unauthorized")?;
        if !token.starts_with(KEY_PREFIX) {
            return match &self.open {
                Some((expected, session))
                    if constant_time_eq(token.as_bytes(), expected.as_bytes()) =>
                {
                    keyed_enough(false)?;
                    Ok(session.clone())
                }
                _ => Err("unauthorized".into()),
            };
        }
        let key = self.hub.authenticate(token, Utc::now())?;
        let mut agents = self.agents.lock();
        if let Some(session) = agents.get(&key.id) {
            // A renewed key starts over.
            if session.gate.as_ref().is_some_and(|g| g.current().is_ok()) {
                return Ok(session.clone());
            }
            session.close();
        }
        let gate = Arc::new(AgentGate::new(self.hub.clone(), &key));
        let session = Session::new(
            self.workspace.as_ref(),
            Some(gate),
            self.last_activity.clone(),
        );
        agents.insert(key.id, session.clone());
        Ok(session)
    }

    /// Drop the sessions of keys that ended.
    fn close_ended(&self) {
        self.agents.lock().retain(|_, session| {
            let good = session.gate.as_ref().is_some_and(|g| g.current().is_ok());
            if !good {
                session.close();
            }
            good
        });
        if let Some((_, session)) = &self.open
            && keyed_enough(false).is_err()
        {
            session.close();
        }
    }

    fn all(&self) -> Vec<Session> {
        self.open
            .iter()
            .map(|(_, session)| session.clone())
            .chain(self.agents.lock().values().cloned())
            .collect()
    }
}

fn unauthorized(why: String) -> Response {
    (StatusCode::UNAUTHORIZED, Json(json!({ "error": why }))).into_response()
}

pub fn generate_bearer_token() -> String {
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

/// Whether the request carries this token.
pub fn verify_bearer_auth(headers: &HeaderMap, expected: &str) -> bool {
    bearer(headers).is_some_and(|token| constant_time_eq(token.as_bytes(), expected.as_bytes()))
}

fn bearer(headers: &HeaderMap) -> Option<&str> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    value
        .strip_prefix("Bearer ")
        .or_else(|| value.strip_prefix("bearer "))
        .map(str::trim)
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
    let state = match state.session(&headers) {
        Ok(session) => session,
        Err(why) => return unauthorized(why),
    };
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
    let state = match state.session(&headers) {
        Ok(session) => session,
        Err(why) => return unauthorized(why),
    };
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
    let state = match state.session(&headers) {
        Ok(session) => session,
        Err(why) => return unauthorized(why),
    };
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
    state: &Session,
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
    // The plain token opens everything, whatever the key would allow.
    if std::env::var_os(KEY_ENV).is_some() {
        anyhow::bail!(
            "{KEY_ENV} does not limit `mcp --http`; remove the variable and let each client send its key as the bearer token, or run `sqlly-cli agents serve`"
        );
    }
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

    let last_activity = Arc::new(Mutex::new(Instant::now()));
    let open = Session::new(workspace.as_ref(), None, last_activity.clone());
    let state = HttpState {
        open: Some((bearer_token.clone(), open)),
        agents: Arc::default(),
        hub: HubStore::default(),
        workspace,
        last_activity,
    };
    let listener = tokio::net::TcpListener::bind(socket_addr).await?;
    let local_addr = listener.local_addr()?;
    if generated {
        eprintln!(
            "SQLLY MCP HTTP server listening on http://{local_addr}/mcp (Bearer token: {bearer_token})"
        );
    } else {
        eprintln!("SQLLY MCP HTTP server listening on http://{local_addr}/mcp");
    }
    serve(
        listener,
        state,
        Some(prune_and_idle(idle_override)),
        None,
        CancellationToken::new(),
    )
    .await
}

/// Serve agent keys, and nothing else, to this computer until told to stop.
pub async fn run_agents(
    port: u16,
    workspace: Option<PathBuf>,
    stop: CancellationToken,
) -> anyhow::Result<()> {
    sqlly_engines::duckdb::serve_only_ai();
    let hub = HubStore::default();
    hub.load().map_err(anyhow::Error::msg)?;
    prune_and_idle(None);
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .map_err(|error| anyhow::anyhow!("port {port} on this computer is not free: {error}"))?;
    let url = endpoint::url(listener.local_addr()?.port());
    let state = HttpState {
        open: None,
        agents: Arc::default(),
        hub,
        workspace,
        last_activity: Arc::new(Mutex::new(Instant::now())),
    };
    eprintln!("Agent Hub is listening on {url}");
    serve(listener, state, None, Some(url), stop).await
}

/// Runs until `stop`, or until nothing was asked for `idle` seconds. `url` is
/// what to tell the app while this runs.
async fn serve(
    listener: tokio::net::TcpListener,
    state: HttpState,
    idle: Option<u64>,
    url: Option<String>,
    stop: CancellationToken,
) -> anyhow::Result<()> {
    let app = Router::new()
        .route("/health", get(handle_health))
        .route(
            "/mcp",
            post(handle_mcp_post)
                .get(handle_mcp_get)
                .delete(handle_mcp_delete),
        )
        .layer(axum::middleware::from_fn(enforce_local_only))
        .with_state(state.clone());

    let maintained = state.clone();
    let closing = state.clone();
    let stopped = stop.clone();
    let announced = url.clone();
    let maintenance = tokio::spawn(async move {
        loop {
            if let Some(url) = &announced
                && let Err(error) = endpoint::announce(maintained.hub.dir(), url, Utc::now())
            {
                tracing::warn!("could not record the endpoint: {error}");
            }
            tokio::time::sleep(Duration::from_secs(5)).await;
            let _ = sweep_expired(Utc::now());
            maintained.close_ended();
            for session in maintained.all() {
                if session.sessions.lock().is_empty() {
                    session.server.withdraw_client();
                } else {
                    session.server.announce_client();
                }
                for uri in session.server.poll_updated_resource_uris() {
                    let notif = json!({
                        "jsonrpc": "2.0",
                        "method": "notifications/resources/updated",
                        "params": { "uri": uri },
                    });
                    let _ = session.resource_tx.send(notif.to_string());
                }
            }
            if idle.is_some_and(|idle| {
                maintained.last_activity.lock().elapsed() > Duration::from_secs(idle)
            }) {
                tracing::info!("HTTP MCP idle timeout; exiting");
                stop.cancel();
            }
            if stop.is_cancelled() {
                break;
            }
        }
    });
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        stopped.cancelled().await;
        // Event streams stay open until their session is gone, and a
        // graceful end waits for them.
        for session in closing.all() {
            session.close();
        }
        closing.agents.lock().clear();
    })
    .await?;
    maintenance.abort();
    for session in state.all() {
        session.server.withdraw_client();
    }
    if url.is_some() {
        endpoint::withdraw(state.hub.dir());
    }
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
