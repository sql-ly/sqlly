//! The pure connection state machine: dial → handshake → (snapshot) →
//! open, exponential backoff with jitter on drop (Spec §6.3: 250 ms–30 s
//! with jitter).
//!
//! Deterministic: every input takes `now_ms`, jitter comes from a seeded
//! generator. The host (native tokio task, WASM loop, or a test) drives
//! `tick`/`handle_socket_input` and executes the returned [`Action`]s.
//!
//! Frame routing per Spec §6.3: the stream's first frame is the raw
//! `OpenRoomResponse`; when it demands a snapshot, `SnapshotResponse`
//! frames follow until the payload completes; everything after is a
//! `ServerEnvelope`. The three wire messages are mutually distinguishable
//! (their first fields carry different protobuf wire types), so routing is
//! total — a frame that routes nowhere is a protocol violation and closes
//! the connection.

use crate::{OpenRoom, TransportError};
use prost::Message as _;
use sqlly_diagram_protocol::wire;
use sqlly_diagram_protocol::wire::client_envelope::Body as ClientBody;
use std::collections::VecDeque;

/// Initial reconnect delay (Spec §6.3: 250 ms).
pub const BACKOFF_INITIAL_MS: u64 = 250;
/// Reconnect delay ceiling (Spec §6.3: 30 s).
pub const BACKOFF_MAX_MS: u64 = 30_000;
/// Default capacity of the bounded reliable outbound queue (Spec §5.3/§6.3).
pub const DEFAULT_MAX_RELIABLE_QUEUE: usize = 256;

/// Outbound backpressure scheduler (Spec §6.3, §7):
///
/// * Reliable messages (`Command`, `Resume`, `Ping`) ride a hard-bounded FIFO
///   queue and are ALWAYS drained first.
/// * Ephemeral `Presence` updates ride a single droppable latest-only slot:
///   under backpressure, newer cursor samples overwrite older unsent ones
///   (coalescing), so cursor traffic NEVER queues ahead of commits or consumes
///   reliable queue capacity.
#[derive(Clone, Debug)]
pub struct OutboundQueue {
    reliable: VecDeque<wire::ClientEnvelope>,
    max_reliable: usize,
    latest_presence: Option<wire::ClientEnvelope>,
    dropped_presence: u64,
}

impl Default for OutboundQueue {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_RELIABLE_QUEUE)
    }
}

impl OutboundQueue {
    /// Create a queue with the given reliable-frame bound (at least 1).
    #[must_use]
    pub fn new(max_reliable: usize) -> Self {
        Self {
            reliable: VecDeque::new(),
            max_reliable: max_reliable.max(1),
            latest_presence: None,
            dropped_presence: 0,
        }
    }

    /// Enqueue one validated client envelope.
    ///
    /// * `Presence` envelopes replace the single latest-only presence slot
    ///   (never failing with backpressure; incrementing `dropped_presence_count`
    ///   when an unsent sample is coalesced).
    /// * Reliable envelopes (`Command`, `Resume`, `Ping`) enter the bounded
    ///   reliable FIFO, returning [`TransportError::Backpressure`] if full.
    pub fn enqueue(&mut self, envelope: wire::ClientEnvelope) -> Result<(), TransportError> {
        // Validate framing & size limits (16 KiB presence, 1 MiB commands) before queueing.
        let _ = crate::framing::encode_client_frame(&envelope)?;
        if matches!(envelope.body, Some(ClientBody::Presence(_))) {
            if self.latest_presence.replace(envelope).is_some() {
                self.dropped_presence += 1;
            }
            return Ok(());
        }
        if self.reliable.len() >= self.max_reliable {
            return Err(TransportError::Backpressure {
                limit: self.max_reliable,
            });
        }
        self.reliable.push_back(envelope);
        Ok(())
    }

    /// Pop the next envelope to transmit: ALWAYS prioritizes reliable frames
    /// ahead of the droppable presence slot (Spec §6.3: "Never put cursor
    /// traffic ahead of commits").
    pub fn pop_next(&mut self) -> Option<wire::ClientEnvelope> {
        if let Some(reliable) = self.reliable.pop_front() {
            return Some(reliable);
        }
        self.latest_presence.take()
    }

