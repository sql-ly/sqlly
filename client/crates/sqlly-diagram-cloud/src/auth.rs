//! Identity, principals, and signed-token validation contracts (Spec §13).
//!
//! Principals are derived exclusively from verified tokens — never from
//! client-supplied actor IDs, display names, roles, or tenant IDs.

use std::collections::BTreeSet;
use std::fmt;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlly_diagram_model::{ActorId, DiagramId};
use sqlly_diagram_protocol::wire;
use sqlly_diagram_room::Role;
use uuid::Uuid;

/// Strongly typed tenant identifier for strict tenant isolation (Spec §13).
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Serialize, Deserialize)]
#[serde(transparent)]
pub struct TenantId(Uuid);

impl TenantId {
    /// Wrap a UUID as a tenant identifier.
    #[must_use]
    pub const fn new(id: Uuid) -> Self {
        Self(id)
    }

    /// Underlying UUID.
    #[must_use]
    pub const fn as_uuid(self) -> Uuid {
        self.0
    }
}

impl fmt::Display for TenantId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0.hyphenated())
    }
}

/// Strongly typed room identifier (aligned with `DiagramId`).
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RoomId(Uuid);

impl RoomId {
    /// Wrap a UUID as a room identifier.
    #[must_use]
    pub const fn new(id: Uuid) -> Self {
        Self(id)
    }

    /// Underlying UUID.
    #[must_use]
    pub const fn as_uuid(self) -> Uuid {
        self.0
    }
}

impl From<DiagramId> for RoomId {
    fn from(id: DiagramId) -> Self {
        Self(id.as_uuid())
    }
}

impl fmt::Display for RoomId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0.hyphenated())
    }
}

/// Verified SQLLY account principal (Spec §13).
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct AccountPrincipal {
    /// Owning tenant derived from the verified identity token.
    pub tenant_id: TenantId,
    /// Verified account actor ID.
    pub actor_id: ActorId,
    /// Server-verified display name.
    pub display_name: String,
    /// Unique token ID (`jti`) for revocation tracking.
    pub token_id: String,
}

/// Verified invitation-bound guest principal (Spec §13).
///
/// Guests receive a server-issued opaque session identity (`session_actor_id`)
/// and a short-lived token scoped strictly to one `(tenant_id, room_id, role)`
/// derived from a valid invitation. A display name alone is never authorization.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct GuestPrincipal {
    /// Owning tenant of the invitation.
    pub tenant_id: TenantId,
    /// Single room this guest token is scoped to.
    pub room_id: RoomId,
    /// Server-issued opaque actor identity for this guest session.
    pub session_actor_id: ActorId,
    /// Bounded guest display name.
    pub display_name: String,
    /// Invitation record ID this guest redeemed.
    pub invite_id: Uuid,
    /// Role granted by the invitation (`Owner`, `Admin`, `Editor`, `Viewer`).
    pub role: Role,
    /// Unique token ID (`jti`) for revocation tracking.
    pub token_id: String,
}

/// Verified caller identity produced by [`TokenValidator`].
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Principal {
    /// Authenticated SQLLY account.
    Account(AccountPrincipal),
    /// Invitation-bound guest session.
    Guest(GuestPrincipal),
}

impl Principal {
    /// Tenant the principal belongs to.
    #[must_use]
    pub const fn tenant_id(&self) -> TenantId {
        match self {
            Self::Account(a) => a.tenant_id,
            Self::Guest(g) => g.tenant_id,
        }
    }

    /// Server-verified actor identity attributed to committed events and audits.
    #[must_use]
    pub const fn actor_id(&self) -> ActorId {
        match self {
            Self::Account(a) => a.actor_id,
            Self::Guest(g) => g.session_actor_id,
        }
    }

    /// Verified display name.
    #[must_use]
    pub fn display_name(&self) -> &str {
        match self {
            Self::Account(a) => &a.display_name,
            Self::Guest(g) => &g.display_name,
        }
    }

    /// Unique token ID (`jti`).
    #[must_use]
    pub fn token_id(&self) -> &str {
        match self {
            Self::Account(a) => &a.token_id,
            Self::Guest(g) => &g.token_id,
        }
    }

