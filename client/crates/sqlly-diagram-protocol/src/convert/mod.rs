//! Wire ⇄ model/engine conversions.
//!
//! This module is the **only** place in the crate that names
//! `sqlly-diagram-model` or `sqlly-diagram-engine` types, so a model change
//! surfaces as compile errors here and nowhere else.
//!
//! Direction conventions:
//!
//! * *Encode* — `TryFrom<&model::T> for wire::T`: borrows the canonical state,
//!   fails only on structurally impossible values (out-of-range coordinates,
//!   oversized extensions).
//! * *Decode* — `TryFrom<wire::T> for model::T`: consumes the wire message and
//!   validates everything the wire cannot express in its types — 16-byte UUID
//!   lengths, unknown enum values, duplicate map keys, entry/id agreement.
//!
//! Unknown oneof variants are rejected explicitly at every level: transports
//! call [`crate::validate`] right after `decode`, and these conversions repeat
//! the check so a converted value can never be an implicit no-op.

pub mod codec;
#[cfg(feature = "engine-convert")]
pub mod engine;

pub use codec::{decode_document_bytes, encode_document_bytes};
#[cfg(feature = "engine-convert")]
pub use engine::rejection_from_error;
pub mod ids;
pub mod model;
