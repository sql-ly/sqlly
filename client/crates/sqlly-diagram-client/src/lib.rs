//! `sqlly-diagram-client`: the editor-side collaboration session for SQLLY
//! Diagram Studio (Spec §6).
//!
//! A [`DiagramSession`] binds the editor to a room — local or remote —
//! through one semantic contract:
//!
//! * **Optimistic editing.** [`DiagramSession::submit`] pre-checks the batch
//!   against the confirmed document (lightweight feedback), predicts its
//!   effect into the optimistic overlay and queues the intent. The ACK and
//!   the committed event may arrive in either order; only the committed
//!   event advances the confirmed document (Spec §6: "ACK alone never
//!   advances the confirmed state").
//! * **Rollback and rebase.** A rejection removes the offending intent and
//!   rebuilds the overlay; a resync demand suspends prediction for every
//!   intent (retained, never silently dropped) until a snapshot re-bases
//!   the session; [`DiagramSession::retry`] re-bases an intent explicitly.
//! * **Server-ordered application.** Committed events apply exactly once in
//!   strict revision order; each is verified against the room's semantic
//!   hash, and a mismatch (or an unfillable gap) demands a resync instead
//!   of guessing.
//! * **Presence.** Outbound cursor/selection/drag samples coalesce to at
//!   most 20 Hz with a movement threshold; inbound samples populate the
//!   remote table with TTL eviction. Drag previews are presence-only
//!   ([`DiagramSession::stage_drag_preview`]); the durable move is a normal
//!   batch (Spec §7).
//! * **View-state separation.** The camera, selection, filters and theme
//!   live in [`model::PersonalView`] ([`DiagramSession::view_mut`]) — local
//!   only, never canonical, never touched by server events.
//!
//! # Runtime neutrality
//!
//! The session never reads a clock, spawns or locks: the host passes
//! `now_ms` with every call, feeds [`wire::ServerEnvelope`]s in and drains
//! [`wire::ClientEnvelope`]s out. Transport bindings (in-process channels,
//! WebSocket) live in the transport crates.
//!
//! # The engine seam
//!
//! Reducer access goes through [`engine_api`], the single module naming the
//! `sqlly-diagram-engine` API surface (see its docs for the swap path when
//! the engine crate lands).

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod config;
pub mod engine_api;
pub mod error;
pub mod pending;
pub mod presence;
pub mod session;
pub mod snapshot;

pub use config::SessionConfig;
pub use error::ClientError;
pub use pending::{PendingCommand, PendingQueue, PendingStatus};
pub use presence::{RemotePresence, RemotePresenceTable};
pub use session::{ClientEvent, DiagramSession, SessionState};
pub use snapshot::{
    DEFAULT_MAX_SNAPSHOT_BYTES, SnapshotAssembler, SnapshotAssemblyStatus, chunk_snapshot,
};