    /// Room scope for guest tokens (`None` for account tokens, whose room
    /// membership is checked against the room's ACL).
    #[must_use]
    pub const fn scoped_room(&self) -> Option<RoomId> {
        match self {
            Self::Account(_) => None,
            Self::Guest(g) => Some(g.room_id),
        }
    }

    /// True when this principal is a guest.
    #[must_use]
    pub const fn is_guest(&self) -> bool {
        matches!(self, Self::Guest(_))
    }
}

/// Wire-serializable role representation inside [`TokenClaims`].
#[derive(Copy, Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClaimRole {
    /// Room owner.
    Owner,
    /// Room administrator.
    Admin,
    /// Room editor.
    Editor,
    /// Read-only viewer.
    Viewer,
}

impl From<ClaimRole> for Role {
    fn from(value: ClaimRole) -> Self {
        match value {
            ClaimRole::Owner => Self::Owner,
            ClaimRole::Admin => Self::Admin,
            ClaimRole::Editor => Self::Editor,
            ClaimRole::Viewer => Self::Viewer,
        }
    }
}

impl From<Role> for ClaimRole {
    fn from(value: Role) -> Self {
        match value {
            Role::Owner => Self::Owner,
            Role::Admin => Self::Admin,
            Role::Editor => Self::Editor,
            Role::Viewer => Self::Viewer,
        }
    }
}

impl TryFrom<wire::SessionRole> for ClaimRole {
    type Error = AuthError;

    fn try_from(value: wire::SessionRole) -> Result<Self, Self::Error> {
        match value {
            wire::SessionRole::Owner => Ok(Self::Owner),
            wire::SessionRole::Admin => Ok(Self::Admin),
            wire::SessionRole::Editor => Ok(Self::Editor),
            wire::SessionRole::Viewer => Ok(Self::Viewer),
            wire::SessionRole::Unspecified => Err(AuthError::InvalidRole),
        }
    }
}

/// Signed token claims validated by [`TokenValidator`] (Spec §13).
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct TokenClaims {
    /// Expected token issuer (e.g. `"https://auth.sqlly.app"`).
    pub issuer: String,
    /// Expected audience (e.g. `"sqlly-diagram-cloud"`).
    pub audience: String,
    /// Verified actor ID (account ID or server-issued guest session actor ID).
    pub subject_actor_id: ActorId,
    /// Owning tenant ID.
    pub tenant_id: TenantId,
    /// Verified display name.
    pub display_name: String,
    /// True for invitation-bound guest tokens.
    pub is_guest: bool,
    /// Required room scope for guests; optional hint for account tokens.
    pub room_scope: Option<RoomId>,
    /// Required invite ID for guests.
    pub invite_id: Option<Uuid>,
    /// Role granted to a guest token (ignored for account tokens; account
    /// roles come from room membership).
    pub guest_role: Option<ClaimRole>,
    /// Unique token identifier (`jti`) for explicit revocation.
    pub token_id: String,
    /// Issue timestamp in epoch milliseconds.
    pub issued_at_ms: u64,
    /// Expiration timestamp in epoch milliseconds (strictly expired when
    /// `now_ms >= expires_at_ms`).
    pub expires_at_ms: u64,
}

