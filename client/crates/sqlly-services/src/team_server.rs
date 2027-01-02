//! The desktop end of a SQLly team server: sign in through the browser, list
//! the connections a person was given, and open one.
//!
//! No password and no database address of a shared connection reaches this
//! side in a form that could be used: the server's engine holds them, and
//! this side sends it requests ([`crate::remote::RemoteServices`]) and gets
//! results. What the person may do is decided there, for every request.
//!
//! The sign-in follows RFC 8252: the browser shows the server's own page, and
//! hands back a code on `127.0.0.1` that is worth something only with a
//! secret this side made up (PKCE). The token it is traded for is kept in
//! memory, so quitting the app signs it out of this side.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use futures::{SinkExt as _, StreamExt as _};
use reqwest::StatusCode;
use serde::Deserialize;
use sqlly_ai::outbound::{Client, Feature, error_text, is_blocked};
use sqlly_core::credential_proxy::{
    PROXY_PROTOCOL_MIN_SUPPORTED, PROXY_PROTOCOL_VERSION, ProxyCatalog, ProxyServerMessage,
};
use sqlly_remote::engine_protocol::{FramedTransport, ProtocolError, RawFrame};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::Role;
use tokio_util::sync::{CancellationToken, DropGuard};

use crate::Services;
use crate::remote::RemoteServices;
use crate::security::authorize_url::{code_challenge_s256, generate_code_verifier, generate_state};
use crate::security::loopback_redirect::{
    LoopbackCallback, LoopbackError, LoopbackPages, LoopbackServer,
};

/// How long the browser part may take.
const SIGN_IN_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// Frames waiting for this side to read them. Past this the server waits.
const INBOUND_FRAMES: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TeamServerError {
    #[error("enter an https address like https://sql.example.com")]
    Address,
    #[error("the browser could not answer this app: {0}")]
    Browser(String),
    #[error("nobody finished the sign-in in the browser")]
    TimedOut,
    /// The answer in the browser was not to this sign-in, or came too late.
    #[error("the sign-in was not accepted; start again")]
    NotAccepted,
    #[error("the sign-in has ended")]
    SignedOut,
    /// In the server's own words, in this computer's language.
    #[error("{0}")]
    Refused(String),
    #[error("the server could not be reached: {0}")]
    Unreachable(String),
    #[error("the address answered, but not as a team server that allows the desktop app")]
    NotATeamServer,
    #[error("the server speaks version {0} of the protocol, which this app does not")]
    Version(u32),
}

type Outcome<T> = Result<T, TeamServerError>;

/// The address people type, without a slash at the end. Plain http is for
/// this computer only: the token must not cross a network in clear.
pub fn server_address(text: &str) -> Outcome<String> {
    let text = text.trim();
    let text = if text.contains("://") {
        text.to_string()
    } else {
        format!("https://{text}")
    };
    let url = url::Url::parse(&text).map_err(|_| TeamServerError::Address)?;
    let loopback = match url.host() {
        Some(url::Host::Domain(name)) => name == "localhost",
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => return Err(TeamServerError::Address),
    };
    let plain = url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none();
    if !plain || !(url.scheme() == "https" || url.scheme() == "http" && loopback) {
        return Err(TeamServerError::Address);
    }
    Ok(url.as_str().trim_end_matches('/').to_string())
}

/// The team server holds the connections a person opens through it, so it
/// counts as part of a connection, like a relay.
fn http() -> Outcome<Client> {
    Client::new(Feature::TeamServer, |builder| {
        builder
            .connect_timeout(REQUEST_TIMEOUT)
            // A WebSocket starts as an HTTP/1.1 request.
            .http1_only()
            // A redirect would hand the token to another address.
            .redirect(reqwest::redirect::Policy::none())
    })
    .map_err(unreachable_server)
}

