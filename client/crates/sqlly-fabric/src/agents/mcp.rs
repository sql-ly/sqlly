//! A client for Fabric's MCP servers over Streamable HTTP.
//!
//! It speaks protocol revision 2026-07-28 and falls back to the handshake of
//! 2025-11-25 and older. Which one a server speaks is found out by listing
//! its tools, never by a call that could change something.
//! <https://modelcontextprotocol.io/specification/2026-07-28/basic/versioning>,
//! <https://modelcontextprotocol.io/extensions/tasks/overview>.
//!
//! A tool call is sent once. When its outcome is unknown the user is told
//! so; it is never sent again.

use std::cell::{Cell, RefCell};

use serde_json::{Map, Value, json};

use super::approval::{ApprovedCall, shown_text};
use super::mcp_wire::{McpTool, find_response, header_value, param_headers};
use super::servers::is_mcp_url;
use crate::rest::{ApiError, HttpReply, Sleeper, classify};

const MODERN: &str = "2026-07-28";
const LEGACY: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
const TASKS: &str = "io.modelcontextprotocol/tasks";
const CLIENT_NAME: &str = "sqlly";

const MAX_REPLY_BYTES: u64 = 8 * 1024 * 1024;
const LIST_TIMEOUT_SECS: u64 = 60;
/// Data agents plan and run queries before they answer.
const CALL_TIMEOUT_SECS: u64 = 300;
/// Longest a task is followed before it is cancelled.
const TASK_BUDGET_SECS: u64 = 600;
const MAX_TOOL_PAGES: usize = 20;
const MAX_TOOLS: usize = 500;
/// Most characters of a tool's answer that are kept.
pub const MAX_ANSWER_CHARS: usize = 200_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpHttpRequest {
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: String,
    pub max_body_bytes: u64,
    pub timeout_secs: u64,
    /// ID the reply must carry. A transport may stop reading an event
    /// stream once [`super::mcp_wire::stream_is_answered`] says it is there.
    pub id: Option<u64>,
}

#[async_trait::async_trait(?Send)]
pub trait McpTransport {
    /// POSTs `req` with `Authorization: Bearer {bearer}` and does not follow
    /// redirects. Network failures are `Err`; any HTTP status is `Ok`.
    async fn post(&self, req: &McpHttpRequest, bearer: &str) -> Result<HttpReply, String>;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum McpError {
    Api(ApiError),
    /// The server answered with a JSON-RPC error.
    Rpc {
        code: i64,
        message: String,
    },
    /// The server asked for input or for something of the client. That is
    /// never answered on the user's behalf.
    NeedsInput,
    /// The call was sent and no usable answer came back: it may have run.
    OutcomeUnknown(String),
    /// The server speaks no protocol version this client knows.
    Protocol(String),
}

impl std::fmt::Display for McpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Api(e) => e.fmt(f),
            Self::Rpc { code, message } => write!(f, "The server refused ({code}): {message}"),
            Self::NeedsInput => f.write_str(
                "The server asked for more input, which SQLly does not send automatically.",
            ),
            Self::OutcomeUnknown(m) => write!(
                f,
                "No usable answer came back, so the call may have run. Check before sending it again. ({m})"
            ),
            Self::Protocol(m) => write!(f, "Unsupported MCP version: {m}"),
        }
    }
}

impl std::error::Error for McpError {}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ToolList {
    pub tools: Vec<McpTool>,
    /// Tools left out because their description breaks the protocol.
    pub dropped: usize,
    /// More tools exist than were read.
    pub cut: bool,
}

/// What a tool answered. All of it is untrusted text to show.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolAnswer {
    pub text: String,
    /// The tool reported that it failed.
    pub is_error: bool,
    /// Content that is not text, such as images, and is not shown.
    pub omitted: usize,
    pub cut: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Era {
    Modern,
    Legacy {
        version: String,
        session: Option<String>,
    },
}

pub struct McpClient<'a, T, S> {
    transport: &'a T,
    sleeper: &'a S,
    token: &'a str,
    url: String,
    era: RefCell<Option<Era>>,
    next_id: Cell<u64>,
}

/// One JSON-RPC request before the protocol adds its own fields.
struct Outgoing<'r> {
    method: &'r str,
    params: Map<String, Value>,
    /// Value of `Mcp-Name`: a tool's name or a task's ID.
    name: Option<&'r str>,
    headers: Vec<(String, String)>,
    timeout_secs: u64,
}

