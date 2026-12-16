//! Shared SHA-256 helpers for operation tokens and history value fingerprints.
//!
//! Every variable-length field is length-prefixed so adjacent fields cannot be re-split into a
//! colliding token. Arrow types are written with [`DigestWriter::data_type`], a tagged encoding
//! owned by this crate, rather than `Debug`/`Display` output that Arrow may change between
//! releases.

use arrow_schema::{DataType, Field, IntervalUnit, TimeUnit, UnionMode};
use sha2::{Digest, Sha256};

pub(crate) struct DigestWriter {
    hasher: Sha256,
}

impl DigestWriter {
    pub(crate) fn new() -> Self {
        Self {
            hasher: Sha256::new(),
        }
    }

    pub(crate) fn bytes(&mut self, value: &[u8]) {
        self.hasher.update(value);
    }

    pub(crate) fn u64(&mut self, value: u64) {
        self.bytes(&value.to_be_bytes());
    }

    pub(crate) fn i64(&mut self, value: i64) {
        self.bytes(&value.to_be_bytes());
    }

    pub(crate) fn bytes_with_length(&mut self, value: &[u8]) {
        self.u64(value.len() as u64);
        self.bytes(value);
    }

    pub(crate) fn text(&mut self, value: &str) {
        self.bytes_with_length(value.as_bytes());
    }

    pub(crate) fn optional_text(&mut self, value: Option<&str>) {
        match value {
            Some(value) => {
                self.u64(1);
                self.text(value);
            }
            None => self.u64(0),
        }
    }

    /// Writes a canonical, crate-owned encoding of an Arrow type tree.
    pub(crate) fn data_type(&mut self, data_type: &DataType) {
        match data_type {
            DataType::Null => self.text("null"),
            DataType::Boolean => self.text("bool"),
            DataType::Int8 => self.text("i8"),
            DataType::Int16 => self.text("i16"),
            DataType::Int32 => self.text("i32"),
            DataType::Int64 => self.text("i64"),
            DataType::UInt8 => self.text("u8"),
            DataType::UInt16 => self.text("u16"),
            DataType::UInt32 => self.text("u32"),
            DataType::UInt64 => self.text("u64"),
            DataType::Float16 => self.text("f16"),
            DataType::Float32 => self.text("f32"),
            DataType::Float64 => self.text("f64"),
            DataType::Timestamp(unit, zone) => {
                self.text("timestamp");
                self.time_unit(*unit);
                self.optional_text(zone.as_deref());
            }
            DataType::Date32 => self.text("date32"),
            DataType::Date64 => self.text("date64"),
            DataType::Time32(unit) => {
                self.text("time32");
                self.time_unit(*unit);
            }
            DataType::Time64(unit) => {
                self.text("time64");
                self.time_unit(*unit);
            }
            DataType::Duration(unit) => {
                self.text("duration");
                self.time_unit(*unit);
            }
            DataType::Interval(unit) => {
                self.text("interval");
                self.text(match unit {
                    IntervalUnit::YearMonth => "year_month",
                    IntervalUnit::DayTime => "day_time",
                    IntervalUnit::MonthDayNano => "month_day_nano",
                });
            }
            DataType::Binary => self.text("binary"),
            DataType::FixedSizeBinary(width) => {
                self.text("fixed_binary");
                self.i64(i64::from(*width));
            }
            DataType::LargeBinary => self.text("large_binary"),
            DataType::BinaryView => self.text("binary_view"),
            DataType::Utf8 => self.text("utf8"),
            DataType::LargeUtf8 => self.text("large_utf8"),
            DataType::Utf8View => self.text("utf8_view"),
            DataType::List(item) => {
                self.text("list");
                self.field(item);
            }
            DataType::ListView(item) => {
                self.text("list_view");
                self.field(item);
            }
            DataType::FixedSizeList(item, width) => {
                self.text("fixed_list");
                self.i64(i64::from(*width));
                self.field(item);
            }
            DataType::LargeList(item) => {
                self.text("large_list");
                self.field(item);
            }
            DataType::LargeListView(item) => {
                self.text("large_list_view");
                self.field(item);
            }
            DataType::Struct(fields) => {
                self.text("struct");
                self.u64(fields.len() as u64);
                for field in fields {
                    self.field(field);
                }
            }
            DataType::Union(fields, mode) => {
                self.text("union");
                self.text(match mode {
                    UnionMode::Sparse => "sparse",
                    UnionMode::Dense => "dense",
                });
                self.u64(fields.len() as u64);
                for (type_id, field) in fields.iter() {
                    self.i64(i64::from(type_id));
                    self.field(field);
                }
            }
            DataType::Dictionary(key, value) => {
                self.text("dictionary");
                self.data_type(key);
                self.data_type(value);
            }
            DataType::Decimal32(precision, scale) => self.decimal("decimal32", *precision, *scale),
            DataType::Decimal64(precision, scale) => self.decimal("decimal64", *precision, *scale),
            DataType::Decimal128(precision, scale) => {
                self.decimal("decimal128", *precision, *scale)
            }
            DataType::Decimal256(precision, scale) => {
                self.decimal("decimal256", *precision, *scale)
            }
            DataType::Map(entries, sorted) => {
                self.text("map");
                self.u64(u64::from(*sorted));
                self.field(entries);
            }
            DataType::RunEndEncoded(run_ends, values) => {
                self.text("run_end_encoded");
                self.field(run_ends);
                self.field(values);
            }
        }
    }

