//! The editor-side session: optimistic state, pending intents, server-ordered
//! event application and view-state separation (Spec §6).
//!
//! A [`DiagramSession`] is the object the editor binds to — never an HTTP
//! endpoint. It is a **runtime-neutral state machine**: the host feeds it
//! server envelopes ([`DiagramSession::handle_server_envelope`]) and drains
//! its outbound queue ([`DiagramSession::take_outgoing`]); every call takes
//! `now_ms` so tests drive simulated time. There are no locks, no async, no
//! clock reads.
//!
//! # State layers
//!
//! * `confirmed` — the server-ordered document, advanced only by committed
//!   events (each verified against the room's semantic hash) or a snapshot;
//! * `optimistic` — confirmed plus every pending intent's predicted effect;
//!   the canvas renders this;
//! * [`PersonalView`] — camera, selection, filters: local-only, never part
//!   of the shared document and never touched by server events.
//!
//! # Ordering rules (Spec §6)
//!
//! * ACK and commit may arrive in either order; **the ACK alone never
//!   advances confirmed state** — the committed event does;
//! * committed events apply exactly once in strict revision order; a gap
//!   buffers (bounded) and asks the host for replay or resync;
//! * a rejection rolls back the offending intent and rebuilds the overlay;
//! * a resync demand suspends prediction for every pending intent (retained
//!   for explicit retry) until a snapshot re-bases the session.

use sqlly_diagram_model as model;
use sqlly_diagram_model::{ActorId, CommandId, DiagramId, SessionId};
use sqlly_diagram_protocol::capability::{self, CHUNKED_SNAPSHOT, DRAG_PREVIEWS, PRESENCE, RESUME};
use sqlly_diagram_protocol::uuid as wire_uuid;
use sqlly_diagram_protocol::validate::validate_server_envelope;
use sqlly_diagram_protocol::wire;
use sqlly_diagram_protocol::wire::client_envelope::Body as ClientBody;
use sqlly_diagram_protocol::wire::server_envelope::Body as ServerBody;
use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;

use crate::config::SessionConfig;
use crate::engine_api::{self, CommittedEvent, DiagramReducer, Operation};
use crate::error::ClientError;
use crate::pending::{PendingQueue, PendingStatus};
use crate::presence::{OutboundPresence, RemotePresenceTable};

/// Connection lifecycle of the client session.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum SessionState {
    /// `connect_request` issued; waiting for the `OpenRoomResponse`.
    Handshaking,
    /// Editing: confirmed state tracks the room.
    Open,
    /// Repairing from a snapshot; prediction suspended, new batches blocked.
    Resyncing,
    /// Transport dropped; pending intents retained for resume.
    Disconnected,
}

/// Everything a session's host observes, in callback form.
#[derive(Clone, Debug, PartialEq)]
pub enum ClientEvent {
    /// The handshake completed.
    SessionOpen {
        /// Room-assigned session identity.
        session_id: SessionId,
        /// Room revision at open.
        revision: u64,
        /// The room requires a snapshot before editing.
        snapshot_required: bool,
    },
    /// The session's own batch was accepted (the ACK — confirmed state is
    /// NOT advanced yet).
    BatchAccepted {
        /// The accepted command.
        command_id: CommandId,
        /// The revision the room assigned (the commit event will carry it).
        revision: u64,
    },
    /// The session's own batch (or a retried one) was rejected; the
    /// optimistic overlay was rolled back.
    BatchRejected {
        /// The rejected command.
        command_id: CommandId,
        /// Machine-readable rejection (code, message, diagnostics, the room
        /// revision it was evaluated against).
        rejection: wire::Rejection,
    },
    /// A committed event was applied in revision order (own or remote).
    BatchCommitted {
        /// The command that produced it.
        command_id: CommandId,
        /// The revision after this event.
        revision: u64,
        /// True when this session authored the batch.
        own: bool,
    },
    /// A remote session's presence updated.
    PresenceUpdated {
        /// The remote session.
        session: SessionId,
        /// Its bounded display name.
        display_name: String,
        /// Its latest sample.
        presence: wire::Presence,
    },
    /// A remote session departed (disconnect or host drop).
    PresenceDeparted {
        /// The remote session.
        session: SessionId,
    },
    /// A remote presence entry expired (no samples within the TTL).
    PresenceExpired {
        /// The remote session.
        session: SessionId,
    },
    /// The room demanded a snapshot resync (Spec §6: a revision gap the
    /// replay log cannot repair, or a semantic-hash mismatch).
    ResyncRequired {
        /// The room's revision at demand time.
        revision: u64,
        /// Why.
        reason: String,
    },
    /// Committed events jumped ahead of the confirmed revision; the host
    /// should trigger replay (`resume_request`) or a snapshot. Events in
    /// the gap are buffered until the hole fills.
    ReplayGap {
        /// The session's confirmed revision.
        have: u64,
        /// The revision the room sent.
        saw: u64,
    },
    /// A snapshot was applied (open or resync complete).
    SnapshotApplied {
        /// The snapshot's revision.
        revision: u64,
    },
    /// A heartbeat pong (echoes the nonce).
    HeartbeatPong {
        /// The echoed nonce.
        nonce: u64,
    },
    /// The server envelope failed post-decode validation — a peer speaking
    /// a newer protocol, or a broken server.
    ProtocolViolation(sqlly_diagram_protocol::error::ProtocolError),
}

