//! `sqlly-diagram-room`: the authoritative collaboration room for SQLLY
//! Diagram Studio (Spec §5.3).
//!
//! A [`Room`] owns the canonical document, the revision counter, the session
//! registry, the dedupe index, the bounded replay log, the presence map and
//! per-session outbound queues. It processes submitted batches **serially**,
//! assigns one revision per accepted atomic batch, and broadcasts committed
//! events in authoritative order.
//!
//! # Runtime neutrality
//!
//! The room is a plain value type driven by its host:
//!
//! * every call takes `now_ms` — the room never reads a clock, so tests step
//!   simulated time and run identical logic;
//! * outputs queue per session as [`RoomOutput`] values and are drained via
//!   [`Room::take_outbox`] — no callbacks, no locks, no async runtime;
//! * queues are hard-bounded: a slow subscriber is disconnected with a
//!   resync demand instead of blocking the room ([`RoomConfig`]);
//! * sessions heartbeat every 15 s and time out at 45 s; presence entries
//!   expire on the same TTL and stale sequence numbers are dropped.
//!
//! # The engine seam
//!
//! Reducer evaluation goes through [`crate::engine_api`], the single module
//! naming the `sqlly-diagram-engine` API surface and the protocol's wire
//! conversions for it.
//!
//! # Scope
//!
//! The room does no I/O, holds no credentials, and never touches GPUI or
//! database drivers. Transport bindings live in the transport crates;
//! durable storage is `sqlly-diagram-storage`'s job.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod config;
pub mod engine_api;
pub mod error;
pub mod history;
pub mod presence;
pub mod room;
pub mod session;

pub use config::{DEFAULT_PALETTE, RoomConfig};
pub use error::{CloseReason, RoomError};
pub use presence::PresenceEntry;
pub use room::{
    CommitSink, LegacyReducerAdapter, PreparedCommit, Room, RoomOutput, RoomReducer, SessionJoin,
};
pub use session::{Role, SessionInfoView, SessionState};