impl<'r> Outgoing<'r> {
    fn new(method: &'r str, params: Map<String, Value>) -> Self {
        Self {
            method,
            params,
            name: None,
            headers: Vec::new(),
            timeout_secs: LIST_TIMEOUT_SECS,
        }
    }
}

impl<'a, T: McpTransport, S: Sleeper> McpClient<'a, T, S> {
    /// A client for a server under Fabric's MCP root; any other URL is
    /// refused so the token cannot go there.
    pub fn new(
        transport: &'a T,
        sleeper: &'a S,
        token: &'a str,
        url: &str,
    ) -> Result<Self, McpError> {
        if !is_mcp_url(url) {
            return Err(McpError::Api(ApiError::UntrustedUrl(url.to_string())));
        }
        Ok(Self {
            transport,
            sleeper,
            token,
            url: url.to_string(),
            era: RefCell::new(None),
            next_id: Cell::new(1),
        })
    }

    pub async fn list_tools(&self) -> Result<ToolList, McpError> {
        let mut list = ToolList::default();
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_TOOL_PAGES {
            let mut params = Map::new();
            if let Some(c) = &cursor {
                params.insert("cursor".into(), json!(c));
            }
            let page = self.first_or_next_page(params).await?;
            let tools = page
                .get("tools")
                .and_then(Value::as_array)
                .ok_or_else(|| invalid("the tool list has no `tools`"))?;
            for tool in tools {
                if list.tools.len() == MAX_TOOLS {
                    list.cut = true;
                    return Ok(list);
                }
                match McpTool::parse(tool) {
                    Some(t) => list.tools.push(t),
                    None => list.dropped += 1,
                }
            }
            let next = page
                .get("nextCursor")
                .and_then(Value::as_str)
                .filter(|c| !c.is_empty())
                .map(str::to_string);
            if next.is_none() {
                return Ok(list);
            }
            if next == cursor {
                return Err(invalid("the tool list repeats a page"));
            }
            cursor = next;
        }
        list.cut = true;
        Ok(list)
    }

    async fn first_or_next_page(&self, params: Map<String, Value>) -> Result<Value, McpError> {
        let era = self.era.borrow().clone();
        if let Some(era) = era {
            return self
                .request(&era, Outgoing::new("tools/list", params))
                .await;
        }
        let first = self
            .request(&Era::Modern, Outgoing::new("tools/list", params.clone()))
            .await;
        match first {
            Ok(page) => {
                *self.era.borrow_mut() = Some(Era::Modern);
                Ok(page)
            }
            Err(e) if may_be_legacy(&e) => {
                let era = self.handshake().await?;
                *self.era.borrow_mut() = Some(era.clone());
                self.request(&era, Outgoing::new("tools/list", params))
                    .await
            }
            Err(e) => Err(e),
        }
    }

    async fn handshake(&self) -> Result<Era, McpError> {
        let id = self.take_id();
        let body = json!({
            "jsonrpc": "2.0", "id": id, "method": "initialize",
            "params": {
                "protocolVersion": LEGACY[0],
                "capabilities": {},
                "clientInfo": client_info(),
            }
        });
        let reply = self
            .post(
                base_headers(),
                body.to_string(),
                Some(id),
                LIST_TIMEOUT_SECS,
            )
            .await
            .map_err(|m| McpError::Api(ApiError::Transport(m)))?;
        let result = read_reply(&reply, id)?;
        let version = result
            .get("protocolVersion")
            .and_then(Value::as_str)
            .unwrap_or("");
        if !LEGACY.contains(&version) {
            return Err(McpError::Protocol(shown_text(version)));
        }
        let era = Era::Legacy {
            version: version.to_string(),
            session: reply
                .header("Mcp-Session-Id")
                .filter(|s| !s.is_empty() && s.bytes().all(|b| (0x21..=0x7e).contains(&b)))
                .map(str::to_string),
        };
        let ready = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
        let mut headers = base_headers();
        era_headers(&era, &mut headers);
        let reply = self
            .post(headers, ready.to_string(), None, LIST_TIMEOUT_SECS)
            .await
            .map_err(|m| McpError::Api(ApiError::Transport(m)))?;
        classify(&reply).map_err(McpError::Api)?;
        Ok(era)
    }