/// The editor-side collaboration session.
pub struct DiagramSession {
    actor: ActorId,
    display_name: String,
    diagram_id: Option<DiagramId>,
    session_id: Option<SessionId>,
    role: wire::SessionRole,
    capabilities: u64,
    color: u32,
    reducer: Box<dyn DiagramReducer>,
    config: SessionConfig,
    state: SessionState,

    confirmed: Arc<model::Diagram>,
    confirmed_revision: u64,
    optimistic: Arc<model::Diagram>,
    empty_placeholder: Arc<model::Diagram>,
    optimistic_generation: u64,
    optimistic_validated: bool,

    pending: PendingQueue,
    outgoing: VecDeque<wire::ClientEnvelope>,

    presence_out: OutboundPresence,
    remote: RemotePresenceTable,

    heartbeat_nonce: u64,
    last_ping_ms: Option<u64>,
    last_pong_ms: Option<u64>,

    gap_buffer: BTreeMap<u64, CommittedEvent>,

    view: model::PersonalView,
}

impl DiagramSession {
    /// Build a session for `actor` with the given reducer (the production
    /// engine's reducer; tests use the room crate's reference one).
    #[must_use]
    pub fn new(
        actor: ActorId,
        display_name: &str,
        reducer: Box<dyn DiagramReducer>,
        config: SessionConfig,
    ) -> Self {
        let presence_out =
            OutboundPresence::new(config.presence_interval_ms, config.cursor_threshold_units);
        let empty = Arc::new(empty_diagram());
        Self {
            actor,
            display_name: crate::presence::bound_display_name(display_name),
            diagram_id: None,
            session_id: None,
            role: wire::SessionRole::Unspecified,
            capabilities: 0,
            color: 0,
            reducer,
            config,
            state: SessionState::Disconnected,
            confirmed: Arc::clone(&empty),
            confirmed_revision: 0,
            optimistic: Arc::clone(&empty),
            empty_placeholder: empty,
            optimistic_generation: 0,
            optimistic_validated: false,
            pending: PendingQueue::default(),
            outgoing: VecDeque::new(),
            presence_out,
            remote: RemotePresenceTable::default(),
            heartbeat_nonce: 0,
            last_ping_ms: None,
            last_pong_ms: None,
            gap_buffer: BTreeMap::new(),
            view: model::PersonalView::default_view(),
        }
    }

    // -- identity / read accessors -------------------------------------------

    /// This session's actor.
    #[must_use]
    pub fn actor(&self) -> ActorId {
        self.actor
    }

    /// This session's display name.
    #[must_use]
    pub fn display_name(&self) -> &str {
        &self.display_name
    }

    /// The bound session id (`None` until the handshake completes).
    #[must_use]
    pub fn session_id(&self) -> Option<SessionId> {
        self.session_id
    }

    /// The diagram this session edits.
    #[must_use]
    pub fn diagram_id(&self) -> Option<DiagramId> {
        self.diagram_id
    }

    /// The role the room granted.
    #[must_use]
    pub fn role(&self) -> wire::SessionRole {
        self.role
    }

    /// True when the room granted a write-capable role (`Owner`, `Admin`, or
    /// `Editor`).
    #[must_use]
    pub fn can_submit(&self) -> bool {
        matches!(
            self.role,
            wire::SessionRole::Owner | wire::SessionRole::Admin | wire::SessionRole::Editor
        )
    }

    /// The capabilities the room granted.
    #[must_use]
    pub fn capabilities(&self) -> u64 {
        self.capabilities
    }

