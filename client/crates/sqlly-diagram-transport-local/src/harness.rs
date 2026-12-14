//! `LocalRoomHarness`: two-plus clients, one room, **simulated time and
//! links** — the standalone release proof that every local interaction
//! flows through the future shared-room contract (Spec §7).
//!
//! The harness never sleeps: time is an integer clock the test advances;
//! deliveries are scheduled with a simulated per-link latency; drops and
//! reordering come from a seeded deterministic LCG. A test that passes here
//! passes with real latency later — the envelope contract is identical.
//!
//! Unary payloads (`OpenRoomResponse`, `SnapshotResponse`) cross the same
//! link: in production they ride the RPC channel, here they are scheduled
//! deliveries the session consumes in order.

use sqlly_diagram_client::engine_api as client_engine;
use sqlly_diagram_client::{ClientError, ClientEvent, DiagramSession, SessionState};
use sqlly_diagram_model as model;
use sqlly_diagram_model::{ActorId, DiagramId, SessionId};
use sqlly_diagram_protocol::wire;
use sqlly_diagram_room::{Room, RoomConfig, RoomOutput, RoomReducer, SessionJoin};
use std::collections::BTreeMap;

use crate::channel::WireMode;

/// Which direction an in-flight message travels.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum Direction {
    /// Client → room.
    ToRoom,
    /// Room → client.
    ToClient,
}

/// What crosses a link.
#[derive(Clone, Debug)]
pub enum Delivery {
    /// A realtime `ServerEnvelope` (room → client).
    ServerEnvelope(wire::ServerEnvelope),
    /// The `OpenRoom` RPC reply (room → client).
    OpenRoom(wire::OpenRoomResponse),
    /// The `GetSnapshot` RPC reply (room → client).
    Snapshot(wire::SnapshotResponse),
    /// A realtime `ClientEnvelope` (client → room).
    ClientEnvelope(wire::ClientEnvelope),
}

/// Per-link impairment knobs (set per client, changeable mid-test).
#[derive(Clone, Debug)]
pub struct LinkConditions {
    /// One-way simulated latency.
    pub latency_ms: u64,
    /// Probability `[0, 1)` that a message is dropped at send time.
    pub drop_rate: f64,
    /// When true, delivery times jitter so messages reorder.
    pub reorder: bool,
}

impl Default for LinkConditions {
    fn default() -> Self {
        Self {
            latency_ms: 5,
            drop_rate: 0.0,
            reorder: false,
        }
    }
}

/// Deterministic 64-bit LCG (no OS RNG anywhere in the harness).
#[derive(Clone, Debug)]
pub struct Lcg(u64);

impl Lcg {
    /// Seed a generator.
    #[must_use]
    pub fn new(seed: u64) -> Self {
        Self(seed.max(1))
    }

    /// Next raw value.
    pub fn next_u64(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0
    }

    /// Next value in `[0, 1)`.
    pub fn next_f64(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }
}

/// Index of a client inside the harness.
pub type ClientId = usize;

/// A harness client: session + link + observed events.
struct LocalClient {
    actor: ActorId,
    session: DiagramSession,
    link: LinkConditions,
    connected: bool,
    events: Vec<ClientEvent>,
    /// Client-side errors (local rejections).
    errors: Vec<ClientError>,
    /// Room-side refusals (protocol violations on the room boundary).
    room_refusals: Vec<String>,
    /// When true, the harness does not drain this client's room-side outbox,
    /// simulating a stalled socket / send-buffer backpressure.
    outbox_paused: bool,
}

/// Harness counters from a pumping round.
#[derive(Copy, Clone, Default, Debug, PartialEq, Eq)]
pub struct StepReport {
    /// Messages delivered this round.
    pub delivered: usize,
    /// Messages dropped by the link this round.
    pub dropped: usize,
    /// Wire-mode validation failures (must be zero in every passing test).
    pub wire_errors: usize,
}

