//! Portable binary gRPC-Web framing (`application/grpc-web+proto`) for the
//! unary `DiagramService` RPCs (Spec §§6.1–6.2).
//!
//! Pure Rust and 100% WASM-clean (zero I/O): native `tonic` / HTTP clients and
//! browser `fetch` adapters share the exact same 5-byte length-prefixed frame
//! codec and HTTP/1.1 trailer parser.
//!
//! # Wire layout (gRPC-Web specification)
//!
//! Every gRPC-Web body is a sequence of framed chunks:
//!
//! ```text
//! +-----------+-------------------------+-------------------+
//! | flags (1) | payload length (4, BE)  | payload (N bytes) |
//! +-----------+-------------------------+-------------------+
//! ```
//!
//! * `flags == 0x00`: uncompressed protobuf data frame;
//! * `flags == 0x80`: uncompressed HTTP/1.1 trailers frame (`key: value\r\n`);
//! * bit 0 (`0x01`): compressed flag (rejected explicitly here — this build
//!   sends/expects uncompressed protobuf frames; large snapshots use chunked
//!   pages).

use std::collections::BTreeMap;

use sqlly_diagram_protocol::validate::ValidateOneof as _;
use sqlly_diagram_protocol::wire;

use crate::TransportError;
use crate::framing::MAX_COMMAND_BYTES;

/// Canonical gRPC-Web binary protobuf content type.
pub const GRPC_WEB_CONTENT_TYPE: &str = "application/grpc-web+proto";

/// Size of the gRPC-Web frame prefix: 1 flag byte + 4-byte big-endian length.
pub const FRAME_HEADER_LEN: usize = 5;

/// Frame flag for an uncompressed data frame.
pub const FLAG_DATA: u8 = 0x00;

/// Frame flag bit indicating a trailers frame.
pub const FLAG_TRAILERS: u8 = 0x80;

/// Frame flag bit indicating a compressed payload (unsupported by this codec).
pub const FLAG_COMPRESSED: u8 = 0x01;

/// Default maximum decoded size for a unary snapshot response (64 MiB).
pub const MAX_UNARY_SNAPSHOT_BYTES: usize = 64 * 1024 * 1024;

/// Unary RPC methods on `sqlly.diagram.v1.DiagramService` (Spec §6.2).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum UnaryMethod {
    /// `rpc OpenRoom(OpenRoomRequest) returns (OpenRoomResponse)`
    OpenRoom,
    /// `rpc GetSnapshot(SnapshotRequest) returns (SnapshotResponse)`
    GetSnapshot,
    /// `rpc Submit(CommandBatch) returns (CommandResult)`
    Submit,
    /// `rpc GetChanges(ChangesRequest) returns (ChangesResponse)`
    GetChanges,
}

impl UnaryMethod {
    /// Canonical gRPC HTTP path for this unary RPC.
    #[must_use]
    pub const fn path(self) -> &'static str {
        match self {
            Self::OpenRoom => "/sqlly.diagram.v1.DiagramService/OpenRoom",
            Self::GetSnapshot => "/sqlly.diagram.v1.DiagramService/GetSnapshot",
            Self::Submit => "/sqlly.diagram.v1.DiagramService/Submit",
            Self::GetChanges => "/sqlly.diagram.v1.DiagramService/GetChanges",
        }
    }

    /// Full RPC URL against a base HTTP(S) origin (no trailing-slash doubling).
    #[must_use]
    pub fn url(self, base: &str) -> String {
        let base = base.trim_end_matches('/');
        format!("{base}{}", self.path())
    }
}

/// Decoded gRPC status extracted from trailers or HTTP response headers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GrpcStatus {
    /// Numeric gRPC status code (`0` = OK).
    pub code: u32,
    /// Percent-decoded `grpc-message` trailer, or empty if absent.
    pub message: String,
    /// All parsed trailer headers (lowercased ASCII keys).
    pub trailers: BTreeMap<String, String>,
}

