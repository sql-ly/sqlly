//! The authoritative room: one document, one revision counter, serial batch
//! processing (Spec §5.3).
//!
//! The room is a **runtime-neutral value type**. It never reads a clock,
//! spawns, sleeps or holds locks across awaits: the host passes `now_ms`
//! with every call and drains each session's outbound queue via
//! [`Room::take_outbox`]. A native host can drive it from a Tokio actor, a
//! WASM host from a single-threaded loop — the core is the same.
//!
//! Outputs are [`RoomOutput`] values because the wire contract carries the
//! handshake (`OpenRoomResponse`) and snapshots (`SnapshotResponse`) as
//! unary RPC replies, outside the realtime `ServerEnvelope` stream (Spec
//! §6.2); the host maps each variant onto its channel.
//!
//! Processing order per submitted batch:
//!
//! 1. dedupe on `(actor, command_id)` — a retry re-receives its cached
//!    result instead of being applied twice;
//! 2. structural decode into an engine batch with the **session-derived**
//!    actor;
//! 3. base-revision sanity (`base_revision` may be behind — rebase per
//!    Spec §5.1 — but never ahead of the room head);
//! 4. reducer evaluation against the current state (authoritative ordering:
//!    the first batch the room sees wins);
//! 5. on success: install onto a fresh state copy, hash it, bump the
//!    revision once, append to the replay log, broadcast the commit to every
//!    open session and ACK the submitter;
//! 6. on failure: neither publish nor report an accepted revision — the
//!    submitter alone receives the rejection.

use sqlly_diagram_model::{ActorId, CommandId, Diagram, DiagramId, SessionId};
use sqlly_diagram_protocol::capability::{self, DRAG_PREVIEWS, PRESENCE, RESUME};
use sqlly_diagram_protocol::uuid as wire_uuid;
use sqlly_diagram_protocol::validate::validate_client_envelope;
use sqlly_diagram_protocol::version::{PROTOCOL_MINOR, check_peer_major};
use sqlly_diagram_protocol::wire;
use sqlly_diagram_protocol::wire::client_envelope::Body as ClientBody;
use sqlly_diagram_protocol::wire::server_envelope::Body as ServerBody;
use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::Arc;

use crate::config::RoomConfig;
use crate::engine_api as engine;
use crate::error::{CloseReason, RoomError};
use crate::history::{DedupeIndex, DedupeKey, ReplayLog};
use crate::presence::PresenceRegistry;
use crate::session::{Role, SessionInfoView, SessionRecord, SessionState};

/// Revision- and version-aware authoritative reducer for a [`Room`]
/// (Spec §5.1).
///
/// Unlike the stateless [`engine::DiagramReducer`], a `RoomReducer` receives
/// the room's current revision and [`engine::FieldVersions`] (including delete
/// tombstones) so it can:
///
/// * automatically rebase non-conflicting stale `base_revision` batches when
///   preconditions hold;
/// * reject stale same-field edits with [`engine::DiagramError::PreconditionFailed`]
///   carrying `current_value`;
/// * reject stale edits or upserts targeting deleted (tombstoned) objects.
pub trait RoomReducer {
    /// Evaluate `batch` against `state` at `current_revision` with tracked
    /// `versions`, returning the committed [`engine::AppliedBatch`] and updated
    /// [`engine::FieldVersions`] without mutating `state` or `versions`.
    fn apply_at_revision(
        &self,
        state: &Diagram,
        current_revision: u64,
        versions: &engine::FieldVersions,
        batch: &engine::CommandBatch,
    ) -> Result<(engine::AppliedBatch, engine::FieldVersions), engine::DiagramError>;

    /// Mutates `state` and `versions` in place on the happy path, returning
    /// `(CommittedEvent, inverse_operations)` (with `inverse_operations` in
    /// undo order so the caller can roll back if a downstream durable commit
    /// hook fails).
    ///
    /// The default implementation delegates to [`Self::apply_at_revision`] so
    /// custom reducers remain 100% backwards-compatible.
    fn apply_at_revision_in_place(
        &self,
        state: &mut Diagram,
        versions: &mut engine::FieldVersions,
        current_revision: u64,
        batch: &engine::CommandBatch,
        _trusted_base: bool,
    ) -> Result<(engine::CommittedEvent, Vec<engine::Operation>), engine::DiagramError> {
        let (applied, next_versions) =
            self.apply_at_revision(state, current_revision, versions, batch)?;
        let mut committed = applied.committed;
        let event = committed
            .pop()
            .expect("an applied batch always carries one committed event");
        *state = applied.diagram;
        *versions = next_versions;
        Ok((event, applied.inverse))
    }
}

impl RoomReducer for engine::Reducer {
    fn apply_at_revision(
        &self,
        state: &Diagram,
        current_revision: u64,
        versions: &engine::FieldVersions,
        batch: &engine::CommandBatch,
    ) -> Result<(engine::AppliedBatch, engine::FieldVersions), engine::DiagramError> {
        engine::Reducer::apply_at_revision(self, state, current_revision, versions, batch)
    }