impl StepReport {
    fn add(&mut self, other: Self) {
        self.delivered += other.delivered;
        self.dropped += other.dropped;
        self.wire_errors += other.wire_errors;
    }
}

/// Two-plus client local harness over one authoritative room.
pub struct LocalRoomHarness {
    room: Room,
    diagram_id: DiagramId,
    make_client_reducer: Box<dyn Fn() -> Box<dyn client_engine::DiagramReducer>>,
    now_ms: u64,
    rng: Lcg,
    wire_mode: WireMode,
    default_link: LinkConditions,
    clients: Vec<LocalClient>,
    in_flight: Vec<Scheduled>,
    delivery_seq: u64,
    id_counter: u128,
}

struct Scheduled {
    deliver_at_ms: u64,
    seq: u64,
    client: ClientId,
    direction: Direction,
    message: Delivery,
}

impl LocalRoomHarness {
    /// Build a harness over `diagram`. `make_room_reducer` builds the
    /// authoritative reducer; `make_client_reducer` builds each client's
    /// pre-check reducer (one instance per participant — the deployment
    /// shape).
    #[must_use]
    pub fn new(
        diagram: model::Diagram,
        make_room_reducer: impl Fn() -> Box<dyn RoomReducer> + 'static,
        make_client_reducer: impl Fn() -> Box<dyn client_engine::DiagramReducer> + 'static,
        config: RoomConfig,
        seed: u64,
        wire_mode: WireMode,
    ) -> Self {
        let diagram_id = diagram.id;
        Self {
            room: Room::new(diagram, (make_room_reducer)(), config),
            diagram_id,
            make_client_reducer: Box::new(make_client_reducer),
            now_ms: 0,
            rng: Lcg::new(seed),
            wire_mode,
            default_link: LinkConditions::default(),
            clients: Vec::new(),
            in_flight: Vec::new(),
            delivery_seq: 0,
            id_counter: 0x1000,
        }
    }

    /// The standard test harness: the room crate's reference reducer for
    /// the room, pass-through reducers for the clients.
    #[must_use]
    pub fn with_test_reducers(
        diagram: model::Diagram,
        config: RoomConfig,
        seed: u64,
        wire_mode: WireMode,
    ) -> Self {
        let (room_reducer, client_reducer) = crate::reducer::test_reducer_pair();
        Self::new(
            diagram,
            room_reducer,
            client_reducer,
            config,
            seed,
            wire_mode,
        )
    }

    /// A harness whose CLIENTS pre-check leniently (pass-through) while the
    /// room keeps the reference reducer — server rejections flow through
    /// the whole stack to the client's rollback path.
    #[must_use]
    pub fn with_lenient_clients(
        diagram: model::Diagram,
        config: RoomConfig,
        seed: u64,
        wire_mode: WireMode,
    ) -> Self {
        let (room_reducer, client_reducer) = crate::reducer::lenient_client_reducer_pair();
        Self::new(
            diagram,
            room_reducer,
            client_reducer,
            config,
            seed,
            wire_mode,
        )
    }

    // -- identity ---------------------------------------------------------------

    /// The diagram id every client binds to.
    #[must_use]
    pub fn diagram_id(&self) -> DiagramId {
        self.diagram_id
    }

    /// The simulated clock.
    #[must_use]
    pub fn now(&self) -> u64 {
        self.now_ms
    }

    /// The wire mode (Direct or RoundTrip).
    #[must_use]
    pub fn wire_mode(&self) -> WireMode {
        self.wire_mode
    }

    fn next_id(&mut self) -> u128 {
        self.id_counter += 1;
        self.id_counter
    }

    // -- client lifecycle -----------------------------------------------------------

    /// Add a client with the `Editor` role and run the open handshake through
    /// the link. The client receives its session id, snapshot (cold open) and
    /// any replay in delivery order.
    pub fn add_client(&mut self, display_name: &str) -> ClientId {
        self.add_client_with_role(display_name, wire::SessionRole::Editor)
    }

