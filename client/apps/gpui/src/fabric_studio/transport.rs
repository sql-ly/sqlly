//! Native transport and timer for the Fabric REST client. The bearer token
//! is attached per request and never logged.
//!
//! A sweep over many workspaces or tables can outlast the access token it
//! started with, so requests go through [`LiveTransport`]: it sends each
//! one with the token held at that moment, asks for a new one shortly
//! before the held one expires, and after an HTTP 401 asks once for a
//! newly minted one and sends the request again.

mod mcp;

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use chrono::{DateTime, Utc};
use tokio::sync::{mpsc, oneshot};

use sqlly_fabric::rest::{FabricClient, FabricTransport, HttpReply, HttpRequest, Method, Sleeper};

/// Longest wait for a connection to open.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// Longest silence between two reads of a reply before it is given up. A
/// large OneLake file may take minutes in all; it must not stall for this
/// long.
const READ_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
/// Longest a Fabric REST call may take in all. Its replies are JSON pages,
/// not files.
const REST_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Clone)]
pub struct ReqwestFabricTransport {
    client: reqwest::Client,
}

impl ReqwestFabricTransport {
    pub fn new() -> Result<Self, String> {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let client = reqwest::Client::builder()
            // Fabric marks its empty 202 answers as gzip; unpacking nothing
            // fails, and an accepted change would read as a lost answer.
            .no_gzip()
            .connect_timeout(CONNECT_TIMEOUT)
            .read_timeout(READ_IDLE_TIMEOUT)
            // Never follow a redirect with the token attached; the client
            // validates any service-returned URL before calling it.
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Self { client })
    }
}

/// The one transport (and connection pool) every Fabric Studio request
/// goes through.
pub fn shared() -> Result<&'static ReqwestFabricTransport, String> {
    static SHARED: OnceLock<Result<ReqwestFabricTransport, String>> = OnceLock::new();
    SHARED
        .get_or_init(ReqwestFabricTransport::new)
        .as_ref()
        .map_err(Clone::clone)
}

/// How long before a token expires a request stops using it and asks for
/// the next one. The same margin the token minter keeps, so the answer is
/// a new token rather than the held one again.
const RENEW_BEFORE_EXPIRY: chrono::Duration = chrono::Duration::minutes(5);

/// An access token and when it stops working.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveToken {
    pub token: String,
    pub expires_at: DateTime<Utc>,
}

/// A request for the account's current token, answered where tokens are
/// minted (the UI thread). `None` when none can be had without signing in.
pub struct TokenRequest {
    /// The held token was refused: mint a new one rather than hand the
    /// held one back.
    pub mint: bool,
    pub reply: oneshot::Sender<Option<LiveToken>>,
}

/// The token a running piece of live work sends, replaced as it ages.
pub struct LiveTokens {
    held: parking_lot::Mutex<LiveToken>,
    /// One renewal at a time: requests running side by side that all find
    /// the token old ask once between them.
    renewing: tokio::sync::Mutex<()>,
    ask: mpsc::UnboundedSender<TokenRequest>,
}

impl LiveTokens {
    /// The tokens, starting with `first`, and where their requests for a
    /// newer one arrive.
    pub fn new(first: LiveToken) -> (Arc<Self>, mpsc::UnboundedReceiver<TokenRequest>) {
        let (ask, asked) = mpsc::unbounded_channel();
        let tokens = Self {
            held: parking_lot::Mutex::new(first),
            renewing: tokio::sync::Mutex::new(()),
            ask,
        };
        (Arc::new(tokens), asked)
    }

    fn held(&self) -> LiveToken {
        self.held.lock().clone()
    }

    /// The token for a request sent at `now`: the held one, or a newer one
    /// when the held one is about to expire. The held one is still tried
    /// when no newer one can be had.
    async fn for_request(&self, now: DateTime<Utc>) -> String {
        let held = self.held();
        if held.expires_at > now + RENEW_BEFORE_EXPIRY {
            return held.token;
        }
        self.renew(&held.token, false).await.unwrap_or(held.token)
    }

    /// A token other than `used`, which is too old or was refused. `None`
    /// when there is none.
    async fn renew(&self, used: &str, mint: bool) -> Option<String> {
        let _one_at_a_time = self.renewing.lock().await;
        let held = self.held();
        if held.token != used {
            // Another request renewed it while this one waited.
            return Some(held.token);
        }
        let (reply, answer) = oneshot::channel();
        self.ask.send(TokenRequest { mint, reply }).ok()?;
        let newer = answer.await.ok()??;
        *self.held.lock() = newer.clone();
        (newer.token != used).then_some(newer.token)
    }
}

