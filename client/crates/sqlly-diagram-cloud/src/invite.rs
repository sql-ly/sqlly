//! Room invitation store and high-entropy token lifecycle (Spec §13).
//!
//! Invitations generate 256-bit tokens from an injected [`EntropySource`],
//! store ONLY the SHA-256 hash at rest, bind strictly to `(tenant_id, room_id,
//! role)`, and enforce expiry, explicit revocation, and optional `max_uses`.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlly_diagram_model::ActorId;
use sqlly_diagram_protocol::limits::DISPLAY_NAME_MAX_BYTES;
use sqlly_diagram_protocol::wire;
use sqlly_diagram_room::Role;
use uuid::Uuid;

use crate::auth::{ClaimRole, RoomId, TenantId, TokenClaims, constant_time_eq, hex_encode};

/// Required entropy size in bytes for invitation tokens (256 bits).
pub const INVITE_TOKEN_ENTROPY_BYTES: usize = 32;

/// Injected entropy source for invitation token and guest ID generation.
/// Keeps the cloud contract crate deterministic under test while production
/// hosts supply OS CSPRNG entropy.
pub trait EntropySource {
    /// Fill `dest` with cryptographically strong random bytes.
    fn fill_bytes(&mut self, dest: &mut [u8]);
}

/// Deterministic SHA-256 counter DRBG for repeatable tests (never for
/// production use).
#[derive(Clone, Debug)]
pub struct DeterministicEntropy {
    seed: [u8; 32],
    counter: u64,
}

impl DeterministicEntropy {
    /// Create a deterministic stream from a seed.
    #[must_use]
    pub fn new(seed: u64) -> Self {
        let digest: [u8; 32] = Sha256::digest(seed.to_be_bytes()).into();
        Self {
            seed: digest,
            counter: 0,
        }
    }
}

impl EntropySource for DeterministicEntropy {
    fn fill_bytes(&mut self, dest: &mut [u8]) {
        let mut offset = 0usize;
        while offset < dest.len() {
            let mut hasher = Sha256::new();
            hasher.update(self.seed);
            hasher.update(self.counter.to_be_bytes());
            let block: [u8; 32] = hasher.finalize().into();
            self.counter = self.counter.wrapping_add(1);
            let take = (dest.len() - offset).min(block.len());
            dest[offset..offset + take].copy_from_slice(&block[..take]);
            offset += take;
        }
    }
}

/// Parameters for issuing a new room invitation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InviteConfig {
    /// Owning tenant.
    pub tenant_id: TenantId,
    /// Target room this invitation grants access to.
    pub room_id: RoomId,
    /// Role granted to guests who redeem this invitation.
    pub role: wire::SessionRole,
    /// Actor who created the invitation.
    pub created_by: ActorId,
    /// Expiration timestamp in epoch milliseconds.
    pub expires_at_ms: u64,
    /// Optional cap on total redemptions (`None` = unlimited until expiry/revocation).
    pub max_uses: Option<u32>,
}

/// Persisted invitation metadata. Stores ONLY [`Self::token_hash`] (SHA-256),
/// NEVER the raw invitation token (Spec §13).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InviteRecord {
    /// Stable invitation identifier.
    pub id: Uuid,
    /// Owning tenant.
    pub tenant_id: TenantId,
    /// Scoped room.
    pub room_id: RoomId,
    /// Role granted by this invitation.
    pub role: ClaimRole,
    /// SHA-256 hash of the raw token; raw token is never persisted.
    pub token_hash: [u8; 32],
    /// Creator actor ID.
    pub created_by: ActorId,
    /// Creation timestamp (epoch ms).
    pub created_at_ms: u64,
    /// Expiration timestamp (epoch ms).
    pub expires_at_ms: u64,
    /// Explicit revocation timestamp, if revoked.
    pub revoked_at_ms: Option<u64>,
    /// Optional use cap.
    pub max_uses: Option<u32>,
    /// Number of completed redemptions so far.
    pub uses: u32,
}

impl InviteRecord {
    /// Resolved room role.
    #[must_use]
    pub fn room_role(&self) -> Role {
        self.role.into()
    }

    /// True when the invite is neither revoked nor expired at `now_ms`.
    #[must_use]
    pub const fn is_valid_at(&self, now_ms: u64) -> bool {
        self.revoked_at_ms.is_none() && now_ms < self.expires_at_ms
    }