impl GrpcStatus {
    /// True when `code == 0` (`OK`).
    #[must_use]
    pub const fn is_ok(&self) -> bool {
        self.code == 0
    }
}

/// One decoded gRPC-Web frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GrpcWebFrame {
    /// Uncompressed protobuf message payload.
    Data(Vec<u8>),
    /// Parsed trailers block (lowercased keys).
    Trailers(BTreeMap<String, String>),
}

/// Encode a raw protobuf payload into a single 5-byte-prefixed gRPC-Web data
/// frame, enforcing `max_bytes`.
///
/// # Errors
///
/// [`TransportError::Oversize`] when `payload.len() > max_bytes` or exceeds
/// `u32::MAX`.
pub fn encode_data_frame(payload: &[u8], max_bytes: usize) -> Result<Vec<u8>, TransportError> {
    if payload.len() > max_bytes {
        return Err(TransportError::Oversize {
            limit: max_bytes,
            actual: payload.len(),
        });
    }
    let len_u32 = u32::try_from(payload.len()).map_err(|_| TransportError::Oversize {
        limit: u32::MAX as usize,
        actual: payload.len(),
    })?;
    let mut out = Vec::with_capacity(FRAME_HEADER_LEN + payload.len());
    out.push(FLAG_DATA);
    out.extend_from_slice(&len_u32.to_be_bytes());
    out.extend_from_slice(payload);
    Ok(out)
}

/// Encode key-value pairs into a gRPC-Web trailers frame (`0x80` + BE length +
/// `key: value\r\n` lines).
#[must_use]
pub fn encode_trailers_frame<K, V>(trailers: &[(K, V)]) -> Vec<u8>
where
    K: AsRef<str>,
    V: AsRef<str>,
{
    let mut body = String::new();
    for (key, value) in trailers {
        body.push_str(&key.as_ref().to_ascii_lowercase());
        body.push_str(": ");
        body.push_str(value.as_ref());
        body.push_str("\r\n");
    }
    let bytes = body.as_bytes();
    let len_u32 = u32::try_from(bytes.len()).unwrap_or(u32::MAX);
    let mut out = Vec::with_capacity(FRAME_HEADER_LEN + bytes.len());
    out.push(FLAG_TRAILERS);
    out.extend_from_slice(&len_u32.to_be_bytes());
    out.extend_from_slice(&bytes[..len_u32 as usize]);
    out
}

/// Decode all gRPC-Web frames from a response or request body, enforcing
/// `max_frame_bytes` per frame BEFORE allocating payload copies.
///
/// # Errors
///
/// [`TransportError::Decode`] on truncated headers/payloads or unsupported
/// flags/compression, [`TransportError::Oversize`] on over-limit frames.
pub fn decode_frames(
    bytes: &[u8],
    max_frame_bytes: usize,
) -> Result<Vec<GrpcWebFrame>, TransportError> {
    let mut cursor = 0usize;
    let mut frames = Vec::new();
    while cursor < bytes.len() {
        if bytes.len() - cursor < FRAME_HEADER_LEN {
            return Err(TransportError::Decode(format!(
                "truncated gRPC-Web frame header at offset {cursor}: {} bytes remaining",
                bytes.len() - cursor
            )));
        }
        let flags = bytes[cursor];
        let payload_len = u32::from_be_bytes([
            bytes[cursor + 1],
            bytes[cursor + 2],
            bytes[cursor + 3],
            bytes[cursor + 4],
        ]) as usize;
        cursor += FRAME_HEADER_LEN;

        if flags & FLAG_COMPRESSED != 0 {
            return Err(TransportError::Decode(
                "compressed gRPC-Web frames are unsupported".to_owned(),
            ));
        }
        if flags != FLAG_DATA && flags != FLAG_TRAILERS {
            return Err(TransportError::Decode(format!(
                "unknown gRPC-Web frame flags 0x{flags:02x}"
            )));
        }
        if payload_len > max_frame_bytes {
            return Err(TransportError::Oversize {
                limit: max_frame_bytes,
                actual: payload_len,
            });
        }
        let end = cursor
            .checked_add(payload_len)
            .ok_or_else(|| TransportError::Decode("gRPC-Web frame length overflow".to_owned()))?;
        if end > bytes.len() {
            return Err(TransportError::Decode(format!(
                "truncated gRPC-Web frame payload: expected {payload_len} bytes, got {}",
                bytes.len() - cursor
            )));
        }
        let payload = &bytes[cursor..end];
        cursor = end;

        if flags == FLAG_TRAILERS {
            frames.push(GrpcWebFrame::Trailers(parse_trailers(payload)?));
        } else {
            frames.push(GrpcWebFrame::Data(payload.to_vec()));
        }
    }
    Ok(frames)
}

