//! Shared conversion helpers: typed IDs, colors, coordinates and enum
//! translation between the wire contract and the canonical model.
//!
//! Everything here is total except where a wire payload is structurally
//! invalid (wrong byte length, out-of-range coordinate, unknown enum value) —
//! those are `ProtocolError`s, never silent defaults.

use crate::error::{ProtocolError, Result};
use crate::uuid::uuid_from_bytes;

/// Decode a 16-byte wire UUID into a typed model ID.
///
/// Works for every model ID newtype: they all implement `From<uuid::Uuid>`.
pub(crate) fn decode_id<T: From<uuid::Uuid>>(bytes: &[u8], field: &'static str) -> Result<T> {
    uuid_from_bytes(bytes, field).map(T::from)
}

/// Encode a typed model ID into its 16-byte wire representation.
pub(crate) fn encode_id<T: Into<uuid::Uuid> + Copy>(id: T) -> Vec<u8> {
    crate::uuid::uuid_to_bytes(id.into())
}

/// Encode an `Rgba8` as the packed `0xRRGGBBAA` wire form.
pub(crate) fn encode_rgba(color: &sqlly_diagram_model::Rgba8) -> u32 {
    u32::from(color.r) << 24
        | u32::from(color.g) << 16
        | u32::from(color.b) << 8
        | u32::from(color.a)
}

/// Decode a packed `0xRRGGBBAA` wire color. Total: every `u32` is a color.
pub(crate) fn decode_rgba(raw: u32) -> sqlly_diagram_model::Rgba8 {
    sqlly_diagram_model::Rgba8 {
        r: (raw >> 24) as u8,
        g: (raw >> 16) as u8,
        b: (raw >> 8) as u8,
        a: raw as u8,
    }
}

/// Decode a raw fixed-point coordinate, rejecting values outside the model's
/// representable range (`LogicalPx::MAX_UNITS`).
pub(crate) fn decode_coord(
    raw: i64,
    field: &'static str,
) -> Result<sqlly_diagram_model::LogicalPx> {
    if sqlly_diagram_model::LogicalPx::units_in_range(raw) {
        Ok(sqlly_diagram_model::LogicalPx(raw))
    } else {
        Err(ProtocolError::CoordinateOutOfRange {
            field,
            value: raw,
            max: crate::limits::MAX_COORDINATE_RAW,
        })
    }
}

/// Translate a wire enum field into its model counterpart.
///
/// Rejects both the `*_UNSPECIFIED = 0` sentinel and values this build does
/// not know. prost's generated accessors map unknown values onto the
/// sentinel, so reading the raw `i32` and re-validating is the only way to
/// keep the check explicit (see the crate docs on the unknown-field hazard).
pub(crate) fn enum_from_raw<E>(raw: i32, field: &'static str) -> Result<E>
where
    E: TryFrom<i32, Error = prost::UnknownEnumValue> + Copy,
{
    if raw == 0 {
        return Err(ProtocolError::UnknownEnumValue { field, value: raw });
    }
    E::try_from(raw).map_err(|_| ProtocolError::UnknownEnumValue { field, value: raw })
}

#[cfg(test)]
mod tests {
    use super::{decode_coord, decode_id, decode_rgba, encode_id, encode_rgba, enum_from_raw};
    use crate::error::ProtocolError;
    use sqlly_diagram_model::{EntityId, LogicalPx, Rgba8};

    #[test]
    fn typed_ids_round_trip_through_sixteen_bytes() {
        let id = EntityId::from(uuid::Uuid::from_u128(0xfeed));
        let bytes = encode_id(id);
        assert_eq!(bytes.len(), 16);
        assert_eq!(decode_id::<EntityId>(&bytes, "entity_id").unwrap(), id);
        assert_eq!(
            decode_id::<EntityId>(&bytes[..15], "entity_id").unwrap_err(),
            ProtocolError::InvalidUuid {
                field: "entity_id",
                len: 15
            }
        );
    }

    #[test]
    fn rgba_packs_rrggbbaa() {
        let color = Rgba8 {
            r: 0x12,
            g: 0x34,
            b: 0x56,
            a: 0x78,
        };
        let packed = encode_rgba(&color);
        assert_eq!(packed, 0x1234_5678);
        assert_eq!(decode_rgba(packed), color);
        assert_eq!(
            decode_rgba(0),
            Rgba8 {
                r: 0,
                g: 0,
                b: 0,
                a: 0
            }
        );
    }

    #[test]
    fn coordinates_reject_out_of_range_units() {
        let max = LogicalPx::MAX_UNITS;
        assert_eq!(decode_coord(max, "x").unwrap(), LogicalPx(max));
        assert_eq!(decode_coord(-max, "x").unwrap(), LogicalPx(-max));
        assert_eq!(
            decode_coord(max + 1, "x").unwrap_err(),
            ProtocolError::CoordinateOutOfRange {
                field: "x",
                value: max + 1,
                max
            }
        );
    }

    #[test]
    fn enum_decoding_rejects_the_sentinel_and_unknown_values() {
        assert_eq!(
            enum_from_raw::<crate::wire::Dialect>(0, "dialect").unwrap_err(),
            ProtocolError::UnknownEnumValue {
                field: "dialect",
                value: 0
            }
        );
        assert_eq!(
            enum_from_raw::<crate::wire::Dialect>(99, "dialect").unwrap_err(),
            ProtocolError::UnknownEnumValue {
                field: "dialect",
                value: 99
            }
        );
        assert_eq!(
            enum_from_raw::<crate::wire::Dialect>(crate::wire::Dialect::Postgres as i32, "dialect")
                .unwrap(),
            crate::wire::Dialect::Postgres
        );
    }
}