fn unreachable_server(error: reqwest::Error) -> TeamServerError {
    if is_blocked(&error) {
        return TeamServerError::Unreachable(error_text(&error));
    }
    // The address is on screen already.
    let error = error.without_url();
    let mut text = error.to_string();
    let mut cause = std::error::Error::source(&error);
    while let Some(next) = cause {
        text = next.to_string();
        cause = next.source();
    }
    TeamServerError::Unreachable(text)
}

/// A sign-in waiting for the browser.
pub struct PendingSignIn {
    address: String,
    state: String,
    verifier: String,
    listener: Arc<LoopbackServer>,
}

impl PendingSignIn {
    /// Listen for the browser's answer. Then open [`Self::url`] in it and
    /// call [`Self::finish`].
    pub async fn start(address: &str, pages: LoopbackPages) -> Outcome<Self> {
        let address = server_address(address)?;
        let state = generate_state();
        let listener =
            LoopbackServer::bind_any_port("/callback", state.clone(), SIGN_IN_TIMEOUT, pages)
                .await
                .map_err(|error| TeamServerError::Browser(error.to_string()))?;
        Ok(Self {
            address,
            state,
            verifier: generate_code_verifier(),
            listener,
        })
    }

    #[must_use]
    pub fn url(&self) -> String {
        format!(
            "{}/desktop/authorize/{}/{}/{}",
            self.address,
            self.listener.port(),
            self.state,
            code_challenge_s256(&self.verifier)
        )
    }

    /// Wait for the browser, and trade its code for a session. `device` is
    /// what the server's administrators see.
    pub async fn finish(self, device: &str) -> Outcome<TeamServer> {
        #[derive(Deserialize)]
        struct Reply {
            token: String,
            user: String,
        }
        let answer = self.listener.wait_for_callback().await;
        let code = match answer {
            Ok(LoopbackCallback::Code { code, state })
                if state.as_deref() == Some(self.state.as_str()) =>
            {
                code
            }
            Ok(_) => return Err(TeamServerError::NotAccepted),
            Err(LoopbackError::Timeout(_)) => return Err(TeamServerError::TimedOut),
            Err(error) => return Err(TeamServerError::Browser(error.to_string())),
        };
        let http = http()?;
        let reply = http
            .post(format!("{}/api/desktop/token", self.address))
            .timeout(REQUEST_TIMEOUT)
            .json(&serde_json::json!({
                "code": code,
                "verifier": self.verifier,
                "device": device,
            }))
            .send()
            .await
            .map_err(unreachable_server)?;
        let reply: Reply = read(reply, TeamServerError::NotAccepted).await?;
        Ok(TeamServer {
            address: self.address,
            user: reply.user,
            token: reply.token,
            http,
        })
    }
}

/// The JSON of a good answer; `forbidden` is what a 403 means here.
async fn read<T: serde::de::DeserializeOwned>(
    reply: reqwest::Response,
    forbidden: TeamServerError,
) -> Outcome<T> {
    match reply.status() {
        StatusCode::OK => reply
            .json()
            .await
            .map_err(|_| TeamServerError::NotATeamServer),
        StatusCode::UNAUTHORIZED => Err(TeamServerError::SignedOut),
        StatusCode::FORBIDDEN => Err(forbidden),
        StatusCode::NOT_FOUND => Err(TeamServerError::NotATeamServer),
        status => Err(TeamServerError::Unreachable(status.to_string())),
    }
}

/// A set of connections the person may open from this app.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SharedProfile {
    pub id: String,
    pub name: String,
    /// The rights, as the server's team file spells them. For display: the
    /// server holds every request to them.
    #[serde(default)]
    pub can: Vec<String>,
    /// An administrator made it read-only for everyone.
    #[serde(default)]
    pub locked: bool,
    /// Rows a query sends at most, when there is a limit.
    #[serde(default)]
    pub max_rows: Option<u64>,
}