/// Parse an HTTP/1.1 gRPC-Web trailers payload into a lowercased key-value
/// map. Normalizes `\r\n` to `\n` for cross-platform safety.
///
/// # Errors
///
/// [`TransportError::Decode`] on non-UTF-8 bytes or malformed header lines.
pub fn parse_trailers(bytes: &[u8]) -> Result<BTreeMap<String, String>, TransportError> {
    let text = std::str::from_utf8(bytes)
        .map_err(|error| TransportError::Decode(format!("trailers are not UTF-8: {error}")))?;
    let normalized = text.replace("\r\n", "\n");
    let mut map = BTreeMap::new();
    for line in normalized.split('\n') {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Some((name, value)) = trimmed.split_once(':') else {
            return Err(TransportError::Decode(format!(
                "malformed gRPC-Web trailer line: {trimmed:?}"
            )));
        };
        let key = name.trim().to_ascii_lowercase();
        if key.is_empty() {
            return Err(TransportError::Decode(
                "gRPC-Web trailer has empty header name".to_owned(),
            ));
        }
        let val = value.trim().to_owned();
        map.insert(key, val);
    }
    Ok(map)
}

/// Encode a unary protobuf request message into a single gRPC-Web data frame.
pub fn encode_unary_request<M: prost::Message>(
    message: &M,
    max_bytes: usize,
) -> Result<Vec<u8>, TransportError> {
    let encoded_len = message.encoded_len();
    if encoded_len > max_bytes {
        return Err(TransportError::Oversize {
            limit: max_bytes,
            actual: encoded_len,
        });
    }
    encode_data_frame(&message.encode_to_vec(), max_bytes)
}

/// Decode a unary gRPC-Web response body (plus optional HTTP header
/// `grpc-status` for trailers-only responses), checking `grpc-status == 0`
/// and returning the decoded protobuf response together with [`GrpcStatus`].
///
/// # Errors
///
/// [`TransportError::GrpcStatus`] on a non-zero `grpc-status`,
/// [`TransportError::Oversize`] on over-limit frames,
/// [`TransportError::Decode`] on malformed framing, missing data frame,
/// multiple data frames, or protobuf decode errors.
pub fn decode_unary_response<M: prost::Message + Default>(
    body: &[u8],
    header_grpc_status: Option<u32>,
    header_grpc_message: Option<&str>,
    max_bytes: usize,
) -> Result<(M, GrpcStatus), TransportError> {
    let frames = decode_frames(body, max_bytes)?;
    let mut data_payload: Option<Vec<u8>> = None;
    let mut trailers = BTreeMap::new();

    for frame in frames {
        match frame {
            GrpcWebFrame::Data(bytes) => {
                if data_payload.is_some() {
                    return Err(TransportError::Decode(
                        "unary gRPC-Web response contained multiple data frames".to_owned(),
                    ));
                }
                data_payload = Some(bytes);
            }
            GrpcWebFrame::Trailers(map) => {
                trailers.extend(map);
            }
        }
    }

    let code = if let Some(raw) = trailers.get("grpc-status") {
        raw.parse::<u32>().map_err(|_| {
            TransportError::Decode(format!("invalid grpc-status trailer value {raw:?}"))
        })?
    } else if let Some(header_code) = header_grpc_status {
        header_code
    } else {
        return Err(TransportError::Decode(
            "gRPC-Web response missing grpc-status trailer/header".to_owned(),
        ));
    };

    let raw_message = trailers
        .get("grpc-message")
        .map(String::as_str)
        .or(header_grpc_message)
        .unwrap_or("");
    let message = percent_decode(raw_message);
    let status = GrpcStatus {
        code,
        message: message.clone(),
        trailers,
    };

    if !status.is_ok() {
        return Err(TransportError::GrpcStatus { code, message });
    }

    let payload = data_payload.ok_or_else(|| {
        TransportError::Decode("unary gRPC-Web response contained no data frame".to_owned())
    })?;
    let decoded =
        M::decode(payload.as_slice()).map_err(|error| TransportError::Decode(error.to_string()))?;
    Ok((decoded, status))
}