    fn apply_at_revision_in_place(
        &self,
        state: &mut Diagram,
        versions: &mut engine::FieldVersions,
        current_revision: u64,
        batch: &engine::CommandBatch,
        trusted_base: bool,
    ) -> Result<(engine::CommittedEvent, Vec<engine::Operation>), engine::DiagramError> {
        engine::Reducer::apply_at_revision_in_place(
            self,
            state,
            versions,
            current_revision,
            batch,
            trusted_base,
        )
    }
}

/// Adapts a stateless [`engine::DiagramReducer`] to [`RoomReducer`], enforcing
/// revision, precondition, tombstone and version tracking on top of it.
pub struct LegacyReducerAdapter(pub Box<dyn engine::DiagramReducer>);

impl RoomReducer for LegacyReducerAdapter {
    fn apply_at_revision(
        &self,
        state: &Diagram,
        current_revision: u64,
        versions: &engine::FieldVersions,
        batch: &engine::CommandBatch,
    ) -> Result<(engine::AppliedBatch, engine::FieldVersions), engine::DiagramError> {
        if batch.diagram_id != state.id {
            return Err(engine::DiagramError::DiagramMismatch {
                batch_diagram: batch.diagram_id,
                state_diagram: state.id,
            });
        }
        if batch.base_revision > current_revision {
            return Err(engine::DiagramError::RevisionConflict {
                base_revision: batch.base_revision,
                current_revision,
            });
        }
        let is_rebased = batch.base_revision < current_revision;
        versions.check_batch(state, batch, is_rebased)?;
        let applied = self.0.apply(state, batch)?;
        let mut scratch = state.clone();
        let ops_applied = engine::apply_operations(&mut scratch, &applied.event().operations)?;
        let mut next_versions = versions.clone();
        next_versions.record_applied(&ops_applied);
        Ok((applied, next_versions))
    }
}

/// A validated, prepared mutation handed to a durable [`CommitSink`] BEFORE
/// the room installs state or broadcasts any output (Spec §5.3).
#[derive(Clone, Debug)]
pub struct PreparedCommit<'a> {
    /// Diagram identity.
    pub diagram_id: DiagramId,
    /// Authoritative revision being committed (`room.revision() + 1`).
    pub revision: u64,
    /// Session that submitted the command.
    pub session: SessionId,
    /// Verified actor principal.
    pub actor: ActorId,
    /// Idempotency key of the batch.
    pub command_id: CommandId,
    /// Normalized committed event (including canonical post-commit hash).
    pub event: &'a engine::CommittedEvent,
    /// Resulting canonical diagram state to install if durable commit succeeds.
    pub diagram: &'a Diagram,
    /// Resulting field versions and tombstones to install if durable commit succeeds.
    pub versions: &'a engine::FieldVersions,
}