    /// Writes a field's name, type, nullability, and sorted metadata.
    pub(crate) fn field(&mut self, field: &Field) {
        self.text(field.name());
        self.data_type(field.data_type());
        self.u64(u64::from(field.is_nullable()));
        self.metadata(field.metadata());
    }

    pub(crate) fn metadata(&mut self, metadata: &std::collections::HashMap<String, String>) {
        let mut entries = metadata.iter().collect::<Vec<_>>();
        entries.sort_unstable_by(|left, right| left.0.cmp(right.0));
        self.u64(entries.len() as u64);
        for (key, value) in entries {
            self.text(key);
            self.text(value);
        }
    }

    fn time_unit(&mut self, unit: TimeUnit) {
        self.text(match unit {
            TimeUnit::Second => "s",
            TimeUnit::Millisecond => "ms",
            TimeUnit::Microsecond => "us",
            TimeUnit::Nanosecond => "ns",
        });
    }

    fn decimal(&mut self, tag: &str, precision: u8, scale: i8) {
        self.text(tag);
        self.u64(u64::from(precision));
        self.i64(i64::from(scale));
    }

    pub(crate) fn hex(self) -> String {
        encode_hex(&self.hasher.finalize())
    }
}

/// Encodes `bytes` as lowercase hexadecimal in a single allocation.
pub(crate) fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

/// Decodes a 64-character lowercase hexadecimal SHA-256 string into raw bytes.
pub(crate) fn decode_hex_32(hex: &str) -> Option<[u8; 32]> {
    let bytes = hex.as_bytes();
    if bytes.len() != 64 {
        return None;
    }
    let nibble = |b: u8| -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    };
    let mut out = [0_u8; 32];
    for (index, dst) in out.iter_mut().enumerate() {
        *dst = (nibble(bytes[index * 2])? << 4) | nibble(bytes[index * 2 + 1])?;
    }
    Some(out)
}

/// SHA-256 over length-prefixed parts.
pub(crate) fn sha256_parts(parts: &[&[u8]]) -> String {
    let mut digest = DigestWriter::new();
    for part in parts {
        digest.bytes_with_length(part);
    }
    digest.hex()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    #[test]
    fn matches_the_standard_sha256_vector() {
        let mut digest = DigestWriter::new();
        digest.bytes(b"abc");
        assert_eq!(
            digest.hex(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn type_encoding_distinguishes_nested_shapes() {
        let encode = |data_type: &DataType| {
            let mut digest = DigestWriter::new();
            digest.data_type(data_type);
            digest.hex()
        };
        let item = |nullable| Arc::new(Field::new("item", DataType::Float32, nullable));
        let samples = [
            DataType::FixedSizeList(item(false), 4),
            DataType::FixedSizeList(item(true), 4),
            DataType::FixedSizeList(item(false), 8),
            DataType::List(item(false)),
            DataType::Timestamp(TimeUnit::Microsecond, None),
            DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
            DataType::Decimal128(10, 2),
            DataType::Decimal128(10, 3),
        ];
        let digests = samples.iter().map(encode).collect::<Vec<_>>();
        let unique = digests
            .iter()
            .collect::<std::collections::BTreeSet<_>>()
            .len();
        assert_eq!(unique, samples.len());
        assert_eq!(encode(&samples[0]), encode(&samples[0].clone()));
    }
}
