//! Object-store (`s3://`, `az://`/`abfss://`, `gs://`) and managed LanceDB
//! (`db://`) connections.
//!
//! Everything here is read-only: remote adapters never carry mutation state
//! and report every write capability as unsupported. Credentials arrive as
//! [`SecretString`]s resolved by the caller from the OS credential store,
//! are handed to the SDK once, and are scrubbed from every error this module
//! returns. Managed LanceDB is a preview: it is integration-tested against
//! the open-source LanceDB REST server (`tests/managed_rest.rs`) but not
//! against LanceDB Cloud or Enterprise, and says so through
//! [`RemoteVerification`].

mod capabilities;
mod location;
mod open;
mod options;
mod redact;
mod secret;

use std::fmt;

use serde::{Deserialize, Serialize};

pub use capabilities::remote_maintenance_guidance;
pub use location::{ObjectStoreProvider, RemoteLocation, is_remote_uri, parse_remote_uri};
pub use open::{RemoteAccess, RemoteOpenRequest};
pub use options::{
    EffectivePrincipal, ManagedOptions, ManagedTls, ObjectStoreCredentials, ObjectStoreOptions,
};
pub(crate) use redact::error_chain;
pub use redact::{Redactor, redact_text};
pub use secret::SecretString;

/// Why a remote operation failed, for typed UI messages and capability
/// probes. Classified from HTTP status codes where the SDK exposes them,
/// otherwise from the (already redacted) error text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoteFailure {
    /// The credentials were rejected or are missing/expired.
    Authentication,
    /// The identity is valid but lacks permission for this action.
    PermissionDenied,
    /// The bucket, container, dataset, database or table does not exist.
    NotFound,
    /// Certificate verification or TLS handshake failure.
    Tls,
    Timeout,
    /// DNS, connection refused, proxy or other transport failure.
    Network,
    /// The service or SDK does not implement this action.
    NotSupported,
    Other,
}

impl fmt::Display for RemoteFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Authentication => "credentials were rejected",
            Self::PermissionDenied => "permission denied",
            Self::NotFound => "not found",
            Self::Tls => "TLS certificate verification failed",
            Self::Timeout => "timed out",
            Self::Network => "the service could not be reached",
            Self::NotSupported => "not supported by the service",
            Self::Other => "remote error",
        })
    }
}

/// Whether a remote connection type has been verified end to end.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "state")]
pub enum RemoteVerification {
    /// Covered by integration tests against a real or emulated service.
    Verified,
    /// Shipped behind a preview label; `reason` says what is unverified.
    Preview { reason: String },
}

pub(crate) const MANAGED_PREVIEW_REASON: &str = "Managed LanceDB support is a preview: it uses the LanceDB 0.42.1 remote client and is integration-tested against the open-source LanceDB REST server, but not yet against a live LanceDB Cloud or Enterprise deployment";

/// Server build details a managed deployment reported about itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagedServerInfo {
    pub lance_version: String,
    pub lancedb_version: String,
    pub release: Option<String>,
}

/// Secret-free details of a cloud or managed connection, for the connection
/// header, the capability panel and diagnostics.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteConnectionInfo {
    pub location: RemoteLocation,
    pub region: Option<String>,
    pub endpoint: Option<String>,
    pub principal: EffectivePrincipal,
    /// Reported by managed deployments that answer the server-info call.
    pub server: Option<ManagedServerInfo>,
    pub verification: RemoteVerification,
}

/// Classify a failure from its redacted text and optional HTTP status.
pub(crate) fn classify(text: &str, status: Option<u16>) -> RemoteFailure {
    match status {
        Some(401) => return RemoteFailure::Authentication,
        Some(403) => return RemoteFailure::PermissionDenied,
        Some(404) => return RemoteFailure::NotFound,
        Some(408 | 504) => return RemoteFailure::Timeout,
        Some(501) => return RemoteFailure::NotSupported,
        _ => {}
    }
    let lower = text.to_ascii_lowercase();
    let any = |needles: &[&str]| needles.iter().any(|needle| lower.contains(needle));
    if any(&[
        "invalidaccesskeyid",
        "signaturedoesnotmatch",
        "expiredtoken",
        "invalidtoken",
        "authenticationfailed",
        "unauthorized",
        "status: 401",
        "401 unauthorized",
        "invalid api key",
        "no credentials",
        "credentials not found",
        "failed to load credentials",
        "could not find any credentials",
    ]) {
        RemoteFailure::Authentication
    } else if any(&[
        "accessdenied",
        "access denied",
        "authorizationpermissionmismatch",
        "authorizationfailure",
        "forbidden",
        "status: 403",
        "permission denied",
        "does not have storage.objects",
    ]) {
        RemoteFailure::PermissionDenied
    } else if any(&[
        "nosuchbucket",
        "nosuchkey",
        "containernotfound",
        "blobnotfound",
        "not found",
        "notfound",
        "status: 404",
        "does not exist",
    ]) {
        RemoteFailure::NotFound
    } else if any(&[
        "certificate",
        "unknownissuer",
        "invalid peer certificate",
        "tls handshake",
        "ssl",
    ]) {
        RemoteFailure::Tls
    } else if any(&[
        "dns error",
        "failed to lookup address",
        "connection refused",
        "tcp connect error",
        "connection reset",
        "network is unreachable",
    ]) {
        RemoteFailure::Network
    } else if any(&["timed out", "deadline has elapsed"]) {
        // After the specific transport failures: retry summaries mention
        // `retry_timeout` even when the real cause was a refused connection.
        RemoteFailure::Timeout
    } else if any(&["error sending request", "error trying to connect", "proxy"]) {
        RemoteFailure::Network
    } else if any(&[
        "not supported",
        "notsupported",
        "not implemented",
        "unsupported",
    ]) {
        RemoteFailure::NotSupported
    } else {
        RemoteFailure::Other
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_status_codes_before_text() {
        assert_eq!(
            classify("anything", Some(401)),
            RemoteFailure::Authentication
        );
        assert_eq!(
            classify("not found", Some(403)),
            RemoteFailure::PermissionDenied
        );
        assert_eq!(classify("x", Some(404)), RemoteFailure::NotFound);
        assert_eq!(
            classify("<Code>SignatureDoesNotMatch</Code>", None),
            RemoteFailure::Authentication
        );
        assert_eq!(
            classify("<Code>AccessDenied</Code>", None),
            RemoteFailure::PermissionDenied
        );
        assert_eq!(classify("NoSuchBucket", None), RemoteFailure::NotFound);
        assert_eq!(
            classify("invalid peer certificate: UnknownIssuer", None),
            RemoteFailure::Tls
        );
        assert_eq!(
            classify(
                "error sending request: dns error: failed to lookup address",
                None
            ),
            RemoteFailure::Network
        );
        assert_eq!(
            classify("operation timed out", None),
            RemoteFailure::Timeout
        );
        assert_eq!(
            classify(
                "after 3 retries, retry_timeout: 180s - tcp connect error: Connection refused",
                None
            ),
            RemoteFailure::Network
        );
        assert_eq!(
            classify("error sending request: operation timed out", None),
            RemoteFailure::Timeout
        );
        assert_eq!(classify("weird", None), RemoteFailure::Other);
    }
}