    /// The presence color the room assigned (`0` before the handshake).
    #[must_use]
    pub fn color(&self) -> u32 {
        self.color
    }

    /// The connection lifecycle state.
    #[must_use]
    pub fn state(&self) -> SessionState {
        self.state
    }

    /// The confirmed document (server-ordered truth).
    #[must_use]
    pub fn confirmed(&self) -> &model::Diagram {
        &self.confirmed
    }

    /// The confirmed revision.
    #[must_use]
    pub fn confirmed_revision(&self) -> u64 {
        self.confirmed_revision
    }

    /// The optimistic document (confirmed + pending prediction) — what the
    /// canvas renders.
    #[must_use]
    pub fn optimistic(&self) -> &model::Diagram {
        &self.optimistic
    }

    /// Monotonically increasing counter bumped whenever [`Self::optimistic`]
    /// changes, allowing renderers and scene graphs to perform O(1) dirty
    /// checks without hashing or diffing the diagram.
    #[must_use]
    pub fn optimistic_generation(&self) -> u64 {
        self.optimistic_generation
    }

    /// The pending intents, in submission order.
    #[must_use]
    pub fn pending(&self) -> &PendingQueue {
        &self.pending
    }

    /// The local-only view state. Never touched by server events.
    #[must_use]
    pub fn view(&self) -> &model::PersonalView {
        &self.view
    }

    /// The local-only view state, mutable. Never part of the shared
    /// document (Spec §6: view-state separation).
    #[must_use]
    pub fn view_mut(&mut self) -> &mut model::PersonalView {
        &mut self.view
    }

    /// Remote sessions' live presence.
    #[must_use]
    pub fn remote_presence(&self) -> &RemotePresenceTable {
        &self.remote
    }

    /// The capability bits this session requests: everything it implements.
    #[must_use]
    pub fn requested_capabilities() -> u64 {
        CHUNKED_SNAPSHOT | PRESENCE | DRAG_PREVIEWS | RESUME
    }

    // -- handshake -----------------------------------------------------------

    /// The `OpenRoomRequest` to (re)connect with: resuming from the
    /// confirmed revision, requesting this build's capabilities.
    #[must_use]
    pub fn connect_request(&mut self, diagram_id: DiagramId) -> wire::OpenRoomRequest {
        self.diagram_id = Some(diagram_id);
        self.state = SessionState::Handshaking;
        wire::OpenRoomRequest {
            diagram_id: wire_uuid::uuid_to_bytes(diagram_id.as_uuid()),
            protocol_major: sqlly_diagram_protocol::PROTOCOL_MAJOR,
            protocol_minor: sqlly_diagram_protocol::PROTOCOL_MINOR,
            last_revision: self.confirmed_revision,
            capability_mask: Self::requested_capabilities(),
        }
    }

    /// Apply the `OpenRoomResponse`. When the room says a snapshot is
    /// required the session waits in [`SessionState::Resyncing`]; otherwise
    /// it opens and — when intents survived — sends a `Resume` plus the
    /// pending batches again (idempotent per Spec §6.3).
    ///
    /// # Errors
    ///
    /// [`ClientError::Protocol`] when the response carries malformed ids.
    pub fn open_room(
        &mut self,
        response: wire::OpenRoomResponse,
    ) -> Result<Vec<ClientEvent>, ClientError> {
        let session_id = SessionId::new(
            wire_uuid::uuid_from_bytes(&response.session_id, "session_id")
                .map_err(ClientError::Protocol)?,
        );
        self.session_id = Some(session_id);
        self.capabilities = response.capability_mask;
        self.role = wire::SessionRole::try_from(response.role).unwrap_or(wire::SessionRole::Viewer);
        self.color = response.color_rgba;
        self.last_ping_ms = None;
        self.last_pong_ms = None;

        let events = vec![ClientEvent::SessionOpen {
            session_id,
            revision: response.revision,
            snapshot_required: response.snapshot_required,
        }];

        if response.snapshot_required {
            self.state = SessionState::Resyncing;
            return Ok(events);
        }

        self.state = SessionState::Open;
        if !self.pending.is_empty() {
            // Resume first (the room resends any results it already had),
            // then the intents it never processed (idempotent retry).
            self.outgoing.push_back(wire::ClientEnvelope {
                body: Some(ClientBody::Resume(wire::Resume {
                    last_revision: self.confirmed_revision,
                    pending_command_ids: self
                        .pending
                        .command_ids()
                        .iter()
                        .map(|id| wire_uuid::uuid_to_bytes(id.as_uuid()))
                        .collect(),
                })),
            });
            for entry in self.pending.entries() {
                if entry.status == PendingStatus::NeedsRebase {
                    continue; // explicit retry only, Spec §5.1
                }
                let wire_batch = engine_api::command_batch_to_wire(&entry.batch)
                    .map_err(ClientError::Protocol)?;
                self.outgoing.push_back(wire::ClientEnvelope {
                    body: Some(ClientBody::Command(wire_batch)),
                });
            }
        }
        Ok(events)
    }