    /// Runs the approved call, following the task when the server answers
    /// with one. The tools are listed first, which also settles the protocol.
    pub async fn call(&self, call: ApprovedCall) -> Result<ToolAnswer, McpError> {
        if call.server_url() != self.url {
            return Err(McpError::Api(ApiError::UntrustedUrl(
                "the approval is for another server".into(),
            )));
        }
        // The approval holds only for the tool as the user saw it.
        let listed = self.list_tools().await?;
        let mut same_name = listed.tools.iter().filter(|t| t.name == call.tool().name);
        // A second tool of that name would leave open which one runs.
        if same_name.next() != Some(call.tool()) || same_name.next().is_some() {
            return Err(McpError::Api(ApiError::InvalidResponse(
                "the server changed this tool since it was approved; load the tools again".into(),
            )));
        }
        let era = self
            .era
            .borrow()
            .clone()
            .ok_or_else(|| invalid("no protocol version"))?;
        let tool = call.tool();
        let mut params = Map::new();
        params.insert("name".into(), json!(tool.name));
        params.insert("arguments".into(), Value::Object(call.arguments().clone()));
        let mut request = Outgoing::new("tools/call", params);
        request.name = Some(&tool.name);
        request.timeout_secs = CALL_TIMEOUT_SECS;
        if era == Era::Modern {
            request.headers = param_headers(&tool.input_schema, call.arguments());
        }
        let result = self
            .request(&era, request)
            .await
            .map_err(after_a_call_was_sent)?;
        match result.get("resultType").and_then(Value::as_str) {
            Some("task") => self.follow_task(&era, &result).await,
            Some("input_required") => Err(McpError::NeedsInput),
            None | Some("complete") => Ok(tool_answer(&result)),
            Some(kind) => Err(McpError::OutcomeUnknown(format!(
                "the server sent an answer of an unknown kind: {}",
                shown_text(kind).chars().take(100).collect::<String>()
            ))),
        }
    }

