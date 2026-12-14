//! `sqlly-diagram-transport-remote`: the client side of the realtime
//! transport for SQLLY Diagram Studio (Spec §6).
//!
//! # The trait
//!
//! [`DiagramTransport`] is the boxed-future transport the editor binds to:
//! `connect` opens a room (handshake + optional snapshot), `send` feeds
//! `ClientEnvelope`s, `events` streams `ServerEnvelope`s, `close` hangs up.
//! The [`TransportFuture`]/[`EventStream`] aliases carry a `Send` bound on
//! native targets and none on WASM (Spec §6: "WASM does not require Send
//! futures"), so one trait serves both.
//!
//! # The wire mapping (Spec §6.3)
//!
//! * one **binary** protobuf envelope per WebSocket message, subprotocol
//!   [`SUBPROTOCOL`]; text frames are rejected outright;
//! * the stream begins with a raw `OpenRoomRequest` (client → server) and
//!   `OpenRoomResponse` (server → client) — the unary handshake messages of
//!   Spec §6.2, which the realtime stream has no envelope body for — then
//!   switches to envelopes; when the response demands a snapshot, the
//!   server follows with one `SnapshotResponse` frame;
//! * frames larger than the protocol's 1 MiB command bound are rejected
//!   before decode ([`framing`]).
//!
//! The [`machine`] module is the pure, deterministic connection state
//! machine (dial → handshake → open, exponential backoff 250 ms–30 s with
//! jitter on drop) a host drives with wall-clock ticks; [`native`] wires
//! the same state machine to tokio-tungstenite behind the `native-ws`
//! feature. There is deliberately **no server in this repo** — this crate
//! speaks the client side only.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod endpoint;
pub mod framing;
pub mod grpc_web;
pub mod machine;

#[cfg(feature = "native-ws")]
pub mod native;

#[cfg(all(target_arch = "wasm32", feature = "wasm-ws"))]
pub mod wasm;

pub use endpoint::room_stream_url;
pub use framing::{
    MAX_COMMAND_BYTES, MAX_FRAME_BYTES, MAX_PRESENCE_BYTES, WsFrame, decode_client_frame,
    decode_server_frame, decode_ws_client_frame, decode_ws_server_frame, encode_client_frame,
    encode_server_frame,
};
pub use grpc_web::{
    GRPC_WEB_CONTENT_TYPE, GrpcStatus, GrpcWebFrame, UnaryMethod, decode_frames,
    decode_unary_response, encode_data_frame, encode_trailers_frame, encode_unary_request,
    parse_trailers,
};
pub use machine::{
    Action, ConnState, ConnectionMachine, DEFAULT_MAX_RELIABLE_QUEUE, MachineEvent, OutboundQueue,
};

use sqlly_diagram_protocol::error::ProtocolError;
use sqlly_diagram_protocol::wire;
use std::future::Future;
use std::pin::Pin;

/// Error surface of the transport.
#[derive(Debug, thiserror::Error)]
pub enum TransportError {
    /// The WebSocket/HTTP dial failed (DNS, TCP, upgrade).
    #[error("connect failed: {0}")]
    Connect(String),
    /// The handshake frames failed (version mismatch, bad response).
    #[error("handshake failed: {0}")]
    Handshake(String),
    /// The server sent text where only binary frames are allowed.
    #[error("text frames are rejected; the stream carries binary protobuf only")]
    TextFrame,
    /// A frame exceeded the protocol bound and was rejected before decode.
    #[error("frame of {actual} bytes exceeds the {limit} byte bound")]
    Oversize {
        /// The bound that was hit.
        limit: usize,
        /// The actual frame size.
        actual: usize,
    },
    /// An envelope failed post-decode validation (unknown variant, …).
    #[error("envelope rejected: {0}")]
    Protocol(#[source] ProtocolError),
    /// A frame did not decode as protobuf.
    #[error("frame does not decode: {0}")]
    Decode(String),
    /// The connection is closed; nothing more can be sent or received.
    #[error("the connection is closed")]
    Closed,
    /// Sending failed (sink errored or was dropped).
    #[error("send failed: {0}")]
    Send(String),
    /// The bounded reliable outbound queue is full (Spec §5.3/§6.3).
    #[error("reliable outbound queue reached its bound ({limit})")]
    Backpressure {
        /// Configured queue bound.
        limit: usize,
    },
    /// A unary gRPC-Web call completed with a non-zero `grpc-status`.
    #[error("gRPC-Web error (status {code}): {message}")]
    GrpcStatus {
        /// Standard numeric gRPC status code.
        code: u32,
        /// Decoded `grpc-message` trailer text.
        message: String,
    },
}

impl From<ProtocolError> for TransportError {
    fn from(value: ProtocolError) -> Self {
        Self::Protocol(value)
    }
}

/// The handshake a [`DiagramTransport::connect`] performs: the WebSocket
/// endpoint plus the room request it must carry.
#[derive(Clone, Debug)]
pub struct OpenRoom {
    /// WebSocket URL of the room stream, e.g. from [`room_stream_url`].
    pub url: String,
    /// The room request (diagram, protocol version, resume point,
    /// capabilities).
    pub request: wire::OpenRoomRequest,
}

/// The result of a successful handshake: the room's response plus its
/// snapshot when [`wire::OpenRoomResponse::snapshot_required`] was set.
#[derive(Clone, Debug)]
pub struct SessionInfo {
    /// The room's handshake reply (session id, revision, negotiated minor,
    /// capabilities, role, presence color).
    pub response: wire::OpenRoomResponse,
    /// The snapshot the room pushed at open, when required.
    pub snapshot: Option<wire::SnapshotResponse>,
}

/// Boxed future with the target-appropriate bounds: `Send` on native, none
/// on WASM (Spec §6).
#[cfg(not(target_arch = "wasm32"))]
pub type TransportFuture<'a, T> =
    Pin<Box<dyn Future<Output = Result<T, TransportError>> + Send + 'a>>;

/// Boxed future with the target-appropriate bounds: no `Send` on WASM
/// (single-threaded browsers).
#[cfg(target_arch = "wasm32")]
pub type TransportFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, TransportError>> + 'a>>;

/// The server envelope stream.
#[cfg(not(target_arch = "wasm32"))]
pub type EventStream =
    Pin<Box<dyn futures::Stream<Item = Result<wire::ServerEnvelope, TransportError>> + Send>>;

/// The server envelope stream (WASM: no `Send`).
#[cfg(target_arch = "wasm32")]
pub type EventStream =
    Pin<Box<dyn futures::Stream<Item = Result<wire::ServerEnvelope, TransportError>>>>;

/// The realtime transport the editor binds to (Spec §6).
///
/// Implemented by the native WebSocket binding ([`native`]); the local
/// in-process transport in `sqlly-diagram-transport-local` speaks the same
/// envelope contract through channels.
pub trait DiagramTransport {
    /// Open the room: dial, run the handshake, fetch the snapshot when the
    /// room demands one, and leave the stream ready for `send`/`events`.
    fn connect(&self, request: OpenRoom) -> TransportFuture<'_, SessionInfo>;

    /// Send one client envelope on the stream.
    fn send(&self, message: wire::ClientEnvelope) -> TransportFuture<'_, ()>;

    /// The server envelope stream (commits, results, presence, resync,
    /// pongs).
    fn events(&self) -> EventStream;

    /// Close the stream gracefully.
    fn close(&self) -> TransportFuture<'_, ()>;
}