/// Durable commit hook invoked synchronously after validation and preparation,
/// and BEFORE the room installs state, advances revision, or queues any ACK
/// or broadcast (Spec §5.3: "Validate and prepare mutation, commit durable
/// storage, install state, then broadcast and ACK. On failure neither publish
/// nor report accepted revision.").
pub trait CommitSink {
    /// Persist the prepared mutation durably. Returning `Err(reason)` aborts
    /// installation and broadcast cleanly, leaving room state untouched.
    fn commit(&mut self, prepared: &PreparedCommit<'_>) -> Result<(), String>;
}

impl<F> CommitSink for F
where
    F: FnMut(&PreparedCommit<'_>) -> Result<(), String>,
{
    fn commit(&mut self, prepared: &PreparedCommit<'_>) -> Result<(), String> {
        self(prepared)
    }
}

/// Everything a session's channel carries: the unary handshake and snapshot
/// replies plus the realtime envelopes.
#[derive(Clone, Debug, PartialEq)]
pub enum RoomOutput {
    /// `OpenRoom` RPC reply.
    OpenRoom(wire::OpenRoomResponse),
    /// `GetSnapshot` RPC reply (also pushed when a resume cannot be
    /// repaired from the replay log).
    Snapshot(wire::SnapshotResponse),
    /// One realtime `ServerEnvelope`.
    Envelope(wire::ServerEnvelope),
}

/// Handshake request as the host presents it: identity comes from the
/// authenticated context, never from the payload (Spec §5).
#[derive(Clone, Debug)]
pub struct SessionJoin {
    /// Room-assigned session identity (host/infra assigned).
    pub session_id: SessionId,
    /// Verified principal.
    pub actor: ActorId,
    /// Display name to broadcast (the room bounds its length).
    pub display_name: String,
    /// Verified role.
    pub role: wire::SessionRole,
    /// The client's `OpenRoomRequest`.
    pub request: wire::OpenRoomRequest,
}

type CachedSnapshot = (u64, Arc<Vec<u8>>, [u8; 32]);

/// One authoritative diagram room.
pub struct Room {
    diagram: Diagram,
    revision: u64,
    base_validated: bool,
    versions: engine::FieldVersions,
    reducer: Box<dyn RoomReducer>,
    commit_sink: Option<Box<dyn CommitSink>>,
    config: RoomConfig,
    sessions: HashMap<SessionId, SessionRecord>,
    active_sessions: BTreeSet<SessionId>,
    presence: PresenceRegistry,
    replay: ReplayLog,
    dedupe: DedupeIndex,
    outboxes: HashMap<SessionId, VecDeque<RoomOutput>>,
    snapshot_cache: RefCell<Option<CachedSnapshot>>,
    joins: usize,
}

impl Room {
    /// Open a room over `diagram` at revision 0. The reducer is the
    /// authoritative engine; the config supplies every bound.
    #[must_use]
    pub fn new(diagram: Diagram, reducer: Box<dyn RoomReducer>, config: RoomConfig) -> Self {
        Self {
            replay: ReplayLog::new(config.replay_log_capacity),
            dedupe: DedupeIndex::new(config.dedupe_capacity),
            diagram,
            revision: 0,
            base_validated: false,
            versions: engine::FieldVersions::new(),
            reducer,
            commit_sink: None,
            config,
            sessions: HashMap::new(),
            active_sessions: BTreeSet::new(),
            presence: PresenceRegistry::default(),
            outboxes: HashMap::new(),
            snapshot_cache: RefCell::new(None),
            joins: 0,
        }
    }

    /// Convenience constructor backed by the reference `sqlly-diagram-engine`
    /// [`engine::Reducer`].
    #[must_use]
    pub fn with_engine(diagram: Diagram, config: RoomConfig) -> Self {
        Self::new(diagram, Box::new(engine::Reducer), config)
    }

    /// Install or clear a durable [`CommitSink`] invoked automatically on
    /// every accepted command submitted through [`Self::handle_envelope`].
    pub fn set_commit_sink(&mut self, sink: Option<Box<dyn CommitSink>>) {
        self.commit_sink = sink;
    }

    /// The current canonical document.
    #[must_use]
    pub fn diagram(&self) -> &Diagram {
        &self.diagram
    }

    /// The current room revision (starts at 0, +1 per accepted batch).
    #[must_use]
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// The room's tracked per-`(object, field)` versions and delete tombstones
    /// (Spec §5.1).
    #[must_use]
    pub fn field_versions(&self) -> &engine::FieldVersions {
        &self.versions
    }

    /// Current version of `(object, field)`; 0 when never touched.
    #[must_use]
    pub fn version_of(&self, object: engine::ObjectId, field: &'static str) -> u64 {
        self.versions.version_of(object, field)
    }

    /// The room configuration.
    #[must_use]
    pub fn config(&self) -> &RoomConfig {
        &self.config
    }

    /// Summaries for every known session (open or closed).
    #[must_use]
    pub fn sessions(&self) -> Vec<SessionInfoView> {
        self.sessions.values().map(SessionRecord::view).collect()
    }

    /// One session's summary.
    #[must_use]
    pub fn session_info(&self, session: SessionId) -> Option<SessionInfoView> {
        self.sessions.get(&session).map(SessionRecord::view)
    }

    /// A session's live presence entry, if any.
    #[must_use]
    pub fn presence(&self, session: SessionId) -> Option<&crate::presence::PresenceEntry> {
        self.presence.get(session)
    }

    /// Number of open (Active) sessions.
    #[must_use]
    pub fn open_session_count(&self) -> usize {
        self.active_sessions.len()
    }

    /// Drain one session's outbound queue (handshake responses, snapshots,
    /// commits, presence, everything). The host delivers these over the
    /// session's channels.
    pub fn take_outbox(&mut self, session: SessionId) -> Vec<RoomOutput> {
        let drained = match self.outboxes.get_mut(&session) {
            Some(queue) => queue.drain(..).collect(),
            None => Vec::new(),
        };
        if !self.active_sessions.contains(&session) {
            self.outboxes.remove(&session);
        }
        drained
    }

    /// Length of a session's queued outbound outputs (backpressure
    /// introspection).
    #[must_use]
    pub fn outbox_len(&self, session: SessionId) -> usize {
        self.outboxes.get(&session).map_or(0, VecDeque::len)
    }

    // -- session lifecycle ---------------------------------------------------

    /// Process an open-room handshake: negotiate version and capabilities,
    /// verify the target diagram ID, register the session (disambiguating
    /// duplicate display names per Spec §7), then queue the response and
    /// (when the client is cold or too far behind) the snapshot and/or
    /// replayed commits.
    ///
    /// # Errors
    ///
    /// [`RoomError::Protocol`] on an unsupported major version or malformed
    /// `diagram_id`, [`RoomError::ProtocolMismatch`] on unknown capability
    /// bits, [`RoomError::DiagramMismatch`] when `join.request.diagram_id`
    /// does not match this room's diagram, [`RoomError::SessionExists`] when
    /// the session ID is taken.
    pub fn open_session(&mut self, join: SessionJoin, now_ms: u64) -> Result<(), RoomError> {
        check_peer_major(join.request.protocol_major).map_err(RoomError::Protocol)?;
        if !capability::all_known(join.request.capability_mask) {
            return Err(RoomError::ProtocolMismatch);
        }
        let requested_diagram = DiagramId::new(
            wire_uuid::uuid_from_bytes(&join.request.diagram_id, "diagram_id")
                .map_err(RoomError::Protocol)?,
        );
        if requested_diagram != self.diagram.id {
            return Err(RoomError::DiagramMismatch {
                requested: requested_diagram,
                actual: self.diagram.id,
            });
        }
        if self.sessions.contains_key(&join.session_id) {
            return Err(RoomError::SessionExists(join.session_id));
        }

        let role = Role::from_wire(join.role);
        let granted = join.request.capability_mask & capability::KNOWN_MASK;
        let color = self.config.palette[self.joins % self.config.palette.len()];
        self.joins += 1;
        let active_names: HashSet<&str> = self
            .active_sessions
            .iter()
            .filter_map(|id| self.sessions.get(id))
            .map(|record| record.display_name.as_str())
            .collect();
        let display_name =
            SessionRecord::disambiguate_display_name(&join.display_name, &active_names);

        let last_revision = join.request.last_revision;
        let snapshot_required =
            last_revision == 0 || !self.replay.covers(last_revision, self.revision);
        // Majors match (checked above), so the negotiated minor is the
        // lower of the two. With today's `PROTOCOL_MINOR == 0` this always
        // lands on ours; the general shape stays for future minor bumps.
        #[allow(clippy::unnecessary_min_or_max)]
        let negotiated_minor = join.request.protocol_minor.min(PROTOCOL_MINOR);

        self.sessions.insert(
            join.session_id,
            SessionRecord {
                id: join.session_id,
                actor: join.actor,
                display_name: display_name.clone(),
                role,
                capabilities: granted,
                color,
                presence_sequence: 0,
                state: SessionState::Active,
                last_seen_ms: now_ms,
            },
        );
        self.active_sessions.insert(join.session_id);
        self.outboxes.insert(join.session_id, VecDeque::new());
        self.presence
            .register(join.session_id, &display_name, now_ms);

        let response = wire::OpenRoomResponse {
            session_id: wire_uuid::uuid_to_bytes(join.session_id.as_uuid()),
            revision: self.revision,
            protocol_minor: negotiated_minor,
            snapshot_required,
            capability_mask: granted,
            role: role.to_wire() as i32,
            color_rgba: color,
        };
        self.push_output(join.session_id, RoomOutput::OpenRoom(response));
        if snapshot_required {
            self.push_output(join.session_id, RoomOutput::Snapshot(self.snapshot()));
        } else if self.revision > last_revision {
            for event in self.replay.events_after(last_revision) {
                self.push_output(
                    join.session_id,
                    RoomOutput::Envelope(wire::ServerEnvelope {
                        body: Some(ServerBody::Commit(event)),
                    }),
                );
            }
        }

        // Tell the other sessions someone joined (Spec §7: the room bounds
        // the label at open), and hand the newcomer the current presence
        // roster — otherwise a late joiner never learns about the sessions
        // that opened before it.
        self.broadcast_presence_event(
            join.session_id,
            &display_name,
            wire::Presence::default(),
            false,
        );
        self.send_presence_roster(join.session_id);
        Ok(())
    }

    /// Queue one presence event per existing open session so a newcomer
    /// starts with the full roster (Spec §7: initial sync).
    fn send_presence_roster(&mut self, newcomer: SessionId) {
        let mut overflowed = false;
        let max_outbox = self.config.max_outbox_per_session;
        for &session in &self.active_sessions {
            if session == newcomer {
                continue;
            }
            let Some(entry) = self.presence.get(session) else {
                continue;
            };
            let queue = self.outboxes.entry(newcomer).or_default();
            if queue.len() >= max_outbox {
                overflowed = true;
                break;
            }
            let event = wire::ServerEnvelope {
                body: Some(ServerBody::Presence(wire::PresenceEvent {
                    session_id: wire_uuid::uuid_to_bytes(session.as_uuid()),
                    display_name: entry.display_name.clone(),
                    presence: Some(entry.presence.clone()),
                    departed: false,
                })),
            };
            queue.push_back(RoomOutput::Envelope(event));
        }
        if overflowed {
            self.handle_slow_subscriber(newcomer);
        }
    }

    /// Handle one envelope from a session. Everything the session receives
    /// in reply lands in its outbox. When a durable [`CommitSink`] is
    /// installed via [`Self::set_commit_sink`], accepted commands are handed
    /// to it BEFORE state is installed or broadcast (Spec §5.3).
    ///
    /// # Errors
    ///
    /// [`RoomError::UnknownSession`] / [`RoomError::SessionClosed`] when the
    /// session is gone; [`RoomError::Protocol`] when the envelope fails
    /// post-decode validation (the host should drop the connection);
    /// [`RoomError::CommitFailed`] when the durable commit sink fails (leaving
    /// room state and outboxes untouched).
    pub fn handle_envelope(
        &mut self,
        session: SessionId,
        envelope: &wire::ClientEnvelope,
        now_ms: u64,
    ) -> Result<(), RoomError> {
        let mut sink = self.commit_sink.take();
        let outcome = match sink.as_deref_mut() {
            Some(hook) => self.handle_envelope_inner(session, envelope, now_ms, Some(hook)),
            None => self.handle_envelope_inner(session, envelope, now_ms, None),
        };
        self.commit_sink = sink;
        outcome
    }

    /// Handle one envelope with a per-call durable [`CommitSink`] hook
    /// (Spec §5.3). Overrides any room-level sink for this call.
    ///
    /// # Errors
    ///
    /// Same as [`Self::handle_envelope`].
    pub fn handle_envelope_with_commit_hook<S: CommitSink>(
        &mut self,
        session: SessionId,
        envelope: &wire::ClientEnvelope,
        now_ms: u64,
        sink: &mut S,
    ) -> Result<(), RoomError> {
        self.handle_envelope_inner(session, envelope, now_ms, Some(sink))
    }

    /// Submit one command batch with a per-call durable [`CommitSink`] hook
    /// (Spec §5.3). The hook runs after validation and preparation, and BEFORE
    /// room state installation, revision bump, ACK, or broadcast. On hook
    /// failure, returns [`RoomError::CommitFailed`] with room state untouched
    /// and nothing broadcast.
    ///
    /// # Errors
    ///
    /// Same as [`Self::handle_envelope`].
    pub fn submit_with_commit_hook<S: CommitSink>(
        &mut self,
        session: SessionId,
        batch: wire::CommandBatch,
        now_ms: u64,
        sink: &mut S,
    ) -> Result<(), RoomError> {
        let envelope = wire::ClientEnvelope {
            body: Some(ClientBody::Command(batch)),
        };
        self.handle_envelope_inner(session, &envelope, now_ms, Some(sink))
    }

    fn handle_envelope_inner(
        &mut self,
        session: SessionId,
        envelope: &wire::ClientEnvelope,
        now_ms: u64,
        commit_hook: Option<&mut dyn CommitSink>,
    ) -> Result<(), RoomError> {
        let record = self
            .sessions
            .get_mut(&session)
            .ok_or(RoomError::UnknownSession(session))?;
        match record.state {
            SessionState::Active => record.last_seen_ms = now_ms,
            SessionState::Closed(reason) => {
                return Err(RoomError::SessionClosed {
                    session,
                    reason: reason.as_str(),
                });
            }
        }

        validate_client_envelope(envelope).map_err(RoomError::Protocol)?;
        let (role, capabilities, actor) = {
            let record = &self.sessions[&session];
            (record.role, record.capabilities, record.actor)
        };

        match &envelope.body {
            Some(ClientBody::Command(batch)) => {
                let command_id = wire_uuid::uuid_from_bytes(&batch.command_id, "command_id")
                    .map(CommandId::new)
                    .unwrap_or(CommandId::NIL);
                if !role.can_submit() {
                    self.reject(
                        session,
                        command_id,
                        wire::Rejection {
                            code: wire::ErrorCode::Unauthorized as i32,
                            message: "viewer sessions cannot submit commands".to_owned(),
                            ..wire::Rejection::default()
                        },
                    );
                    return Ok(());
                }
                self.submit(session, actor, batch, command_id, commit_hook)?;
            }
            Some(ClientBody::Presence(presence)) => {
                if capability::has(capabilities, PRESENCE) {
                    let mut presence = presence.clone();
                    if !capability::has(capabilities, DRAG_PREVIEWS) {
                        // Cursor traffic without drag-preview rights: strip
                        // the preview, keep the cursor.
                        presence.drag_preview = None;
                    }
                    self.handle_presence(session, presence, now_ms);
                }
            }
            Some(ClientBody::Ping(ping)) => {
                self.push_output(
                    session,
                    RoomOutput::Envelope(wire::ServerEnvelope {
                        body: Some(ServerBody::Pong(wire::Heartbeat { nonce: ping.nonce })),
                    }),
                );
            }
            Some(ClientBody::Resume(resume)) if capability::has(capabilities, RESUME) => {
                self.handle_resume(session, actor, resume.clone());
            }
            Some(ClientBody::Resume(_)) => {} // RESUME not granted: ignored
            // validate_client_envelope rejected bodyless envelopes already.
            None => {}
        }
        Ok(())
    }

    /// Close a session (host-driven drop) and broadcast the departure.
    /// Closing twice is a no-op.
    ///
    /// # Errors
    ///
    /// [`RoomError::UnknownSession`] when the session never existed.
    pub fn disconnect_session(
        &mut self,
        session: SessionId,
        reason: CloseReason,
    ) -> Result<(), RoomError> {
        let record = self
            .sessions
            .get_mut(&session)
            .ok_or(RoomError::UnknownSession(session))?;
        if record.state == SessionState::Active {
            record.state = SessionState::Closed(reason);
        }
        self.active_sessions.remove(&session);
        if let Some(entry) = self.presence.remove(session) {
            self.broadcast_presence_event(session, &entry.display_name, entry.presence, true);
        }
        Ok(())
    }

    /// Time-driven sweeps: disconnect silent sessions, expire stale presence
    /// (Spec §7: cursor disappears on disconnect or TTL expiry). Returns the
    /// sessions closed by this tick.
    pub fn tick(&mut self, now_ms: u64) -> Vec<SessionId> {
        let mut closed = Vec::new();
        // `active_sessions` is already in ascending `SessionId` order ->
        // deterministic close order without sorting.
        let timed_out: Vec<SessionId> = self
            .active_sessions
            .iter()
            .copied()
            .filter(|id| {
                self.sessions
                    .get(id)
                    .is_some_and(|record| record.is_timed_out(now_ms, &self.config))
            })
            .collect();
        for session in timed_out {
            if self
                .disconnect_session(session, CloseReason::HeartbeatTimeout)
                .is_ok()
            {
                closed.push(session);
            }
        }

        for session in self.presence.expired(now_ms, self.config.presence_ttl_ms) {
            if let Some(entry) = self.presence.remove(session) {
                self.broadcast_presence_event(session, &entry.display_name, entry.presence, true);
            }
        }
        closed
    }

    // -- snapshot / replay ---------------------------------------------------

    /// Returns `(encoded_document_bytes, sha256)` cached by `self.revision`.
    fn encoded_snapshot(&self) -> (Arc<Vec<u8>>, [u8; 32]) {
        if let Some((rev, bytes, digest)) = self.snapshot_cache.borrow().as_ref()
            && *rev == self.revision
        {
            return (Arc::clone(bytes), *digest);
        }
        let bytes = sqlly_diagram_protocol::encode_document_bytes(&self.diagram)
            .expect("room state is always wire-encodable");
        let digest = sha256(&bytes);
        let arc = Arc::new(bytes);
        *self.snapshot_cache.borrow_mut() = Some((self.revision, Arc::clone(&arc), digest));
        (arc, digest)
    }

    /// Encode the current document as a snapshot response: the prost
    /// `Document` bytes plus their SHA-256 (Spec §6.2: validate hash before
    /// trusting a payload).
    #[must_use]
    pub fn snapshot(&self) -> wire::SnapshotResponse {
        let (bytes, digest) = self.encoded_snapshot();
        wire::SnapshotResponse {
            revision: self.revision,
            sha256: digest.to_vec(),
            payload: Some(wire::snapshot_response::Payload::Document((*bytes).clone())),
        }
    }

    /// Encode the current document as paginated [`wire::SnapshotPage`]
    /// responses with at most `max_chunk_bytes` per chunk and
    /// `chunks_per_page` chunks per page (Spec §6.2/§6.3).
    #[must_use]
    pub fn snapshot_pages(
        &self,
        max_chunk_bytes: usize,
        chunks_per_page: usize,
    ) -> Vec<wire::SnapshotResponse> {
        let (bytes, digest_arr) = self.encoded_snapshot();
        let digest = digest_arr.to_vec();
        let chunk_size = max_chunk_bytes.max(1);
        let per_page = chunks_per_page.max(1);

        let total_chunks = if bytes.is_empty() {
            1
        } else {
            bytes.len().div_ceil(chunk_size)
        };
        let total_pages = total_chunks.div_ceil(per_page);
        let mut pages = Vec::with_capacity(total_pages);
        for page_idx in 0..total_pages {
            let chunk_start = page_idx * per_page;
            let chunk_end = (chunk_start + per_page).min(total_chunks);
            let mut chunks = Vec::with_capacity(chunk_end - chunk_start);
            for chunk_idx in chunk_start..chunk_end {
                let data = if bytes.is_empty() {
                    Vec::new()
                } else {
                    let lo = chunk_idx * chunk_size;
                    let hi = (lo + chunk_size).min(bytes.len());
                    bytes[lo..hi].to_vec()
                };
                chunks.push(wire::SnapshotChunk {
                    chunk_index: chunk_idx as u32,
                    chunk_count: total_chunks as u32,
                    data,
                });
            }
            let final_page = page_idx + 1 == total_pages;
            let next_page_token = if final_page {
                None
            } else {
                Some(((page_idx + 1) as u32).to_be_bytes().to_vec())
            };
            pages.push(wire::SnapshotResponse {
                revision: self.revision,
                sha256: digest.clone(),
                payload: Some(wire::snapshot_response::Payload::Page(wire::SnapshotPage {
                    revision: self.revision,
                    chunks,
                    sha256: digest.clone(),
                    final_page,
                    next_page_token,
                })),
            });
        }
        pages
    }

    /// True when a client confirming `last_revision` can be repaired from
    /// the replay log alone.
    #[must_use]
    pub fn can_replay(&self, last_revision: u64) -> bool {
        self.replay.covers(last_revision, self.revision)
    }

    // -- internals -------------------------------------------------------------

    /// Submit flow: dedupe, decode, evaluate (with field versions &
    /// tombstones), commit durable hook, install, broadcast.
    fn submit(
        &mut self,
        session: SessionId,
        actor: ActorId,
        batch: &wire::CommandBatch,
        command_id: CommandId,
        commit_hook: Option<&mut dyn CommitSink>,
    ) -> Result<(), RoomError> {
        let key = DedupeKey { actor, command_id };

        // 1. Idempotency: a retry re-receives its cached result.
        if let Some(cached) = self.dedupe.get(&key) {
            let result = cached.clone();
            self.push_output(
                session,
                RoomOutput::Envelope(wire::ServerEnvelope {
                    body: Some(ServerBody::Result(result)),
                }),
            );
            return Ok(());
        }

        // 2. Decode into an engine batch with the session-derived actor.
        let mirror_batch = match engine::command_batch_from_wire(batch.clone(), actor) {
            Ok(mirror) => mirror,
            Err(err) => {
                self.reject(
                    session,
                    command_id,
                    wire::Rejection {
                        code: wire::ErrorCode::ProtocolMismatch as i32,
                        message: err.to_string(),
                        current_revision: self.revision,
                        ..wire::Rejection::default()
                    },
                );
                return Ok(());
            }
        };

        // 3. A batch claiming a base revision ahead of the room head cannot
        //    exist; behind is a rebase arbitrated by `apply_at_revision_in_place`
        //    against `self.versions` and delete tombstones (Spec §5.1).
        if mirror_batch.base_revision > self.revision {
            self.reject(
                session,
                command_id,
                wire::Rejection {
                    code: wire::ErrorCode::RevisionConflict as i32,
                    message: format!(
                        "batch base revision {} is ahead of the room revision {}",
                        mirror_batch.base_revision, self.revision
                    ),
                    current_revision: self.revision,
                    ..wire::Rejection::default()
                },
            );
            return Ok(());
        }

        // 4. Authoritative evaluation in place (zero Diagram::clone, zero
        //    FieldVersions::clone when no CommitSink is installed). If a
        //    CommitSink is present, snapshot versions only so we can roll back
        //    both diagram (via inverse) and versions on sink error.
        let versions_backup = commit_hook.as_ref().map(|_| self.versions.clone());
        match self.reducer.apply_at_revision_in_place(
            &mut self.diagram,
            &mut self.versions,
            self.revision,
            &mirror_batch,
            self.base_validated,
        ) {
            Err(error) => {
                let mut rejection = engine::rejection_from_error(&error);
                rejection.current_revision = self.revision;
                self.reject(session, command_id, rejection);
                Ok(())
            }
            Ok((mut committed_event, inverse)) => {
                let new_revision = self.revision + 1;
                committed_event.revision = new_revision;
                committed_event.command_id = command_id;
                committed_event.actor = actor;

                // 5. Prepare wire event and commit to durable storage BEFORE
                //    advancing revision or broadcasting (Spec §5.3).
                let commit = match engine::committed_batch_to_wire(&committed_event) {
                    Ok(commit) => commit,
                    Err(err) => {
                        let _ = engine::apply_operations_only(&mut self.diagram, &inverse);
                        if let Some(prev) = versions_backup {
                            self.versions = prev;
                        }
                        self.reject(
                            session,
                            command_id,
                            wire::Rejection {
                                code: wire::ErrorCode::Internal as i32,
                                message: err.to_string(),
                                current_revision: self.revision,
                                ..wire::Rejection::default()
                            },
                        );
                        return Ok(());
                    }
                };

                if let Some(sink) = commit_hook {
                    let prepared = PreparedCommit {
                        diagram_id: self.diagram.id,
                        revision: new_revision,
                        session,
                        actor,
                        command_id,
                        event: &committed_event,
                        diagram: &self.diagram,
                        versions: &self.versions,
                    };
                    if let Err(reason) = sink.commit(&prepared) {
                        // Spec §5.3: on durable commit failure neither publish
                        // nor report accepted revision; roll back room state.
                        let _ = engine::apply_operations_only(&mut self.diagram, &inverse);
                        if let Some(prev) = versions_backup {
                            self.versions = prev;
                        }
                        return Err(RoomError::CommitFailed(reason));
                    }
                }

                // 6. Finalize revision, invalidate snapshot cache, record
                //    replay log and dedupe.
                self.revision = new_revision;
                self.base_validated = true;
                self.snapshot_cache.get_mut().take();
                self.replay.push(commit.clone());

                // 7. ACK the submitter, then broadcast the commit to everyone
                //    (submitter included — its confirmed state advances on the
                //    commit, never on the ACK alone, Spec §6).
                let result = wire::CommandResult {
                    command_id: wire_uuid::uuid_to_bytes(command_id.as_uuid()),
                    revision: new_revision,
                    result: Some(wire::command_result::Result::Accepted(true)),
                };
                self.dedupe.insert(key, result.clone());
                self.push_output(
                    session,
                    RoomOutput::Envelope(wire::ServerEnvelope {
                        body: Some(ServerBody::Result(result)),
                    }),
                );

                // Broadcast directly over `active_sessions` (zero Vec alloc,
                // zero sorting; defer any rare slow-subscriber disconnect).
                let max_outbox = self.config.max_outbox_per_session;
                let mut overflowed = Vec::new();
                let mut remaining = self.active_sessions.len();
                let mut commit_slot = Some(commit);
                for &other in &self.active_sessions {
                    remaining -= 1;
                    let queue = self.outboxes.entry(other).or_default();
                    if queue.len() >= max_outbox {
                        overflowed.push(other);
                    } else {
                        let body = if remaining == 0 {
                            commit_slot.take().expect("last active session")
                        } else {
                            commit_slot.as_ref().expect("commit available").clone()
                        };
                        queue.push_back(RoomOutput::Envelope(wire::ServerEnvelope {
                            body: Some(ServerBody::Commit(body)),
                        }));
                    }
                }
                for slow in overflowed {
                    self.handle_slow_subscriber(slow);
                }
                Ok(())
            }
        }
    }

    /// Queue a rejection for the submitter.
    fn reject(&mut self, session: SessionId, command_id: CommandId, rejection: wire::Rejection) {
        let result = wire::CommandResult {
            command_id: wire_uuid::uuid_to_bytes(command_id.as_uuid()),
            revision: 0,
            result: Some(wire::command_result::Result::Rejected(rejection)),
        };
        self.push_output(
            session,
            RoomOutput::Envelope(wire::ServerEnvelope {
                body: Some(ServerBody::Result(result)),
            }),
        );
    }

    /// Presence update: sequence-gate, then broadcast to every other open
    /// session.
    fn handle_presence(&mut self, session: SessionId, presence: wire::Presence, now_ms: u64) {
        let last_accepted = self
            .sessions
            .get(&session)
            .map_or(0, |record| record.presence_sequence);
        if presence.sequence <= last_accepted {
            return; // stale sample (Spec §7: discard stale sequences)
        }
        if let Some(record) = self.sessions.get_mut(&session) {
            record.presence_sequence = presence.sequence;
        }
        let display_name = self
            .presence
            .display_name(session)
            .unwrap_or_default()
            .to_owned();
        if self
            .presence
            .apply(session, presence.clone(), last_accepted, now_ms)
        {
            self.broadcast_presence_event(session, &display_name, presence, false);
        }
    }

    /// Resume flow (Spec §6: "Connection opens with resume or initial
    /// sync"): resend cached results for the client's pending commands, then
    /// replay what the log still covers, or demand a snapshot resync.
    fn handle_resume(&mut self, session: SessionId, actor: ActorId, resume: wire::Resume) {
        for bytes in &resume.pending_command_ids {
            let Ok(command_id) = wire_uuid::uuid_from_bytes(bytes, "pending_command_id") else {
                continue;
            };
            if let Some(cached) = self
                .dedupe
                .get(&DedupeKey {
                    actor,
                    command_id: CommandId::new(command_id),
                })
                .cloned()
            {
                self.push_output(
                    session,
                    RoomOutput::Envelope(wire::ServerEnvelope {
                        body: Some(ServerBody::Result(cached)),
                    }),
                );
            }
        }

        if resume.last_revision >= self.revision {
            return;
        }
        if self.replay.covers(resume.last_revision, self.revision) {
            for event in self.replay.events_after(resume.last_revision) {
                self.push_output(
                    session,
                    RoomOutput::Envelope(wire::ServerEnvelope {
                        body: Some(ServerBody::Commit(event)),
                    }),
                );
            }
        } else {
            let revision = self.revision;
            self.push_output(
                session,
                RoomOutput::Envelope(wire::ServerEnvelope {
                    body: Some(ServerBody::Resync(wire::ResyncRequired {
                        revision,
                        reason: "replay log no longer covers your revision".to_owned(),
                    })),
                }),
            );
            self.push_output(session, RoomOutput::Snapshot(self.snapshot()));
        }
    }

    /// Queue an enriched presence event for every open session except
    /// `except`.
    fn broadcast_presence_event(
        &mut self,
        except: SessionId,
        display_name: &str,
        presence: wire::Presence,
        departed: bool,
    ) {
        let recipient_count = self
            .active_sessions
            .iter()
            .filter(|&&s| s != except)
            .count();
        if recipient_count == 0 {
            return;
        }
        let event = wire::ServerEnvelope {
            body: Some(ServerBody::Presence(wire::PresenceEvent {
                session_id: wire_uuid::uuid_to_bytes(except.as_uuid()),
                display_name: display_name.to_owned(),
                presence: Some(presence),
                departed,
            })),
        };
        let max_outbox = self.config.max_outbox_per_session;
        let mut overflowed = Vec::new();
        let mut remaining = recipient_count;
        let mut event_slot = Some(event);
        for &session in &self.active_sessions {
            if session == except {
                continue;
            }
            remaining -= 1;
            let queue = self.outboxes.entry(session).or_default();
            if queue.len() >= max_outbox {
                overflowed.push(session);
            } else {
                let msg = if remaining == 0 {
                    event_slot.take().expect("last recipient")
                } else {
                    event_slot.as_ref().expect("event available").clone()
                };
                queue.push_back(RoomOutput::Envelope(msg));
            }
        }
        for slow in overflowed {
            self.handle_slow_subscriber(slow);
        }
    }

    /// Queue an output for one session, disconnecting it when its queue
    /// overflows (Spec §5.3: a slow subscriber is disconnected with a resync
    /// demand rather than blocking other users).
    fn push_output(&mut self, session: SessionId, output: RoomOutput) {
        let overflowing = self
            .outboxes
            .get(&session)
            .is_some_and(|queue| queue.len() >= self.config.max_outbox_per_session);
        if overflowing {
            self.handle_slow_subscriber(session);
            return;
        }
        self.outboxes.entry(session).or_default().push_back(output);
    }

    /// Disconnect a slow subscriber whose outbox overflowed, replacing its
    /// backlog with a resync demand plus snapshot.
    fn handle_slow_subscriber(&mut self, session: SessionId) {
        let snapshot = self.snapshot();
        let revision = self.revision;
        let queue = self.outboxes.entry(session).or_default();
        queue.clear();
        queue.push_back(RoomOutput::Envelope(wire::ServerEnvelope {
            body: Some(ServerBody::Resync(wire::ResyncRequired {
                revision,
                reason: "slow subscriber: outbound queue overflow".to_owned(),
            })),
        }));
        queue.push_back(RoomOutput::Snapshot(snapshot));
        if let Some(record) = self.sessions.get_mut(&session) {
            record.state = SessionState::Closed(CloseReason::SlowSubscriber);
        }
        self.active_sessions.remove(&session);
        if let Some(entry) = self.presence.remove(session) {
            self.broadcast_presence_event(session, &entry.display_name, entry.presence, true);
        }
    }
}

/// SHA-256 over exactly the snapshot payload bytes.
pub(crate) fn sha256(bytes: &[u8]) -> [u8; 32] {
    use sha2::Digest;
    sha2::Sha256::digest(bytes).into()
}