// ---------------------------------------------------------------------------
// Typed helpers for the 4 DiagramService unary RPCs (Spec §6.2)
// ---------------------------------------------------------------------------

/// Encode an `OpenRoom` unary request.
pub fn encode_open_room(request: &wire::OpenRoomRequest) -> Result<Vec<u8>, TransportError> {
    encode_unary_request(request, MAX_COMMAND_BYTES)
}

/// Decode an `OpenRoom` unary response.
pub fn decode_open_room(
    body: &[u8],
    header_status: Option<u32>,
    header_message: Option<&str>,
) -> Result<(wire::OpenRoomResponse, GrpcStatus), TransportError> {
    decode_unary_response(body, header_status, header_message, MAX_COMMAND_BYTES)
}

/// Encode a `GetSnapshot` unary request.
pub fn encode_get_snapshot(request: &wire::SnapshotRequest) -> Result<Vec<u8>, TransportError> {
    encode_unary_request(request, MAX_COMMAND_BYTES)
}

/// Decode and validate a `GetSnapshot` unary response.
pub fn decode_get_snapshot(
    body: &[u8],
    header_status: Option<u32>,
    header_message: Option<&str>,
) -> Result<(wire::SnapshotResponse, GrpcStatus), TransportError> {
    let (resp, status): (wire::SnapshotResponse, GrpcStatus) = decode_unary_response(
        body,
        header_status,
        header_message,
        MAX_UNARY_SNAPSHOT_BYTES,
    )?;
    resp.validate()?;
    Ok((resp, status))
}

/// Encode and validate a `Submit` unary request.
pub fn encode_submit(batch: &wire::CommandBatch) -> Result<Vec<u8>, TransportError> {
    for op in &batch.operations {
        op.validate()?;
    }
    encode_unary_request(batch, MAX_COMMAND_BYTES)
}

/// Decode and validate a `Submit` unary response.
pub fn decode_submit(
    body: &[u8],
    header_status: Option<u32>,
    header_message: Option<&str>,
) -> Result<(wire::CommandResult, GrpcStatus), TransportError> {
    let (resp, status): (wire::CommandResult, GrpcStatus) =
        decode_unary_response(body, header_status, header_message, MAX_COMMAND_BYTES)?;
    resp.validate()?;
    Ok((resp, status))
}

/// Encode a `GetChanges` unary request.
pub fn encode_get_changes(request: &wire::ChangesRequest) -> Result<Vec<u8>, TransportError> {
    encode_unary_request(request, MAX_COMMAND_BYTES)
}