/// Sends every request with the token [`LiveTokens`] holds at that moment
/// (the `bearer` the client passes is the one the work started with), and
/// once more with a newly minted token after an HTTP 401.
pub struct LiveTransport<T: 'static> {
    inner: &'static T,
    tokens: Arc<LiveTokens>,
}

/// A transport could echo the header back; never surface the token.
fn masked(error: String, token: &str) -> String {
    if token.is_empty() {
        error
    } else {
        error.replace(token, "***")
    }
}

#[async_trait::async_trait(?Send)]
impl<T: FabricTransport> FabricTransport for LiveTransport<T> {
    async fn send(&self, req: &HttpRequest, _bearer: &str) -> Result<HttpReply, String> {
        let token = self.tokens.for_request(Utc::now()).await;
        let reply = self
            .inner
            .send(req, &token)
            .await
            .map_err(|e| masked(e, &token))?;
        if reply.status != 401 {
            return Ok(reply);
        }
        match self.tokens.renew(&token, true).await {
            Some(newer) => self
                .inner
                .send(req, &newer)
                .await
                .map_err(|e| masked(e, &newer)),
            None => Ok(reply),
        }
    }
}

#[async_trait::async_trait(?Send)]
impl<T: sqlly_fabric::onelake::OneLakeTransport> sqlly_fabric::onelake::OneLakeTransport
    for LiveTransport<T>
{
    async fn get(
        &self,
        url: &str,
        bearer: &str,
        range: Option<(u64, u64)>,
    ) -> Result<sqlly_fabric::onelake::BinaryReply, String> {
        self.get_capped(url, bearer, range, u64::MAX).await
    }

    async fn get_capped(
        &self,
        url: &str,
        _bearer: &str,
        range: Option<(u64, u64)>,
        max_bytes: u64,
    ) -> Result<sqlly_fabric::onelake::BinaryReply, String> {
        let token = self.tokens.for_request(Utc::now()).await;
        let reply = self
            .inner
            .get_capped(url, &token, range, max_bytes)
            .await
            .map_err(|e| masked(e, &token))?;
        if reply.status != 401 {
            return Ok(reply);
        }
        match self.tokens.renew(&token, true).await {
            Some(newer) => self
                .inner
                .get_capped(url, &newer, range, max_bytes)
                .await
                .map_err(|e| masked(e, &newer)),
            None => Ok(reply),
        }
    }
}

/// What a live request runs with, off the UI thread: the account's token,
/// kept current, and the shared transport. Build the Fabric client with
/// [`Self::client`].
pub struct LiveSession {
    /// The token the work started with. Requests send the current one.
    token: String,
    transport: LiveTransport<ReqwestFabricTransport>,
    pub sleeper: TokioSleeper,
}

impl LiveSession {
    /// A session starting with `first`, and where its requests for a newer
    /// token arrive: answer them for as long as the work runs.
    pub fn new(
        first: LiveToken,
        transport: &'static ReqwestFabricTransport,
    ) -> (Self, mpsc::UnboundedReceiver<TokenRequest>) {
        let token = first.token.clone();
        let (tokens, asked) = LiveTokens::new(first);
        let session = Self {
            token,
            transport: LiveTransport {
                inner: transport,
                tokens,
            },
            sleeper: TokioSleeper,
        };
        (session, asked)
    }

    pub fn client(&self) -> FabricClient<'_, LiveTransport<ReqwestFabricTransport>, TokioSleeper> {
        FabricClient::new(&self.transport, &self.sleeper, &self.token)
    }

    /// The client for a session started with `plane`'s scope
    /// ([`FabricStudioView::with_token_for_scope`](super::FabricStudioView)).
    pub fn client_for(
        &self,
        plane: sqlly_fabric::plane::Plane,
    ) -> FabricClient<'_, LiveTransport<ReqwestFabricTransport>, TokioSleeper> {
        FabricClient::for_plane(plane, &self.transport, &self.sleeper, &self.token)
    }

    pub fn onelake(
        &self,
        lakehouse: sqlly_fabric::ResourceKey,
    ) -> sqlly_fabric::onelake::OneLakeClient<'_, LiveTransport<ReqwestFabricTransport>> {
        sqlly_fabric::onelake::OneLakeClient::new(&self.transport, &self.token, lakehouse)
    }
}