    /// Apply a snapshot (the room sent one at open, or the host fetched one
    /// after a resync demand). Re-bases the confirmed document; pending
    /// intents survive as `NeedsRebase` for explicit retry.
    ///
    /// # Errors
    ///
    /// [`ClientError::InvalidSnapshot`] on hash mismatch, undecodable
    /// payload or chunked pages (chunked delivery needs the host's
    /// reassembly; the local room always sends single-shot snapshots).
    pub fn apply_snapshot(
        &mut self,
        snapshot: &wire::SnapshotResponse,
    ) -> Result<Vec<ClientEvent>, ClientError> {
        let Some(wire::snapshot_response::Payload::Document(bytes)) = &snapshot.payload else {
            return Err(ClientError::InvalidSnapshot(
                "chunked snapshot page: the host must reassemble pages before applying".to_owned(),
            ));
        };
        if !snapshot.sha256.is_empty() {
            let digest = sha256(bytes);
            if digest != snapshot.sha256.as_slice() {
                return Err(ClientError::InvalidSnapshot(format!(
                    "snapshot hash mismatch: payload {digest:?} vs header {:?}",
                    snapshot.sha256
                )));
            }
        }
        self.apply_snapshot_bytes(snapshot.revision, bytes)
    }

    /// Apply a snapshot whose SHA-256 digest was already verified upstream
    /// (e.g. by [`crate::SnapshotAssembler`]), skipping a redundant full
    /// SHA-256 pass.
    ///
    /// # Errors
    ///
    /// [`ClientError::InvalidSnapshot`] on undecodable payload or chunked pages.
    pub fn apply_verified_snapshot(
        &mut self,
        snapshot: &wire::SnapshotResponse,
    ) -> Result<Vec<ClientEvent>, ClientError> {
        let Some(wire::snapshot_response::Payload::Document(bytes)) = &snapshot.payload else {
            return Err(ClientError::InvalidSnapshot(
                "chunked snapshot page: the host must reassemble pages before applying".to_owned(),
            ));
        };
        self.apply_snapshot_bytes(snapshot.revision, bytes)
    }

    fn apply_snapshot_bytes(
        &mut self,
        revision: u64,
        bytes: &[u8],
    ) -> Result<Vec<ClientEvent>, ClientError> {
        let diagram = sqlly_diagram_protocol::decode_document_bytes(bytes).map_err(|err| {
            ClientError::InvalidSnapshot(format!("snapshot violates the model: {err}"))
        })?;

        let arc = Arc::new(diagram);
        self.confirmed = Arc::clone(&arc);
        self.confirmed_revision = revision;
        self.optimistic = arc;
        self.optimistic_generation = self.optimistic_generation.wrapping_add(1);
        self.optimistic_validated = false;
        self.pending.demote_all();
        self.gap_buffer.clear();
        self.state = SessionState::Open;
        Ok(vec![ClientEvent::SnapshotApplied { revision }])
    }

    /// The transport dropped. Pending intents are retained; prediction is
    /// suspended until the session reopens (resume) or a snapshot lands.
    pub fn connection_lost(&mut self) {
        self.state = SessionState::Disconnected;
        if !Arc::ptr_eq(&self.optimistic, &self.confirmed) {
            self.optimistic = Arc::clone(&self.confirmed);
            self.optimistic_generation = self.optimistic_generation.wrapping_add(1);
        }
        self.outgoing.clear();
    }

    /// The `Resume` envelope for an in-place replay request (a revision gap
    /// the host can repair without reconnecting).
    #[must_use]
    pub fn resume_request(&mut self) -> wire::ClientEnvelope {
        wire::ClientEnvelope {
            body: Some(ClientBody::Resume(wire::Resume {
                last_revision: self.confirmed_revision,
                pending_command_ids: self
                    .pending
                    .command_ids()
                    .iter()
                    .map(|id| wire_uuid::uuid_to_bytes(id.as_uuid()))
                    .collect(),
            })),
        }
    }

