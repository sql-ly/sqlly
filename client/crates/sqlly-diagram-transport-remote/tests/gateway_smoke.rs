//! Loopback integration tests for Spec §6 & §14:
//!
//! Spins up a real local TCP test gateway speaking BOTH:
//! * Binary WebSocket (`sqlly.diagram.v1` subprotocol) wired to a real
//!   `sqlly-diagram-room::Room` backed by `sqlly-diagram-engine` — exercising
//!   2 concurrent `WsTransport` clients, command submission & automatic rebase,
//!   commit broadcasts, presence/cursor exchange, text-frame rejection (both
//!   directions), and identical confirmed revision & canonical hash convergence.
//! * HTTP/1.1 gRPC-Web unary endpoints (`/sqlly.diagram.v1.DiagramService/OpenRoom`,
//!   `GetSnapshot`, `Submit`, `GetChanges`) over a real loopback TCP socket
//!   using `grpc_web::{encode_unary_request, decode_unary_response}`, verified
//!   against the exact same live `Room` (including WS broadcast of gRPC-Web
//!   commits).

#![cfg(feature = "native-ws")]
#![forbid(unsafe_code)]

use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use futures::sink::SinkExt;
use futures::stream::StreamExt;
use prost::Message as _;
use sha2::{Digest, Sha256};
use sqlly_diagram_model::{
    self as model, ActorId, ColumnId, Diagram, DiagramId, EntityId, RelationshipId, SchemaId,
    SessionId, canonical_hash,
};
use sqlly_diagram_protocol::capability::{CHUNKED_SNAPSHOT, DRAG_PREVIEWS, PRESENCE, RESUME};
use sqlly_diagram_protocol::uuid::{uuid_from_bytes, uuid_to_bytes};
use sqlly_diagram_protocol::version::{PROTOCOL_MAJOR, PROTOCOL_MINOR, SUBPROTOCOL};
use sqlly_diagram_protocol::wire;
use sqlly_diagram_protocol::wire::client_envelope::Body as ClientBody;
use sqlly_diagram_protocol::wire::server_envelope::Body as ServerBody;
use sqlly_diagram_room::engine_api;
use sqlly_diagram_room::{CloseReason, Room, RoomConfig, RoomOutput, SessionJoin};
use sqlly_diagram_transport_remote::grpc_web::{
    self, GRPC_WEB_CONTENT_TYPE, GrpcStatus, GrpcWebFrame, MAX_UNARY_SNAPSHOT_BYTES, UnaryMethod,
    decode_frames, decode_unary_response, encode_data_frame, encode_trailers_frame,
    encode_unary_request,
};
use sqlly_diagram_transport_remote::native::WsTransport;
use sqlly_diagram_transport_remote::{
    DiagramTransport, MAX_COMMAND_BYTES, OpenRoom, TransportError, framing, room_stream_url,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::handshake::server::{
    Request as ServerRequest, Response as ServerResponse,
};
use tokio_tungstenite::tungstenite::http::header::SEC_WEBSOCKET_PROTOCOL;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use uuid::Uuid;

const ALL_CAPS: u64 = CHUNKED_SNAPSHOT | PRESENCE | DRAG_PREVIEWS | RESUME;
const IO_TIMEOUT: Duration = Duration::from_secs(5);

// ---------------------------------------------------------------------------
// Fixture diagram (real model + real sqlly-diagram-engine reducer)
// ---------------------------------------------------------------------------

fn det_uuid(n: u128) -> Uuid {
    Uuid::from_u128(n)
}

fn diagram_id() -> DiagramId {
    DiagramId::new(det_uuid(1))
}

fn users_id() -> EntityId {
    EntityId::new(det_uuid(3))
}

fn orders_id() -> EntityId {
    EntityId::new(det_uuid(4))
}

fn fixture_diagram() -> Diagram {
    let diag_id = diagram_id();
    let schema_id = SchemaId::new(det_uuid(2));
    let users = users_id();
    let orders = orders_id();
    let users_pk = ColumnId::new(det_uuid(5));
    let users_email = ColumnId::new(det_uuid(6));
    let orders_pk = ColumnId::new(det_uuid(7));
    let orders_user = ColumnId::new(det_uuid(8));

    let make_col = |id: ColumnId, name: &str| model::Column {
        id,
        name: name.to_owned(),
        ordinal: 0,
        normalized_type: "integer".into(),
        raw_type: "int4".into(),
        length: None,
        precision: None,
        scale: None,
        nullable: false,
        default: None,
        generation: None,
        collation: None,
        comment: None,
    };

    let users_entity = model::Entity {
        id: users,
        schema: schema_id,
        kind: model::EntityKind::Table,
        name: "users".to_owned(),
        columns: vec![users_pk, users_email],
        column_data: BTreeMap::from([
            (users_pk, make_col(users_pk, "id")),
            (users_email, make_col(users_email, "email")),
        ]),
        constraints: BTreeMap::new(),
        indexes: BTreeMap::new(),
        comment: None,
        definition: None,
        source_identity: None,
    };

    let orders_entity = model::Entity {
        id: orders,
        schema: schema_id,
        kind: model::EntityKind::Table,
        name: "orders".to_owned(),
        columns: vec![orders_pk, orders_user],
        column_data: BTreeMap::from([
            (orders_pk, make_col(orders_pk, "id")),
            (orders_user, make_col(orders_user, "user_id")),
        ]),
        constraints: BTreeMap::new(),
        indexes: BTreeMap::new(),
        comment: None,
        definition: None,
        source_identity: None,
    };

    let fk = model::Relationship {
        id: RelationshipId::new(det_uuid(9)),
        source_entity: orders,
        target_entity: users,
        column_pairs: vec![(orders_user, users_pk)],
        kind: model::RelationshipKind::ForeignKey,
        cardinality: model::Cardinality::ManyToOne,
        on_delete: None,
        on_update: None,
        provenance: model::Provenance::UserCreated,
        constraint_name: None,
    };

    Diagram {
        id: diag_id,
        format_version: model::FORMAT_VERSION,
        name: "gateway-smoke".into(),
        dialect: model::Dialect::Postgres,
        sources: BTreeMap::new(),
        schemas: BTreeMap::from([(
            schema_id,
            model::Schema {
                id: schema_id,
                source: None,
                name: "public".into(),
                comment: None,
                comparison: model::NameComparison::CaseInsensitive,
            },
        )]),
        entities: BTreeMap::from([(users, users_entity), (orders, orders_entity)]),
        relationships: BTreeMap::from([(RelationshipId::new(det_uuid(9)), fk)]),
        custom_types: BTreeMap::new(),
        areas: BTreeMap::new(),
        notes: BTreeMap::new(),
        layout: model::DiagramLayout {
            positions: BTreeMap::from([
                (
                    users,
                    model::Point {
                        x: model::LogicalPx(0),
                        y: model::LogicalPx(0),
                    },
                ),
                (
                    orders,
                    model::Point {
                        x: model::LogicalPx(6400),
                        y: model::LogicalPx(0),
                    },
                ),
            ]),
            sizes: BTreeMap::new(),
            display_modes: BTreeMap::new(),
            entity_colors: BTreeMap::new(),
            edge_waypoints: BTreeMap::new(),
            z_order: vec![users, orders],
        },
        extensions: model::ExtensionBag::default(),
    }
}

// ---------------------------------------------------------------------------
// Dual-protocol loopback gateway (Binary WebSocket + HTTP/1.1 gRPC-Web)
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Dedicated serial Room actor (Room is !Send by design, Spec §5.3)
// ---------------------------------------------------------------------------

enum RoomCmd {
    WsOpen {
        request: wire::OpenRoomRequest,
        outbox_tx: mpsc::UnboundedSender<RoomOutput>,
        reply: oneshot::Sender<Result<(SessionId, Vec<RoomOutput>), String>>,
    },
    WsEnvelope {
        session_id: SessionId,
        envelope: wire::ClientEnvelope,
        reply: oneshot::Sender<Result<(), String>>,
    },
    WsDisconnect {
        session_id: SessionId,
    },
    GrpcOpenRoom {
        request: wire::OpenRoomRequest,
        reply: oneshot::Sender<Result<wire::OpenRoomResponse, (u32, String)>>,
    },
    GrpcGetSnapshot {
        request: wire::SnapshotRequest,
        reply: oneshot::Sender<Result<wire::SnapshotResponse, (u32, String)>>,
    },
    GrpcSubmit {
        batch: wire::CommandBatch,
        reply: oneshot::Sender<Result<wire::CommandResult, (u32, String)>>,
    },
    GrpcGetChanges {
        request: wire::ChangesRequest,
        reply: oneshot::Sender<Result<wire::ChangesResponse, (u32, String)>>,
    },
    RevisionAndHash {
        reply: oneshot::Sender<(u64, [u8; 32])>,
    },
}

#[derive(Clone)]
struct RoomHandle {
    tx: mpsc::UnboundedSender<RoomCmd>,
}

struct GatewayActor {
    room: Room,
    committed_log: Arc<StdMutex<Vec<wire::CommittedBatch>>>,
    ws_senders: HashMap<SessionId, mpsc::UnboundedSender<RoomOutput>>,
    unary_session: Option<SessionId>,
    next_id: u128,
    now_ms: u64,
}

impl GatewayActor {
    fn new(diagram: Diagram) -> Self {
        let committed_log: Arc<StdMutex<Vec<wire::CommittedBatch>>> =
            Arc::new(StdMutex::new(Vec::new()));
        let sink_log = Arc::clone(&committed_log);

        let mut room = Room::with_engine(diagram, RoomConfig::default());
        room.set_commit_sink(Some(Box::new(
            move |prepared: &sqlly_diagram_room::PreparedCommit<'_>| {
                let wire_commit = engine_api::committed_batch_to_wire(prepared.event)
                    .map_err(|err| err.to_string())?;
                sink_log.lock().expect("commit log lock").push(wire_commit);
                Ok(())
            },
        )));

        Self {
            room,
            committed_log,
            ws_senders: HashMap::new(),
            unary_session: None,
            next_id: 100,
            now_ms: 1_000,
        }
    }

    fn alloc_identity(&mut self, prefix: &str) -> (SessionId, ActorId, String) {
        self.next_id += 1;
        let id = self.next_id;
        (
            SessionId::new(det_uuid(id)),
            ActorId::new(det_uuid(id + 10_000)),
            format!("{prefix}-{id}"),
        )
    }

    fn tick_ms(&mut self) -> u64 {
        self.now_ms += 10;
        self.now_ms
    }

    /// Deliver every queued `RoomOutput` for every live WS session.
    fn flush_ws_outboxes(&mut self) {
        let sids: Vec<SessionId> = self.ws_senders.keys().copied().collect();
        for sid in sids {
            let outputs = self.room.take_outbox(sid);
            if let Some(tx) = self.ws_senders.get(&sid) {
                for output in outputs {
                    let _ = tx.send(output);
                }
            }
        }
    }

    fn run(mut self, mut rx: mpsc::UnboundedReceiver<RoomCmd>) {
        while let Some(cmd) = rx.blocking_recv() {
            match cmd {
                RoomCmd::WsOpen {
                    request,
                    outbox_tx,
                    reply,
                } => {
                    let (sid, actor, name) = self.alloc_identity("ws");
                    let now = self.tick_ms();
                    let join = SessionJoin {
                        session_id: sid,
                        actor,
                        display_name: name,
                        role: wire::SessionRole::Editor,
                        request,
                    };
                    let res = match self.room.open_session(join, now) {
                        Ok(()) => {
                            let initial = self.room.take_outbox(sid);
                            self.ws_senders.insert(sid, outbox_tx);
                            self.flush_ws_outboxes();
                            Ok((sid, initial))
                        }
                        Err(err) => Err(err.to_string()),
                    };
                    let _ = reply.send(res);
                }
                RoomCmd::WsEnvelope {
                    session_id,
                    envelope,
                    reply,
                } => {
                    let now = self.tick_ms();
                    let res = self
                        .room
                        .handle_envelope(session_id, &envelope, now)
                        .map_err(|e| e.to_string());
                    self.flush_ws_outboxes();
                    let _ = reply.send(res);
                }
                RoomCmd::WsDisconnect { session_id } => {
                    self.ws_senders.remove(&session_id);
                    let _ = self
                        .room
                        .disconnect_session(session_id, CloseReason::HostDisconnect);
                    self.flush_ws_outboxes();
                }
                RoomCmd::GrpcOpenRoom { request, reply } => {
                    let (sid, actor, name) = self.alloc_identity("grpc-web");
                    let now = self.tick_ms();
                    let join = SessionJoin {
                        session_id: sid,
                        actor,
                        display_name: name,
                        role: wire::SessionRole::Editor,
                        request,
                    };
                    let res = match self.room.open_session(join, now) {
                        Ok(()) => {
                            self.unary_session = Some(sid);
                            let outputs = self.room.take_outbox(sid);
                            self.flush_ws_outboxes();
                            outputs
                                .into_iter()
                                .find_map(|o| match o {
                                    RoomOutput::OpenRoom(resp) => Some(resp),
                                    _ => None,
                                })
                                .ok_or_else(|| (13, "missing OpenRoomResponse".to_owned()))
                        }
                        Err(err) => Err((3, err.to_string())),
                    };
                    let _ = reply.send(res);
                }
                RoomCmd::GrpcGetSnapshot { request, reply } => {
                    let requested = uuid_from_bytes(&request.diagram_id, "diagram_id").ok();
                    let res = if requested != Some(self.room.diagram().id.as_uuid()) {
                        Err((5, "diagram not found".to_owned()))
                    } else {
                        Ok(self.room.snapshot())
                    };
                    let _ = reply.send(res);
                }
                RoomCmd::GrpcSubmit { batch, reply } => {
                    let res = match self.unary_session {
                        None => Err((9, "open room before submit".to_owned())),
                        Some(sid) => {
                            let now = self.tick_ms();
                            let env = wire::ClientEnvelope {
                                body: Some(ClientBody::Command(batch)),
                            };
                            match self.room.handle_envelope(sid, &env, now) {
                                Ok(()) => {
                                    let outputs = self.room.take_outbox(sid);
                                    self.flush_ws_outboxes();
                                    outputs
                                        .into_iter()
                                        .find_map(|o| match o {
                                            RoomOutput::Envelope(wire::ServerEnvelope {
                                                body: Some(ServerBody::Result(r)),
                                            }) => Some(r),
                                            _ => None,
                                        })
                                        .ok_or_else(|| (13, "missing CommandResult".to_owned()))
                                }
                                Err(err) => Err((13, err.to_string())),
                            }
                        }
                    };
                    let _ = reply.send(res);
                }
                RoomCmd::GrpcGetChanges { request, reply } => {
                    let requested = uuid_from_bytes(&request.diagram_id, "diagram_id").ok();
                    let res = if requested != Some(self.room.diagram().id.as_uuid()) {
                        Err((5, "diagram not found".to_owned()))
                    } else {
                        let can_replay = self.room.can_replay(request.after_revision);
                        let events = if can_replay {
                            let log = self.committed_log.lock().expect("commit log lock");
                            let iter = log
                                .iter()
                                .filter(|ev| ev.revision > request.after_revision)
                                .cloned();
                            if request.limit > 0 {
                                iter.take(request.limit as usize).collect()
                            } else {
                                iter.collect()
                            }
                        } else {
                            Vec::new()
                        };
                        Ok(wire::ChangesResponse {
                            events,
                            snapshot_required: !can_replay,
                        })
                    };
                    let _ = reply.send(res);
                }
                RoomCmd::RevisionAndHash { reply } => {
                    let _ = reply.send((self.room.revision(), canonical_hash(self.room.diagram())));
                }
            }
        }
    }
}

