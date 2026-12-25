//! The remote-engine transport: everything between a SQLLY client and an
//! engine it does not host itself.
//!
//! `noise` is the zero-knowledge handshake and key storage,
//! `engine_protocol` the request/response vocabulary, and `transport` the
//! client end that dials a bridge directly or rides a relay. The framing
//! itself stays in `sqlly-wire`, which the relay links *alone* — that crate
//! boundary is what proves the relay cannot decrypt what it forwards.

pub mod engine_protocol;
#[cfg(not(target_arch = "wasm32"))]
pub mod noise;
#[cfg(not(target_arch = "wasm32"))]
pub mod transport;

/// How an engine's refusal of a statement on a SELECT-only connection starts.
/// The bridge's audit log tells such a refusal from a database error by it.
pub const READ_ONLY_POLICY: &str =
    "this connection is read-only by policy: only SELECT statements may run";
