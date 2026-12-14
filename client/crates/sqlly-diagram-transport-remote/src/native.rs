//! The native `DiagramTransport` over tokio-tungstenite (feature
//! `native-ws`).
//!
//! TLS note: this binding dials plaintext `ws://` by default. The spec
//! requires TLS in production; the app adds TLS through the workspace's
//! rustls stack (the `tokio-tungstenite` rustls features drag an
//! `aws-lc-rs` default provider the workspace deliberately avoids — see
//! the relay app's jsonwebtoken note — so a TLS wiring belongs to the
//! app's provider setup, not to this crate).

use crate::{
    DiagramTransport, EventStream, OpenRoom, SessionInfo, TransportError, TransportFuture,
};
use futures::sink::SinkExt;
use futures::stream::{SplitSink, SplitStream, StreamExt};
use prost::Message as _;
use sqlly_diagram_protocol::version::SUBPROTOCOL;
use sqlly_diagram_protocol::wire;
use std::sync::Arc;
use tokio::sync::Mutex;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::header::SEC_WEBSOCKET_PROTOCOL;

type WsStream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// The native WebSocket transport.
#[derive(Clone, Debug)]
pub struct WsTransport {
    inner: Arc<WsTransportInner>,
}

#[derive(Debug, Default)]
struct WsTransportInner {
    /// The current socket's send half (`connect` installs it).
    send: Mutex<Option<SplitSink<WsStream, Message>>>,
    /// The current socket's receive half; `events` takes it exactly once.
    recv: Mutex<Option<SplitStream<WsStream>>>,
}

impl WsTransport {
    /// A transport with no open socket; `connect` opens one.
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: Arc::new(WsTransportInner::default()),
        }
    }
}

impl Default for WsTransport {
    fn default() -> Self {
        Self::new()
    }
}

impl DiagramTransport for WsTransport {
    fn connect(&self, request: OpenRoom) -> TransportFuture<'_, SessionInfo> {
        Box::pin(async move {
            // Fresh socket per connect: drop any previous halves.
            {
                let mut send = self.inner.send.lock().await;
                *send = None;
            }
            let (mut ws, handshake_response) = dial(&request.url).await?;
            let selected = handshake_response
                .headers()
                .get(SEC_WEBSOCKET_PROTOCOL)
                .and_then(|value| value.to_str().ok());
            crate::endpoint::check_subprotocol(selected)?;

            // Handshake: one raw OpenRoomRequest frame, one response frame,
            // plus a snapshot frame when the room demands one (Spec §6.3).
            ws.send(Message::Binary(request.request.encode_to_vec().into()))
                .await
                .map_err(|error| TransportError::Send(error.to_string()))?;

            let open = read_frame(&mut ws).await?;
            let response = wire::OpenRoomResponse::decode(open.as_slice()).map_err(|error| {
                TransportError::Handshake(format!(
                    "first frame is not an OpenRoomResponse: {error}"
                ))
            })?;
            let snapshot = if response.snapshot_required {
                let frame = read_frame(&mut ws).await?;
                Some(
                    wire::SnapshotResponse::decode(frame.as_slice()).map_err(|error| {
                        TransportError::Handshake(format!("expected a snapshot frame: {error}"))
                    })?,
                )
            } else {
                None
            };

            let (sink, stream) = ws.split();
            *self.inner.send.lock().await = Some(sink);
            *self.inner.recv.lock().await = Some(stream);
            Ok(SessionInfo { response, snapshot })
        })
    }

    fn send(&self, message: wire::ClientEnvelope) -> TransportFuture<'_, ()> {
        Box::pin(async move {
            let frame = crate::framing::encode_client_frame(&message)?;
            let mut send = self.inner.send.lock().await;
            match send.as_mut() {
                Some(sink) => sink
                    .send(Message::Binary(frame.into()))
                    .await
                    .map_err(|error| TransportError::Send(error.to_string())),
                None => Err(TransportError::Closed),
            }
        })
    }

    fn events(&self) -> EventStream {
        // Pump the CURRENT socket's receive half: decode every binary frame
        // into a validated ServerEnvelope; any error (malformed frame,
        // close, socket failure) consumes the half and ends the stream —
        // the host's connection machine backs off and reconnects.
        Box::pin(futures::stream::unfold(
            self.inner.clone(),
            |inner| async move {
                let next: Option<Result<wire::ServerEnvelope, TransportError>> = {
                    let mut recv = inner.recv.lock().await;
                    match recv.as_mut() {
                        Some(stream) => {
                            let outcome = match read_frame(stream).await {
                                Ok(bytes) => crate::framing::decode_server_frame(&bytes),
                                Err(error) => Err(error),
                            };
                            if outcome.is_err() {
                                // A fatal error consumes the receive half; the
                                // stream yields the error once, then ends.
                                *recv = None;
                            }
                            Some(outcome)
                        }
                        None => None,
                    }
                };
                next.map(|item| (item, inner))
            },
        ))
    }

    fn close(&self) -> TransportFuture<'_, ()> {
        Box::pin(async move {
            let mut send = self.inner.send.lock().await;
            if let Some(mut sink) = send.take() {
                let _ = sink.close().await;
            }
            Ok(())
        })
    }
}