struct TestGateway {
    addr: SocketAddr,
    room: RoomHandle,
    accept_handle: tokio::task::JoinHandle<()>,
}

impl TestGateway {
    async fn start(diagram: Diagram) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback gateway");
        let addr = listener.local_addr().expect("gateway local addr");

        let (tx, rx) = mpsc::unbounded_channel();
        std::thread::spawn(move || {
            GatewayActor::new(diagram).run(rx);
        });
        let room = RoomHandle { tx };
        let accept_room = room.clone();

        let accept_handle = tokio::spawn(async move {
            while let Ok((stream, _peer)) = listener.accept().await {
                let conn_room = accept_room.clone();
                tokio::spawn(async move {
                    handle_tcp_connection(stream, conn_room).await;
                });
            }
        });

        Self {
            addr,
            room,
            accept_handle,
        }
    }

    fn ws_url(&self, diag_id: DiagramId) -> String {
        room_stream_url(&format!("ws://{}", self.addr), diag_id.as_uuid())
    }

    async fn room_revision_and_hash(&self) -> (u64, [u8; 32]) {
        let (reply, rx) = oneshot::channel();
        self.room
            .tx
            .send(RoomCmd::RevisionAndHash { reply })
            .expect("room actor alive");
        rx.await.expect("room actor reply")
    }
}