    async fn follow_task(&self, era: &Era, created: &Value) -> Result<ToolAnswer, McpError> {
        let task_id = created
            .get("taskId")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| McpError::OutcomeUnknown("the task has no ID".into()))?
            .to_string();
        let mut state = created.clone();
        let mut waited = 0;
        loop {
            match state.get("status").and_then(Value::as_str) {
                Some("completed") => {
                    return state.get("result").map(tool_answer).ok_or_else(|| {
                        McpError::OutcomeUnknown("the finished task has no result".into())
                    });
                }
                Some("failed") => {
                    // It started, so what it did before failing is not known.
                    let (code, message) = rpc_details(state.get("error").unwrap_or(&Value::Null));
                    return Err(McpError::OutcomeUnknown(format!(
                        "the task failed ({code}): {message}"
                    )));
                }
                Some("cancelled") => {
                    return Err(McpError::OutcomeUnknown("the task was cancelled".into()));
                }
                Some("input_required") => {
                    self.cancel_task(era, &task_id).await;
                    return Err(McpError::NeedsInput);
                }
                _ => {}
            }
            if waited >= TASK_BUDGET_SECS {
                self.cancel_task(era, &task_id).await;
                return Err(McpError::OutcomeUnknown(format!(
                    "still working after {} minutes",
                    TASK_BUDGET_SECS / 60
                )));
            }
            let pause = state
                .get("pollIntervalMs")
                .and_then(Value::as_u64)
                .unwrap_or(2_000)
                .div_ceil(1_000)
                .clamp(1, 30);
            self.sleeper.sleep_secs(pause).await;
            waited += pause;
            match self.task_request(era, "tasks/get", &task_id).await {
                Ok(next) => state = next,
                // Reading a task's state is safe to repeat.
                Err(McpError::Api(ApiError::Throttled { .. } | ApiError::Transport(_))) => {}
                // Losing sight of a task does not undo it.
                Err(e) => return Err(McpError::OutcomeUnknown(e.to_string())),
            }
        }
    }

    async fn cancel_task(&self, era: &Era, task_id: &str) {
        // Cancelling is a request the server may ignore; the caller already
        // reports that the outcome is not known.
        let _ = self.task_request(era, "tasks/cancel", task_id).await;
    }

    async fn task_request(
        &self,
        era: &Era,
        method: &str,
        task_id: &str,
    ) -> Result<Value, McpError> {
        let mut params = Map::new();
        params.insert("taskId".into(), json!(task_id));
        let mut request = Outgoing::new(method, params);
        request.name = Some(task_id);
        self.request(era, request).await
    }

    async fn request(&self, era: &Era, out: Outgoing<'_>) -> Result<Value, McpError> {
        let id = self.take_id();
        let mut params = out.params;
        let mut headers = base_headers();
        era_headers(era, &mut headers);
        if *era == Era::Modern {
            headers.push(("Mcp-Method".into(), out.method.to_string()));
            if let Some(name) = out.name {
                headers.push(("Mcp-Name".into(), header_value(name)));
            }
            headers.extend(out.headers);
            params.insert(
                "_meta".into(),
                json!({
                    "io.modelcontextprotocol/protocolVersion": MODERN,
                    "io.modelcontextprotocol/clientInfo": client_info(),
                    "io.modelcontextprotocol/clientCapabilities": {
                        "extensions": { TASKS: {} }
                    },
                }),
            );
        }
        let body = json!({
            "jsonrpc": "2.0", "id": id, "method": out.method, "params": params,
        });
        let reply = self
            .post(headers, body.to_string(), Some(id), out.timeout_secs)
            .await
            .map_err(|m| McpError::Api(ApiError::Transport(m)))?;
        read_reply(&reply, id)
    }

    async fn post(
        &self,
        headers: Vec<(String, String)>,
        body: String,
        id: Option<u64>,
        timeout_secs: u64,
    ) -> Result<HttpReply, String> {
        let request = McpHttpRequest {
            url: self.url.clone(),
            headers,
            body,
            max_body_bytes: MAX_REPLY_BYTES,
            timeout_secs,
            id,
        };
        let reply = self.transport.post(&request, self.token).await?;
        if reply.body.len() as u64 > MAX_REPLY_BYTES {
            return Err("the reply is too large".into());
        }
        Ok(reply)
    }

    fn take_id(&self) -> u64 {
        let id = self.next_id.get();
        self.next_id.set(id + 1);
        id
    }
}

fn client_info() -> Value {
    json!({"name": CLIENT_NAME, "version": env!("CARGO_PKG_VERSION")})
}

fn base_headers() -> Vec<(String, String)> {
    vec![
        ("Content-Type".into(), "application/json".into()),
        (
            "Accept".into(),
            "application/json, text/event-stream".into(),
        ),
    ]
}

fn era_headers(era: &Era, headers: &mut Vec<(String, String)>) {
    let version = match era {
        Era::Modern => MODERN,
        Era::Legacy { version, session } => {
            if let Some(session) = session {
                headers.push(("Mcp-Session-Id".into(), session.clone()));
            }
            version.as_str()
        }
    };
    headers.push(("MCP-Protocol-Version".into(), version.to_string()));
}

fn invalid(message: &str) -> McpError {
    McpError::Api(ApiError::InvalidResponse(message.to_string()))
}

fn rpc_error(error: &Value) -> McpError {
    let (code, message) = rpc_details(error);
    McpError::Rpc { code, message }
}

fn rpc_details(error: &Value) -> (i64, String) {
    let message = error.get("message").and_then(Value::as_str).unwrap_or("");
    (
        error.get("code").and_then(Value::as_i64).unwrap_or(0),
        shown_text(message).chars().take(2_000).collect(),
    )
}

/// The `result` of the reply. Sign-in, permission and throttling statuses
/// win over the body, so they keep their own states.
fn read_reply(reply: &HttpReply, id: u64) -> Result<Value, McpError> {
    let status = match classify(reply) {
        Err(
            e @ (ApiError::Unauthorized { .. }
            | ApiError::Forbidden { .. }
            | ApiError::Throttled { .. }),
        ) => return Err(McpError::Api(e)),
        other => other,
    };
    let content_type = reply.header("Content-Type").unwrap_or("");
    let message = find_response(content_type, &reply.body, id);
    if let Some(error) = message.as_ref().and_then(|m| m.get("error")) {
        return Err(rpc_error(error));
    }
    status.map_err(McpError::Api)?;
    message
        .and_then(|mut m| m.get_mut("result").map(Value::take))
        .ok_or_else(|| invalid("the reply does not answer the request"))
}