    /// Add a client with an explicit [`wire::SessionRole`] and run the open
    /// handshake through the link.
    pub fn add_client_with_role(
        &mut self,
        display_name: &str,
        role: wire::SessionRole,
    ) -> ClientId {
        let index = self.clients.len();
        let actor = ActorId::new(uuid::Uuid::from_u128(0xA000 + self.next_id()));
        let mut session = DiagramSession::new(
            actor,
            display_name,
            (self.make_client_reducer)(),
            sqlly_diagram_client::SessionConfig::default(),
        );
        let request = session.connect_request(self.diagram_id);
        let session_id = SessionId::new(uuid::Uuid::from_u128(0xB000 + self.next_id()));
        let join = SessionJoin {
            session_id,
            actor,
            display_name: display_name.to_owned(),
            role,
            request,
        };
        self.room
            .open_session(join, self.now_ms)
            .expect("handshake opens in the harness");
        self.clients.push(LocalClient {
            actor,
            session,
            link: self.default_link.clone(),
            connected: true,
            events: Vec::new(),
            errors: Vec::new(),
            room_refusals: Vec::new(),
            outbox_paused: false,
        });
        // The new session's outbox maps to the client before the OpenRoom
        // delivery assigns the session id client-side. The pump then picks
        // up everything else (e.g. the joined-presence event the other
        // sessions just received).
        self.schedule_session_outbox(session_id, index);
        self.pump_room_outboxes();
        index
    }

    /// Drop the connection: scheduled messages to/from this client vanish,
    /// the room closes the session, the client suspends prediction.
    pub fn disconnect(&mut self, client: ClientId) {
        self.in_flight
            .retain(|scheduled| scheduled.client != client);
        self.clients[client].connected = false;
        self.clients[client].session.connection_lost();
        // The room knew this session by the id its response assigned.
        let session_id = self.clients[client].session.session_id();
        if let Some(session_id) = session_id {
            self.room
                .disconnect_session(session_id, sqlly_diagram_room::CloseReason::HostDisconnect)
                .expect("session closes");
            self.pump_room_outboxes();
        }
    }

    /// Reconnect: a fresh handshake resuming from the client's confirmed
    /// revision. The room issues a NEW session id per connection; the
    /// client-side id updates when the response is delivered.
    pub fn reconnect(&mut self, client: ClientId) {
        let role = match self.clients[client].session.role() {
            wire::SessionRole::Unspecified => wire::SessionRole::Editor,
            known => known,
        };
        let display_name = self.clients[client].session.display_name().to_owned();
        let request = self.clients[client]
            .session
            .connect_request(self.diagram_id);
        let session_id = SessionId::new(uuid::Uuid::from_u128(0xB000 + self.next_id()));
        let join = SessionJoin {
            session_id,
            actor: self.clients[client].actor,
            display_name,
            role,
            request,
        };
        self.room
            .open_session(join, self.now_ms)
            .expect("reconnect opens");
        self.clients[client].connected = true;
        self.schedule_session_outbox(session_id, client);
    }

    /// Per-link conditions for one client.
    pub fn set_link(&mut self, client: ClientId, link: LinkConditions) {
        self.clients[client].link = link;
    }

    /// Pause or resume draining a client's room-side outbox. Pausing
    /// simulates a stalled send buffer / TCP backpressure so tests can
    /// deterministically trigger slow-subscriber overflow and eviction.
    pub fn set_outbox_paused(&mut self, client: ClientId, paused: bool) {
        self.clients[client].outbox_paused = paused;
    }

    /// Remove scheduled in-flight deliveries matching `predicate` and return
    /// how many messages were dropped. Useful for targeted chaos tests (for
    /// example, dropping an ACK while letting the originating command commit).
    pub fn drop_in_flight<F>(&mut self, mut predicate: F) -> usize
    where
        F: FnMut(ClientId, Direction, &Delivery) -> bool,
    {
        let before = self.in_flight.len();
        self.in_flight.retain(|scheduled| {
            !predicate(scheduled.client, scheduled.direction, &scheduled.message)
        });
        before - self.in_flight.len()
    }

