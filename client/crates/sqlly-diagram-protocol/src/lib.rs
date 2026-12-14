//! `sqlly-diagram-protocol`: the `sqlly.diagram.v1` wire contract for SQLLY
//! Diagram Studio — protobuf message definitions, version negotiation,
//! capability/limit constants and conversions to the canonical model and
//! engine types.
//!
//! # Layering
//!
//! * [`wire`] / [`gen`] — the generated prost message types for
//!   `proto/diagram/v1/{diagram,document}.proto` (package `sqlly.diagram.v1`).
//!   Pure data: no I/O, no GPUI, no database — transport crates implement the
//!   bindings.
//! * [`version`], [`capability`], [`limits`] — negotiation and bounds
//!   constants shared by every transport (native, WASM, local).
//! * [`validate`] — the post-decode checks that keep unknown variants explicit.
//! * [`convert`] *(feature `convert`, default on)* — `TryFrom` conversions
//!   between wire messages and `sqlly-diagram-model` / `sqlly-diagram-engine`
//!   types. This is the only place that touches those crates.
//!
//! # The prost unknown-field hazard, and how this crate compensates
//!
//! prost (like most protobuf runtimes) **discards fields it does not know**.
//! Two consequences matter for a forward-compatible realtime contract
//! (Spec §6.2):
//!
//! 1. A *newer* peer sending a `oneof` variant this build does not know leaves
//!    the decoded `oneof` as `None` — the variant silently vanishes. If code
//!    treated `None` as "nothing to do", a rename or a delete from a newer
//!    client would become a silent no-op.
//! 2. An enum value this build does not know decodes to the field's default
//!    (`0`, the `*_UNSPECIFIED` sentinel) through prost's accessors; the raw
//!    `i32` keeps the true value but nothing forces code to look at it.
//!
//! This crate compensates in four ways instead of relying on silent drops:
//!
//! * **Explicit post-decode rejection.** Every oneof-carrying message has a
//!   `validate` ([`validate::ValidateOneof`], [`validate::validate_client_envelope`])
//!   that turns a missing variant into [`error::ProtocolError::UnknownVariant`].
//!   Transports call it immediately after `decode`. Conversions repeat the
//!   check so a converted message can never be an implicit no-op.
//! * **Raw enum validation.** Enum fields are converted from their raw `i32`
//!   through `prost::Enumeration::try_from`, so both the unspecified sentinel
//!   and unknown values fail with
//!   [`error::ProtocolError::UnknownEnumValue`] instead of decoding as a
//!   default.
//! * **Negotiation, not hope.** [`version::ProtocolVersion`] rejects foreign
//!   major versions outright and pins both peers to the lower of their minor
//!   versions ([`version::PROTOCOL_MINOR`] bumps with every additive change);
//!   [`capability`] masks declare which optional features each side actually
//!   implements.
//! * **A committed descriptor set.** The compatibility tests compare the
//!   compiled `FileDescriptorSet` against a committed golden copy, so any
//!   accidental tag, type or name change fails CI before it ships.
//!
//! # Tag discipline
//!
//! Wire tags are never reused. Removed tags are named in `reserved` comments
//! at the removal site (see `Operation` for the one pre-freeze change from the
//! Spec §6.2 starter). New variants always append with the next free tag and
//! bump [`version::PROTOCOL_MINOR`].

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod capability;
pub mod envelope;
pub mod error;
pub mod limits;
pub mod uuid;
pub mod validate;
pub mod version;

/// Generated prost message types, mounted at the `sqlly.diagram.v1` package
/// path. Prefer the flat [`wire`] re-export.
pub mod generated {
    /// Protobuf package `sqlly.diagram.v1`, generated from
    /// `proto/diagram/v1/{diagram,document}.proto`.
    #[allow(clippy::all, missing_docs)]
    pub mod sqlly {
        /// Diagram Studio protocol namespace.
        pub mod diagram {
            /// Major version 1 of the wire contract.
            pub mod v1 {
                include!(concat!(env!("OUT_DIR"), "/sqlly.diagram.v1.rs"));
            }
        }
    }
}

/// Flat re-export of the generated `sqlly.diagram.v1` wire messages. All
/// conversions and tests are written against this module.
pub mod wire {
    pub use crate::generated::sqlly::diagram::v1::*;
}

/// Conversions between wire messages and the canonical model/engine types.
#[cfg(feature = "convert")]
pub mod convert;

#[cfg(feature = "convert")]
pub use convert::{decode_document_bytes, encode_document_bytes};
pub use error::{ProtocolError, Result};
pub use version::{PROTOCOL_MAJOR, PROTOCOL_MINOR, ProtocolVersion, SUBPROTOCOL};