/// A reply body read chunk by chunk up to `max` bytes. `Ok((body, true))`
/// when more than `max` bytes came: the body is cut at `max` and the rest
/// is not read.
async fn read_capped(
    mut next: impl AsyncFnMut() -> Result<Option<Vec<u8>>, String>,
    max: u64,
) -> Result<(Vec<u8>, bool), String> {
    let max = usize::try_from(max).unwrap_or(usize::MAX);
    let mut body = Vec::new();
    while let Some(chunk) = next().await? {
        let room = max - body.len();
        if chunk.len() > room {
            body.extend_from_slice(&chunk[..room]);
            return Ok((body, true));
        }
        body.extend_from_slice(&chunk);
    }
    Ok((body, false))
}

async fn response_body(
    response: &mut reqwest::Response,
    max: u64,
) -> Result<(Vec<u8>, bool), String> {
    read_capped(
        async || {
            response
                .chunk()
                .await
                .map(|c| c.map(|b| b.to_vec()))
                .map_err(|e| e.without_url().to_string())
        },
        max,
    )
    .await
}

fn reply_headers(response: &reqwest::Response) -> Vec<(String, String)> {
    response
        .headers()
        .iter()
        .filter_map(|(k, v)| Some((k.as_str().to_string(), v.to_str().ok()?.to_string())))
        .collect()
}

#[async_trait::async_trait(?Send)]
impl FabricTransport for ReqwestFabricTransport {
    async fn send(&self, req: &HttpRequest, bearer: &str) -> Result<HttpReply, String> {
        let builder = match req.method {
            Method::Get => self.client.get(&req.url),
            Method::Post | Method::Put | Method::Patch | Method::Delete => self
                .client
                .request(
                    match req.method {
                        Method::Put => reqwest::Method::PUT,
                        Method::Patch => reqwest::Method::PATCH,
                        Method::Delete => reqwest::Method::DELETE,
                        _ => reqwest::Method::POST,
                    },
                    &req.url,
                )
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(post_body(req.body.as_deref())),
        };
        let mut response = builder
            .timeout(REST_TIMEOUT)
            .bearer_auth(bearer)
            .header(reqwest::header::ACCEPT, "application/json")
            .send()
            .await
            .map_err(|e| e.without_url().to_string())?;
        let status = response.status().as_u16();
        let headers = reply_headers(&response);
        // Stop reading once the reply is longer than the client accepts,
        // rather than hold all of it in memory first.
        let (body, over) = response_body(&mut response, req.max_body_bytes).await?;
        if over {
            return Err(format!(
                "the reply is over the {} byte limit",
                req.max_body_bytes
            ));
        }
        Ok(HttpReply {
            status,
            headers,
            body: String::from_utf8_lossy(&body).into_owned(),
        })
    }
}

/// OneLake reads (ADLS Gen2 List Paths and Read). Bodies stay bytes:
/// checkpoints are Parquet. Redirects are not followed, as above. No
/// whole-request timeout: a large file is fine as long as it keeps coming
/// (see [`READ_IDLE_TIMEOUT`]).
#[async_trait::async_trait(?Send)]
impl sqlly_fabric::onelake::OneLakeTransport for ReqwestFabricTransport {
    async fn get(
        &self,
        url: &str,
        bearer: &str,
        range: Option<(u64, u64)>,
    ) -> Result<sqlly_fabric::onelake::BinaryReply, String> {
        self.get_capped(url, bearer, range, u64::MAX).await
    }

    /// Stops reading at `max_bytes`: a server that ignores `Range` never
    /// fills memory with the whole file.
    async fn get_capped(
        &self,
        url: &str,
        bearer: &str,
        range: Option<(u64, u64)>,
        max_bytes: u64,
    ) -> Result<sqlly_fabric::onelake::BinaryReply, String> {
        let mut builder = self
            .client
            .get(url)
            .bearer_auth(bearer)
            .header("x-ms-version", sqlly_fabric::onelake::DFS_API_VERSION);
        if let Some((start, end)) = range {
            builder = builder.header(reqwest::header::RANGE, format!("bytes={start}-{end}"));
        }
        let mut response = builder
            .send()
            .await
            .map_err(|e| e.without_url().to_string())?;
        let status = response.status().as_u16();
        let headers = reply_headers(&response);
        let (body, _cut) = response_body(&mut response, max_bytes).await?;
        Ok(sqlly_fabric::onelake::BinaryReply {
            status,
            headers,
            body,
        })
    }
}