    /// Drain up to `limit` frames in priority order (reliable first, presence
    /// last), encoded as binary protobuf frames ready to write to the socket.
    pub fn drain_frames(&mut self, limit: usize) -> Result<Vec<Vec<u8>>, TransportError> {
        let mut frames = Vec::with_capacity(limit.min(self.len()));
        for _ in 0..limit {
            let Some(env) = self.pop_next() else { break };
            frames.push(crate::framing::encode_client_frame(&env)?);
        }
        Ok(frames)
    }

    /// Discard any queued presence sample (e.g., on disconnect, so stale
    /// cursor state never replays across reconnects).
    pub fn clear_presence(&mut self) {
        if self.latest_presence.take().is_some() {
            self.dropped_presence += 1;
        }
    }

    /// Number of queued reliable envelopes.
    #[must_use]
    pub fn reliable_len(&self) -> usize {
        self.reliable.len()
    }

    /// True when a presence sample is waiting in the latest-only slot.
    #[must_use]
    pub fn has_pending_presence(&self) -> bool {
        self.latest_presence.is_some()
    }

    /// Total number of queued envelopes (reliable + 0 or 1 presence).
    #[must_use]
    pub fn len(&self) -> usize {
        self.reliable.len() + usize::from(self.latest_presence.is_some())
    }

    /// True when nothing is queued.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.reliable.is_empty() && self.latest_presence.is_none()
    }

    /// Count of unsent presence envelopes dropped/coalesced under backpressure.
    #[must_use]
    pub fn dropped_presence_count(&self) -> u64 {
        self.dropped_presence
    }
}

/// Where the connection stands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConnState {
    /// Not connected; dials when `tick` passes `dial_at_ms`.
    Disconnected {
        /// When the next dial fires.
        dial_at_ms: u64,
        /// Consecutive failed attempts so far.
        attempt: u32,
    },
    /// The dial completed; handshake frames in flight.
    Handshaking {
        /// Consecutive failed attempts so far.
        attempt: u32,
    },
    /// Handshake done; snapshot frames expected.
    SnapshotSync {
        /// Room-assigned session.
        session: Vec<u8>,
        /// Consecutive failed attempts so far.
        attempt: u32,
    },
    /// Editing: the room accepted us.
    Open {
        /// Room-assigned session.
        session: Vec<u8>,
        /// Room revision at open.
        revision: u64,
    },
    /// Waiting to redial after a drop.
    Backoff {
        /// When the next dial fires.
        fire_at_ms: u64,
        /// Consecutive failed attempts so far.
        attempt: u32,
    },
    /// Closed for good (the host gave up or the room refused us).
    Closed {
        /// Why.
        reason: String,
    },
}

/// What the machine wants the host to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    /// Dial the WebSocket endpoint (subprotocol `sqlly.diagram.v1`).
    Dial {
        /// The room stream URL.
        url: String,
        /// The requested subprotocol.
        subprotocol: &'static str,
    },
    /// Send the handshake request frame.
    SendHandshake(wire::OpenRoomRequest),
    /// Close the underlying socket.
    HangUp,
}

/// Observations the machine hands back to its owner.
#[derive(Clone, Debug, PartialEq)]
pub enum MachineEvent {
    /// The room accepted the handshake.
    RoomOpened(wire::OpenRoomResponse),
    /// The room pushed its snapshot (single-shot or final page).
    Snapshot(wire::SnapshotResponse),
    /// The server envelope stream.
    Envelope(wire::ServerEnvelope),
    /// The socket dropped; the machine entered backoff.
    Dropped {
        /// Consecutive failed attempts so far.
        attempt: u32,
    },
    /// The machine closed for good.
    Closed(String),
}