    // -- outbound actions ------------------------------------------------------

    /// Submit a batch with a caller-chosen idempotency key (deterministic
    /// tests use this; [`Self::submit`] generates one).
    ///
    /// The local pre-check runs the reducer against the **optimistic**
    /// document (Spec §6: "validate lightweight feedback") so consecutive
    /// pending edits (such as creating an entity and immediately adding a
    /// column, or back-to-back renames) compose cleanly without false local
    /// rejections.
    ///
    /// # Errors
    ///
    /// [`ClientError::NotOpen`] when not editing, [`ClientError::
    /// ResyncInProgress`] while resyncing, [`ClientError::RejectedLocally`]
    /// when the pre-check fails, [`ClientError::Protocol`] on encode
    /// failure.
    pub fn submit_with_id(
        &mut self,
        command_id: CommandId,
        operations: Vec<Operation>,
        preconditions: Vec<engine_api::Precondition>,
        now_ms: u64,
    ) -> Result<CommandId, ClientError> {
        match self.state {
            SessionState::Open => {}
            SessionState::Resyncing => return Err(ClientError::ResyncInProgress),
            other => return Err(ClientError::NotOpen(other)),
        }
        let diagram_id = self.diagram_id.ok_or(ClientError::NotOpen(self.state))?;
        let batch = engine_api::CommandBatch {
            diagram_id,
            command_id,
            actor: self.actor,
            base_revision: self.confirmed_revision,
            operations,
            preconditions,
        };

        // Lightweight local validation & optimistic prediction directly in
        // place on `optimistic` without computing `canonical_hash()` and
        // without rebuilding the whole overlay from scratch.
        let was_shared = Arc::ptr_eq(&self.optimistic, &self.confirmed);
        let optimistic_mut = Arc::make_mut(&mut self.optimistic);
        if let Err(err) = self.reducer.apply_optimistic_in_place(
            optimistic_mut,
            &batch,
            self.optimistic_validated,
        ) {
            if was_shared {
                self.optimistic = Arc::clone(&self.confirmed);
            }
            return Err(ClientError::RejectedLocally(err));
        }

        let wire_batch = match engine_api::command_batch_to_wire(&batch) {
            Ok(wb) => wb,
            Err(err) => {
                self.rebuild_optimistic();
                return Err(ClientError::Protocol(err));
            }
        };

        self.optimistic_validated = true;
        self.optimistic_generation = self.optimistic_generation.wrapping_add(1);
        self.pending.push_new(batch, now_ms);
        self.outgoing.push_back(wire::ClientEnvelope {
            body: Some(ClientBody::Command(wire_batch)),
        });
        Ok(command_id)
    }

    /// Submit with a generated (`uuid` v4) idempotency key.
    ///
    /// # Errors
    ///
    /// See [`Self::submit_with_id`].
    pub fn submit(
        &mut self,
        operations: Vec<Operation>,
        preconditions: Vec<engine_api::Precondition>,
        now_ms: u64,
    ) -> Result<CommandId, ClientError> {
        let command_id = CommandId::new(uuid::Uuid::new_v4());
        self.submit_with_id(command_id, operations, preconditions, now_ms)
    }

    /// Explicitly retry a pending intent: re-based onto the current
    /// confirmed revision, re-validated, re-activated and re-sent (Spec
    /// §5.1: the user explicitly retries a stale edit).
    ///
    /// # Errors
    ///
    /// [`ClientError::UnknownCommand`] when no such intent is pending,
    /// [`ClientError::RejectedLocally`] when the re-check fails (the intent
    /// stays `NeedsRebase`), [`ClientError::NotOpen`] / [`ClientError::
    /// ResyncInProgress`] per state.
    pub fn retry(&mut self, command_id: CommandId) -> Result<CommandId, ClientError> {
        match self.state {
            SessionState::Open => {}
            SessionState::Resyncing => return Err(ClientError::ResyncInProgress),
            other => return Err(ClientError::NotOpen(other)),
        }
        let Some(mut batch) = self
            .pending
            .rebase_and_activate(command_id, self.confirmed_revision)
        else {
            return Err(ClientError::UnknownCommand(command_id));
        };
        batch.base_revision = self.confirmed_revision;

        // Build the next optimistic diagram in a single pass from `confirmed`:
        // preceding predicted intents, then re-validated `batch` (no hash!),
        // then any subsequent predicted intents.
        let mut next_optimistic = (*self.confirmed).clone();
        let mut seen_target = false;
        let mut retry_err = None;
        for entry in self.pending.predicted() {
            if entry.batch.command_id == command_id {
                seen_target = true;
                if let Err(error) =
                    self.reducer
                        .apply_optimistic_in_place(&mut next_optimistic, &batch, false)
                {
                    retry_err = Some(error);
                    break;
                }
                continue;
            }
            let _ =
                engine_api::apply_operations_only(&mut next_optimistic, &entry.batch.operations);
        }
        if retry_err.is_none()
            && !seen_target
            && let Err(error) =
                self.reducer
                    .apply_optimistic_in_place(&mut next_optimistic, &batch, false)
        {
            retry_err = Some(error);
        }
        if let Some(error) = retry_err {
            if let Some(slot) = self.pending.find_mut(command_id) {
                slot.status = PendingStatus::NeedsRebase;
            }
            self.rebuild_optimistic();
            return Err(ClientError::RejectedLocally(error));
        }

        let wire_batch =
            engine_api::command_batch_to_wire(&batch).map_err(ClientError::Protocol)?;
        self.optimistic = Arc::new(next_optimistic);
        self.optimistic_generation = self.optimistic_generation.wrapping_add(1);
        self.outgoing.push_back(wire::ClientEnvelope {
            body: Some(ClientBody::Command(wire_batch)),
        });
        Ok(command_id)
    }

