//! `sqlly-diagram-transport-local`: the in-process transport for SQLLY
//! Diagram Studio — typed channels with the exact envelope contract of the
//! future network path, plus [`LocalRoomHarness`], the deterministic
//! two-client proof harness (Spec §6/§7).
//!
//! # What lives here
//!
//! * [`WireMode`] — `Direct` passes typed values; `RoundTrip` protobuf-
//!   encodes and decodes every message before delivery, so a wire mismatch
//!   surfaces in tests instead of production.
//! * [`local_channel`] — matched bounded queues carrying one envelope per
//!   message (the local stand-in for the WebSocket path).
//! * [`LocalRoomHarness`] — one authoritative [`Room`], two-plus
//!   [`DiagramSession`]s, a simulated clock, seeded deterministic link
//!   impairments (latency, drops, reordering). Tests never sleep: they
//!   advance time and pump deliveries.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod channel;
pub mod harness;
pub mod reducer;

pub use channel::{LocalClientEnd, LocalRoomEnd, WireError, WireMode, local_channel};
pub use harness::{
    ClientId, Delivery, Direction, Lcg, LinkConditions, LocalRoomHarness, StepReport,
};
pub use reducer::PassThroughReducer;
