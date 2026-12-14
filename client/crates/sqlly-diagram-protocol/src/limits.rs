//! Message size and timing bounds (Spec §6.3).
//!
//! Transports enforce these at the frame level; the conversion layer enforces
//! the structural ones (extension bag, coordinates) so a bad message is
//! rejected before it reaches the model.

/// Initial command bound: a `ClientEnvelope` carrying a `CommandBatch` is at
/// most 1 MiB on the wire.
pub const MAX_COMMAND_BYTES: usize = 1024 * 1024;

/// Presence bound: a `ClientEnvelope` carrying `Presence` is at most 16 KiB on
/// the wire. Presence is droppable traffic and must never crowd out commits.
pub const MAX_PRESENCE_BYTES: usize = 16 * 1024;

/// Application heartbeat interval: ping/pong every 15 seconds (Spec §6.3).
pub const HEARTBEAT_INTERVAL_SECS: u64 = 15;

/// Presence expiry: a session whose presence has not refreshed for ~45 seconds
/// is dropped from the presence map (Spec §6.3/§7).
pub const PRESENCE_TTL_SECS: u64 = 45;

/// Maximum absolute coordinate accepted in 1/16-logical-pixel units: the model
/// rejects logical coordinates beyond ±2^43, which is ±2^43 * 16 raw units.
pub const MAX_COORDINATE_RAW: i64 = 1 << 47;

/// Maximum length of an extension namespace (`com.example`-style), aligned
/// with `sqlly_diagram_model::extensions::MAX_NAMESPACE_LEN`.
pub const EXTENSION_NAMESPACE_MAX_BYTES: usize = 100;

/// Maximum length of an extension key inside a namespace, aligned with
/// `sqlly_diagram_model::extensions::MAX_KEY_LEN`.
pub const EXTENSION_KEY_MAX_BYTES: usize = 128;

/// Maximum size of one extension value, aligned with
/// `sqlly_diagram_model::extensions::MAX_VALUE_BYTES`.
pub const EXTENSION_VALUE_MAX_BYTES: usize = 16 * 1024;

/// Maximum number of namespaces in one extension bag, aligned with
/// `sqlly_diagram_model::extensions::MAX_NAMESPACES`.
pub const EXTENSION_MAX_NAMESPACES: usize = 64;

/// Maximum number of entries per extension namespace, aligned with
/// `sqlly_diagram_model::extensions::MAX_ENTRIES_PER_NAMESPACE`.
pub const EXTENSION_MAX_ENTRIES_PER_NAMESPACE: usize = 256;

/// Maximum total size of one document's extension payload, all namespaces
/// combined, aligned with `sqlly_diagram_model::extensions::MAX_TOTAL_BYTES`.
pub const EXTENSION_TOTAL_MAX_BYTES: usize = 1024 * 1024;

/// Maximum length of a presence display name; the server truncates or rejects
/// longer names before broadcast (Spec §7).
pub const DISPLAY_NAME_MAX_BYTES: usize = 128;