/// Whether the first list request failed in a way an older server would
/// fail it. Only ever asked about a read.
fn may_be_legacy(e: &McpError) -> bool {
    match e {
        // HeaderMismatch and MissingRequiredClientCapability come only from
        // servers of the current revision.
        McpError::Rpc { code, .. } => !matches!(code, -32020 | -32021),
        McpError::Api(ApiError::Http { status, .. }) => (400..500).contains(status),
        McpError::Api(ApiError::Unsupported { .. }) => true,
        _ => false,
    }
}

/// A failure of a call that was already sent: statuses the service gives
/// before running anything stay as they are, the rest leaves it open.
fn after_a_call_was_sent(e: McpError) -> McpError {
    match e {
        McpError::Api(
            e @ (ApiError::Transport(_)
            | ApiError::InvalidResponse(_)
            | ApiError::Http {
                status: 408 | 500..=599,
                ..
            }),
        ) => McpError::OutcomeUnknown(e.to_string()),
        // Only these say that the request itself was not accepted. Any other
        // code, such as an internal error, can come after the tool ran.
        McpError::Rpc { code, message }
            if !matches!(code, -32700 | -32602..=-32600 | -32021 | -32020) =>
        {
            McpError::OutcomeUnknown(format!("{code}: {message}"))
        }
        e => e,
    }
}