/// A signed-in server. Has no `Debug`, so its token cannot end up in a log.
#[derive(Clone)]
pub struct TeamServer {
    address: String,
    user: String,
    token: String,
    http: Client,
}

impl TeamServer {
    #[must_use]
    pub fn address(&self) -> &str {
        &self.address
    }

    #[must_use]
    pub fn user(&self) -> &str {
        &self.user
    }

    pub async fn profiles(&self) -> Outcome<Vec<SharedProfile>> {
        #[derive(Deserialize)]
        struct Reply {
            profiles: Vec<SharedProfile>,
        }
        let reply = self
            .http
            .get(format!("{}/api/desktop/connections", self.address))
            .timeout(REQUEST_TIMEOUT)
            .bearer_auth(&self.token)
            .send()
            .await
            .map_err(unreachable_server)?;
        let reply: Reply = read(reply, TeamServerError::SignedOut).await?;
        Ok(reply.profiles)
    }

    /// End the session on the server too, and with it everything open.
    pub async fn sign_out(&self) -> Outcome<()> {
        let reply = self
            .http
            .post(format!("{}/api/desktop/sign-out", self.address))
            .timeout(REQUEST_TIMEOUT)
            .bearer_auth(&self.token)
            .send()
            .await
            .map_err(unreachable_server)?;
        match read::<serde_json::Value>(reply, TeamServerError::SignedOut).await {
            Ok(_) | Err(TeamServerError::SignedOut) => Ok(()),
            Err(error) => Err(error),
        }
    }

    /// Open the connections of one profile. `language` is an
    /// `Accept-Language` value for the server's own messages.
    pub async fn open(&self, profile: &str, language: &str) -> Outcome<TeamSession> {
        let plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_');
        if !profile.chars().all(plain) {
            return Err(TeamServerError::NotATeamServer);
        }
        let opened = tokio::time::timeout(REQUEST_TIMEOUT, async {
            let mut socket = self.socket(profile, language).await?;
            let catalog = greet(&mut socket).await?;
            Ok::<_, TeamServerError>((socket, catalog))
        });
        match opened.await {
            Ok(opened) => {
                let (socket, catalog) = opened?;
                Ok(TeamSession::over(socket, catalog))
            }
            Err(_) => Err(TeamServerError::Unreachable("no answer".into())),
        }
    }

    async fn socket(
        &self,
        profile: &str,
        language: &str,
    ) -> Outcome<WebSocketStream<reqwest::Upgraded>> {
        let nonce: [u8; 16] = rand::random();
        let key = base64::engine::general_purpose::STANDARD.encode(nonce);
        let reply = self
            .http
            .get(format!("{}/proxy?profile={profile}", self.address))
            .bearer_auth(&self.token)
            .header("Connection", "Upgrade")
            .header("Upgrade", "websocket")
            .header("Sec-WebSocket-Version", "13")
            .header("Sec-WebSocket-Key", &key)
            .header("Accept-Language", language)
            .send()
            .await
            .map_err(unreachable_server)?;
        let accepted = reply
            .headers()
            .get("sec-websocket-accept")
            .is_some_and(|accept| {
                accept.as_bytes() == derive_accept_key(key.as_bytes()).as_bytes()
            });
        if reply.status() != StatusCode::SWITCHING_PROTOCOLS || !accepted {
            return Err(match reply.status() {
                StatusCode::UNAUTHORIZED => TeamServerError::SignedOut,
                status if status.is_server_error() => {
                    TeamServerError::Unreachable(status.to_string())
                }
                _ => TeamServerError::NotATeamServer,
            });
        }
        let upgraded = reply.upgrade().await.map_err(unreachable_server)?;
        Ok(WebSocketStream::from_raw_socket(upgraded, Role::Client, None).await)
    }
}

