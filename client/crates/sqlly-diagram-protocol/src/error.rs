//! Conversion error type for the `sqlly.diagram.v1` wire contract.

/// Errors produced when moving messages between the `sqlly.diagram.v1` wire
/// representation and the canonical model/engine types, or when validating
/// wire envelopes on their own.
///
/// Every variant names the offending field so a rejection can be surfaced to
/// the user with actionable context. Unknown oneof variants and unknown enum
/// values are always explicit errors: prost silently drops what it does not
/// recognize (see the crate docs for the hazard this creates), and this crate
/// refuses to turn that into a silent no-op.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProtocolError {
    /// A UUID-carrying `bytes` field did not carry exactly 16 bytes.
    #[error("`{field}` must be exactly 16 UUID bytes, got {len}")]
    InvalidUuid {
        /// Name of the offending wire field.
        field: &'static str,
        /// Actual byte length seen.
        len: usize,
    },

    /// A fixed-length byte field (state hash, snapshot fingerprint) had the
    /// wrong length.
    #[error("`{field}` must be exactly {expected} bytes, got {actual}")]
    InvalidLength {
        /// Name of the offending wire field.
        field: &'static str,
        /// Required length.
        expected: usize,
        /// Actual byte length seen.
        actual: usize,
    },

    /// A decoded `oneof` carried no variant: the peer used a field number this
    /// build does not know, and prost dropped it as an unknown field.
    #[error(
        "`{message}` has no known variant; the peer may be newer than this build (protocol negotiation required)"
    )]
    UnknownVariant {
        /// Name of the wire message whose oneof was empty.
        message: &'static str,
    },

    /// A decoded enum field held the zero sentinel or a value this build does
    /// not know. prost cannot distinguish the two (both arrive as the default
    /// variant or the raw value depending on build), and both mean the peers
    /// disagree about the wire contract.
    #[error("`{field}` carries an unknown or unspecified enum value ({value})")]
    UnknownEnumValue {
        /// Name of the offending wire field.
        field: &'static str,
        /// Raw enum value seen (0 for the unspecified sentinel).
        value: i32,
    },

    /// A repeated-entry list (the wire form of a UUID-keyed map) carried the
    /// same key twice.
    #[error("`{field}` contains a duplicate key")]
    DuplicateKey {
        /// Name of the offending entry list.
        field: &'static str,
    },

    /// A field violated a structural invariant: an empty string where content
    /// is required, an index key with neither column nor expression, a
    /// missing entry payload, and similar.
    #[error("`{field}` is invalid: {reason}")]
    InvalidField {
        /// Name of the offending wire field.
        field: &'static str,
        /// What is wrong with it.
        reason: String,
    },

    /// A field was listed in a patch mask but carried no value where the
    /// target model field cannot be cleared.
    #[error("`{field}` is listed in the patch mask but carries no value")]
    MissingMaskedValue {
        /// Name of the masked wire field.
        field: &'static str,
    },

    /// A message or field exceeded a size limit from [`crate::limits`].
    #[error("`{message}` is {actual} bytes, over the {limit} byte limit")]
    TooLarge {
        /// Name of the over-large message or field.
        message: &'static str,
        /// Limit in bytes.
        limit: usize,
        /// Actual size in bytes.
        actual: usize,
    },

    /// A coordinate field exceeded the model's fixed-point bound
    /// ([`crate::limits::MAX_COORDINATE_RAW`] in 1/16-logical-pixel units).
    #[error("`{field}` coordinate {value} exceeds the +/-{max} fixed-point bound")]
    CoordinateOutOfRange {
        /// Name of the offending wire field.
        field: &'static str,
        /// Value seen, in 1/16-logical-pixel units.
        value: i64,
        /// Maximum absolute value accepted, in 1/16-logical-pixel units.
        max: i64,
    },

    /// The peer declared a protocol major version this build does not support.
    #[error("protocol major version {actual} is unsupported; this build speaks major {expected}")]
    MajorVersionMismatch {
        /// Major version this build implements.
        expected: u32,
        /// Major version the peer declared.
        actual: u32,
    },
}

/// Convenience alias for conversion results.
pub type Result<T> = std::result::Result<T, ProtocolError>;

#[cfg(test)]
mod tests {
    use super::ProtocolError;

    #[test]
    fn error_display_names_the_field() {
        let err = ProtocolError::InvalidUuid {
            field: "entity_id",
            len: 4,
        };
        assert_eq!(
            err.to_string(),
            "`entity_id` must be exactly 16 UUID bytes, got 4"
        );
        // Errors are compared in tests; keep them cheap to clone and compare.
        let clone = err.clone();
        assert_eq!(clone, err);
    }
}