    // -- actions ----------------------------------------------------------------------

    /// Submit a batch through the client session with a deterministic
    /// command id. Local pre-check failures land in the client's error log.
    pub fn submit(
        &mut self,
        client: ClientId,
        operations: Vec<sqlly_diagram_client::engine_api::Operation>,
        preconditions: Vec<sqlly_diagram_client::engine_api::Precondition>,
    ) -> Result<model::CommandId, ClientError> {
        let command_id = model::CommandId::new(uuid::Uuid::from_u128(0xC000 + self.next_id()));
        self.clients[client]
            .session
            .submit_with_id(command_id, operations, preconditions, self.now_ms)
            .inspect_err(|error| {
                self.clients[client].errors.push(error.clone());
            })?;
        self.pump_client_outgoing(client);
        Ok(command_id)
    }

    /// Stage and flush a cursor update.
    pub fn send_cursor(&mut self, client: ClientId, x: i64, y: i64, visible: bool) {
        self.clients[client].session.stage_cursor(
            model::Point {
                x: model::LogicalPx(x),
                y: model::LogicalPx(y),
            },
            visible,
        );
        self.clients[client].session.flush_presence(self.now_ms);
        self.pump_client_outgoing(client);
    }

    /// Stage and flush a drag preview (presence-only; the durable move is a
    /// normal batch, Spec §7).
    pub fn send_drag_preview(
        &mut self,
        client: ClientId,
        preview: Option<sqlly_diagram_client::engine_api::EntityPosition>,
    ) {
        self.clients[client].session.stage_drag_preview(preview);
        self.clients[client].session.flush_presence(self.now_ms);
        self.pump_client_outgoing(client);
    }

    /// One client's session, mutably (test-side direct manipulation).
    pub fn client_mut(&mut self, client: ClientId) -> &mut DiagramSession {
        &mut self.clients[client].session
    }

    /// Retry a pending intent explicitly (Spec §5.1: stale edits retry on
    /// user action).
    pub fn retry(
        &mut self,
        client: ClientId,
        command_id: model::CommandId,
    ) -> Result<(), ClientError> {
        self.clients[client]
            .session
            .retry(command_id)
            .inspect_err(|error| {
                self.clients[client].errors.push(error.clone());
            })?;
        self.pump_client_outgoing(client);
        Ok(())
    }

    /// The client's explicit `resume_request` after a replay gap.
    pub fn request_replay(&mut self, client: ClientId) {
        let envelope = self.clients[client].session.resume_request();
        self.schedule(
            client,
            Direction::ToRoom,
            Delivery::ClientEnvelope(envelope),
        );
    }

    // -- clock ---------------------------------------------------------------------------

    /// Advance simulated time by `ms`, sweeping the room and the clients,
    /// then delivering everything due.
    pub fn advance_time(&mut self, ms: u64) -> StepReport {
        self.now_ms += ms;
        let mut report = StepReport::default();
        report.add(self.run_clock_sweeps());
        report.add(self.step());
        report
    }

    /// Advance to an absolute time (never backwards).
    pub fn advance_to(&mut self, at_ms: u64) -> StepReport {
        if at_ms > self.now_ms {
            return self.advance_time(at_ms - self.now_ms);
        }
        StepReport::default()
    }

    fn run_clock_sweeps(&mut self) -> StepReport {
        let mut report = StepReport::default();
        let closed = self.room.tick(self.now_ms);
        if !closed.is_empty() {
            self.pump_room_outboxes();
        }
        for index in 0..self.clients.len() {
            if !self.clients[index].connected {
                continue;
            }
            if let Some(ping) = self.clients[index].session.heartbeat_envelope(self.now_ms) {
                self.schedule(index, Direction::ToRoom, Delivery::ClientEnvelope(ping));
            }
            let events = self.clients[index].session.tick(self.now_ms);
            self.clients[index].events.extend(events);
        }
        // Sweeps schedule traffic; deliver it.
        report.add(self.step());
        report
    }