    /// Build signed guest [`TokenClaims`] bound strictly to this invitation's
    /// `(tenant_id, room_id, role, id)` with a fresh server-issued opaque
    /// `session_actor_id` (Spec §13).
    pub fn build_guest_claims(
        &self,
        issuer: impl Into<String>,
        audience: impl Into<String>,
        display_name: &str,
        now_ms: u64,
        session_ttl_ms: u64,
        entropy: &mut dyn EntropySource,
    ) -> Result<TokenClaims, InviteError> {
        let trimmed = display_name.trim();
        if trimmed.is_empty() || trimmed.len() > DISPLAY_NAME_MAX_BYTES {
            return Err(InviteError::InvalidDisplayName);
        }
        let mut actor_bytes = [0u8; 16];
        entropy.fill_bytes(&mut actor_bytes);
        if actor_bytes.iter().all(|&b| b == 0) {
            return Err(InviteError::InsufficientEntropy);
        }
        let mut jti_bytes = [0u8; 16];
        entropy.fill_bytes(&mut jti_bytes);
        if jti_bytes.iter().all(|&b| b == 0) {
            return Err(InviteError::InsufficientEntropy);
        }
        // Guest token never outlives the invitation itself.
        let expires_at_ms = now_ms
            .saturating_add(session_ttl_ms)
            .min(self.expires_at_ms);
        Ok(TokenClaims {
            issuer: issuer.into(),
            audience: audience.into(),
            subject_actor_id: ActorId::new(Uuid::from_bytes(actor_bytes)),
            tenant_id: self.tenant_id,
            display_name: trimmed.to_owned(),
            is_guest: true,
            room_scope: Some(self.room_id),
            invite_id: Some(self.id),
            guest_role: Some(self.role),
            token_id: format!("guest_{}", hex_encode(&jti_bytes)),
            issued_at_ms: now_ms,
            expires_at_ms,
        })
    }
}

/// Output of [`InviteStore::create`]: the persisted metadata plus the one-time
/// `raw_token` to hand out to the inviter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IssuedInvite {
    /// Stored metadata (holds only `token_hash`).
    pub record: InviteRecord,
    /// Raw high-entropy token (returned once; never stored in `InviteStore`).
    pub raw_token: String,
}

/// Invitation store failures.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum InviteError {
    /// No invitation matches the supplied ID or token hash.
    #[error("invitation not found")]
    NotFound,
    /// Invitation has expired.
    #[error("invitation expired at {expires_at_ms} (now {now_ms})")]
    Expired {
        /// Expiration timestamp.
        expires_at_ms: u64,
        /// Current timestamp.
        now_ms: u64,
    },
    /// Invitation was explicitly revoked.
    #[error("invitation has been revoked")]
    Revoked,
    /// Invitation reached its configured redemption cap.
    #[error("invitation exhausted its max_uses limit ({max_uses})")]
    UseLimitExhausted {
        /// Configured cap.
        max_uses: u32,
    },
    /// Invitation belongs to a different room.
    #[error("invitation is scoped to room {expected}, not {actual}")]
    RoomMismatch {
        /// Room the invitation grants access to.
        expected: RoomId,
        /// Room the caller tried to redeem against.
        actual: RoomId,
    },
    /// Invitation belongs to a different tenant.
    #[error("invitation is scoped to tenant {expected}, not {actual}")]
    TenantMismatch {
        /// Tenant the invitation belongs to.
        expected: TenantId,
        /// Tenant the caller tried to redeem against.
        actual: TenantId,
    },
    /// Role was `SessionRole::Unspecified`.
    #[error("invitation role cannot be unspecified")]
    InvalidRole,
    /// Guest display name was empty or exceeded the protocol byte limit.
    #[error("guest display name is empty or exceeds maximum length")]
    InvalidDisplayName,
    /// Supplied expiry was not in the future (`expires_at_ms <= now_ms`) or `max_uses == Some(0)`.
    #[error("invalid invitation configuration: {0}")]
    InvalidConfig(&'static str),
    /// Entropy source produced degenerate all-zero bytes.
    #[error("entropy source produced degenerate zero output")]
    InsufficientEntropy,
}

/// SHA-256 digest of a raw invitation token.
#[must_use]
pub fn hash_invite_token(raw_token: &str) -> [u8; 32] {
    Sha256::digest(raw_token.as_bytes()).into()
}

/// Contract for invitation persistence and redemption (Spec §13).
pub trait InviteStore {
    /// Create a new invitation, hashing its token with SHA-256 at rest.
    fn create(
        &mut self,
        config: InviteConfig,
        now_ms: u64,
        entropy: &mut dyn EntropySource,
    ) -> Result<IssuedInvite, InviteError>;

    /// Redeem `raw_token` for `(tenant_id, room_id)` at `now_ms`, checking
    /// hash, tenant/room scope, expiry, revocation, and `max_uses`, and
    /// atomically incrementing `uses`.
    fn redeem(
        &mut self,
        raw_token: &str,
        tenant_id: TenantId,
        room_id: RoomId,
        now_ms: u64,
    ) -> Result<InviteRecord, InviteError>;