impl Drop for TestGateway {
    fn drop(&mut self) {
        self.accept_handle.abort();
    }
}

/// Dispatch each accepted TCP stream to either the binary WebSocket handler
/// (`GET ...`) or the HTTP/1.1 gRPC-Web unary handler (`POST ...`).
async fn handle_tcp_connection(stream: TcpStream, room: RoomHandle) {
    let mut prefix = [0u8; 4];
    loop {
        match stream.peek(&mut prefix).await {
            Ok(0) | Err(_) => return,
            Ok(n) if n < 4 => tokio::task::yield_now().await,
            Ok(_) => break,
        }
    }

    if &prefix == b"GET " {
        handle_ws_connection(stream, room).await;
    } else if &prefix == b"POST" {
        handle_grpc_web_connection(stream, room).await;
    }
}

async fn handle_ws_connection(stream: TcpStream, room: RoomHandle) {
    #[allow(clippy::result_large_err)]
    let callback = |request: &ServerRequest, mut response: ServerResponse| match request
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
            .expect("400 response")),
    };

    let Ok(mut ws) = tokio_tungstenite::accept_hdr_async(stream, callback).await else {
        return;
    };

    // Handshake: first frame must be a raw binary OpenRoomRequest.
    let first_bytes = match ws.next().await {
        Some(Ok(Message::Binary(bytes))) => bytes,
        Some(Ok(Message::Text(_))) => {
            let _ = ws
                .send(Message::Close(Some(CloseFrame {
                    code: CloseCode::Unsupported,
                    reason: "text frames are rejected".into(),
                })))
                .await;
            return;
        }
        _ => return,
    };

    let Ok(open_req) = wire::OpenRoomRequest::decode(first_bytes.as_ref()) else {
        let _ = ws.close(None).await;
        return;
    };

    let (tx, mut rx) = mpsc::unbounded_channel::<RoomOutput>();
    let (reply_tx, reply_rx) = oneshot::channel();
    if room
        .tx
        .send(RoomCmd::WsOpen {
            request: open_req,
            outbox_tx: tx,
            reply: reply_tx,
        })
        .is_err()
    {
        return;
    }
    let Ok(Ok((session_id, initial_outputs))) = reply_rx.await else {
        return;
    };

    // Send handshake replies (OpenRoomResponse, optional SnapshotResponse,
    // and any initial presence roster envelopes) in exact room order.
    for output in initial_outputs {
        let bytes = match output {
            RoomOutput::OpenRoom(resp) => resp.encode_to_vec(),
            RoomOutput::Snapshot(snap) => snap.encode_to_vec(),
            RoomOutput::Envelope(env) => framing::encode_server_frame(&env)
                .expect("room server envelope encodes within bounds"),
        };
        if ws.send(Message::Binary(bytes.into())).await.is_err() {
            return;
        }
    }

    let (mut ws_sink, mut ws_stream) = ws.split();
    let writer = tokio::spawn(async move {
        while let Some(output) = rx.recv().await {
            let bytes = match output {
                RoomOutput::OpenRoom(resp) => resp.encode_to_vec(),
                RoomOutput::Snapshot(snap) => snap.encode_to_vec(),
                RoomOutput::Envelope(env) => match framing::encode_server_frame(&env) {
                    Ok(b) => b,
                    Err(_) => break,
                },
            };
            if ws_sink.send(Message::Binary(bytes.into())).await.is_err() {
                break;
            }
        }
        ws_sink
    });

    let mut rejected_text = false;
    while let Some(frame) = ws_stream.next().await {
        match frame {
            Ok(Message::Binary(bytes)) => {
                let Ok(envelope) = framing::decode_client_frame(bytes.as_ref()) else {
                    break;
                };
                let (reply_tx, reply_rx) = oneshot::channel();
                if room
                    .tx
                    .send(RoomCmd::WsEnvelope {
                        session_id,
                        envelope,
                        reply: reply_tx,
                    })
                    .is_err()
                {
                    break;
                }
                if !matches!(reply_rx.await, Ok(Ok(()))) {
                    break;
                }
            }
            Ok(Message::Text(_)) => {
                // Spec §6.3: text frames are rejected outright.
                rejected_text = true;
                break;
            }
            Ok(Message::Close(_)) | Err(_) => break,
            Ok(_) => break,
        }
    }

    let _ = room.tx.send(RoomCmd::WsDisconnect { session_id });

    if let Ok(mut ws_sink) = writer.await
        && rejected_text
    {
        let _ = ws_sink
            .send(Message::Close(Some(CloseFrame {
                code: CloseCode::Unsupported,
                reason: "text frames are rejected".into(),
            })))
            .await;
    }
}