/// The body of a POST. Fabric answers HTTP 411 (Length Required) to a POST
/// with an empty body, which is what getDefinition sends, so a bodyless POST
/// carries an empty JSON object instead.
fn post_body(body: Option<&str>) -> String {
    match body {
        Some(b) if !b.is_empty() => b.to_string(),
        _ => "{}".to_string(),
    }
}

/// Waits on the tokio runtime the live work runs on.
#[derive(Clone, Copy, Default)]
pub struct TokioSleeper;

#[async_trait::async_trait(?Send)]
impl Sleeper for TokioSleeper {
    async fn sleep_secs(&self, secs: u64) {
        tokio::time::sleep(Duration::from_secs(secs)).await;
    }
}

/// Runs the CPU-bound steps of a Delta log read (Parquet checkpoint
/// decode, large commit parses) on tokio's blocking pool, so the thread
/// awaiting the read keeps serving its other requests.
#[derive(Clone, Copy, Default)]
pub struct BlockingOffload;

impl sqlly_fabric::delta_log::Offload for BlockingOffload {
    async fn run<R: Send + 'static>(&self, work: impl FnOnce() -> R + Send + 'static) -> R {
        match tokio::task::spawn_blocking(work).await {
            Ok(out) => out,
            Err(e) => std::panic::resume_unwind(e.into_panic()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Answers one request like Fabric answers an accepted change: 202, no
    /// body, marked as gzip when the client asked for it. Returns the request.
    fn accepting_server() -> (String, std::thread::JoinHandle<String>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/jobs", listener.local_addr().unwrap());
        let served = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut seen = Vec::new();
            let mut buffer = [0; 1024];
            while !seen.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = stream.read(&mut buffer).unwrap();
                assert_ne!(n, 0, "the request ended early");
                seen.extend_from_slice(&buffer[..n]);
            }
            let request = String::from_utf8_lossy(&seen).to_ascii_lowercase();
            let packed = if request.contains("accept-encoding: gzip") {
                "Content-Encoding: gzip\r\n"
            } else {
                ""
            };
            write!(stream, "HTTP/1.1 202 Accepted\r\nLocation: https://x/instances/r1\r\n{packed}Connection: close\r\n\r\n").unwrap();
            request
        });
        (url, served)
    }

    #[test]
    fn an_accepted_change_with_an_empty_body_is_not_a_lost_answer() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let (url, served) = accepting_server();
        let request = HttpRequest {
            method: Method::Post,
            url,
            body: None,
            max_body_bytes: 1024,
        };
        let reply = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(ReqwestFabricTransport::new().unwrap().send(&request, "tok"))
            .unwrap();
        assert_eq!((reply.status, reply.body.as_str()), (202, ""));
        assert_eq!(reply.header("location"), Some("https://x/instances/r1"));
        assert!(served.join().unwrap().contains("content-length: "));
    }

    fn block_on<T>(future: impl Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("a current-thread runtime")
            .block_on(future)
    }

    fn chunks(parts: &[&[u8]]) -> impl AsyncFnMut() -> Result<Option<Vec<u8>>, String> {
        let mut left: std::collections::VecDeque<Vec<u8>> =
            parts.iter().map(|p| p.to_vec()).collect();
        async move || Ok(left.pop_front())
    }

    /// Answers 401 to the tokens in `refused` and 200 to any other, and
    /// keeps the token of every request.
    #[derive(Default)]
    struct Fake {
        refused: Vec<&'static str>,
        sent: parking_lot::Mutex<Vec<String>>,
    }

    #[async_trait::async_trait(?Send)]
    impl FabricTransport for Fake {
        async fn send(&self, _req: &HttpRequest, bearer: &str) -> Result<HttpReply, String> {
            self.sent.lock().push(bearer.to_string());
            let status = if self.refused.contains(&bearer) {
                401
            } else {
                200
            };
            Ok(HttpReply {
                status,
                headers: Vec::new(),
                body: format!("echo {bearer}"),
            })
        }
    }

    fn token(text: &str, minutes: i64) -> LiveToken {
        LiveToken {
            token: text.to_string(),
            expires_at: Utc::now() + chrono::Duration::minutes(minutes),
        }
    }

    /// Sends `requests` GETs through a [`LiveTransport`] over `fake` that
    /// starts with `first`; each ask for a token gets the next of
    /// `answers`. Returns the reply statuses and whether each ask wanted a
    /// newly minted token.
    fn send_through(
        fake: Fake,
        first: LiveToken,
        answers: Vec<Option<LiveToken>>,
        requests: usize,
    ) -> (Vec<u16>, Vec<String>, Vec<bool>) {
        let fake: &'static Fake = Box::leak(Box::new(fake));
        let (tokens, mut asked) = LiveTokens::new(first);
        let transport = LiveTransport {
            inner: fake,
            tokens,
        };
        let req = HttpRequest {
            method: Method::Get,
            url: "https://api.fabric.microsoft.com/v1/workspaces".into(),
            body: None,
            max_body_bytes: 1024,
        };
        let (statuses, asks) = block_on(async {
            let answer = async {
                let mut answers = answers.into_iter();
                let mut asks = Vec::new();
                while let Some(request) = asked.recv().await {
                    asks.push(request.mint);
                    let _ = request.reply.send(answers.next().flatten());
                }
                asks
            };
            let send = async {
                let mut statuses = Vec::new();
                for _ in 0..requests {
                    let reply = transport.send(&req, "the-first-token").await;
                    statuses.push(reply.expect("a reply").status);
                }
                // Ends the answering side.
                drop(transport);
                statuses
            };
            tokio::join!(send, answer)
        });
        (statuses, fake.sent.lock().clone(), asks)
    }

    #[test]
    fn a_token_with_time_left_is_sent_as_it_is() {
        let (statuses, sent, asks) =
            send_through(Fake::default(), token("first", 60), Vec::new(), 2);
        assert_eq!(statuses, [200, 200]);
        assert_eq!(sent, ["first", "first"]);
        assert!(asks.is_empty(), "no token was asked for");
    }

    #[test]
    fn a_token_about_to_expire_is_replaced_before_the_request() {
        // A long sweep: the token it started with has two minutes left.
        let (statuses, sent, asks) = send_through(
            Fake::default(),
            token("first", 2),
            vec![Some(token("second", 60))],
            2,
        );
        assert_eq!(statuses, [200, 200]);
        assert_eq!(sent, ["second", "second"], "the old token is never sent");
        assert_eq!(asks, [false], "asked once; the second request reuses it");
    }

    #[test]
    fn a_refused_token_is_minted_again_and_the_request_sent_once_more() {
        let fake = Fake {
            refused: vec!["first"],
            ..Fake::default()
        };
        let (statuses, sent, asks) =
            send_through(fake, token("first", 60), vec![Some(token("second", 60))], 2);
        assert_eq!(statuses, [200, 200], "the sweep goes on");
        assert_eq!(sent, ["first", "second", "second"]);
        assert_eq!(asks, [true], "a refused token must be minted anew");
    }

    #[test]
    fn a_refusal_with_no_newer_token_is_the_answer() {
        let fake = Fake {
            refused: vec!["first", "second"],
            ..Fake::default()
        };
        // No token to be had, then one that is refused as well.
        let (statuses, sent, asks) = send_through(
            fake,
            token("first", 60),
            vec![None, Some(token("second", 60))],
            2,
        );
        assert_eq!(statuses, [401, 401]);
        // One retry for a request, never a loop.
        assert_eq!(sent, ["first", "first", "second"]);
        assert_eq!(asks, [true, true]);
    }

    #[test]
    fn an_error_never_carries_the_token_in_use() {
        assert_eq!(
            masked("sent Bearer abc to host".into(), "abc"),
            "sent Bearer *** to host"
        );
        assert_eq!(masked("plain".into(), ""), "plain");
    }

    #[test]
    fn a_body_within_the_limit_is_read_whole() {
        let out = block_on(read_capped(chunks(&[b"ab", b"cd"]), 4));
        assert_eq!(out, Ok((b"abcd".to_vec(), false)));
    }

    #[test]
    fn reading_stops_at_the_limit_and_says_the_body_was_longer() {
        let mut reads = 0;
        let mut source = chunks(&[b"abc", b"def", b"ghi"]);
        let out = block_on(read_capped(
            async || {
                reads += 1;
                source().await
            },
            4,
        ));
        assert_eq!(out, Ok((b"abcd".to_vec(), true)));
        // The third chunk was never asked for.
        assert_eq!(reads, 2);
    }

    #[test]
    fn a_failed_read_is_the_error() {
        let out = block_on(read_capped(async || Err("reset".to_string()), 4));
        assert_eq!(out, Err("reset".to_string()));
    }

    #[test]
    fn a_bodyless_post_sends_an_empty_json_object() {
        // getDefinition has no body; Fabric answers 411 to an empty one.
        assert_eq!(post_body(None), "{}");
        assert_eq!(post_body(Some("")), "{}");
        assert_eq!(
            post_body(Some(r#"{"format":"ipynb"}"#)),
            r#"{"format":"ipynb"}"#
        );
    }
}