/// Read what the server says first: its connections, or why not.
async fn greet<S>(socket: &mut WebSocketStream<S>) -> Outcome<ProxyCatalog>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut refusal = None;
    while let Some(message) = socket.next().await {
        let text = match message {
            Ok(Message::Text(text)) => text,
            Ok(Message::Close(frame)) => {
                // 4000 and the HTTP status, as browsers are told.
                if frame.is_some_and(|frame| u16::from(frame.code) == 4401) {
                    return Err(TeamServerError::SignedOut);
                }
                break;
            }
            Ok(_) => continue,
            Err(_) => break,
        };
        match serde_json::from_str::<ProxyServerMessage>(text.as_str()) {
            Ok(ProxyServerMessage::Hello {
                protocol, catalog, ..
            }) => {
                return if (PROXY_PROTOCOL_MIN_SUPPORTED..=PROXY_PROTOCOL_VERSION)
                    .contains(&protocol)
                {
                    Ok(catalog)
                } else {
                    Err(TeamServerError::Version(protocol))
                };
            }
            Ok(ProxyServerMessage::Error { message }) => refusal = Some(message),
            Ok(ProxyServerMessage::License { .. }) => {}
            Err(_) => return Err(TeamServerError::NotATeamServer),
        }
    }
    Err(match refusal {
        Some(message) => TeamServerError::Refused(message),
        None => TeamServerError::Unreachable("the connection closed".into()),
    })
}

/// One open profile. Dropping it closes the socket, and with it everything
/// that still uses its services.
pub struct TeamSession {
    /// The connections, without any secret.
    pub catalog: ProxyCatalog,
    pub services: Services,
    /// Turns `true` when the session is over, whoever ended it.
    pub closed: watch::Receiver<bool>,
    /// What the server said last, if it said why.
    pub reason: Arc<Mutex<Option<String>>>,
    _stop: DropGuard,
}

impl TeamSession {
    fn over<S>(socket: WebSocketStream<S>, catalog: ProxyCatalog) -> Self
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let (inbound_tx, inbound) = mpsc::channel(INBOUND_FRAMES);
        let (outbound, outbound_rx) = mpsc::unbounded_channel();
        let (closed_tx, closed) = watch::channel(false);
        let reason = Arc::new(Mutex::new(None));
        let stop = CancellationToken::new();
        let work = pump(socket, inbound_tx, outbound_rx, Arc::clone(&reason));
        let stopped = stop.clone();
        tokio::spawn(async move {
            let _ = stopped.run_until_cancelled(work).await;
            let _ = closed_tx.send(true);
        });
        let remote = RemoteServices::from_transport(TeamTransport { inbound, outbound });
        Self {
            catalog,
            services: remote.into_services(),
            closed,
            reason,
            _stop: stop.drop_guard(),
        }
    }
}

/// The engine's requests and answers, one frame to a message. The socket has
/// a task of its own, so the server's pings are answered while nothing runs.
struct TeamTransport {
    inbound: mpsc::Receiver<Result<RawFrame, ProtocolError>>,
    outbound: mpsc::UnboundedSender<Vec<u8>>,
}

#[async_trait]
impl FramedTransport for TeamTransport {
    async fn recv(&mut self) -> Result<Option<RawFrame>, ProtocolError> {
        self.inbound.recv().await.transpose()
    }

    async fn send(&mut self, frame: &RawFrame) -> Result<(), ProtocolError> {
        self.outbound
            .send(frame.to_payload())
            .map_err(|_| ProtocolError::decode("the team server's session is closed"))
    }
}