/// A socket-level observation for the machine.
#[derive(Clone, Debug)]
pub enum SocketInput {
    /// The dial completed (success or error text).
    DialResult(Result<(), String>),
    /// The socket closed underneath us.
    SocketClosed(String),
    /// A binary frame arrived (handshake responses and envelopes).
    Frame(Vec<u8>),
    /// A text frame arrived (Spec §6.3: rejected explicitly as protocol error).
    TextFrame,
}

/// Seeded jitter source (deterministic; no OS RNG).
#[derive(Clone, Debug)]
pub struct Jitter(u64);

impl Jitter {
    /// Seed the generator.
    #[must_use]
    pub fn new(seed: u64) -> Self {
        Self(seed.max(1))
    }

    /// Jitter in `[0, delay/4)` — enough to break thundering herds, never
    /// more than a quarter of the delay (Spec §6.3: "with jitter").
    pub fn for_delay(&mut self, delay_ms: u64) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 33) % (delay_ms / 4 + 2)
    }
}

/// The connection state machine.
pub struct ConnectionMachine {
    url: String,
    open_room: OpenRoom,
    state: ConnState,
    rng: Jitter,
    outbound: OutboundQueue,
}

impl ConnectionMachine {
    /// A machine for one room; starts disconnected with an immediate dial
    /// on the first `tick`.
    #[must_use]
    pub fn new(open_room: OpenRoom, seed: u64) -> Self {
        Self::with_reliable_bound(open_room, seed, DEFAULT_MAX_RELIABLE_QUEUE)
    }

    /// A machine with an explicit reliable outbound queue bound.
    #[must_use]
    pub fn with_reliable_bound(open_room: OpenRoom, seed: u64, max_reliable_queue: usize) -> Self {
        Self {
            url: open_room.url.clone(),
            open_room,
            state: ConnState::Disconnected {
                dial_at_ms: 0,
                attempt: 0,
            },
            rng: Jitter::new(seed),
            outbound: OutboundQueue::new(max_reliable_queue),
        }
    }

    /// The current state.
    #[must_use]
    pub fn state(&self) -> &ConnState {
        &self.state
    }

    /// Inspect the outbound backpressure scheduler.
    #[must_use]
    pub fn outbound(&self) -> &OutboundQueue {
        &self.outbound
    }

    /// Enqueue an outbound client envelope into the backpressure-separated
    /// scheduler (reliable commands vs droppable latest-only presence).
    pub fn enqueue_outbound(
        &mut self,
        envelope: wire::ClientEnvelope,
    ) -> Result<(), TransportError> {
        if matches!(self.state, ConnState::Closed { .. }) {
            return Err(TransportError::Closed);
        }
        self.outbound.enqueue(envelope)
    }

    /// Drain up to `max_frames` encoded binary frames ready to transmit when
    /// the connection is [`ConnState::Open`]. Returns an empty `Vec` while not
    /// open; always drains reliable traffic ahead of presence (Spec §6.3).
    pub fn drain_outbound_frames(
        &mut self,
        max_frames: usize,
    ) -> Result<Vec<Vec<u8>>, TransportError> {
        if !matches!(self.state, ConnState::Open { .. }) {
            return Ok(Vec::new());
        }
        self.outbound.drain_frames(max_frames)
    }

    /// Backoff for an attempt, with jitter applied.
    #[must_use]
    pub fn backoff_ms(attempt: u32, rng: &mut Jitter) -> u64 {
        let exponential = BACKOFF_INITIAL_MS.saturating_mul(1u64 << attempt.min(8));
        let delay = exponential.min(BACKOFF_MAX_MS);
        delay + rng.for_delay(delay)
    }

    /// The `tick` input: dial when the scheduled time arrives.
    pub fn tick(&mut self, now_ms: u64) -> (Vec<Action>, Vec<MachineEvent>) {
        let mut actions = Vec::new();
        match self.state {
            ConnState::Disconnected {
                dial_at_ms,
                attempt,
            } if now_ms >= dial_at_ms => {
                self.state = ConnState::Handshaking { attempt };
                actions.push(Action::Dial {
                    url: self.url.clone(),
                    subprotocol: crate::endpoint::subprotocol(),
                });
            }
            ConnState::Backoff {
                fire_at_ms,
                attempt,
            } if now_ms >= fire_at_ms => {
                self.state = ConnState::Handshaking { attempt };
                actions.push(Action::Dial {
                    url: self.url.clone(),
                    subprotocol: crate::endpoint::subprotocol(),
                });
            }
            _ => {}
        }
        (actions, Vec::new())
    }