/// Token validation errors.
#[derive(Clone, PartialEq, Eq, Debug, thiserror::Error)]
pub enum AuthError {
    /// Token string did not match `<hex_payload>.<hex_hmac>` or failed JSON decode.
    #[error("malformed authentication token")]
    InvalidFormat,
    /// Signature / MAC verification failed.
    #[error("token signature verification failed")]
    InvalidSignature,
    /// Issuer claim did not match expected issuer.
    #[error("token issuer {actual:?} does not match expected {expected:?}")]
    InvalidIssuer {
        /// Configured issuer.
        expected: String,
        /// Issuer carried by token.
        actual: String,
    },
    /// Audience claim did not match expected audience.
    #[error("token audience {actual:?} does not match expected {expected:?}")]
    InvalidAudience {
        /// Configured audience.
        expected: String,
        /// Audience carried by token.
        actual: String,
    },
    /// Token has expired (`now_ms >= expires_at_ms`).
    #[error("token expired at {expires_at_ms} (now {now_ms})")]
    Expired {
        /// Expiration timestamp.
        expires_at_ms: u64,
        /// Current timestamp.
        now_ms: u64,
    },
    /// Token is not yet valid (`now_ms < issued_at_ms`).
    #[error("token not valid before {issued_at_ms} (now {now_ms})")]
    NotYetValid {
        /// Issue timestamp.
        issued_at_ms: u64,
        /// Current timestamp.
        now_ms: u64,
    },
    /// Token or its backing invite was explicitly revoked.
    #[error("token {token_id:?} has been revoked")]
    Revoked {
        /// Revoked token ID.
        token_id: String,
    },
    /// Guest token omitted required room scope.
    #[error("guest token is missing required room scope")]
    MissingRoomScope,
    /// Guest token omitted required invite binding.
    #[error("guest token is missing required invite binding")]
    MissingInviteBinding,
    /// Guest token omitted or carried an unspecified role.
    #[error("token carries an invalid or unspecified role")]
    InvalidRole,
    /// Display name is empty.
    #[error("token display_name cannot be empty")]
    InvalidDisplayName,
}

/// Contract for validating incoming bearer tokens (Spec §13).
pub trait TokenValidator {
    /// Validate `token` at `now_ms`, verifying signature, issuer, audience,
    /// expiry, and revocation.
    fn validate(&self, token: &str, now_ms: u64) -> Result<Principal, AuthError>;

    /// True when a previously validated `token_id` has been revoked.
    fn is_token_revoked(&self, token_id: &str) -> bool;
}

/// Reference HMAC-SHA256 token validator for cloud contract and security tests.
#[derive(Clone, Debug)]
pub struct HmacTokenValidator {
    issuer: String,
    audience: String,
    signing_key: Vec<u8>,
    revoked_tokens: BTreeSet<String>,
    revoked_invites: BTreeSet<Uuid>,
}

impl HmacTokenValidator {
    /// Create a validator enforcing `issuer`, `audience`, and HMAC-SHA256 with
    /// `signing_key`.
    #[must_use]
    pub fn new(
        issuer: impl Into<String>,
        audience: impl Into<String>,
        signing_key: impl Into<Vec<u8>>,
    ) -> Self {
        Self {
            issuer: issuer.into(),
            audience: audience.into(),
            signing_key: signing_key.into(),
            revoked_tokens: BTreeSet::new(),
            revoked_invites: BTreeSet::new(),
        }
    }

    /// Configured issuer string.
    #[must_use]
    pub fn issuer(&self) -> &str {
        &self.issuer
    }

    /// Configured audience string.
    #[must_use]
    pub fn audience(&self) -> &str {
        &self.audience
    }

    /// Sign `claims` into a deterministic `<hex_json>.<hex_hmac_sha256>` token.
    #[must_use]
    pub fn issue(&self, claims: &TokenClaims) -> String {
        let payload = serde_json::to_vec(claims).expect("TokenClaims is always JSON-serializable");
        let mac = hmac_sha256(&self.signing_key, &payload);
        format!("{}.{}", hex_encode(&payload), hex_encode(&mac))
    }

    /// Revoke one token by its `token_id` (`jti`).
    pub fn revoke_token(&mut self, token_id: impl Into<String>) {
        self.revoked_tokens.insert(token_id.into());
    }

    /// Revoke every guest token bound to `invite_id`.
    pub fn revoke_invite(&mut self, invite_id: Uuid) {
        self.revoked_invites.insert(invite_id);
    }
}