    /// Stage a cursor move in world coordinates. Returns `true` when
    /// presence traffic is due — take it via [`Self::take_outgoing`].
    pub fn stage_cursor(&mut self, point: model::Point, visible: bool) -> bool {
        self.presence_out.stage_cursor(point, visible)
    }

    /// Stage a selection change (publishes at the next presence slot).
    pub fn stage_selection(&mut self, selection: Vec<model::EntityId>) {
        self.presence_out.stage_selection(selection.clone());
        self.view.selection = selection;
    }

    /// Stage a drag preview (transient; the durable move is a normal batch,
    /// Spec §7: "final drop sends one atomic move batch").
    pub fn stage_drag_preview(&mut self, preview: Option<engine_api::EntityPosition>) {
        self.presence_out.stage_drag(preview);
    }

    /// Flush due presence traffic (call after staging, and opportunistically
    /// as time passes). Returns `true` when an envelope was queued.
    pub fn flush_presence(&mut self, now_ms: u64) -> bool {
        if let Some(envelope) = self.presence_out.take_envelope(now_ms) {
            self.outgoing.push_back(envelope);
            return true;
        }
        false
    }

    /// The heartbeat envelope when the interval has elapsed.
    pub fn heartbeat_envelope(&mut self, now_ms: u64) -> Option<wire::ClientEnvelope> {
        if self.state != SessionState::Open {
            return None;
        }
        let due = match self.last_ping_ms {
            Some(last) => now_ms.saturating_sub(last) >= self.config.heartbeat_interval_ms,
            None => true,
        };
        if !due {
            return None;
        }
        self.heartbeat_nonce += 1;
        self.last_ping_ms = Some(now_ms);
        Some(wire::ClientEnvelope {
            body: Some(ClientBody::Ping(wire::Heartbeat {
                nonce: self.heartbeat_nonce,
            })),
        })
    }

    /// Drain the outbound queue; the host delivers these to the transport.
    pub fn take_outgoing(&mut self) -> Vec<wire::ClientEnvelope> {
        self.outgoing.drain(..).collect()
    }

    /// Length of the outbound queue.
    #[must_use]
    pub fn outgoing_len(&self) -> usize {
        self.outgoing.len()
    }

    // -- inbound -----------------------------------------------------------------

    /// Apply one server envelope. Returns the observable events.
    pub fn handle_server_envelope(
        &mut self,
        envelope: &wire::ServerEnvelope,
        now_ms: u64,
    ) -> Vec<ClientEvent> {
        if let Err(error) = validate_server_envelope(envelope) {
            return vec![ClientEvent::ProtocolViolation(error)];
        }
        match &envelope.body {
            Some(ServerBody::Commit(commit)) => {
                match engine_api::committed_batch_from_wire(commit.clone()) {
                    Ok(event) => self.handle_commit(event, now_ms),
                    Err(error) => vec![ClientEvent::ProtocolViolation(error)],
                }
            }
            Some(ServerBody::Result(result)) => self.handle_result(result.clone()),
            Some(ServerBody::Presence(event)) => self.handle_presence_event(event.clone(), now_ms),
            Some(ServerBody::Resync(required)) => {
                self.state = SessionState::Resyncing;
                self.optimistic = Arc::clone(&self.confirmed);
                self.optimistic_generation = self.optimistic_generation.wrapping_add(1);
                self.pending.demote_all();
                vec![ClientEvent::ResyncRequired {
                    revision: required.revision,
                    reason: required.reason.clone(),
                }]
            }
            Some(ServerBody::Pong(pong)) => {
                self.last_pong_ms = Some(now_ms);
                vec![ClientEvent::HeartbeatPong { nonce: pong.nonce }]
            }
            // validate_server_envelope rejected bodyless envelopes already.
            None => vec![],
        }
    }

