//! Fabric MCP servers over the account's token: the same renewal and
//! masking as every other live request, with its own HTTP client because a
//! data agent may be silent for minutes before it answers.

use std::sync::OnceLock;
use std::time::Duration;

use chrono::Utc;
use sqlly_fabric::agents::approval::ApprovedCall;
use sqlly_fabric::agents::mcp::{
    McpClient, McpError, McpHttpRequest, McpTransport, ToolAnswer, ToolList,
};
use sqlly_fabric::agents::mcp_wire::stream_is_answered;
use sqlly_fabric::rest::{ApiError, HttpReply};

use super::{CONNECT_TIMEOUT, LiveSession, LiveTransport, masked, reply_headers};

pub struct McpHttp {
    client: reqwest::Client,
}

fn shared() -> Result<&'static McpHttp, String> {
    static SHARED: OnceLock<Result<McpHttp, String>> = OnceLock::new();
    SHARED
        .get_or_init(|| {
            let _ = rustls::crypto::ring::default_provider().install_default();
            let client = reqwest::Client::builder()
                .connect_timeout(CONNECT_TIMEOUT)
                // Never follow a redirect with the token attached.
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .map_err(|e| e.to_string())?;
            Ok(McpHttp { client })
        })
        .as_ref()
        .map_err(Clone::clone)
}

#[async_trait::async_trait(?Send)]
impl McpTransport for McpHttp {
    async fn post(&self, req: &McpHttpRequest, bearer: &str) -> Result<HttpReply, String> {
        let mut builder = self
            .client
            .post(&req.url)
            .timeout(Duration::from_secs(req.timeout_secs))
            .bearer_auth(bearer)
            .body(req.body.clone());
        for (name, value) in &req.headers {
            builder = builder.header(name, value);
        }
        let mut response = builder
            .send()
            .await
            .map_err(|e| e.without_url().to_string())?;
        let status = response.status().as_u16();
        let headers = reply_headers(&response);
        let is_stream = headers.iter().any(|(name, value)| {
            name.eq_ignore_ascii_case("content-type")
                && value.to_ascii_lowercase().contains("text/event-stream")
        });
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|e| e.without_url().to_string())?
        {
            body.extend_from_slice(&chunk);
            if body.len() as u64 > req.max_body_bytes {
                return Err(format!(
                    "the reply is over the {} byte limit",
                    req.max_body_bytes
                ));
            }
            // The server may keep the stream open after the answer.
            if is_stream
                && body.ends_with(b"\n")
                && req
                    .id
                    .is_some_and(|id| stream_is_answered(&String::from_utf8_lossy(&body), id))
            {
                break;
            }
        }
        Ok(HttpReply {
            status,
            headers,
            body: String::from_utf8_lossy(&body).into_owned(),
        })
    }
}

#[async_trait::async_trait(?Send)]
impl<T: McpTransport> McpTransport for LiveTransport<T> {
    /// A 401 is refused before anything runs, so sending once more with a
    /// new token cannot run a tool twice.
    async fn post(&self, req: &McpHttpRequest, _bearer: &str) -> Result<HttpReply, String> {
        let token = self.tokens.for_request(Utc::now()).await;
        let reply = self
            .inner
            .post(req, &token)
            .await
            .map_err(|e| masked(e, &token))?;
        if reply.status != 401 {
            return Ok(reply);
        }
        match self.tokens.renew(&token, true).await {
            Some(newer) => self
                .inner
                .post(req, &newer)
                .await
                .map_err(|e| masked(e, &newer)),
            None => Ok(reply),
        }
    }
}

impl LiveSession {
    fn mcp_transport(&self) -> Result<LiveTransport<McpHttp>, McpError> {
        Ok(LiveTransport {
            inner: shared().map_err(|e| McpError::Api(ApiError::Transport(e)))?,
            tokens: self.transport.tokens.clone(),
        })
    }

    /// The tools of the MCP server at `url`. Nothing but the request itself
    /// is sent.
    pub async fn mcp_tools(&self, url: &str) -> Result<ToolList, McpError> {
        let transport = self.mcp_transport()?;
        McpClient::new(&transport, &self.sleeper, &self.token, url)?
            .list_tools()
            .await
    }

    /// Sends a call the user approved, once.
    pub async fn mcp_call(&self, call: ApprovedCall) -> Result<ToolAnswer, McpError> {
        let transport = self.mcp_transport()?;
        let url = call.server_url().to_string();
        McpClient::new(&transport, &self.sleeper, &self.token, &url)?
            .call(call)
            .await
    }
}
