//! Room stream endpoint URLs (Spec §6.3: `/api/diagram/v1/rooms/{id}/stream`).

use crate::TransportError;
use sqlly_diagram_protocol::uuid::uuid_to_bytes;
use sqlly_diagram_protocol::version::SUBPROTOCOL;

/// Build the room stream URL for a deployment base (scheme `ws` or `wss`).
///
/// TLS (`wss`) is required in production; the base is caller-supplied so
/// the client never builds credentials into URLs.
#[must_use]
pub fn room_stream_url(base: &str, diagram_id: uuid::Uuid) -> String {
    let base = base.trim_end_matches('/');
    format!(
        "{base}/api/diagram/v1/rooms/{}/stream",
        uuid_to_bytes(diagram_id)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    )
}

/// The WebSocket subprotocol to request (`sqlly.diagram.v1`).
#[must_use]
pub fn subprotocol() -> &'static str {
    SUBPROTOCOL
}

/// Validate a dialed response's subprotocol — the server must have selected
/// ours (Spec §6.3: reject unsupported versions).
///
/// # Errors
///
/// [`TransportError::Handshake`] when the selection differs.
pub fn check_subprotocol(selected: Option<&str>) -> Result<(), TransportError> {
    match selected {
        Some(protocol) if protocol == SUBPROTOCOL => Ok(()),
        Some(other) => Err(TransportError::Handshake(format!(
            "server selected subprotocol {other:?}; this build speaks {SUBPROTOCOL:?}"
        ))),
        None => Err(TransportError::Handshake(
            "server selected no subprotocol; this build speaks sqlly.diagram.v1".to_owned(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    #[test]
    fn urls_follow_the_spec_path() {
        let id = Uuid::from_u128(1);
        let url = room_stream_url("wss://sqlly.app", id);
        assert!(url.starts_with("wss://sqlly.app/api/diagram/v1/rooms/"));
        assert!(url.ends_with("/stream"));
        assert!(url.contains("00000000000000000000000000000001"));
        // Trailing slashes on the base do not double.
        let url = room_stream_url("ws://localhost:8080/", id);
        assert!(url.starts_with("ws://localhost:8080/api/"));
    }

    #[test]
    fn subprotocol_must_match() {
        assert!(check_subprotocol(Some("sqlly.diagram.v1")).is_ok());
        assert!(check_subprotocol(None).is_err());
        assert!(check_subprotocol(Some("sqlly.diagram.v2")).is_err());
        assert_eq!(subprotocol(), "sqlly.diagram.v1");
    }
}