    /// Explicitly revoke an invitation by ID.
    fn revoke(&mut self, invite_id: Uuid, now_ms: u64) -> Result<(), InviteError>;

    /// Look up an invitation record by ID.
    fn get(&self, invite_id: Uuid) -> Option<&InviteRecord>;

    /// True when `invite_id` exists, is not revoked, and has not expired at `now_ms`.
    fn is_active(&self, invite_id: Uuid, now_ms: u64) -> bool;
}

/// In-memory reference [`InviteStore`] for contract and security tests.
/// Stores ONLY [`InviteRecord`] (hashed tokens, never raw tokens).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct InMemoryInviteStore {
    records: BTreeMap<Uuid, InviteRecord>,
}

impl InMemoryInviteStore {
    /// Empty invitation store.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// All persisted records (contains hashes only, never raw tokens).
    #[must_use]
    pub fn records(&self) -> &BTreeMap<Uuid, InviteRecord> {
        &self.records
    }
}

impl InviteStore for InMemoryInviteStore {
    fn create(
        &mut self,
        config: InviteConfig,
        now_ms: u64,
        entropy: &mut dyn EntropySource,
    ) -> Result<IssuedInvite, InviteError> {
        let role = ClaimRole::try_from(config.role).map_err(|_| InviteError::InvalidRole)?;
        if config.expires_at_ms <= now_ms {
            return Err(InviteError::InvalidConfig(
                "expires_at_ms must be greater than now_ms",
            ));
        }
        if config.max_uses == Some(0) {
            return Err(InviteError::InvalidConfig("max_uses cannot be 0"));
        }

        let mut id_bytes = [0u8; 16];
        entropy.fill_bytes(&mut id_bytes);
        let mut token_bytes = [0u8; INVITE_TOKEN_ENTROPY_BYTES];
        entropy.fill_bytes(&mut token_bytes);
        if id_bytes.iter().all(|&b| b == 0) || token_bytes.iter().all(|&b| b == 0) {
            return Err(InviteError::InsufficientEntropy);
        }

        let id = Uuid::from_bytes(id_bytes);
        let raw_token = format!("sqinv_{}", hex_encode(&token_bytes));
        let token_hash = hash_invite_token(&raw_token);

        let record = InviteRecord {
            id,
            tenant_id: config.tenant_id,
            room_id: config.room_id,
            role,
            token_hash,
            created_by: config.created_by,
            created_at_ms: now_ms,
            expires_at_ms: config.expires_at_ms,
            revoked_at_ms: None,
            max_uses: config.max_uses,
            uses: 0,
        };
        self.records.insert(id, record.clone());
        Ok(IssuedInvite { record, raw_token })
    }

    fn redeem(
        &mut self,
        raw_token: &str,
        tenant_id: TenantId,
        room_id: RoomId,
        now_ms: u64,
    ) -> Result<InviteRecord, InviteError> {
        let candidate_hash = hash_invite_token(raw_token);
        let matched_id = self
            .records
            .iter()
            .find(|(_, record)| constant_time_eq(&record.token_hash, &candidate_hash))
            .map(|(id, _)| *id)
            .ok_or(InviteError::NotFound)?;

        let record = self
            .records
            .get_mut(&matched_id)
            .ok_or(InviteError::NotFound)?;

        if record.tenant_id != tenant_id {
            return Err(InviteError::TenantMismatch {
                expected: record.tenant_id,
                actual: tenant_id,
            });
        }
        if record.room_id != room_id {
            return Err(InviteError::RoomMismatch {
                expected: record.room_id,
                actual: room_id,
            });
        }
        if record.revoked_at_ms.is_some() {
            return Err(InviteError::Revoked);
        }
        if now_ms >= record.expires_at_ms {
            return Err(InviteError::Expired {
                expires_at_ms: record.expires_at_ms,
                now_ms,
            });
        }
        if let Some(max) = record.max_uses
            && record.uses >= max
        {
            return Err(InviteError::UseLimitExhausted { max_uses: max });
        }

        record.uses += 1;
        Ok(record.clone())
    }

    fn revoke(&mut self, invite_id: Uuid, now_ms: u64) -> Result<(), InviteError> {
        let record = self
            .records
            .get_mut(&invite_id)
            .ok_or(InviteError::NotFound)?;
        if record.revoked_at_ms.is_none() {
            record.revoked_at_ms = Some(now_ms);
        }
        Ok(())
    }

    fn get(&self, invite_id: Uuid) -> Option<&InviteRecord> {
        self.records.get(&invite_id)
    }

    fn is_active(&self, invite_id: Uuid, now_ms: u64) -> bool {
        self.records
            .get(&invite_id)
            .is_some_and(|record| record.is_valid_at(now_ms))
    }
}