impl TokenValidator for HmacTokenValidator {
    fn validate(&self, token: &str, now_ms: u64) -> Result<Principal, AuthError> {
        let (payload_hex, mac_hex) = token.split_once('.').ok_or(AuthError::InvalidFormat)?;
        if mac_hex.contains('.') {
            return Err(AuthError::InvalidFormat);
        }
        let payload = hex_decode(payload_hex).ok_or(AuthError::InvalidFormat)?;
        let provided_mac = hex_decode(mac_hex).ok_or(AuthError::InvalidFormat)?;
        if provided_mac.len() != 32 {
            return Err(AuthError::InvalidSignature);
        }
        let expected_mac = hmac_sha256(&self.signing_key, &payload);
        if !constant_time_eq(&expected_mac, &provided_mac) {
            return Err(AuthError::InvalidSignature);
        }

        let claims: TokenClaims =
            serde_json::from_slice(&payload).map_err(|_| AuthError::InvalidFormat)?;

        if claims.issuer != self.issuer {
            return Err(AuthError::InvalidIssuer {
                expected: self.issuer.clone(),
                actual: claims.issuer,
            });
        }
        if claims.audience != self.audience {
            return Err(AuthError::InvalidAudience {
                expected: self.audience.clone(),
                actual: claims.audience,
            });
        }
        if now_ms < claims.issued_at_ms {
            return Err(AuthError::NotYetValid {
                issued_at_ms: claims.issued_at_ms,
                now_ms,
            });
        }
        if now_ms >= claims.expires_at_ms {
            return Err(AuthError::Expired {
                expires_at_ms: claims.expires_at_ms,
                now_ms,
            });
        }
        if claims.token_id.is_empty() || self.revoked_tokens.contains(&claims.token_id) {
            return Err(AuthError::Revoked {
                token_id: claims.token_id,
            });
        }
        if claims.display_name.trim().is_empty() {
            return Err(AuthError::InvalidDisplayName);
        }

        if claims.is_guest {
            let room_id = claims.room_scope.ok_or(AuthError::MissingRoomScope)?;
            let invite_id = claims.invite_id.ok_or(AuthError::MissingInviteBinding)?;
            if self.revoked_invites.contains(&invite_id) {
                return Err(AuthError::Revoked {
                    token_id: claims.token_id,
                });
            }
            let role: Role = claims.guest_role.ok_or(AuthError::InvalidRole)?.into();
            Ok(Principal::Guest(GuestPrincipal {
                tenant_id: claims.tenant_id,
                room_id,
                session_actor_id: claims.subject_actor_id,
                display_name: claims.display_name,
                invite_id,
                role,
                token_id: claims.token_id,
            }))
        } else {
            Ok(Principal::Account(AccountPrincipal {
                tenant_id: claims.tenant_id,
                actor_id: claims.subject_actor_id,
                display_name: claims.display_name,
                token_id: claims.token_id,
            }))
        }
    }

    fn is_token_revoked(&self, token_id: &str) -> bool {
        self.revoked_tokens.contains(token_id)
    }
}

/// Pure RFC 2104 HMAC-SHA256 using workspace `sha2::Sha256`.
pub(crate) fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    const BLOCK_SIZE: usize = 64;
    let mut key_block = [0u8; BLOCK_SIZE];
    if key.len() > BLOCK_SIZE {
        let hashed = Sha256::digest(key);
        key_block[..32].copy_from_slice(&hashed);
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }

    let mut ipad = [0x36u8; BLOCK_SIZE];
    let mut opad = [0x5cu8; BLOCK_SIZE];
    for i in 0..BLOCK_SIZE {
        ipad[i] ^= key_block[i];
        opad[i] ^= key_block[i];
    }

    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(data);
    let inner_digest = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_digest);
    outer.finalize().into()
}

/// Constant-time byte-slice comparison (fixed length or equal length).
pub(crate) fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub(crate) fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

pub(crate) fn hex_decode(hex: &str) -> Option<Vec<u8>> {
    let bytes = hex.as_bytes();
    if !bytes.len().is_multiple_of(2) {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() / 2);
    let (pairs, _) = bytes.as_chunks::<2>();
    for &[hi_b, lo_b] in pairs {
        let hi = nibble(hi_b)?;
        let lo = nibble(lo_b)?;
        out.push((hi << 4) | lo);
    }
    Some(out)
}

const fn nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hmac_sha256_matches_rfc_4231_test_vector_1() {
        // RFC 4231 Test Case 1: key = 20 bytes of 0x0b, data = "Hi There".
        let key = [0x0bu8; 20];
        let mac = hmac_sha256(&key, b"Hi There");
        assert_eq!(
            hex_encode(&mac),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
    }
}