async fn dial(
    url: &str,
) -> Result<
    (
        WsStream,
        tokio_tungstenite::tungstenite::handshake::client::Response,
    ),
    TransportError,
> {
    let mut request = url
        .into_client_request()
        .map_err(|error| TransportError::Connect(error.to_string()))?;
    request.headers_mut().insert(
        SEC_WEBSOCKET_PROTOCOL,
        SUBPROTOCOL
            .parse()
            .map_err(|_| TransportError::Connect("subprotocol header build".to_owned()))?,
    );
    let (ws, response) = tokio_tungstenite::connect_async(request)
        .await
        .map_err(|error| TransportError::Connect(error.to_string()))?;
    Ok((ws, response))
}

/// One binary frame; text frames are rejected outright (Spec §6.3).
async fn read_frame(
    stream: &mut (
             impl futures::Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin
         ),
) -> Result<Vec<u8>, TransportError> {
    match stream.next().await {
        Some(Ok(Message::Binary(bytes))) => Ok(bytes.to_vec()),
        Some(Ok(Message::Text(_))) => Err(TransportError::TextFrame),
        Some(Ok(Message::Close(_))) => Err(TransportError::Closed),
        Some(Ok(_)) => Err(TransportError::Decode("unexpected frame kind".into())),
        Some(Err(error)) => Err(TransportError::Connect(error.to_string())),
        None => Err(TransportError::Closed),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::framing;
    use sqlly_diagram_protocol::wire::OpenRoomRequest;
    use tokio_tungstenite::WebSocketStream;
    use tokio_tungstenite::tungstenite::handshake::server::{
        Request as ServerRequest, Response as ServerResponse,
    };

    fn open_room(url: &str) -> OpenRoom {
        OpenRoom {
            url: url.to_owned(),
            request: OpenRoomRequest {
                diagram_id: uuid::Uuid::from_u128(1).as_bytes().to_vec(),
                protocol_major: sqlly_diagram_protocol::PROTOCOL_MAJOR,
                protocol_minor: sqlly_diagram_protocol::PROTOCOL_MINOR,
                last_revision: 0,
                capability_mask: 0,
            },
        }
    }

    /// A loopback room: accepts one connection, checks the subprotocol,
    /// answers the handshake, pongs one ping.
    async fn loopback_room(listener: tokio::net::TcpListener) {
        let (stream, _) = listener.accept().await.expect("client connects");
        #[allow(clippy::result_large_err)] // tungstenite's callback shape
        let callback = |request: &ServerRequest, mut response: ServerResponse| {
            // Echo the requested subprotocol (tungstenite's client enforces
            // the agreement itself).
            match request
                .headers()
                .get(SEC_WEBSOCKET_PROTOCOL)
                .and_then(|value| value.to_str().ok())
            {
                Some(SUBPROTOCOL) => {
                    if let Some(value) = request.headers().get(SEC_WEBSOCKET_PROTOCOL) {
                        response
                            .headers_mut()
                            .insert(SEC_WEBSOCKET_PROTOCOL, value.clone());
                    }
                    Ok(response)
                }
                _ => Err(ServerResponse::builder()
                    .status(400)
                    .body(Some("subprotocol mismatch".into()))
                    .unwrap()),
            }
        };
        let mut ws: WebSocketStream<tokio::net::TcpStream> =
            tokio_tungstenite::accept_hdr_async(stream, callback)
                .await
                .expect("upgrade");
        // Handshake: OpenRoomRequest → OpenRoomResponse.
        let first = read_frame(&mut ws).await.expect("handshake frame");
        let _request = wire::OpenRoomRequest::decode(first.as_slice()).expect("open room request");
        let response = wire::OpenRoomResponse {
            session_id: vec![7u8; 16],
            revision: 0,
            snapshot_required: false,
            ..wire::OpenRoomResponse::default()
        };
        ws.send(Message::Binary(
            framing::encode_server_frame(&wire::ServerEnvelope::default())
                .map(|_| response.encode_to_vec())
                .unwrap_or_else(|_| response.encode_to_vec())
                .into(),
        ))
        .await
        .unwrap();
        // One ping → one pong.
        let ping = read_frame(&mut ws).await.expect("ping frame");
        let envelope = framing::decode_client_frame(&ping).expect("ping envelope");
        match envelope.body {
            Some(sqlly_diagram_protocol::wire::client_envelope::Body::Ping(beat)) => {
                let pong = wire::ServerEnvelope::heartbeat_pong(beat.nonce);
                ws.send(Message::Binary(
                    framing::encode_server_frame(&pong).unwrap().into(),
                ))
                .await
                .unwrap();
            }
            other => panic!("expected ping, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn native_transport_dials_handshakes_and_round_trips() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let url = format!(
            "ws://127.0.0.1:{}/api/diagram/v1/rooms/1/stream",
            listener.local_addr().unwrap().port()
        );
        tokio::spawn(loopback_room(listener));

        let transport = WsTransport::new();
        let session = transport.connect(open_room(&url)).await.expect("connect");
        assert_eq!(session.response.revision, 0);
        assert!(!session.response.snapshot_required);
        assert!(session.snapshot.is_none());

        // Send a ping; the room pongs; the events stream yields it.
        transport
            .send(wire::ClientEnvelope::heartbeat(4242))
            .await
            .expect("send");

        let events = transport.events();
        let pongs: Vec<_> = events
            .take(1)
            .filter_map(|event| async move {
                let envelope = event.ok()?;
                match envelope.kind() {
                    Some(sqlly_diagram_protocol::envelope::ServerEnvelopeKind::Heartbeat) => {
                        Some(envelope)
                    }
                    _ => None,
                }
            })
            .collect()
            .await;
        assert_eq!(pongs.len(), 1);
        transport.close().await.expect("close");
    }

    #[tokio::test]
    async fn native_transport_rejects_wrong_subprotocol_at_dial() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let url = format!(
            "ws://127.0.0.1:{}/stream",
            listener.local_addr().unwrap().port()
        );
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("client connects");
            // Accept WITHOUT the subprotocol: the client must refuse.
            let _ = tokio_tungstenite::accept_async(stream).await;
        });

        let transport = WsTransport::new();
        let error = transport
            .connect(open_room(&url))
            .await
            .expect_err("subprotocol mismatch refused");
        // tungstenite's client-side enforcement reports a protocol error
        // at dial; our own check reports Handshake. Both refuse.
        assert!(matches!(
            error,
            TransportError::Handshake(_) | TransportError::Connect(_)
        ));
    }
}