/// Decode and validate a `GetChanges` unary response (validating every
/// `Operation` oneof inside every returned `CommittedBatch`).
pub fn decode_get_changes(
    body: &[u8],
    header_status: Option<u32>,
    header_message: Option<&str>,
) -> Result<(wire::ChangesResponse, GrpcStatus), TransportError> {
    let (resp, status): (wire::ChangesResponse, GrpcStatus) = decode_unary_response(
        body,
        header_status,
        header_message,
        MAX_UNARY_SNAPSHOT_BYTES,
    )?;
    for event in &resp.events {
        for op in &event.operations {
            op.validate()?;
        }
    }
    Ok((resp, status))
}

/// Percent-decode a gRPC `grpc-message` trailer string (RFC 3986 `%XX`).
fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut idx = 0;
    while idx < bytes.len() {
        if bytes[idx] == b'%'
            && idx + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_nibble(bytes[idx + 1]), hex_nibble(bytes[idx + 2]))
        {
            out.push((hi << 4) | lo);
            idx += 3;
            continue;
        }
        out.push(bytes[idx]);
        idx += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

const fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok_response_bytes(msg: &impl prost::Message) -> Vec<u8> {
        let mut body = encode_data_frame(&msg.encode_to_vec(), MAX_COMMAND_BYTES).unwrap();
        body.extend_from_slice(&encode_trailers_frame(&[("grpc-status", "0")]));
        body
    }

    #[test]
    fn unary_method_paths_and_urls_match_diagram_service() {
        assert_eq!(
            UnaryMethod::OpenRoom.path(),
            "/sqlly.diagram.v1.DiagramService/OpenRoom"
        );
        assert_eq!(
            UnaryMethod::GetSnapshot.path(),
            "/sqlly.diagram.v1.DiagramService/GetSnapshot"
        );
        assert_eq!(
            UnaryMethod::Submit.path(),
            "/sqlly.diagram.v1.DiagramService/Submit"
        );
        assert_eq!(
            UnaryMethod::GetChanges.path(),
            "/sqlly.diagram.v1.DiagramService/GetChanges"
        );
        assert_eq!(
            UnaryMethod::Submit.url("https://api.sqlly.app/"),
            "https://api.sqlly.app/sqlly.diagram.v1.DiagramService/Submit"
        );
    }

    #[test]
    fn all_four_unary_rpcs_round_trip_through_grpc_web_frames() {
        // 1. OpenRoom
        let open_req = wire::OpenRoomRequest {
            diagram_id: vec![1u8; 16],
            protocol_major: 1,
            protocol_minor: 0,
            last_revision: 0,
            capability_mask: 0x0F,
        };
        let req_frame = encode_open_room(&open_req).unwrap();
        assert_eq!(req_frame[0], FLAG_DATA);
        assert_eq!(
            u32::from_be_bytes(req_frame[1..5].try_into().unwrap()) as usize,
            req_frame.len() - FRAME_HEADER_LEN
        );
        let open_resp = wire::OpenRoomResponse {
            session_id: vec![2u8; 16],
            revision: 7,
            protocol_minor: 0,
            snapshot_required: true,
            capability_mask: 0x0F,
            role: wire::SessionRole::Admin as i32,
            color_rgba: 0x1122_33FF,
        };
        let (decoded, status) =
            decode_open_room(&ok_response_bytes(&open_resp), None, None).unwrap();
        assert!(status.is_ok());
        assert_eq!(decoded, open_resp);

        // 2. GetSnapshot
        let snap_req = wire::SnapshotRequest {
            diagram_id: vec![1u8; 16],
            page_size: 4,
            page_token: None,
        };
        assert!(!encode_get_snapshot(&snap_req).unwrap().is_empty());
        let snap_resp = wire::SnapshotResponse {
            revision: 7,
            sha256: vec![9u8; 32],
            payload: Some(wire::snapshot_response::Payload::Document(vec![1, 2, 3])),
        };
        let (decoded, status) =
            decode_get_snapshot(&ok_response_bytes(&snap_resp), None, None).unwrap();
        assert!(status.is_ok());
        assert_eq!(decoded, snap_resp);

        // 3. Submit
        let batch = wire::CommandBatch {
            diagram_id: vec![1u8; 16],
            command_id: vec![3u8; 16],
            base_revision: 7,
            operations: vec![wire::Operation {
                kind: Some(wire::operation::Kind::RenameDiagram("v2".into())),
            }],
            preconditions: vec![],
        };
        assert!(!encode_submit(&batch).unwrap().is_empty());
        let submit_resp = wire::CommandResult {
            command_id: vec![3u8; 16],
            revision: 8,
            result: Some(wire::command_result::Result::Accepted(true)),
        };
        let (decoded, status) =
            decode_submit(&ok_response_bytes(&submit_resp), None, None).unwrap();
        assert!(status.is_ok());
        assert_eq!(decoded, submit_resp);

        // 4. GetChanges
        let changes_req = wire::ChangesRequest {
            diagram_id: vec![1u8; 16],
            after_revision: 7,
            limit: 50,
        };
        assert!(!encode_get_changes(&changes_req).unwrap().is_empty());
        let changes_resp = wire::ChangesResponse {
            events: vec![wire::CommittedBatch {
                revision: 8,
                command_id: vec![3u8; 16],
                actor_id: vec![4u8; 16],
                operations: vec![wire::Operation {
                    kind: Some(wire::operation::Kind::RenameDiagram("v2".into())),
                }],
                state_hash: vec![5u8; 32],
            }],
            snapshot_required: false,
        };
        let (decoded, status) =
            decode_get_changes(&ok_response_bytes(&changes_resp), None, None).unwrap();
        assert!(status.is_ok());
        assert_eq!(decoded, changes_resp);
    }

    #[test]
    fn trailers_parser_handles_crlf_lf_and_non_zero_status() {
        let body = encode_trailers_frame(&[
            ("Grpc-Status", "7"),
            ("Grpc-Message", "viewer%20cannot%20write"),
            ("X-Request-Id", "req-42"),
        ]);
        let err = decode_submit(&body, None, None).unwrap_err();
        assert!(matches!(
            err,
            TransportError::GrpcStatus { code: 7, ref message } if message == "viewer cannot write"
        ));

        // LF-only trailers (normalized cross-platform).
        let trailers = parse_trailers(b"grpc-status: 0\nx-custom: hello\n").unwrap();
        assert_eq!(trailers.get("grpc-status").map(String::as_str), Some("0"));
        assert_eq!(trailers.get("x-custom").map(String::as_str), Some("hello"));
    }

    #[test]
    fn rejects_truncated_compressed_oversize_and_unknown_variant_frames() {
        // Truncated header
        assert!(matches!(
            decode_frames(&[0x00, 0x00, 0x00], MAX_COMMAND_BYTES),
            Err(TransportError::Decode(_))
        ));
        // Truncated payload
        assert!(matches!(
            decode_frames(&[0x00, 0x00, 0x00, 0x00, 0x10, 1, 2], MAX_COMMAND_BYTES),
            Err(TransportError::Decode(_))
        ));
        // Compressed frame rejected explicitly
        assert!(matches!(
            decode_frames(&[FLAG_COMPRESSED, 0, 0, 0, 1, 0xAA], MAX_COMMAND_BYTES),
            Err(TransportError::Decode(_))
        ));
        // Oversize frame rejected BEFORE allocation
        assert!(matches!(
            decode_frames(&[FLAG_DATA, 0x7F, 0xFF, 0xFF, 0xFF], 1024),
            Err(TransportError::Oversize { limit: 1024, .. })
        ));
        // Unknown Operation oneof inside GetChanges rejected explicitly
        let bad_changes = wire::ChangesResponse {
            events: vec![wire::CommittedBatch {
                revision: 1,
                operations: vec![wire::Operation { kind: None }],
                ..Default::default()
            }],
            snapshot_required: false,
        };
        assert!(matches!(
            decode_get_changes(&ok_response_bytes(&bad_changes), None, None),
            Err(TransportError::Protocol(_))
        ));
    }
}