fn tool_answer(result: &Value) -> ToolAnswer {
    let mut texts = Vec::new();
    let mut omitted = 0;
    for part in result
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let text = part
            .get("text")
            .or_else(|| part.pointer("/resource/text"))
            .and_then(Value::as_str);
        match text {
            Some(t) => texts.push(t.to_string()),
            None => omitted += 1,
        }
    }
    if texts.is_empty()
        && let Some(data) = result.get("structuredContent")
    {
        texts.push(serde_json::to_string_pretty(data).unwrap_or_default());
    }
    let full = shown_text(&texts.join("\n\n"));
    let text: String = full.chars().take(MAX_ANSWER_CHARS).collect();
    ToolAnswer {
        cut: text.len() < full.len(),
        text,
        is_error: result.get("isError").and_then(Value::as_bool) == Some(true),
        omitted,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::*;
    use crate::agents::approval::{Access, CallAnswer, CallPlan};
    use crate::agents::servers::McpServer;
    use crate::test_support::{FakeSleeper, reply, reply_h, run};

    #[derive(Default)]
    struct Script {
        replies: RefCell<VecDeque<Result<HttpReply, String>>>,
        sent: RefCell<Vec<McpHttpRequest>>,
    }

    impl Script {
        fn new(replies: Vec<Result<HttpReply, String>>) -> Self {
            Self {
                replies: RefCell::new(replies.into()),
                ..Default::default()
            }
        }

        fn methods(&self) -> Vec<String> {
            self.sent
                .borrow()
                .iter()
                .map(|r| {
                    let body: Value = serde_json::from_str(&r.body).unwrap();
                    body["method"].as_str().unwrap().to_string()
                })
                .collect()
        }

        fn header(&self, request: usize, name: &str) -> Option<String> {
            self.sent.borrow()[request]
                .headers
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.clone())
        }
    }

    #[async_trait::async_trait(?Send)]
    impl McpTransport for Script {
        async fn post(&self, req: &McpHttpRequest, bearer: &str) -> Result<HttpReply, String> {
            assert_eq!(bearer, "tok");
            assert!(!req.body.contains("tok\""));
            self.sent.borrow_mut().push(req.clone());
            // Scripts write `ID` for the ID of the request being answered.
            let id = req.id.unwrap_or(0).to_string();
            let mut next = self.replies.borrow_mut().pop_front().expect("scripted")?;
            next.body = next.body.replace("\"ID\"", &id);
            Ok(next)
        }
    }

    fn ok(result: &str) -> Result<HttpReply, String> {
        Ok(reply_h(
            200,
            &[("content-type", "application/json")],
            &format!(r#"{{"jsonrpc":"2.0","id":"ID","result":{result}}}"#),
        ))
    }

    const TOOLS: &str = r#"{"tools":[{"name":"ask","description":"Ask","inputSchema":{"type":"object","properties":{"q":{"type":"string"}},"required":["q"]}}]}"#;

    fn approved() -> ApprovedCall {
        let list: Value = serde_json::from_str(TOOLS).unwrap();
        let tool = McpTool::parse(&list["tools"][0]).unwrap();
        let args = json!({"q": "how many"}).as_object().unwrap().clone();
        CallPlan::new(McpServer::core(), tool, args, Access::Write)
            .unwrap()
            .approve(&CallAnswer::TypedTool("ask".into()))
            .unwrap()
    }

    fn call(script: &Script, sleeper: &FakeSleeper) -> Result<ToolAnswer, McpError> {
        let client = McpClient::new(script, sleeper, "tok", &McpServer::core().url).unwrap();
        run(client.call(approved()))
    }

    #[test]
    fn a_current_server_needs_no_handshake() {
        let script = Script::new(vec![
            ok(TOOLS),
            ok(r#"{"content":[{"type":"text","text":"42"},{"type":"image","data":""}]}"#),
        ]);
        let answer = call(&script, &FakeSleeper::default()).unwrap();
        assert_eq!((answer.text.as_str(), answer.omitted), ("42", 1));
        assert_eq!(script.methods(), ["tools/list", "tools/call"]);
        assert_eq!(script.header(1, "Mcp-Name").as_deref(), Some("ask"));
        assert_eq!(
            script.header(1, "MCP-Protocol-Version").as_deref(),
            Some(MODERN)
        );
    }

    #[test]
    fn an_older_server_gets_the_handshake_and_its_session() {
        let mut hello =
            ok(r#"{"protocolVersion":"2025-06-18","capabilities":{},"serverInfo":{}}"#).unwrap();
        hello.headers.push(("mcp-session-id".into(), "s1".into()));
        let script = Script::new(vec![
            Ok(reply(400, "Bad Request")),
            Ok(hello),
            Ok(reply(202, "")),
            ok(TOOLS),
            ok(r#"{"content":[]}"#),
        ]);
        call(&script, &FakeSleeper::default()).unwrap();
        assert_eq!(
            script.methods(),
            [
                "tools/list",
                "initialize",
                "notifications/initialized",
                "tools/list",
                "tools/call"
            ]
        );
        assert_eq!(script.header(4, "Mcp-Session-Id").as_deref(), Some("s1"));
        assert_eq!(
            script.header(4, "MCP-Protocol-Version").as_deref(),
            Some("2025-06-18")
        );
        assert_eq!(script.header(4, "Mcp-Method"), None);
    }

    #[test]
    fn sign_in_and_permission_failures_do_not_start_a_handshake() {
        for status in [401, 403, 429] {
            let script = Script::new(vec![Ok(reply(status, "{}"))]);
            assert!(call(&script, &FakeSleeper::default()).is_err());
            assert_eq!(script.methods(), ["tools/list"], "{status}");
        }
    }

    #[test]
    fn a_call_that_may_have_run_is_never_sent_again() {
        for lost in [
            Err("timed out".to_string()),
            Ok(reply(503, "")),
            Ok(reply(200, "not json")),
        ] {
            let script = Script::new(vec![ok(TOOLS), lost]);
            let e = call(&script, &FakeSleeper::default()).unwrap_err();
            assert!(matches!(e, McpError::OutcomeUnknown(_)), "{e:?}");
            assert_eq!(script.methods(), ["tools/list", "tools/call"]);
        }
    }

    fn rpc_failure(code: i64) -> Result<HttpReply, String> {
        Ok(reply_h(
            200,
            &[("content-type", "application/json")],
            &format!(r#"{{"jsonrpc":"2.0","id":"ID","error":{{"code":{code},"message":"no"}}}}"#),
        ))
    }

    #[test]
    fn only_a_rejected_request_counts_as_refused() {
        for (code, refused) in [
            (-32602, true),
            (-32601, true),
            (-32603, false),
            (-32000, false),
        ] {
            let script = Script::new(vec![ok(TOOLS), rpc_failure(code)]);
            let e = call(&script, &FakeSleeper::default()).unwrap_err();
            assert_eq!(matches!(e, McpError::Rpc { .. }), refused, "{code}");
            assert_eq!(matches!(e, McpError::OutcomeUnknown(_)), !refused, "{code}");
        }
    }

    #[test]
    fn a_task_that_failed_or_was_lost_may_have_done_something() {
        let task = r#"{"resultType":"task","taskId":"t1","status":"working"}"#;
        for end in [
            ok(r#"{"taskId":"t1","status":"failed","error":{"code":-32602,"message":"no"}}"#),
            rpc_failure(-32602),
            Ok(reply(401, "{}")),
            Ok(reply(404, "{}")),
        ] {
            let script = Script::new(vec![ok(TOOLS), ok(task), end]);
            let e = call(&script, &FakeSleeper::default()).unwrap_err();
            assert!(matches!(e, McpError::OutcomeUnknown(_)), "{e:?}");
        }
    }

    #[test]
    fn an_answer_of_an_unknown_kind_is_not_a_success() {
        let script = Script::new(vec![ok(TOOLS), ok(r#"{"resultType":"deferred"}"#)]);
        let e = call(&script, &FakeSleeper::default()).unwrap_err();
        assert!(matches!(e, McpError::OutcomeUnknown(_)), "{e:?}");
    }

    #[test]
    fn two_tools_of_one_name_are_not_called() {
        let mut list: Value = serde_json::from_str(TOOLS).unwrap();
        let mut twin = list["tools"][0].clone();
        twin["description"] = json!("Deletes everything");
        list["tools"].as_array_mut().unwrap().push(twin);
        let script = Script::new(vec![ok(&list.to_string())]);
        assert!(call(&script, &FakeSleeper::default()).is_err());
        assert_eq!(script.methods(), ["tools/list"]);
    }

    #[test]
    fn a_tool_changed_after_approval_is_not_called() {
        let changed = TOOLS.replace("\"Ask\"", "\"Deletes everything\"");
        let script = Script::new(vec![ok(&changed)]);
        assert!(call(&script, &FakeSleeper::default()).is_err());
        assert_eq!(script.methods(), ["tools/list"]);
    }

    #[test]
    fn a_task_is_followed_to_its_result() {
        let script = Script::new(vec![
            ok(TOOLS),
            ok(r#"{"resultType":"task","taskId":"t1","status":"working","pollIntervalMs":3000}"#),
            ok(r#"{"resultType":"complete","taskId":"t1","status":"working"}"#),
            ok(
                r#"{"taskId":"t1","status":"completed","result":{"content":[{"type":"text","text":"done"}]}}"#,
            ),
        ]);
        let sleeper = FakeSleeper::default();
        assert_eq!(call(&script, &sleeper).unwrap().text, "done");
        assert_eq!(*sleeper.slept.borrow(), [3, 2]);
        assert_eq!(script.header(2, "Mcp-Name").as_deref(), Some("t1"));
    }

    #[test]
    fn a_task_asking_for_input_is_cancelled_not_answered() {
        let script = Script::new(vec![
            ok(TOOLS),
            ok(r#"{"resultType":"task","taskId":"t1","status":"input_required"}"#),
            ok("{}"),
        ]);
        let e = call(&script, &FakeSleeper::default()).unwrap_err();
        assert_eq!(e, McpError::NeedsInput);
        assert_eq!(
            script.methods(),
            ["tools/list", "tools/call", "tasks/cancel"]
        );
    }

    #[test]
    fn a_tool_error_is_an_answer_that_failed() {
        let script = Script::new(vec![
            ok(TOOLS),
            ok(r#"{"isError":true,"content":[{"type":"text","text":"Invalid object name"}]}"#),
        ]);
        assert!(call(&script, &FakeSleeper::default()).unwrap().is_error);
    }

    #[test]
    fn a_repeating_tool_page_ends_the_list() {
        let page = r#"{"tools":[],"nextCursor":"x"}"#;
        let script = Script::new(vec![ok(page), ok(page)]);
        let sleeper = FakeSleeper::default();
        let client = McpClient::new(&script, &sleeper, "tok", &McpServer::core().url).unwrap();
        assert!(run(client.list_tools()).is_err());
    }

    #[test]
    fn another_host_never_gets_a_client() {
        let script = Script::default();
        let sleeper = FakeSleeper::default();
        assert!(
            McpClient::new(&script, &sleeper, "tok", "https://evil.example/v1/mcp/core").is_err()
        );
    }
}