    /// Time-driven sweep: expire remote presence past the TTL.
    pub fn tick(&mut self, now_ms: u64) -> Vec<ClientEvent> {
        let expired = self
            .remote
            .expired(now_ms, self.config.remote_presence_ttl_ms);
        expired
            .iter()
            .filter_map(|session| {
                self.remote
                    .remove(*session)
                    .map(|_| ClientEvent::PresenceExpired { session: *session })
            })
            .collect()
    }

    // -- internals -----------------------------------------------------------------

    /// One committed event, in revision order, exactly once.
    fn handle_commit(&mut self, event: CommittedEvent, now_ms: u64) -> Vec<ClientEvent> {
        if event.revision <= self.confirmed_revision {
            return vec![]; // duplicate (Spec §6: apply exactly once)
        }
        if event.revision > self.confirmed_revision + 1 {
            // Gap: keep buffer ordered by revision and deduplicated.
            if self.gap_buffer.contains_key(&event.revision) {
                return vec![]; // already buffered
            }
            if self.gap_buffer.len() >= self.config.gap_buffer_capacity {
                self.enter_resync();
                return vec![ClientEvent::ResyncRequired {
                    revision: event.revision,
                    reason: "revision gap exceeded the buffer".to_owned(),
                }];
            }
            let saw = event.revision;
            self.gap_buffer.insert(saw, event);
            return vec![ClientEvent::ReplayGap {
                have: self.confirmed_revision,
                saw,
            }];
        }

        // Release any alias held by `self.optimistic` so `Arc::make_mut(&mut
        // self.confirmed)` mutates in place with ZERO Diagram::clone().
        if Arc::ptr_eq(&self.optimistic, &self.confirmed) {
            self.optimistic = Arc::clone(&self.empty_placeholder);
        }

        // Apply in place with inverse rollback on operation or hash failure.
        let confirmed_mut = Arc::make_mut(&mut self.confirmed);
        if let Err(reason) = apply_committed_in_place(confirmed_mut, &event) {
            self.enter_resync();
            return vec![ClientEvent::ResyncRequired {
                revision: event.revision,
                reason,
            }];
        }

        self.confirmed_revision = event.revision;
        let own = self.pending.remove(event.command_id).is_some();
        let mut events = vec![ClientEvent::BatchCommitted {
            command_id: event.command_id,
            revision: event.revision,
            own,
        }];

        // Drain any contiguous buffered events the hole just filled, mutating
        // `confirmed` directly in place in one batch.
        while let Some(buffered) = self.gap_buffer.remove(&(self.confirmed_revision + 1)) {
            let confirmed_mut = Arc::make_mut(&mut self.confirmed);
            if let Err(reason) = apply_committed_in_place(confirmed_mut, &buffered) {
                self.enter_resync();
                events.push(ClientEvent::ResyncRequired {
                    revision: buffered.revision,
                    reason: format!("gap drain failed: {reason}"),
                });
                return events;
            }
            self.confirmed_revision = buffered.revision;
            let own = self.pending.remove(buffered.command_id).is_some();
            events.push(ClientEvent::BatchCommitted {
                command_id: buffered.command_id,
                revision: buffered.revision,
                own,
            });
        }

        self.rebuild_optimistic();
        let _ = now_ms;
        events
    }

    fn enter_resync(&mut self) {
        self.state = SessionState::Resyncing;
        self.optimistic = Arc::clone(&self.confirmed);
        self.optimistic_generation = self.optimistic_generation.wrapping_add(1);
        self.pending.demote_all();
        self.gap_buffer.clear();
    }