async fn pump<S>(
    mut socket: WebSocketStream<S>,
    inbound: mpsc::Sender<Result<RawFrame, ProtocolError>>,
    mut outbound: mpsc::UnboundedReceiver<Vec<u8>>,
    reason: Arc<Mutex<Option<String>>>,
) where
    S: AsyncRead + AsyncWrite + Unpin,
{
    loop {
        tokio::select! {
            request = outbound.recv() => {
                let Some(request) = request else {
                    let _ = socket.close(None).await;
                    return;
                };
                if socket.send(Message::Binary(request.into())).await.is_err() {
                    return;
                }
            }
            message = socket.next() => match message {
                Some(Ok(Message::Binary(payload))) => {
                    if inbound.send(RawFrame::from_payload(&payload)).await.is_err() {
                        return;
                    }
                }
                Some(Ok(Message::Text(text))) => {
                    if let Ok(ProxyServerMessage::Error { message }) =
                        serde_json::from_str(text.as_str())
                    {
                        *reason.lock().expect("close reason") = Some(message);
                    }
                }
                // Reading on sends the answer to a ping.
                Some(Ok(Message::Close(_)) | Err(_)) | None => return,
                Some(Ok(_)) => {}
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type Socket = WebSocketStream<tokio::io::DuplexStream>;

    async fn sockets() -> (Socket, Socket) {
        let (ours, theirs) = tokio::io::duplex(64 * 1024);
        (
            WebSocketStream::from_raw_socket(ours, Role::Client, None).await,
            WebSocketStream::from_raw_socket(theirs, Role::Server, None).await,
        )
    }

    fn empty() -> ProxyCatalog {
        serde_json::from_str(r#"{"profiles":[]}"#).unwrap()
    }

    async fn say(server: &mut Socket, message: &ProxyServerMessage) {
        let text = serde_json::to_string(message).unwrap();
        server.send(Message::Text(text.into())).await.unwrap();
    }

    #[test]
    fn only_an_address_the_token_is_safe_with_is_accepted() {
        for (typed, address) in [
            ("sql.example.com", "https://sql.example.com"),
            (
                " https://sql.example.com/team/ ",
                "https://sql.example.com/team",
            ),
            ("http://127.0.0.1:8080", "http://127.0.0.1:8080"),
            ("http://localhost:8080/", "http://localhost:8080"),
        ] {
            assert_eq!(server_address(typed).as_deref(), Ok(address));
        }
        for bad in [
            "",
            "http://sql.example.com",
            "ftp://sql.example.com",
            "https://me:pw@sql.example.com",
            "https://sql.example.com/?a=b",
            "https://sql.example.com/#a",
            "http://localhost.example.com",
        ] {
            assert_eq!(server_address(bad), Err(TeamServerError::Address), "{bad}");
        }
    }

    #[tokio::test]
    async fn a_refusal_keeps_the_servers_words() {
        let (mut ours, mut server) = sockets().await;
        say(
            &mut server,
            &ProxyServerMessage::Error {
                message: "not for you".into(),
            },
        )
        .await;
        server.close(None).await.unwrap();
        assert_eq!(
            greet(&mut ours).await.err(),
            Some(TeamServerError::Refused("not for you".into()))
        );
    }

    #[tokio::test]
    async fn a_session_answers_pings_while_idle_and_says_why_it_ended() {
        let (ours, mut server) = sockets().await;
        let mut session = TeamSession::over(ours, empty());
        server
            .send(Message::Ping(b"there?".to_vec().into()))
            .await
            .unwrap();
        assert!(matches!(
            server.next().await,
            Some(Ok(Message::Pong(answer))) if answer[..] == b"there?"[..]
        ));
        say(
            &mut server,
            &ProxyServerMessage::Error {
                message: "ended by an administrator".into(),
            },
        )
        .await;
        drop(server);
        session.closed.wait_for(|closed| *closed).await.unwrap();
        assert_eq!(
            session.reason.lock().unwrap().as_deref(),
            Some("ended by an administrator")
        );
    }

    #[tokio::test]
    async fn dropping_a_session_closes_its_socket() {
        let (ours, mut server) = sockets().await;
        let session = TeamSession::over(ours, empty());
        // A tab may still hold the services.
        let _held = session.services.clone();
        drop(session);
        assert!(!matches!(
            server.next().await,
            Some(Ok(Message::Binary(_) | Message::Text(_)))
        ));
    }
}