    /// Deliver everything due at the current time, plus everything those
    /// deliveries make due. Deterministic: `(deliver_at, seq)` order. The
    /// room's outboxes are pumped every round so room-side queueing (from
    /// sweeps or direct room calls) always reaches the clients.
    pub fn step(&mut self) -> StepReport {
        let mut report = StepReport::default();
        loop {
            self.pump_room_outboxes();
            let next = self
                .in_flight
                .iter()
                .filter(|scheduled| scheduled.deliver_at_ms <= self.now_ms)
                .map(|scheduled| scheduled.seq)
                .min();
            let Some(seq) = next else { break };
            let position = self
                .in_flight
                .iter()
                .position(|scheduled| scheduled.seq == seq)
                .expect("the minimum is present");
            let scheduled = self.in_flight.remove(position);
            self.deliver(scheduled, &mut report);
        }
        report
    }

    /// Run until the in-flight queue empties or `budget_ms` of simulated
    /// time passes — the workhorse for tests.
    pub fn run_until_idle(&mut self, budget_ms: u64) -> StepReport {
        let deadline = self.now_ms.saturating_add(budget_ms);
        let mut total = StepReport::default();
        loop {
            total.add(self.step());
            if self.in_flight.is_empty() {
                return total;
            }
            let next_time = self
                .in_flight
                .iter()
                .map(|scheduled| scheduled.deliver_at_ms)
                .min()
                .expect("in-flight is non-empty here");
            if next_time > deadline {
                return total;
            }
            self.now_ms = next_time;
            total.add(self.run_clock_sweeps());
        }
    }

    // -- delivery plumbing ------------------------------------------------------------------

    fn deliver(&mut self, scheduled: Scheduled, report: &mut StepReport) {
        match scheduled.direction {
            Direction::ToRoom => {
                let Delivery::ClientEnvelope(envelope) = scheduled.message else {
                    return;
                };
                let Ok(envelope) = self.wire_mode.apply_client(&envelope) else {
                    report.wire_errors += 1;
                    return;
                };
                let Some(session_id) = self.clients[scheduled.client].session.session_id() else {
                    return; // the client has no open session
                };
                if let Err(error) = self
                    .room
                    .handle_envelope(session_id, &envelope, self.now_ms)
                {
                    self.clients[scheduled.client]
                        .room_refusals
                        .push(error.to_string());
                    return;
                }
                self.pump_room_outboxes();
                report.delivered += 1;
            }
            Direction::ToClient => {
                let events = match &scheduled.message {
                    Delivery::ServerEnvelope(envelope) => {
                        let Ok(envelope) = self.wire_mode.apply_server(envelope) else {
                            report.wire_errors += 1;
                            return;
                        };
                        self.clients[scheduled.client]
                            .session
                            .handle_server_envelope(&envelope, self.now_ms)
                    }
                    Delivery::OpenRoom(response) => self.clients[scheduled.client]
                        .session
                        .open_room(response.clone())
                        .unwrap_or_default(),
                    Delivery::Snapshot(snapshot) => self.clients[scheduled.client]
                        .session
                        .apply_snapshot(snapshot)
                        .unwrap_or_default(),
                    Delivery::ClientEnvelope(_) => return,
                };
                self.clients[scheduled.client].events.extend(events);
                self.pump_client_outgoing(scheduled.client);
                report.delivered += 1;
            }
        }
    }

    /// Drain every MAPPED session outbox in the room and schedule the
    /// messages (broadcasts).
    fn pump_room_outboxes(&mut self) {
        let mapped: Vec<(SessionId, ClientId)> = self
            .room
            .sessions()
            .iter()
            .filter_map(|info| {
                self.client_for_session(info.id)
                    .filter(|&client| !self.clients[client].outbox_paused)
                    .map(|client| (info.id, client))
            })
            .collect();
        for (session_id, client) in mapped {
            self.schedule_session_outbox(session_id, client);
        }
    }