// ---------------------------------------------------------------------------
// HTTP/1.1 gRPC-Web server handler & loopback client
// ---------------------------------------------------------------------------

async fn read_http_request(
    stream: &mut TcpStream,
) -> Option<(String, HashMap<String, String>, Vec<u8>)> {
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 2048];
    let header_end;
    loop {
        let n = stream.read(&mut tmp).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = find_header_end(&buf) {
            header_end = pos;
            break;
        }
    }

    let head_str = std::str::from_utf8(&buf[..header_end])
        .ok()?
        .replace("\r\n", "\n");
    let mut lines = head_str.split('\n');
    let request_line = lines.next()?;
    let path = request_line.split_whitespace().nth(1)?.to_owned();

    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
        }
    }

    let content_len: usize = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let body_start = header_end + 4;
    while buf.len() < body_start + content_len {
        let n = stream.read(&mut tmp).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
    }

    let body = buf[body_start..body_start + content_len].to_vec();
    Some((path, headers, body))
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn grpc_web_ok_body(msg: &impl prost::Message, max_bytes: usize) -> Vec<u8> {
    let mut out = encode_data_frame(&msg.encode_to_vec(), max_bytes).expect("encode data frame");
    out.extend_from_slice(&encode_trailers_frame(&[("grpc-status", "0")]));
    out
}

fn grpc_web_err_body(code: u32, message: &str) -> Vec<u8> {
    let encoded_msg = message.replace(' ', "%20");
    encode_trailers_frame(&[
        ("grpc-status", code.to_string()),
        ("grpc-message", encoded_msg),
    ])
}

async fn write_grpc_web_http_response(stream: &mut TcpStream, body: &[u8]) {
    let header = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {GRPC_WEB_CONTENT_TYPE}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(header.as_bytes()).await;
    let _ = stream.write_all(body).await;
    let _ = stream.flush().await;
}

fn extract_single_data_frame(body: &[u8]) -> Result<Vec<u8>, String> {
    let frames = decode_frames(body, MAX_COMMAND_BYTES).map_err(|e| e.to_string())?;
    for frame in frames {
        if let GrpcWebFrame::Data(bytes) = frame {
            return Ok(bytes);
        }
    }
    Err("missing gRPC-Web request data frame".into())
}

