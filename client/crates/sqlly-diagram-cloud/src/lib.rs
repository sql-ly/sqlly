//! `sqlly-diagram-cloud`: future cloud collaboration contracts and security
//! verification suite (Spec §§3.1, 13, 14).
//!
//! This crate defines **contracts, reference validators/stores, guards, and
//! security tests only** — there is no production hosted gateway, billing,
//! account registration, or web server in this release (Spec §1, §13).
//!
//! # Modules
//!
//! * [`auth`] — [`Principal`] (`AccountPrincipal`, `GuestPrincipal`),
//!   [`TokenClaims`], [`TokenValidator`], and [`HmacTokenValidator`] (verifies
//!   issuer, audience, signature, expiry, and revocation; never trusts
//!   client-supplied identity).
//! * [`invite`] — [`InviteStore`] and [`InMemoryInviteStore`] with high-entropy
//!   token generation, SHA-256 hashing at rest, room/tenant scope,
//!   `SessionRole::{Owner, Admin, Editor, Viewer}`, expiry, revocation, and
//!   optional `max_uses`.
//! * [`guard`] — [`RoomAccessGuard`] enforcing default-private rooms, tenant
//!   and room isolation, per-command role gates (`Viewer` denied writes),
//!   subscription checks, and immediate disconnect of active sessions on
//!   revocation.
//! * [`audit`] — [`AuditEvent`] and [`AuditSink`] logging metadata only
//!   (`timestamp_ms`, `tenant_id`, `room_id`, `actor_id`, `command_id`,
//!   `object_ids`, `outcome`) with type-level redaction guarantees: no schema
//!   names, SQL, cursor coordinates, or secrets can enter the audit log.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod audit;
pub mod auth;
pub mod guard;
pub mod invite;

pub use audit::{AuditAction, AuditEvent, AuditOutcome, AuditSink, InMemoryAuditSink};
pub use auth::{
    AccountPrincipal, AuthError, GuestPrincipal, HmacTokenValidator, Principal, RoomId, TenantId,
    TokenClaims, TokenValidator,
};
pub use guard::{ClientHints, GuardError, RoomAccessGuard};
pub use invite::{
    DeterministicEntropy, EntropySource, InMemoryInviteStore, InviteConfig, InviteError,
    InviteRecord, InviteStore, IssuedInvite,
};