    fn handle_result(&mut self, result: wire::CommandResult) -> Vec<ClientEvent> {
        let Ok(command_id) = wire_uuid::uuid_from_bytes(&result.command_id, "command_id") else {
            return vec![];
        };
        let command_id = CommandId::new(command_id);
        if self.pending.find(command_id).is_none() {
            return vec![]; // stale duplicate of an already-resolved command
        }
        match result.result {
            Some(wire::command_result::Result::Accepted(true)) => {
                self.pending.mark_acked(command_id);
                vec![ClientEvent::BatchAccepted {
                    command_id,
                    revision: result.revision,
                }]
            }
            Some(wire::command_result::Result::Rejected(rejection)) => {
                self.pending.remove(command_id);
                self.rebuild_optimistic();
                vec![ClientEvent::BatchRejected {
                    command_id,
                    rejection,
                }]
            }
            _ => vec![],
        }
    }

    fn handle_presence_event(
        &mut self,
        event: wire::PresenceEvent,
        now_ms: u64,
    ) -> Vec<ClientEvent> {
        let Ok(session) = wire_uuid::uuid_from_bytes(&event.session_id, "session_id") else {
            return vec![];
        };
        let session = SessionId::new(session);
        if event.departed {
            // Departures always surface: the UI clears the ghost cursor
            // even when the remote was never seen (e.g. a TTL race).
            self.remote.remove(session);
            return vec![ClientEvent::PresenceDeparted { session }];
        }
        if !capability::has(self.capabilities, PRESENCE) {
            return vec![];
        }
        let Some(presence) = event.presence else {
            return vec![];
        };
        self.remote
            .apply(session, &event.display_name, presence.clone(), now_ms);
        vec![ClientEvent::PresenceUpdated {
            session,
            display_name: event.display_name,
            presence,
        }]
    }

    /// Optimistic overlay = confirmed + every predicting pending intent, in
    /// queue order (Spec §6: "rebuild remaining overlay").
    ///
    /// When no intents are predicting, shares `confirmed` via `Arc::clone` in
    /// O(1) with zero allocations.
    fn rebuild_optimistic(&mut self) {
        let mut predicted = self.pending.predicted().peekable();
        if predicted.peek().is_none() {
            self.optimistic = Arc::clone(&self.confirmed);
            self.optimistic_generation = self.optimistic_generation.wrapping_add(1);
            return;
        }
        let mut overlay = (*self.confirmed).clone();
        for entry in predicted {
            // Prediction is best-effort: a stale intent may reference
            // objects a concurrent commit removed. It stays visible as
            // pending until the server verdict resolves it.
            let _ = engine_api::apply_operations_only(&mut overlay, &entry.batch.operations);
        }
        self.optimistic = Arc::new(overlay);
        self.optimistic_generation = self.optimistic_generation.wrapping_add(1);
    }
}

/// Applies one committed event directly onto `confirmed` in place, rolling back
/// via its inverse operations if the canonical state hash does not match.
fn apply_committed_in_place(
    confirmed: &mut model::Diagram,
    event: &CommittedEvent,
) -> Result<(), String> {
    let inverse = engine_api::apply_operations_with_inverse(confirmed, &event.operations)
        .map_err(|error| format!("install failed: {error}"))?;
    if event.state_hash != [0u8; 32] {
        let digest = sqlly_diagram_model::canonical_hash(confirmed);
        if digest != event.state_hash {
            let _ = engine_api::apply_operations_only(confirmed, &inverse);
            return Err("committed state hash mismatch".to_owned());
        }
    }
    Ok(())
}

fn empty_diagram() -> model::Diagram {
    model::Diagram {
        id: DiagramId::new(uuid::Uuid::nil()),
        format_version: model::FORMAT_VERSION,
        name: String::new(),
        dialect: model::Dialect::Postgres,
        sources: std::collections::BTreeMap::new(),
        schemas: std::collections::BTreeMap::new(),
        entities: std::collections::BTreeMap::new(),
        relationships: std::collections::BTreeMap::new(),
        custom_types: std::collections::BTreeMap::new(),
        areas: std::collections::BTreeMap::new(),
        notes: std::collections::BTreeMap::new(),
        layout: model::DiagramLayout {
            positions: std::collections::BTreeMap::new(),
            sizes: std::collections::BTreeMap::new(),
            display_modes: std::collections::BTreeMap::new(),
            entity_colors: std::collections::BTreeMap::new(),
            edge_waypoints: std::collections::BTreeMap::new(),
            z_order: Vec::new(),
        },
        extensions: model::ExtensionBag::default(),
    }
}

#[doc(hidden)]
pub fn sha256(bytes: &[u8]) -> [u8; 32] {
    use sha2::Digest;
    sha2::Sha256::digest(bytes).into()
}