async fn handle_grpc_web_connection(mut stream: TcpStream, room: RoomHandle) {
    let Some((path, headers, body)) = read_http_request(&mut stream).await else {
        return;
    };

    if headers.get("content-type").map(String::as_str) != Some(GRPC_WEB_CONTENT_TYPE) {
        let resp = grpc_web_err_body(3, "invalid content-type");
        write_grpc_web_http_response(&mut stream, &resp).await;
        return;
    }

    let req_bytes = match extract_single_data_frame(&body) {
        Ok(bytes) => bytes,
        Err(msg) => {
            let resp = grpc_web_err_body(3, &msg);
            write_grpc_web_http_response(&mut stream, &resp).await;
            return;
        }
    };

    let response_body = match path.as_str() {
        p if p == UnaryMethod::OpenRoom.path() => {
            match wire::OpenRoomRequest::decode(req_bytes.as_slice()) {
                Ok(request) => {
                    let (reply, rx) = oneshot::channel();
                    let _ = room.tx.send(RoomCmd::GrpcOpenRoom { request, reply });
                    match rx.await {
                        Ok(Ok(resp)) => grpc_web_ok_body(&resp, MAX_COMMAND_BYTES),
                        Ok(Err((code, msg))) => grpc_web_err_body(code, &msg),
                        Err(_) => grpc_web_err_body(13, "room actor closed"),
                    }
                }
                Err(err) => grpc_web_err_body(3, &err.to_string()),
            }
        }
        p if p == UnaryMethod::GetSnapshot.path() => {
            match wire::SnapshotRequest::decode(req_bytes.as_slice()) {
                Ok(request) => {
                    let (reply, rx) = oneshot::channel();
                    let _ = room.tx.send(RoomCmd::GrpcGetSnapshot { request, reply });
                    match rx.await {
                        Ok(Ok(snap)) => grpc_web_ok_body(&snap, MAX_UNARY_SNAPSHOT_BYTES),
                        Ok(Err((code, msg))) => grpc_web_err_body(code, &msg),
                        Err(_) => grpc_web_err_body(13, "room actor closed"),
                    }
                }
                Err(err) => grpc_web_err_body(3, &err.to_string()),
            }
        }
        p if p == UnaryMethod::Submit.path() => {
            match wire::CommandBatch::decode(req_bytes.as_slice()) {
                Ok(batch) => {
                    let (reply, rx) = oneshot::channel();
                    let _ = room.tx.send(RoomCmd::GrpcSubmit { batch, reply });
                    match rx.await {
                        Ok(Ok(res)) => grpc_web_ok_body(&res, MAX_COMMAND_BYTES),
                        Ok(Err((code, msg))) => grpc_web_err_body(code, &msg),
                        Err(_) => grpc_web_err_body(13, "room actor closed"),
                    }
                }
                Err(err) => grpc_web_err_body(3, &err.to_string()),
            }
        }
        p if p == UnaryMethod::GetChanges.path() => {
            match wire::ChangesRequest::decode(req_bytes.as_slice()) {
                Ok(request) => {
                    let (reply, rx) = oneshot::channel();
                    let _ = room.tx.send(RoomCmd::GrpcGetChanges { request, reply });
                    match rx.await {
                        Ok(Ok(resp)) => grpc_web_ok_body(&resp, MAX_UNARY_SNAPSHOT_BYTES),
                        Ok(Err((code, msg))) => grpc_web_err_body(code, &msg),
                        Err(_) => grpc_web_err_body(13, "room actor closed"),
                    }
                }
                Err(err) => grpc_web_err_body(3, &err.to_string()),
            }
        }
        _ => grpc_web_err_body(12, "unknown method"),
    };

    write_grpc_web_http_response(&mut stream, &response_body).await;
}

/// Real HTTP/1.1 loopback gRPC-Web unary client using
/// `grpc_web::{encode_unary_request, decode_unary_response}`.
async fn grpc_web_call<Req, Resp>(
    addr: SocketAddr,
    method: UnaryMethod,
    request: &Req,
    max_response_bytes: usize,
) -> Result<(Resp, GrpcStatus), TransportError>
where
    Req: prost::Message,
    Resp: prost::Message + Default,
{
    let framed_req = encode_unary_request(request, MAX_COMMAND_BYTES)?;
    let mut stream = TcpStream::connect(addr)
        .await
        .map_err(|e| TransportError::Connect(e.to_string()))?;

    let http_head = format!(
        "POST {} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: {GRPC_WEB_CONTENT_TYPE}\r\nAccept: {GRPC_WEB_CONTENT_TYPE}\r\nX-Grpc-Web: 1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        method.path(),
        framed_req.len()
    );
    stream
        .write_all(http_head.as_bytes())
        .await
        .map_err(|e| TransportError::Send(e.to_string()))?;
    stream
        .write_all(&framed_req)
        .await
        .map_err(|e| TransportError::Send(e.to_string()))?;
    stream
        .flush()
        .await
        .map_err(|e| TransportError::Send(e.to_string()))?;

    let mut raw = Vec::new();
    stream
        .read_to_end(&mut raw)
        .await
        .map_err(|e| TransportError::Connect(e.to_string()))?;

    let header_end = find_header_end(&raw)
        .ok_or_else(|| TransportError::Decode("incomplete HTTP/1.1 response".into()))?;
    let head_str = std::str::from_utf8(&raw[..header_end])
        .map_err(|e| TransportError::Decode(e.to_string()))?
        .replace("\r\n", "\n");
    let mut lines = head_str.split('\n');
    let status_line = lines
        .next()
        .ok_or_else(|| TransportError::Decode("missing HTTP status line".into()))?;
    assert!(
        status_line.starts_with("HTTP/1.1 200"),
        "expected HTTP 200, got {status_line}"
    );

    let mut hdr_status = None;
    let mut hdr_message = None;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            if key == "grpc-status" {
                hdr_status = v.trim().parse::<u32>().ok();
            } else if key == "grpc-message" {
                hdr_message = Some(v.trim().to_owned());
            }
        }
    }

    let body = &raw[header_end + 4..];
    decode_unary_response(body, hdr_status, hdr_message.as_deref(), max_response_bytes)
}

// ---------------------------------------------------------------------------
// Local client state helpers
// ---------------------------------------------------------------------------

fn open_room_req(diag_id: DiagramId) -> wire::OpenRoomRequest {
    wire::OpenRoomRequest {
        diagram_id: uuid_to_bytes(diag_id.as_uuid()),
        protocol_major: PROTOCOL_MAJOR,
        protocol_minor: PROTOCOL_MINOR,
        last_revision: 0,
        capability_mask: ALL_CAPS,
    }
}