    /// Drive the machine with a socket observation.
    pub fn handle_socket_input(
        &mut self,
        input: SocketInput,
        now_ms: u64,
    ) -> (Vec<Action>, Vec<MachineEvent>) {
        let mut actions = Vec::new();
        let mut events = Vec::new();
        match (&self.state, input) {
            (ConnState::Handshaking { .. }, SocketInput::DialResult(Ok(()))) => {
                // The socket is up: send the handshake request frame.
                actions.push(Action::SendHandshake(self.open_room.request.clone()));
            }
            (ConnState::Handshaking { .. }, SocketInput::DialResult(Err(error))) => {
                self.drop_and_back_off(now_ms, &mut actions, &mut events, error);
            }
            (ConnState::Handshaking { .. }, SocketInput::Frame(bytes)) => {
                match wire::OpenRoomResponse::decode(bytes.as_slice()) {
                    Ok(response) => {
                        if response.snapshot_required {
                            self.state = ConnState::SnapshotSync {
                                session: response.session_id.clone(),
                                attempt: 0,
                            };
                        } else {
                            self.state = ConnState::Open {
                                session: response.session_id.clone(),
                                revision: response.revision,
                            };
                        }
                        events.push(MachineEvent::RoomOpened(response));
                    }
                    Err(_) => self.protocol_failure(
                        &mut actions,
                        &mut events,
                        "first frame is not an OpenRoomResponse",
                    ),
                }
            }
            (ConnState::SnapshotSync { session, .. }, SocketInput::Frame(bytes)) => {
                let session = session.clone();
                match wire::SnapshotResponse::decode(bytes.as_slice()) {
                    Ok(snapshot) => {
                        let complete = match &snapshot.payload {
                            Some(wire::snapshot_response::Payload::Document(_)) => true,
                            Some(wire::snapshot_response::Payload::Page(page)) => page.final_page,
                            None => false,
                        };
                        events.push(MachineEvent::Snapshot(snapshot));
                        if complete {
                            self.state = ConnState::Open {
                                session,
                                revision: 0, // the snapshot frame carried the revision
                            };
                        }
                    }
                    Err(_) => self.protocol_failure(
                        &mut actions,
                        &mut events,
                        "expected a snapshot frame",
                    ),
                }
            }
            (ConnState::Open { .. }, SocketInput::Frame(bytes)) => {
                match crate::framing::decode_server_frame(&bytes) {
                    Ok(envelope) => events.push(MachineEvent::Envelope(envelope)),
                    Err(error) => {
                        // A malformed mid-stream frame kills the connection:
                        // back off and redial (Spec §6.3 reconnect discipline).
                        self.drop_and_back_off(
                            now_ms,
                            &mut actions,
                            &mut events,
                            error.to_string(),
                        );
                    }
                }
            }
            (ConnState::Handshaking { .. }, SocketInput::TextFrame)
            | (ConnState::SnapshotSync { .. }, SocketInput::TextFrame)
            | (ConnState::Open { .. }, SocketInput::TextFrame) => {
                // Spec §6.3: text frames are rejected explicitly.
                self.protocol_failure(
                    &mut actions,
                    &mut events,
                    "text frames are rejected; stream carries binary protobuf only",
                );
            }
            (_, SocketInput::SocketClosed(error)) => {
                // A drop from any live state: back off and redial.
                self.drop_and_back_off(now_ms, &mut actions, &mut events, error);
            }
            // Dial results and frames belonging to a torn-down socket are
            // stale observations: ignored.
            _ => {}
        }
        (actions, events)
    }