    /// Schedule one session's outbox to its client (the pre-delivery
    /// mapping handshakes need: the client learns its session id from the
    /// `OpenRoomResponse` itself).
    fn schedule_session_outbox(&mut self, session_id: SessionId, client: ClientId) {
        for output in self.room.take_outbox(session_id) {
            let delivery = match output {
                RoomOutput::OpenRoom(response) => Delivery::OpenRoom(response),
                RoomOutput::Snapshot(snapshot) => Delivery::Snapshot(snapshot),
                RoomOutput::Envelope(envelope) => Delivery::ServerEnvelope(envelope),
            };
            self.schedule(client, Direction::ToClient, delivery);
        }
    }

    /// Drain one client's session queue and schedule the messages.
    fn pump_client_outgoing(&mut self, client: ClientId) {
        for envelope in self.clients[client].session.take_outgoing() {
            self.schedule(
                client,
                Direction::ToRoom,
                Delivery::ClientEnvelope(envelope),
            );
        }
    }

    fn client_for_session(&self, session_id: SessionId) -> Option<ClientId> {
        self.clients
            .iter()
            .position(|client| client.session.session_id() == Some(session_id))
    }

    fn schedule(&mut self, client: ClientId, direction: Direction, message: Delivery) {
        let link = self.clients[client].link.clone();
        // Drop decision at send time (Spec §6.3 tests drops).
        if self.rng.next_f64() < link.drop_rate {
            return;
        }
        let mut latency = link.latency_ms;
        if link.reorder {
            let jitter = (self.rng.next_u64() % (latency.max(1) / 2 + 1)) as i64;
            let sign = if self.rng.next_f64() < 0.5 { -1 } else { 1 };
            latency = (latency as i64 + sign * jitter).max(0) as u64;
        }
        self.delivery_seq += 1;
        self.in_flight.push(Scheduled {
            deliver_at_ms: self.now_ms.saturating_add(latency),
            seq: self.delivery_seq,
            client,
            direction,
            message,
        });
    }

    // -- introspection ----------------------------------------------------------------------

    /// The room (read-only use; `room_mut` for mutations).
    #[must_use]
    pub fn room(&self) -> &Room {
        &self.room
    }

    /// The room, mutably (tests inject direct room-side actions).
    pub fn room_mut(&mut self) -> &mut Room {
        &mut self.room
    }

    /// One client's session.
    #[must_use]
    pub fn client(&self, client: ClientId) -> &DiagramSession {
        &self.clients[client].session
    }

    /// Events the harness observed for a client (deliveries, ticks).
    #[must_use]
    pub fn events(&self, client: ClientId) -> &[ClientEvent] {
        &self.clients[client].events
    }

    /// Clear one client's event log.
    pub fn clear_events(&mut self, client: ClientId) {
        self.clients[client].events.clear();
    }

    /// Client-side errors (local rejections) logged for a client.
    #[must_use]
    pub fn errors(&self, client: ClientId) -> &[ClientError] {
        &self.clients[client].errors
    }

    /// Room-side refusals logged for a client's traffic.
    #[must_use]
    pub fn room_refusals(&self, client: ClientId) -> &[String] {
        &self.clients[client].room_refusals
    }

    /// Messages still scheduled (test diagnostics).
    #[must_use]
    pub fn in_flight_count(&self) -> usize {
        self.in_flight.len()
    }

    /// The room's current revision.
    #[must_use]
    pub fn room_revision(&self) -> u64 {
        self.room.revision()
    }

    /// Per-session presence sequence numbers as the room sees them.
    #[must_use]
    pub fn room_presence_view(&self) -> BTreeMap<SessionId, u64> {
        self.room
            .sessions()
            .iter()
            .filter_map(|info| {
                self.room
                    .presence(info.id)
                    .map(|entry| (info.id, entry.presence.sequence))
            })
            .collect()
    }

    /// True when a client's session is open (test convenience).
    #[must_use]
    pub fn client_is_open(&self, client: ClientId) -> bool {
        self.clients[client].session.state() == SessionState::Open
    }
}