fn decode_snapshot_diagram(snap: &wire::SnapshotResponse) -> Diagram {
    let Some(wire::snapshot_response::Payload::Document(doc_bytes)) = &snap.payload else {
        panic!("expected full Document payload in SnapshotResponse");
    };
    let digest = Sha256::digest(doc_bytes);
    assert_eq!(
        snap.sha256.as_slice(),
        digest.as_slice(),
        "snapshot SHA-256 must match payload bytes"
    );
    let wire_doc = wire::Document::decode(doc_bytes.as_slice()).expect("decode wire::Document");
    Diagram::try_from(wire_doc).expect("convert wire::Document to Diagram")
}

fn apply_committed_batch(local: &mut Diagram, commit: &wire::CommittedBatch) {
    let event = engine_api::committed_batch_from_wire(commit.clone())
        .expect("decode CommittedBatch into engine event");
    engine_api::apply_operations(local, &event.operations)
        .expect("apply committed operations to local diagram");
    let computed = canonical_hash(local);
    assert_eq!(
        commit.state_hash.as_slice(),
        computed.as_slice(),
        "local canonical_hash must match authoritative state_hash at revision {}",
        commit.revision
    );
}

fn rename_batch(
    diag_id: DiagramId,
    command_id: Uuid,
    base_revision: u64,
    entity_id: EntityId,
    new_name: &str,
) -> wire::CommandBatch {
    wire::CommandBatch {
        diagram_id: uuid_to_bytes(diag_id.as_uuid()),
        command_id: uuid_to_bytes(command_id),
        base_revision,
        operations: vec![wire::Operation {
            kind: Some(wire::operation::Kind::RenameEntity(wire::RenameEntity {
                entity_id: uuid_to_bytes(entity_id.as_uuid()),
                name: new_name.to_owned(),
            })),
        }],
        preconditions: vec![],
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn ws_two_clients_converge_with_commits_presence_and_canonical_hash() {
    let gateway = TestGateway::start(fixture_diagram()).await;
    let url = gateway.ws_url(diagram_id());

    // Connect 2 concurrent WsTransport clients to the same room.
    let client_a = WsTransport::new();
    let client_b = WsTransport::new();

    let (session_a, session_b) = tokio::time::timeout(IO_TIMEOUT, async {
        tokio::join!(
            client_a.connect(OpenRoom {
                url: url.clone(),
                request: open_room_req(diagram_id()),
            }),
            client_b.connect(OpenRoom {
                url: url.clone(),
                request: open_room_req(diagram_id()),
            })
        )
    })
    .await
    .expect("connect timeout");

    let session_a = session_a.expect("client_a connects");
    let session_b = session_b.expect("client_b connects");
    assert!(session_a.response.snapshot_required);
    assert!(session_b.response.snapshot_required);

    let mut diagram_a = decode_snapshot_diagram(session_a.snapshot.as_ref().expect("snap A"));
    let mut diagram_b = decode_snapshot_diagram(session_b.snapshot.as_ref().expect("snap B"));
    let (init_rev, init_hash) = gateway.room_revision_and_hash().await;
    assert_eq!(init_rev, 0);
    assert_eq!(canonical_hash(&diagram_a), init_hash);
    assert_eq!(canonical_hash(&diagram_b), init_hash);

    let mut events_a = client_a.events();
    let mut events_b = client_b.events();

    // Exchange presence/cursor updates in both directions.
    client_a
        .send(wire::ClientEnvelope {
            body: Some(ClientBody::Presence(wire::Presence {
                sequence: 1,
                cursor: Some(wire::Cursor {
                    x: 120,
                    y: 240,
                    visible: true,
                }),
                selection: vec![uuid_to_bytes(users_id().as_uuid())],
                drag_preview: None,
            })),
        })
        .await
        .expect("client_a sends presence");

    client_b
        .send(wire::ClientEnvelope {
            body: Some(ClientBody::Presence(wire::Presence {
                sequence: 1,
                cursor: Some(wire::Cursor {
                    x: 300,
                    y: 450,
                    visible: true,
                }),
                selection: vec![uuid_to_bytes(orders_id().as_uuid())],
                drag_preview: None,
            })),
        })
        .await
        .expect("client_b sends presence");

    // Submit 2 concurrent commands from base_revision 0 (distinct entities so
    // the real sqlly-diagram-engine automatically rebases the second batch),
    // plus a 3rd follow-up rename on `users`.
    let cmd_a1 = det_uuid(1001);
    let cmd_b1 = det_uuid(1002);
    let cmd_a2 = det_uuid(1003);

    client_a
        .send(wire::ClientEnvelope {
            body: Some(ClientBody::Command(rename_batch(
                diagram_id(),
                cmd_a1,
                0,
                users_id(),
                "customers",
            ))),
        })
        .await
        .expect("client_a submits rename");

    client_b
        .send(wire::ClientEnvelope {
            body: Some(ClientBody::Command(rename_batch(
                diagram_id(),
                cmd_b1,
                0,
                orders_id(),
                "invoices",
            ))),
        })
        .await
        .expect("client_b submits rename");

    // Drive both event streams until both clients have seen each other's
    // live cursor presence AND the first 2 commits.
    let mut rev_a = 0u64;
    let mut rev_b = 0u64;
    let mut a_saw_b_cursor = false;
    let mut b_saw_a_cursor = false;

    tokio::time::timeout(IO_TIMEOUT, async {
        while rev_a < 2 || rev_b < 2 || !a_saw_b_cursor || !b_saw_a_cursor {
            tokio::select! {
                Some(item) = events_a.next(), if rev_a < 2 || !a_saw_b_cursor => {
                    let env = item.expect("client_a valid server envelope");
                    match env.body {
                        Some(ServerBody::Commit(commit)) => {
                            apply_committed_batch(&mut diagram_a, &commit);
                            rev_a = commit.revision;
                        }
                        Some(ServerBody::Presence(ev)) => {
                            if ev.session_id == session_b.response.session_id
                                && let Some(p) = ev.presence
                                && let Some(c) = p.cursor
                                && c.x == 300
                                && c.y == 450
                                && c.visible
                            {
                                a_saw_b_cursor = true;
                            }
                        }
                        _ => {}
                    }
                }
                Some(item) = events_b.next(), if rev_b < 2 || !b_saw_a_cursor => {
                    let env = item.expect("client_b valid server envelope");
                    match env.body {
                        Some(ServerBody::Commit(commit)) => {
                            apply_committed_batch(&mut diagram_b, &commit);
                            rev_b = commit.revision;
                        }
                        Some(ServerBody::Presence(ev)) => {
                            if ev.session_id == session_a.response.session_id
                                && let Some(p) = ev.presence
                                && let Some(c) = p.cursor
                                && c.x == 120
                                && c.y == 240
                                && c.visible
                            {
                                b_saw_a_cursor = true;
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
    })
    .await
    .expect("presence + first 2 commits timeout");

    assert!(a_saw_b_cursor, "client_a must receive client_b's cursor");
    assert!(b_saw_a_cursor, "client_b must receive client_a's cursor");

    // Submit a 3rd command from rev 2 and verify both clients converge at rev 3.
    client_a
        .send(wire::ClientEnvelope {
            body: Some(ClientBody::Command(rename_batch(
                diagram_id(),
                cmd_a2,
                2,
                users_id(),
                "accounts",
            ))),
        })
        .await
        .expect("client_a submits follow-up rename");

    tokio::time::timeout(IO_TIMEOUT, async {
        while rev_a < 3 || rev_b < 3 {
            tokio::select! {
                Some(item) = events_a.next(), if rev_a < 3 => {
                    if let Some(ServerBody::Commit(commit)) = item.expect("env a").body {
                        apply_committed_batch(&mut diagram_a, &commit);
                        rev_a = commit.revision;
                    }
                }
                Some(item) = events_b.next(), if rev_b < 3 => {
                    if let Some(ServerBody::Commit(commit)) = item.expect("env b").body {
                        apply_committed_batch(&mut diagram_b, &commit);
                        rev_b = commit.revision;
                    }
                }
            }
        }
    })
    .await
    .expect("3rd commit convergence timeout");

    let (room_rev, room_hash) = gateway.room_revision_and_hash().await;
    assert_eq!(room_rev, 3);
    assert_eq!(rev_a, 3);
    assert_eq!(rev_b, 3);
    assert_eq!(canonical_hash(&diagram_a), room_hash);
    assert_eq!(canonical_hash(&diagram_b), room_hash);
    assert_eq!(diagram_a.entities[&users_id()].name, "accounts");
    assert_eq!(diagram_b.entities[&users_id()].name, "accounts");
    assert_eq!(diagram_a.entities[&orders_id()].name, "invoices");
    assert_eq!(diagram_b.entities[&orders_id()].name, "invoices");

    client_a.close().await.expect("close client_a");
    client_b.close().await.expect("close client_b");
}

#[tokio::test]
async fn ws_gateway_and_client_reject_text_frames() {
    // Part A: Client sends a text frame to the real gateway; gateway must
    // reject it with a Close frame and leave room state untouched.
    let gateway = TestGateway::start(fixture_diagram()).await;
    let url = gateway.ws_url(diagram_id());

    let mut req = url.into_client_request().expect("ws client request");
    req.headers_mut().insert(
        SEC_WEBSOCKET_PROTOCOL,
        SUBPROTOCOL.parse().expect("subprotocol header"),
    );
    let (mut raw_ws, _resp) = tokio_tungstenite::connect_async(req)
        .await
        .expect("raw ws connect");

    // Complete handshake normally.
    raw_ws
        .send(Message::Binary(
            open_room_req(diagram_id()).encode_to_vec().into(),
        ))
        .await
        .expect("send OpenRoomRequest");
    // Drain OpenRoomResponse + SnapshotResponse.
    let _open = raw_ws.next().await.expect("open resp").expect("ok");
    let _snap = raw_ws.next().await.expect("snap resp").expect("ok");

    // Send illegal text frame.
    raw_ws
        .send(Message::Text("{\"illegal\":\"text\"}".into()))
        .await
        .expect("send text frame");

    let next_frame = tokio::time::timeout(IO_TIMEOUT, raw_ws.next())
        .await
        .expect("gateway close timeout");
    match next_frame {
        Some(Ok(Message::Close(Some(frame)))) => {
            assert_eq!(frame.code, CloseCode::Unsupported);
        }
        Some(Ok(Message::Close(None))) | None => {}
        other => panic!("expected gateway to close on text frame, got {other:?}"),
    }

    let (rev, _) = gateway.room_revision_and_hash().await;
    assert_eq!(rev, 0, "rejected text frame must not mutate room");

    // Part B: Server sends a text frame to `WsTransport`; client must reject
    // with `TransportError::TextFrame`.
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind rogue server");
    let rogue_url = format!(
        "ws://{}/api/diagram/v1/rooms/1/stream",
        listener.local_addr().expect("rogue addr")
    );
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept rogue client");
        #[allow(clippy::result_large_err)]
        let cb = |req: &ServerRequest, mut resp: ServerResponse| {
            if let Some(val) = req.headers().get(SEC_WEBSOCKET_PROTOCOL) {
                resp.headers_mut()
                    .insert(SEC_WEBSOCKET_PROTOCOL, val.clone());
            }
            Ok(resp)
        };
        let mut ws = tokio_tungstenite::accept_hdr_async(stream, cb)
            .await
            .expect("upgrade rogue");
        let _ = ws.next().await; // OpenRoomRequest
        let open_resp = wire::OpenRoomResponse {
            session_id: vec![9u8; 16],
            revision: 0,
            snapshot_required: false,
            ..Default::default()
        };
        let _ = ws
            .send(Message::Binary(open_resp.encode_to_vec().into()))
            .await;
        // Now violate Spec §6.3 by sending a text frame.
        let _ = ws.send(Message::Text("not-protobuf".into())).await;
    });

    let transport = WsTransport::new();
    let _session = transport
        .connect(OpenRoom {
            url: rogue_url,
            request: open_room_req(diagram_id()),
        })
        .await
        .expect("handshake succeeds");

    let mut events = transport.events();
    let err = tokio::time::timeout(IO_TIMEOUT, events.next())
        .await
        .expect("events timeout")
        .expect("stream item")
        .expect_err("text frame must error");
    assert!(
        matches!(err, TransportError::TextFrame),
        "expected TransportError::TextFrame, got {err:?}"
    );
}

#[tokio::test]
async fn grpc_web_unary_endpoints_round_trip_against_same_room_and_notify_ws_client() {
    let gateway = TestGateway::start(fixture_diagram()).await;

    // Connect a live WebSocket client to the SAME room so we verify gRPC-Web
    // unary mutations broadcast to realtime WebSocket subscribers too.
    let ws_client = WsTransport::new();
    let ws_session = ws_client
        .connect(OpenRoom {
            url: gateway.ws_url(diagram_id()),
            request: open_room_req(diagram_id()),
        })
        .await
        .expect("ws client connects");
    let mut ws_diagram =
        decode_snapshot_diagram(ws_session.snapshot.as_ref().expect("ws initial snapshot"));
    let mut ws_events = ws_client.events();

    // 1. Unary OpenRoom over HTTP/1.1 gRPC-Web.
    let (open_resp, open_status): (wire::OpenRoomResponse, GrpcStatus) = grpc_web_call(
        gateway.addr,
        UnaryMethod::OpenRoom,
        &open_room_req(diagram_id()),
        MAX_COMMAND_BYTES,
    )
    .await
    .expect("gRPC-Web OpenRoom");
    assert!(open_status.is_ok());
    assert_eq!(open_resp.revision, 0);
    assert!(open_resp.snapshot_required);
    assert_eq!(open_resp.session_id.len(), 16);

    // 2. Unary GetSnapshot over HTTP/1.1 gRPC-Web.
    let snap_req = wire::SnapshotRequest {
        diagram_id: uuid_to_bytes(diagram_id().as_uuid()),
        page_size: 0,
        page_token: None,
    };
    let (snap_resp, snap_status): (wire::SnapshotResponse, GrpcStatus) = grpc_web_call(
        gateway.addr,
        UnaryMethod::GetSnapshot,
        &snap_req,
        MAX_UNARY_SNAPSHOT_BYTES,
    )
    .await
    .expect("gRPC-Web GetSnapshot");
    assert!(snap_status.is_ok());
    assert_eq!(snap_resp.revision, 0);
    let snap_diagram = decode_snapshot_diagram(&snap_resp);
    let (_, init_hash) = gateway.room_revision_and_hash().await;
    assert_eq!(canonical_hash(&snap_diagram), init_hash);

    // 3. Unary Submit over HTTP/1.1 gRPC-Web (rename `users` -> `accounts`).
    let submit_cmd_id = det_uuid(2001);
    let batch = rename_batch(diagram_id(), submit_cmd_id, 0, users_id(), "accounts");
    let (submit_resp, submit_status): (wire::CommandResult, GrpcStatus) =
        grpc_web_call(gateway.addr, UnaryMethod::Submit, &batch, MAX_COMMAND_BYTES)
            .await
            .expect("gRPC-Web Submit");
    assert!(submit_status.is_ok());
    assert_eq!(submit_resp.revision, 1);
    assert_eq!(
        submit_resp.result,
        Some(wire::command_result::Result::Accepted(true))
    );

    // Verify the live WebSocket client receives the commit broadcast from the
    // gRPC-Web Submit and converges to the exact same canonical hash.
    let ws_commit = tokio::time::timeout(IO_TIMEOUT, async {
        loop {
            let env = ws_events
                .next()
                .await
                .expect("ws stream open")
                .expect("valid ws envelope");
            if let Some(ServerBody::Commit(commit)) = env.body {
                break commit;
            }
        }
    })
    .await
    .expect("ws commit broadcast timeout");
    assert_eq!(ws_commit.revision, 1);
    apply_committed_batch(&mut ws_diagram, &ws_commit);

    let (room_rev, room_hash) = gateway.room_revision_and_hash().await;
    assert_eq!(room_rev, 1);
    assert_eq!(canonical_hash(&ws_diagram), room_hash);

    // 4. Unary GetChanges over HTTP/1.1 gRPC-Web.
    let changes_req = wire::ChangesRequest {
        diagram_id: uuid_to_bytes(diagram_id().as_uuid()),
        after_revision: 0,
        limit: 10,
    };
    let (changes_resp, changes_status): (wire::ChangesResponse, GrpcStatus) = grpc_web_call(
        gateway.addr,
        UnaryMethod::GetChanges,
        &changes_req,
        MAX_UNARY_SNAPSHOT_BYTES,
    )
    .await
    .expect("gRPC-Web GetChanges");
    assert!(changes_status.is_ok());
    assert!(!changes_resp.snapshot_required);
    assert_eq!(changes_resp.events.len(), 1);
    assert_eq!(changes_resp.events[0].revision, 1);
    assert_eq!(
        changes_resp.events[0].state_hash.as_slice(),
        room_hash.as_slice()
    );

    // 5. Unary GetSnapshot at revision 1 reflects the committed rename.
    let (snap_resp_v1, snap_status_v1): (wire::SnapshotResponse, GrpcStatus) = grpc_web_call(
        gateway.addr,
        UnaryMethod::GetSnapshot,
        &snap_req,
        MAX_UNARY_SNAPSHOT_BYTES,
    )
    .await
    .expect("gRPC-Web GetSnapshot v1");
    assert!(snap_status_v1.is_ok());
    assert_eq!(snap_resp_v1.revision, 1);
    let snap_diagram_v1 = decode_snapshot_diagram(&snap_resp_v1);
    assert_eq!(snap_diagram_v1.entities[&users_id()].name, "accounts");
    assert_eq!(canonical_hash(&snap_diagram_v1), room_hash);

    // 6. Error path: GetSnapshot for a non-existent diagram returns gRPC status 5 (NOT_FOUND).
    let bad_snap_req = wire::SnapshotRequest {
        diagram_id: uuid_to_bytes(det_uuid(999_999)),
        page_size: 0,
        page_token: None,
    };
    let err: TransportError = grpc_web_call::<_, wire::SnapshotResponse>(
        gateway.addr,
        UnaryMethod::GetSnapshot,
        &bad_snap_req,
        MAX_UNARY_SNAPSHOT_BYTES,
    )
    .await
    .expect_err("unknown diagram must return gRPC error");
    assert!(
        matches!(
            err,
            TransportError::GrpcStatus { code: 5, ref message } if message == "diagram not found"
        ),
        "expected NOT_FOUND (5), got {err:?}"
    );

    ws_client.close().await.expect("close ws client");
    let _ = grpc_web::FLAG_DATA;
}