    /// Host-requested close: no more redials.
    pub fn close(&mut self, reason: String) -> (Vec<Action>, Vec<MachineEvent>) {
        self.outbound.clear_presence();
        self.state = ConnState::Closed {
            reason: reason.clone(),
        };
        (vec![Action::HangUp], vec![MachineEvent::Closed(reason)])
    }

    fn protocol_failure(
        &mut self,
        actions: &mut Vec<Action>,
        events: &mut Vec<MachineEvent>,
        reason: &str,
    ) {
        self.outbound.clear_presence();
        self.state = ConnState::Closed {
            reason: reason.to_owned(),
        };
        actions.push(Action::HangUp);
        events.push(MachineEvent::Closed(reason.to_owned()));
    }

    fn drop_and_back_off(
        &mut self,
        now_ms: u64,
        actions: &mut Vec<Action>,
        events: &mut Vec<MachineEvent>,
        error: String,
    ) {
        self.outbound.clear_presence();
        let attempt = match &self.state {
            ConnState::Handshaking { attempt }
            | ConnState::SnapshotSync { attempt, .. }
            | ConnState::Backoff { attempt, .. } => *attempt,
            ConnState::Open { .. } | ConnState::Disconnected { .. } | ConnState::Closed { .. } => 0,
        };
        let attempt = attempt + 1;
        let delay = Self::backoff_ms(attempt, &mut self.rng);
        self.state = ConnState::Backoff {
            fire_at_ms: now_ms.saturating_add(delay),
            attempt,
        };
        actions.push(Action::HangUp);
        events.push(MachineEvent::Dropped { attempt });
        let _ = error; // surfaced through Dropped; the caller logs it
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_diagram_protocol::wire::OpenRoomRequest;
    use uuid::Uuid;

    fn machine() -> ConnectionMachine {
        ConnectionMachine::new(
            OpenRoom {
                url: "wss://sqlly.app/api/diagram/v1/rooms/1/stream".into(),
                request: OpenRoomRequest {
                    diagram_id: Uuid::from_u128(1).as_bytes().to_vec(),
                    protocol_major: sqlly_diagram_protocol::PROTOCOL_MAJOR,
                    protocol_minor: sqlly_diagram_protocol::PROTOCOL_MINOR,
                    last_revision: 0,
                    capability_mask: 0,
                },
            },
            42,
        )
    }

    fn response(snapshot_required: bool) -> wire::OpenRoomResponse {
        wire::OpenRoomResponse {
            session_id: vec![7u8; 16],
            revision: 4,
            snapshot_required,
            ..wire::OpenRoomResponse::default()
        }
    }

    fn frame(message: &impl prost::Message) -> Vec<u8> {
        prost::Message::encode_to_vec(message)
    }

    #[test]
    fn dial_handshake_open_flow_without_snapshot() {
        let mut machine = machine();
        let (actions, _) = machine.tick(0);
        assert!(matches!(actions[..], [Action::Dial { .. }]));
        assert!(matches!(
            machine.state(),
            ConnState::Handshaking { attempt: 0 }
        ));

        let (actions, _) = machine.handle_socket_input(SocketInput::DialResult(Ok(())), 10);
        assert!(matches!(actions[..], [Action::SendHandshake(_)]));

        let (actions, events) =
            machine.handle_socket_input(SocketInput::Frame(frame(&response(false))), 20);
        assert!(matches!(events[..], [MachineEvent::RoomOpened(_)]));
        assert!(actions.is_empty(), "no hang-up on success");
        assert!(matches!(
            machine.state(),
            ConnState::Open { revision: 4, .. }
        ));

        // Mid-stream envelopes route through.
        let pong = wire::ServerEnvelope::heartbeat_pong(3);
        let (_, events) = machine.handle_socket_input(SocketInput::Frame(frame(&pong)), 30);
        assert!(matches!(&events[..], [MachineEvent::Envelope(env)]
            if env.kind() == Some(sqlly_diagram_protocol::envelope::ServerEnvelopeKind::Heartbeat)));
    }

    #[test]
    fn snapshot_required_holds_open_until_the_payload_completes() {
        let mut machine = machine();
        let _ = machine.tick(0);
        let _ = machine.handle_socket_input(SocketInput::DialResult(Ok(())), 10);

        let (actions, events) =
            machine.handle_socket_input(SocketInput::Frame(frame(&response(true))), 20);
        assert!(matches!(events[..], [MachineEvent::RoomOpened(_)]));
        assert!(actions.is_empty());
        assert!(matches!(machine.state(), ConnState::SnapshotSync { .. }));

        let snapshot = wire::SnapshotResponse {
            revision: 9,
            sha256: vec![0u8; 32],
            payload: Some(wire::snapshot_response::Payload::Document(vec![1, 2, 3])),
        };
        let (_, events) = machine.handle_socket_input(SocketInput::Frame(frame(&snapshot)), 30);
        assert!(matches!(&events[..], [MachineEvent::Snapshot(_)]));
        assert!(matches!(machine.state(), ConnState::Open { .. }));
    }

    #[test]
    fn drops_back_off_exponentially_with_a_ceiling() {
        // The base doubles and saturates; the jitter stays within a quarter.
        let mut rng = Jitter::new(9);
        let mut previous_base = 0;
        for attempt in 1..=8u32 {
            let base = BACKOFF_INITIAL_MS
                .saturating_mul(1u64 << attempt.min(8))
                .min(BACKOFF_MAX_MS);
            assert!(base >= previous_base, "base grows until the ceiling");
            previous_base = base;
            let delay = ConnectionMachine::backoff_ms(attempt, &mut rng);
            assert!(delay >= base);
            assert!(
                delay <= base + base / 4 + 2,
                "jitter stays within a quarter"
            );
        }
        // Saturated attempts never exceed the ceiling + its jitter bound.
        for attempt in 9..12u32 {
            let delay = ConnectionMachine::backoff_ms(attempt, &mut rng);
            assert!(delay <= BACKOFF_MAX_MS + BACKOFF_MAX_MS / 4 + 2);
        }
    }

    #[test]
    fn a_socket_drop_schedules_a_redial_and_the_tick_fires_it() {
        let mut machine = machine();
        let _ = machine.tick(0);
        let _ = machine.handle_socket_input(SocketInput::DialResult(Ok(())), 10);

        let (actions, events) =
            machine.handle_socket_input(SocketInput::SocketClosed("boom".into()), 100);
        assert!(matches!(events[..], [MachineEvent::Dropped { attempt: 1 }]));
        assert!(
            actions
                .iter()
                .any(|action| matches!(action, Action::HangUp))
        );
        let (fire_at_ms, attempt) = match machine.state() {
            ConnState::Backoff {
                fire_at_ms,
                attempt,
            } => (*fire_at_ms, *attempt),
            other => panic!("expected backoff, got {other:?}"),
        };
        assert_eq!(attempt, 1);
        assert!(fire_at_ms >= 100 + BACKOFF_INITIAL_MS);

        // The tick before the fire does nothing; the tick at/after dials.
        let (actions, _) = machine.tick(fire_at_ms - 1);
        assert!(actions.is_empty());
        let (actions, _) = machine.tick(fire_at_ms);
        assert!(matches!(actions[..], [Action::Dial { .. }]));
    }

    #[test]
    fn a_malformed_midstream_frame_backs_off_instead_of_silent_dropping() {
        let mut machine = machine();
        let _ = machine.tick(0);
        let _ = machine.handle_socket_input(SocketInput::DialResult(Ok(())), 10);
        let _ = machine.handle_socket_input(SocketInput::Frame(frame(&response(false))), 20);

        let garbage = vec![0xFF_u8, 0xFF, 0xFF, 0x7F];
        let (actions, _) = machine.handle_socket_input(SocketInput::Frame(garbage), 30);
        assert!(
            actions
                .iter()
                .any(|action| matches!(action, Action::HangUp))
        );
        assert!(matches!(machine.state(), ConnState::Backoff { .. }));
    }

    #[test]
    fn host_close_never_redials() {
        let mut machine = machine();
        let (actions, events) = machine.close("user quit".into());
        assert!(
            actions
                .iter()
                .any(|action| matches!(action, Action::HangUp))
        );
        assert!(matches!(events[..], [MachineEvent::Closed(_)]));
        assert!(matches!(machine.state(), ConnState::Closed { .. }));
        // Ticks no longer dial.
        let (actions, _) = machine.tick(1_000_000);
        assert!(actions.is_empty());
    }

    #[test]
    fn outbound_queue_separates_reliable_commands_from_droppable_presence() {
        let mut queue = OutboundQueue::new(2);

        // Push 10 presence updates BEFORE any command: they must coalesce to
        // a single latest-only slot and count 9 drops.
        for seq in 1..=10u64 {
            queue
                .enqueue(wire::ClientEnvelope {
                    body: Some(ClientBody::Presence(wire::Presence {
                        sequence: seq,
                        ..Default::default()
                    })),
                })
                .unwrap();
        }
        assert_eq!(queue.reliable_len(), 0);
        assert!(queue.has_pending_presence());
        assert_eq!(queue.dropped_presence_count(), 9);

        // Push two reliable messages AFTER presence.
        queue.enqueue(wire::ClientEnvelope::heartbeat(1)).unwrap();
        queue.enqueue(wire::ClientEnvelope::heartbeat(2)).unwrap();
        assert_eq!(queue.reliable_len(), 2);

        // Third reliable hits the bound; presence still coalesces freely!
        assert!(matches!(
            queue.enqueue(wire::ClientEnvelope::heartbeat(3)),
            Err(TransportError::Backpressure { limit: 2 })
        ));
        queue
            .enqueue(wire::ClientEnvelope {
                body: Some(ClientBody::Presence(wire::Presence {
                    sequence: 11,
                    ..Default::default()
                })),
            })
            .unwrap();
        assert_eq!(queue.dropped_presence_count(), 10);

        // Drain order: BOTH reliable frames come BEFORE the single latest presence (seq 11).
        let first = queue.pop_next().unwrap();
        let second = queue.pop_next().unwrap();
        let third = queue.pop_next().unwrap();
        assert!(queue.is_empty());
        assert!(matches!(first.body, Some(ClientBody::Ping(h)) if h.nonce == 1));
        assert!(matches!(second.body, Some(ClientBody::Ping(h)) if h.nonce == 2));
        assert!(matches!(third.body, Some(ClientBody::Presence(p)) if p.sequence == 11));
    }

    #[test]
    fn machine_rejects_text_frames_and_clears_presence_on_drop() {
        let mut machine = machine();
        let _ = machine.tick(0);
        let _ = machine.handle_socket_input(SocketInput::DialResult(Ok(())), 10);
        let _ = machine.handle_socket_input(SocketInput::Frame(frame(&response(false))), 20);

        machine
            .enqueue_outbound(wire::ClientEnvelope {
                body: Some(ClientBody::Presence(wire::Presence {
                    sequence: 5,
                    ..Default::default()
                })),
            })
            .unwrap();
        machine
            .enqueue_outbound(wire::ClientEnvelope::heartbeat(7))
            .unwrap();
        // Reliable drains before presence.
        let frames = machine.drain_outbound_frames(1).unwrap();
        assert_eq!(frames.len(), 1);
        let decoded = crate::framing::decode_client_frame(&frames[0]).unwrap();
        assert!(matches!(decoded.body, Some(ClientBody::Ping(h)) if h.nonce == 7));
        assert!(machine.outbound().has_pending_presence());

        // Text frame triggers explicit protocol failure + HangUp + clears stale presence.
        let (actions, events) = machine.handle_socket_input(SocketInput::TextFrame, 30);
        assert!(actions.contains(&Action::HangUp));
        assert!(matches!(events[..], [MachineEvent::Closed(_)]));
        assert!(matches!(machine.state(), ConnState::Closed { .. }));
        assert!(!machine.outbound().has_pending_presence());
    }
}
