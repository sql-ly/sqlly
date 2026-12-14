//! Deterministic canonical serialization and the canonical hash.
//!
//! The canonical encoding is the one shared fact about a document that every
//! surface agrees on: the engine's state hash (emitted with every committed
//! event), the interchange JSON, and the persistence layer's drift detection
//! all call [`canonical_hash`]. Two documents are semantically identical if
//! and only if their canonical encodings are byte-identical.
//!
//! # Ordering rules
//!
//! The canonical encoding is compact UTF-8 JSON produced from the derived
//! serde implementations, deterministic because the model guarantees:
//!
//! 1. **Every map is a `BTreeMap`.** Entries serialize in ascending key
//!    order — UUID byte order for typed IDs, lexicographic order for
//!    extension namespaces and their keys. Insertion order never leaks.
//! 2. **Every struct field serializes, in declaration order.** Absent
//!    values are explicit `null`s; nothing is skipped, so the field set is
//!    stable per format version.
//! 3. **Ordered children are explicit vectors** (column order, index keys,
//!    relationship pairs, area members, edge waypoints, z-order) and
//!    serialize in their semantic order.
//! 4. **Coordinates are exact decimal strings** (see
//!    [`LogicalPx`](crate::LogicalPx)); the encoding contains no floating
//!    point, no wall-clock time, and no platform-dependent data.
//! 5. **No insignificant whitespace.** The hash input is the compact form.
//!    The interchange file may pretty-print for humans, but it hashes the
//!    compact form through this module — pretty and compact encodings of one
//!    document share one hash.
//!
//! SHA-256 is the digest function; the output is the 32 raw bytes
//! ([`canonical_hash_hex`] renders lowercase hex for logs and reports).

use std::io::Write;

use sha2::{Digest, Sha256};

use crate::coords::{LogicalPx, Point, Rect, Size};
use crate::dialect::{Dialect, NameComparison};
use crate::document::{
    Area, Cardinality, Column, Constraint, ConstraintKind, CustomType, CustomTypeKind, DefaultExpr,
    Diagram, DiagramLayout, DisplayMode, EnforcementMeta, Entity, EntityKind, GenerationKind,
    Index, IndexKey, Note, NoteAnchor, NoteStyle, Provenance, ReferentialAction, Relationship,
    RelationshipKind, Rgba8, Schema, SortDirection, SourceCapabilities, SourceDescriptor,
    SourceIdentity,
};

const HEX: &[u8; 16] = b"0123456789abcdef";

/// Byte sink abstraction shared between [`Sha256Writer`] (zero-alloc hashing)
/// and `Vec<u8>` (tests verifying byte-for-byte identity with `to_json`).
trait ByteSink {
    fn put_bytes(&mut self, data: &[u8]);

    #[inline(always)]
    fn put_byte(&mut self, byte: u8) {
        self.put_bytes(&[byte]);
    }

    fn write_extensions(&mut self, bag: &crate::extensions::ExtensionBag);
}

/// Stack-buffered [`Write`] sink that feeds serialized canonical JSON bytes
/// straight into SHA-256 without allocating a multi-megabyte intermediate
/// `String`.
struct Sha256Writer {
    hasher: Sha256,
    buf: [u8; 8192],
    len: usize,
}

impl Sha256Writer {
    fn new() -> Self {
        Self {
            hasher: Sha256::new(),
            buf: [0; 8192],
            len: 0,
        }
    }

    #[cold]
    #[inline(never)]
    fn write_cold(&mut self, data: &[u8]) {
        if self.len > 0 {
            self.hasher.update(&self.buf[..self.len]);
            self.len = 0;
        }
        if data.len() >= self.buf.len() {
            self.hasher.update(data);
        } else {
            self.buf[..data.len()].copy_from_slice(data);
            self.len = data.len();
        }
    }

    fn finalize(mut self) -> [u8; 32] {
        if self.len > 0 {
            self.hasher.update(&self.buf[..self.len]);
            self.len = 0;
        }
        let digest = self.hasher.finalize();
        let mut hash = [0_u8; 32];
        hash.copy_from_slice(&digest);
        hash
    }
}

impl Write for Sha256Writer {
    #[inline]
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.put_bytes(data);
        Ok(data.len())
    }

    #[inline(always)]
    fn write_all(&mut self, data: &[u8]) -> std::io::Result<()> {
        self.put_bytes(data);
        Ok(())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        if self.len > 0 {
            self.hasher.update(&self.buf[..self.len]);
            self.len = 0;
        }
        Ok(())
    }
}

impl ByteSink for Sha256Writer {
    #[inline(always)]
    fn put_bytes(&mut self, data: &[u8]) {
        if let Some(dst) = self.buf.get_mut(self.len..self.len + data.len()) {
            dst.copy_from_slice(data);
            self.len += data.len();
        } else {
            self.write_cold(data);
        }
    }

    #[inline(always)]
    fn put_byte(&mut self, byte: u8) {
        if let Some(slot) = self.buf.get_mut(self.len) {
            *slot = byte;
            self.len += 1;
        } else {
            self.write_cold(&[byte]);
        }
    }

    fn write_extensions(&mut self, bag: &crate::extensions::ExtensionBag) {
        if bag.is_empty() {
            self.put_bytes(b"{}");
        } else {
            serde_json::to_writer(self, bag)
                .expect("canonical JSON serialization cannot fail for model values");
        }
    }
}

impl ByteSink for Vec<u8> {
    #[inline(always)]
    fn put_bytes(&mut self, data: &[u8]) {
        self.extend_from_slice(data);
    }

    #[inline(always)]
    fn put_byte(&mut self, byte: u8) {
        self.push(byte);
    }

    fn write_extensions(&mut self, bag: &crate::extensions::ExtensionBag) {
        if bag.is_empty() {
            self.extend_from_slice(b"{}");
        } else {
            serde_json::to_writer(self, bag)
                .expect("canonical JSON serialization cannot fail for model values");
        }
    }
}

/// The canonical compact JSON encoding of a diagram.
///
/// Serialization cannot fail for model values: they contain no maps with
/// non-string keys, no floats, and no custom errors.
#[must_use]
pub fn to_json(diagram: &Diagram) -> String {
    serde_json::to_string(diagram)
        .expect("canonical JSON serialization cannot fail for model values")
}

/// The canonical hash: SHA-256 over the UTF-8 bytes of [`to_json`].
///
/// Streams the exact canonical compact JSON directly into a stack-buffered
/// SHA-256 writer with zero heap allocations and zero redundant escape scans on
/// known-ASCII keys, UUIDs, enums, and fixed-point coordinates.
#[must_use]
pub fn canonical_hash(diagram: &Diagram) -> [u8; 32] {
    let mut writer = Sha256Writer::new();
    write_diagram(&mut writer, diagram);
    writer.finalize()
}

/// The canonical hash as lowercase hex, for logs, receipts and test output.
#[must_use]
pub fn canonical_hash_hex(diagram: &Diagram) -> String {
    let hash = canonical_hash(diagram);
    let mut text = String::with_capacity(64);
    for byte in hash {
        text.push(HEX[(byte >> 4) as usize] as char);
        text.push(HEX[(byte & 0x0f) as usize] as char);
    }
    text
}

// ---------------------------------------------------------------------------
// Direct canonical JSON encoder (byte-identical to `serde_json::to_string`)
// ---------------------------------------------------------------------------

#[inline]
fn write_uuid_quoted(w: &mut impl ByteSink, id: uuid::Uuid) {
    let b = id.as_bytes();
    let mut out = [0_u8; 38];
    out[0] = b'"';
    let mut pos = 1;
    for (i, &byte) in b.iter().enumerate() {
        if matches!(i, 4 | 6 | 8 | 10) {
            out[pos] = b'-';
            pos += 1;
        }
        out[pos] = HEX[(byte >> 4) as usize];
        out[pos + 1] = HEX[(byte & 0x0f) as usize];
        pos += 2;
    }
    out[37] = b'"';
    w.put_bytes(&out);
}

#[inline]
fn write_opt_uuid<T: Into<uuid::Uuid> + Copy>(w: &mut impl ByteSink, id: Option<T>) {
    match id {
        Some(v) => write_uuid_quoted(w, v.into()),
        None => w.put_bytes(b"null"),
    }
}

#[inline]
fn write_json_str(w: &mut impl ByteSink, s: &str) {
    let bytes = s.as_bytes();
    // Fast path: pure unescaped bytes (the 99.9% case for SQL identifiers & types).
    if !bytes.iter().any(|&b| b == b'"' || b == b'\\' || b < 0x20) {
        w.put_byte(b'"');
        w.put_bytes(bytes);
        w.put_byte(b'"');
        return;
    }
    write_json_str_escaped(w, bytes);
}

#[cold]
#[inline(never)]
fn write_json_str_escaped(w: &mut impl ByteSink, bytes: &[u8]) {
    w.put_byte(b'"');
    let mut start = 0;
    for (i, &b) in bytes.iter().enumerate() {
        let esc: &[u8] = match b {
            b'"' => b"\\\"",
            b'\\' => b"\\\\",
            0x08 => b"\\b",
            0x0c => b"\\f",
            b'\n' => b"\\n",
            b'\r' => b"\\r",
            b'\t' => b"\\t",
            0x00..=0x1f => {
                if start < i {
                    w.put_bytes(&bytes[start..i]);
                }
                let seq = [
                    b'\\',
                    b'u',
                    b'0',
                    b'0',
                    HEX[(b >> 4) as usize],
                    HEX[(b & 0x0f) as usize],
                ];
                w.put_bytes(&seq);
                start = i + 1;
                continue;
            }
            _ => continue,
        };
        if start < i {
            w.put_bytes(&bytes[start..i]);
        }
        w.put_bytes(esc);
        start = i + 1;
    }
    if start < bytes.len() {
        w.put_bytes(&bytes[start..]);
    }
    w.put_byte(b'"');
}

#[inline]
fn write_opt_str(w: &mut impl ByteSink, s: Option<&String>) {
    match s {
        Some(s) => write_json_str(w, s),
        None => w.put_bytes(b"null"),
    }
}

#[inline]
fn write_bool(w: &mut impl ByteSink, v: bool) {
    w.put_bytes(if v { b"true" } else { b"false" });
}

#[inline]
fn write_u8(w: &mut impl ByteSink, v: u8) {
    if v < 10 {
        w.put_byte(b'0' + v);
    } else if v < 100 {
        w.put_bytes(&[b'0' + (v / 10), b'0' + (v % 10)]);
    } else {
        w.put_bytes(&[b'0' + (v / 100), b'0' + ((v / 10) % 10), b'0' + (v % 10)]);
    }
}

#[inline]
fn write_u32(w: &mut impl ByteSink, mut v: u32) {
    if v < 10 {
        w.put_byte(b'0' + v as u8);
        return;
    }
    let mut buf = [0_u8; 10];
    let mut pos = buf.len();
    while v > 0 {
        pos -= 1;
        buf[pos] = b'0' + (v % 10) as u8;
        v /= 10;
    }
    w.put_bytes(&buf[pos..]);
}

#[inline]
fn write_opt_u32(w: &mut impl ByteSink, v: Option<u32>) {
    match v {
        Some(v) => write_u32(w, v),
        None => w.put_bytes(b"null"),
    }
}

#[inline]
fn write_i32(w: &mut impl ByteSink, v: i32) {
    let mut abs = v.unsigned_abs();
    if v >= 0 && abs < 10 {
        w.put_byte(b'0' + abs as u8);
        return;
    }
    let mut buf = [0_u8; 11];
    let mut pos = buf.len();
    if abs == 0 {
        pos -= 1;
        buf[pos] = b'0';
    } else {
        while abs > 0 {
            pos -= 1;
            buf[pos] = b'0' + (abs % 10) as u8;
            abs /= 10;
        }
    }
    if v < 0 {
        pos -= 1;
        buf[pos] = b'-';
    }
    w.put_bytes(&buf[pos..]);
}

#[inline]
fn write_opt_i32(w: &mut impl ByteSink, v: Option<i32>) {
    match v {
        Some(v) => write_i32(w, v),
        None => w.put_bytes(b"null"),
    }
}

#[inline]
fn write_px(w: &mut impl ByteSink, px: LogicalPx) {
    let mut buf = [0_u8; 32];
    let s = px.fmt_into_buf(&mut buf);
    w.put_byte(b'"');
    w.put_bytes(s.as_bytes());
    w.put_byte(b'"');
}

#[inline]
fn write_point(w: &mut impl ByteSink, p: &Point) {
    let Point { x, y } = *p;
    w.put_bytes(br#"{"x":"#);
    write_px(w, x);
    w.put_bytes(br#","y":"#);
    write_px(w, y);
    w.put_byte(b'}');
}

#[inline]
fn write_size(w: &mut impl ByteSink, s: &Size) {
    let Size { w: width, h } = *s;
    w.put_bytes(br#"{"w":"#);
    write_px(w, width);
    w.put_bytes(br#","h":"#);
    write_px(w, h);
    w.put_byte(b'}');
}

#[inline]
fn write_rect(w: &mut impl ByteSink, r: &Rect) {
    let Rect { origin, size } = r;
    w.put_bytes(br#"{"origin":"#);
    write_point(w, origin);
    w.put_bytes(br#","size":"#);
    write_size(w, size);
    w.put_byte(b'}');
}

#[inline]
fn write_rgba(w: &mut impl ByteSink, c: &Rgba8) {
    let Rgba8 { r, g, b, a } = *c;
    w.put_bytes(br#"{"r":"#);
    write_u8(w, r);
    w.put_bytes(br#","g":"#);
    write_u8(w, g);
    w.put_bytes(br#","b":"#);
    write_u8(w, b);
    w.put_bytes(br#","a":"#);
    write_u8(w, a);
    w.put_byte(b'}');
}

#[inline]
fn write_bytes32_array(w: &mut impl ByteSink, bytes: &[u8; 32]) {
    w.put_byte(b'[');
    for (i, &b) in bytes.iter().enumerate() {
        if i > 0 {
            w.put_byte(b',');
        }
        write_u8(w, b);
    }
    w.put_byte(b']');
}

#[inline]
fn write_uuid_vec<T: Into<uuid::Uuid> + Copy>(w: &mut impl ByteSink, ids: &[T]) {
    w.put_byte(b'[');
    for (i, &id) in ids.iter().enumerate() {
        if i > 0 {
            w.put_byte(b',');
        }
        write_uuid_quoted(w, id.into());
    }
    w.put_byte(b']');
}

#[inline]
fn write_dialect(w: &mut impl ByteSink, d: Dialect) {
    w.put_bytes(match d {
        Dialect::SqlServer => br#""sql_server""#,
        Dialect::Postgres => br#""postgres""#,
        Dialect::MySql => br#""my_sql""#,
        Dialect::MariaDb => br#""maria_db""#,
        Dialect::Sqlite => br#""sqlite""#,
        Dialect::CockroachDb => br#""cockroach_db""#,
        Dialect::ClickHouse => br#""click_house""#,
    });
}

#[inline]
fn write_name_comparison(w: &mut impl ByteSink, c: NameComparison) {
    w.put_bytes(match c {
        NameComparison::CaseSensitive => br#""case_sensitive""#,
        NameComparison::CaseInsensitive => br#""case_insensitive""#,
        NameComparison::CaseInsensitiveAccentInsensitive => {
            br#""case_insensitive_accent_insensitive""#
        }
    });
}

#[inline]
fn write_entity_kind(w: &mut impl ByteSink, k: EntityKind) {
    w.put_bytes(match k {
        EntityKind::Table => br#""table""#,
        EntityKind::View => br#""view""#,
        EntityKind::MaterializedView => br#""materialized_view""#,
        EntityKind::ExternalPlaceholder => br#""external_placeholder""#,
    });
}

#[inline]
fn write_referential_action(w: &mut impl ByteSink, a: Option<ReferentialAction>) {
    w.put_bytes(match a {
        None => b"null",
        Some(ReferentialAction::Cascade) => br#""cascade""#,
        Some(ReferentialAction::Restrict) => br#""restrict""#,
        Some(ReferentialAction::NoAction) => br#""no_action""#,
        Some(ReferentialAction::SetNull) => br#""set_null""#,
        Some(ReferentialAction::SetDefault) => br#""set_default""#,
    });
}

#[inline]
fn write_default_expr(w: &mut impl ByteSink, d: Option<&DefaultExpr>) {
    match d {
        None => w.put_bytes(b"null"),
        Some(DefaultExpr::Literal(s)) => {
            w.put_bytes(br#"{"literal":"#);
            write_json_str(w, s);
            w.put_byte(b'}');
        }
        Some(DefaultExpr::Expression(s)) => {
            w.put_bytes(br#"{"expression":"#);
            write_json_str(w, s);
            w.put_byte(b'}');
        }
    }
}

#[inline]
fn write_generation_kind(w: &mut impl ByteSink, g: Option<GenerationKind>) {
    w.put_bytes(match g {
        None => b"null",
        Some(GenerationKind::Identity) => br#""identity""#,
        Some(GenerationKind::GeneratedAlways) => br#""generated_always""#,
        Some(GenerationKind::Computed { stored: true }) => br#"{"computed":{"stored":true}}"#,
        Some(GenerationKind::Computed { stored: false }) => br#"{"computed":{"stored":false}}"#,
    });
}

fn write_source_descriptor(w: &mut impl ByteSink, s: &SourceDescriptor) {
    let SourceDescriptor {
        engine,
        catalog,
        connection_ref,
        snapshot_fingerprint,
        capabilities:
            SourceCapabilities {
                supports_schemas,
                supports_indexes,
                supports_custom_types,
                supports_materialized_views,
                supports_check_constraints,
                supports_referential_actions,
            },
    } = s;
    w.put_bytes(br#"{"engine":"#);
    write_json_str(w, engine);
    w.put_bytes(br#","catalog":"#);
    write_json_str(w, catalog);
    w.put_bytes(br#","connection_ref":"#);
    write_opt_str(w, connection_ref.as_ref());
    w.put_bytes(br#","snapshot_fingerprint":"#);
    write_bytes32_array(w, snapshot_fingerprint);
    w.put_bytes(br#","capabilities":{"supports_schemas":"#);
    write_bool(w, *supports_schemas);
    w.put_bytes(br#","supports_indexes":"#);
    write_bool(w, *supports_indexes);
    w.put_bytes(br#","supports_custom_types":"#);
    write_bool(w, *supports_custom_types);
    w.put_bytes(br#","supports_materialized_views":"#);
    write_bool(w, *supports_materialized_views);
    w.put_bytes(br#","supports_check_constraints":"#);
    write_bool(w, *supports_check_constraints);
    w.put_bytes(br#","supports_referential_actions":"#);
    write_bool(w, *supports_referential_actions);
    w.put_bytes(b"}}");
}

fn write_schema(w: &mut impl ByteSink, s: &Schema) {
    let Schema {
        id,
        source,
        name,
        comment,
        comparison,
    } = s;
    w.put_bytes(br#"{"id":"#);
    write_uuid_quoted(w, id.as_uuid());
    w.put_bytes(br#","source":"#);
    write_opt_uuid(w, *source);
    w.put_bytes(br#","name":"#);
    write_json_str(w, name);
    w.put_bytes(br#","comment":"#);
    write_opt_str(w, comment.as_ref());
    w.put_bytes(br#","comparison":"#);
    write_name_comparison(w, *comparison);
    w.put_byte(b'}');
}

fn write_column(w: &mut impl ByteSink, c: &Column) {
    let Column {
        id,
        name,
        ordinal,
        normalized_type,
        raw_type,
        length,
        precision,
        scale,
        nullable,
        default,
        generation,
        collation,
        comment,
    } = c;
    w.put_bytes(br#"{"id":"#);
    write_uuid_quoted(w, id.as_uuid());
    w.put_bytes(br#","name":"#);
    write_json_str(w, name);
    w.put_bytes(br#","ordinal":"#);
    write_u32(w, *ordinal);
    w.put_bytes(br#","normalized_type":"#);
    write_json_str(w, normalized_type);
    w.put_bytes(br#","raw_type":"#);
    write_json_str(w, raw_type);
    w.put_bytes(br#","length":"#);
    write_opt_u32(w, *length);
    w.put_bytes(br#","precision":"#);
    write_opt_u32(w, *precision);
    w.put_bytes(br#","scale":"#);
    write_opt_i32(w, *scale);
    w.put_bytes(br#","nullable":"#);
    write_bool(w, *nullable);
    w.put_bytes(br#","default":"#);
    write_default_expr(w, default.as_ref());
    w.put_bytes(br#","generation":"#);
    write_generation_kind(w, *generation);
    w.put_bytes(br#","collation":"#);
    write_opt_str(w, collation.as_ref());
    w.put_bytes(br#","comment":"#);
    write_opt_str(w, comment.as_ref());
    w.put_byte(b'}');
}

fn write_constraint(w: &mut impl ByteSink, c: &Constraint) {
    let Constraint {
        id,
        kind,
        columns,
        name,
        expression,
        enforcement: EnforcementMeta {
            enforced,
            validated,
        },
    } = c;
    w.put_bytes(br#"{"id":"#);
    write_uuid_quoted(w, id.as_uuid());
    w.put_bytes(br#","kind":"#);
    match kind {
        ConstraintKind::PrimaryKey => w.put_bytes(br#""primary_key""#),
        ConstraintKind::Unique => w.put_bytes(br#""unique""#),
        ConstraintKind::Check => w.put_bytes(br#""check""#),
        ConstraintKind::ForeignKey {
            ref_entity,
            ref_columns,
            on_delete,
            on_update,
        } => {
            w.put_bytes(br#"{"foreign_key":{"ref_entity":"#);
            write_uuid_quoted(w, ref_entity.as_uuid());
            w.put_bytes(br#","ref_columns":"#);
            write_uuid_vec(w, ref_columns);
            w.put_bytes(br#","on_delete":"#);
            write_referential_action(w, *on_delete);
            w.put_bytes(br#","on_update":"#);
            write_referential_action(w, *on_update);
            w.put_bytes(b"}}");
        }
    }
    w.put_bytes(br#","columns":"#);
    write_uuid_vec(w, columns);
    w.put_bytes(br#","name":"#);
    write_opt_str(w, name.as_ref());
    w.put_bytes(br#","expression":"#);
    write_opt_str(w, expression.as_ref());
    w.put_bytes(br#","enforcement":{"enforced":"#);
    write_bool(w, *enforced);
    w.put_bytes(br#","validated":"#);
    write_bool(w, *validated);
    w.put_bytes(b"}}");
}

fn write_index(w: &mut impl ByteSink, idx: &Index) {
    let Index {
        id,
        name,
        method,
        keys,
        includes,
        predicate,
        unique,
        vendor_properties,
    } = idx;
    w.put_bytes(br#"{"id":"#);
    write_uuid_quoted(w, id.as_uuid());
    w.put_bytes(br#","name":"#);
    write_json_str(w, name);
    w.put_bytes(br#","method":"#);
    write_opt_str(w, method.as_ref());
    w.put_bytes(br#","keys":["#);
    for (i, k) in keys.iter().enumerate() {
        if i > 0 {
            w.put_byte(b',');
        }
        let IndexKey {
            column,
            direction,
            expression,
        } = k;
        w.put_bytes(br#"{"column":"#);
        write_opt_uuid(w, *column);
        w.put_bytes(br#","direction":"#);
        w.put_bytes(match direction {
            None => b"null",
            Some(SortDirection::Asc) => br#""asc""#,
            Some(SortDirection::Desc) => br#""desc""#,
        });
        w.put_bytes(br#","expression":"#);
        write_opt_str(w, expression.as_ref());
        w.put_byte(b'}');
    }
    w.put_bytes(br#"],"includes":"#);
    write_uuid_vec(w, includes);
    w.put_bytes(br#","predicate":"#);
    write_opt_str(w, predicate.as_ref());
    w.put_bytes(br#","unique":"#);
    write_bool(w, *unique);
    w.put_bytes(br#","vendor_properties":{"#);
    for (i, (k, v)) in vendor_properties.iter().enumerate() {
        if i > 0 {
            w.put_byte(b',');
        }
        write_json_str(w, k);
        w.put_byte(b':');
        write_json_str(w, v);
    }
    w.put_bytes(b"}}");
}

fn write_entity(w: &mut impl ByteSink, e: &Entity) {
    let Entity {
        id,
        schema,
        kind,
        name,
        columns,
        column_data,
        constraints,
        indexes,
        comment,
        definition,
        source_identity,
    } = e;
    w.put_bytes(br#"{"id":"#);
    write_uuid_quoted(w, id.as_uuid());
    w.put_bytes(br#","schema":"#);
    write_uuid_quoted(w, schema.as_uuid());
    w.put_bytes(br#","kind":"#);
    write_entity_kind(w, *kind);
    w.put_bytes(br#","name":"#);
    write_json_str(w, name);
    w.put_bytes(br#","columns":"#);
    write_uuid_vec(w, columns);
    w.put_bytes(br#","column_data":{"#);
    for (i, (cid, col)) in column_data.iter().enumerate() {
        if i > 0 {
            w.put_byte(b',');
        }
        write_uuid_quoted(w, cid.as_uuid());
        w.put_byte(b':');
        write_column(w, col);
    }
    w.put_bytes(br#"},"constraints":{"#);
    for (i, (cid, con)) in constraints.iter().enumerate() {
        if i > 0 {
            w.put_byte(b',');
        }
        write_uuid_quoted(w, cid.as_uuid());
        w.put_byte(b':');
        write_constraint(w, con);
    }
    w.put_bytes(br#"},"indexes":{"#);
    for (i, (iid, idx)) in indexes.iter().enumerate() {
        if i > 0 {
            w.put_byte(b',');
        }
        write_uuid_quoted(w, iid.as_uuid());
        w.put_byte(b':');
        write_index(w, idx);
    }
    w.put_bytes(br#"},"comment":"#);
    write_opt_str(w, comment.as_ref());
    w.put_bytes(br#","definition":"#);
    write_opt_str(w, definition.as_ref());
    w.put_bytes(br#","source_identity":"#);
    match source_identity {
        None => w.put_bytes(b"null"),
        Some(SourceIdentity {
            source,
            qualified_name,
            object_ref,
            fingerprint,
        }) => {
            w.put_bytes(br#"{"source":"#);
            write_uuid_quoted(w, source.as_uuid());
            w.put_bytes(br#","qualified_name":"#);
            write_json_str(w, qualified_name);
            w.put_bytes(br#","object_ref":"#);
            write_opt_str(w, object_ref.as_ref());
            w.put_bytes(br#","fingerprint":"#);
            write_bytes32_array(w, fingerprint);
            w.put_byte(b'}');
        }
    }
    w.put_byte(b'}');
}

fn write_relationship(w: &mut impl ByteSink, r: &Relationship) {
    let Relationship {
        id,
        source_entity,
        target_entity,
        column_pairs,
        kind,
        cardinality,
        on_delete,
        on_update,
        provenance,
        constraint_name,
    } = r;
    w.put_bytes(br#"{"id":"#);
    write_uuid_quoted(w, id.as_uuid());
    w.put_bytes(br#","source_entity":"#);
    write_uuid_quoted(w, source_entity.as_uuid());
    w.put_bytes(br#","target_entity":"#);
    write_uuid_quoted(w, target_entity.as_uuid());
    w.put_bytes(br#","column_pairs":["#);
    for (i, (src, tgt)) in column_pairs.iter().enumerate() {
        if i > 0 {
            w.put_byte(b',');
        }
        w.put_byte(b'[');
        write_uuid_quoted(w, src.as_uuid());
        w.put_byte(b',');
        write_uuid_quoted(w, tgt.as_uuid());
        w.put_byte(b']');
    }
    w.put_bytes(br#"],"kind":"#);
    w.put_bytes(match kind {
        RelationshipKind::ForeignKey => br#""foreign_key""#,
        RelationshipKind::Dependency => br#""dependency""#,
        RelationshipKind::Logical => br#""logical""#,
    });
    w.put_bytes(br#","cardinality":"#);
    w.put_bytes(match cardinality {
        Cardinality::OneToOne => br#""one_to_one""#,
        Cardinality::OneToMany => br#""one_to_many""#,
        Cardinality::ManyToOne => br#""many_to_one""#,
        Cardinality::ManyToMany => br#""many_to_many""#,
    });
    w.put_bytes(br#","on_delete":"#);
    write_referential_action(w, *on_delete);
    w.put_bytes(br#","on_update":"#);
    write_referential_action(w, *on_update);
    w.put_bytes(br#","provenance":"#);
    match provenance {
        Provenance::Imported { source, constraint } => {
            w.put_bytes(br#"{"imported":{"source":"#);
            write_uuid_quoted(w, source.as_uuid());
            w.put_bytes(br#","constraint":"#);
            write_opt_uuid(w, *constraint);
            w.put_bytes(b"}}");
        }
        Provenance::UserCreated => w.put_bytes(br#""user_created""#),
        Provenance::Inferred => w.put_bytes(br#""inferred""#),
    }
    w.put_bytes(br#","constraint_name":"#);
    write_opt_str(w, constraint_name.as_ref());
    w.put_byte(b'}');
}

fn write_custom_type(w: &mut impl ByteSink, t: &CustomType) {
    let CustomType {
        id,
        schema,
        name,
        kind,
        definition,
        dependencies,
    } = t;
    w.put_bytes(br#"{"id":"#);
    write_uuid_quoted(w, id.as_uuid());
    w.put_bytes(br#","schema":"#);
    write_opt_uuid(w, *schema);
    w.put_bytes(br#","name":"#);
    write_json_str(w, name);
    w.put_bytes(br#","kind":"#);
    w.put_bytes(match kind {
        CustomTypeKind::Enum => br#""enum""#,
        CustomTypeKind::Domain => br#""domain""#,
        CustomTypeKind::Composite => br#""composite""#,
        CustomTypeKind::Opaque => br#""opaque""#,
    });
    w.put_bytes(br#","definition":"#);
    write_opt_str(w, definition.as_ref());
    w.put_bytes(br#","dependencies":"#);
    write_uuid_vec(w, dependencies);
    w.put_byte(b'}');
}

fn write_area(w: &mut impl ByteSink, a: &Area) {
    let Area {
        id,
        parent,
        name,
        color,
        members,
        rect,
        collapsed,
    } = a;
    w.put_bytes(br#"{"id":"#);
    write_uuid_quoted(w, id.as_uuid());
    w.put_bytes(br#","parent":"#);
    write_opt_uuid(w, *parent);
    w.put_bytes(br#","name":"#);
    write_json_str(w, name);
    w.put_bytes(br#","color":"#);
    write_rgba(w, color);
    w.put_bytes(br#","members":"#);
    write_uuid_vec(w, members);
    w.put_bytes(br#","rect":"#);
    write_rect(w, rect);
    w.put_bytes(br#","collapsed":"#);
    write_bool(w, *collapsed);
    w.put_byte(b'}');
}

fn write_note(w: &mut impl ByteSink, n: &Note) {
    let Note {
        id,
        text,
        anchor,
        style: NoteStyle { color, font_size },
        rect,
    } = n;
    w.put_bytes(br#"{"id":"#);
    write_uuid_quoted(w, id.as_uuid());
    w.put_bytes(br#","text":"#);
    write_json_str(w, text);
    w.put_bytes(br#","anchor":"#);
    match anchor {
        None => w.put_bytes(b"null"),
        Some(NoteAnchor::Entity(eid)) => {
            w.put_bytes(br#"{"entity":"#);
            write_uuid_quoted(w, eid.as_uuid());
            w.put_byte(b'}');
        }
        Some(NoteAnchor::Column(eid, cid)) => {
            w.put_bytes(br#"{"column":["#);
            write_uuid_quoted(w, eid.as_uuid());
            w.put_byte(b',');
            write_uuid_quoted(w, cid.as_uuid());
            w.put_bytes(b"]}");
        }
    }
    w.put_bytes(br#","style":{"color":"#);
    write_rgba(w, color);
    w.put_bytes(br#","font_size":"#);
    write_px(w, *font_size);
    w.put_bytes(br#"},"rect":"#);
    write_rect(w, rect);
    w.put_byte(b'}');
}

fn write_layout(w: &mut impl ByteSink, l: &DiagramLayout) {
    let DiagramLayout {
        positions,
        sizes,
        display_modes,
        entity_colors,
        edge_waypoints,
        z_order,
    } = l;
    w.put_bytes(br#"{"positions":{"#);
    for (i, (id, pt)) in positions.iter().enumerate() {
        if i > 0 {
            w.put_byte(b',');
        }
        write_uuid_quoted(w, id.as_uuid());
        w.put_byte(b':');
        write_point(w, pt);
    }
    w.put_bytes(br#"},"sizes":{"#);
    for (i, (id, sz)) in sizes.iter().enumerate() {
        if i > 0 {
            w.put_byte(b',');
        }
        write_uuid_quoted(w, id.as_uuid());
        w.put_byte(b':');
        write_size(w, sz);
    }
    w.put_bytes(br#"},"display_modes":{"#);
    for (i, (id, mode)) in display_modes.iter().enumerate() {
        if i > 0 {
            w.put_byte(b',');
        }
        write_uuid_quoted(w, id.as_uuid());
        w.put_bytes(match mode {
            DisplayMode::Compact => br#":"compact""#,
            DisplayMode::Expanded => br#":"expanded""#,
        });
    }
    w.put_bytes(br#"},"entity_colors":{"#);
    for (i, (id, color)) in entity_colors.iter().enumerate() {
        if i > 0 {
            w.put_byte(b',');
        }
        write_uuid_quoted(w, id.as_uuid());
        w.put_byte(b':');
        write_rgba(w, color);
    }
    w.put_bytes(br#"},"edge_waypoints":{"#);
    for (i, (id, pts)) in edge_waypoints.iter().enumerate() {
        if i > 0 {
            w.put_byte(b',');
        }
        write_uuid_quoted(w, id.as_uuid());
        w.put_bytes(b":[");
        for (j, pt) in pts.iter().enumerate() {
            if j > 0 {
                w.put_byte(b',');
            }
            write_point(w, pt);
        }
        w.put_byte(b']');
    }
    w.put_bytes(br#"},"z_order":"#);
    write_uuid_vec(w, z_order);
    w.put_byte(b'}');
}

fn write_diagram(w: &mut impl ByteSink, d: &Diagram) {
    let Diagram {
        id,
        format_version,
        name,
        dialect,
        sources,
        schemas,
        entities,
        relationships,
        custom_types,
        areas,
        notes,
        layout,
        extensions,
    } = d;
    w.put_bytes(br#"{"id":"#);
    write_uuid_quoted(w, id.as_uuid());
    w.put_bytes(br#","format_version":"#);
    write_u32(w, *format_version);
    w.put_bytes(br#","name":"#);
    write_json_str(w, name);
    w.put_bytes(br#","dialect":"#);
    write_dialect(w, *dialect);
    w.put_bytes(br#","sources":{"#);
    for (i, (sid, src)) in sources.iter().enumerate() {
        if i > 0 {
            w.put_byte(b',');
        }
        write_uuid_quoted(w, sid.as_uuid());
        w.put_byte(b':');
        write_source_descriptor(w, src);
    }
    w.put_bytes(br#"},"schemas":{"#);
    for (i, (sid, schema)) in schemas.iter().enumerate() {
        if i > 0 {
            w.put_byte(b',');
        }
        write_uuid_quoted(w, sid.as_uuid());
        w.put_byte(b':');
        write_schema(w, schema);
    }
    w.put_bytes(br#"},"entities":{"#);
    for (i, (eid, entity)) in entities.iter().enumerate() {
        if i > 0 {
            w.put_byte(b',');
        }
        write_uuid_quoted(w, eid.as_uuid());
        w.put_byte(b':');
        write_entity(w, entity);
    }
    w.put_bytes(br#"},"relationships":{"#);
    for (i, (rid, rel)) in relationships.iter().enumerate() {
        if i > 0 {
            w.put_byte(b',');
        }
        write_uuid_quoted(w, rid.as_uuid());
        w.put_byte(b':');
        write_relationship(w, rel);
    }
    w.put_bytes(br#"},"custom_types":{"#);
    for (i, (tid, ct)) in custom_types.iter().enumerate() {
        if i > 0 {
            w.put_byte(b',');
        }
        write_uuid_quoted(w, tid.as_uuid());
        w.put_byte(b':');
        write_custom_type(w, ct);
    }
    w.put_bytes(br#"},"areas":{"#);
    for (i, (aid, area)) in areas.iter().enumerate() {
        if i > 0 {
            w.put_byte(b',');
        }
        write_uuid_quoted(w, aid.as_uuid());
        w.put_byte(b':');
        write_area(w, area);
    }
    w.put_bytes(br#"},"notes":{"#);
    for (i, (nid, note)) in notes.iter().enumerate() {
        if i > 0 {
            w.put_byte(b',');
        }
        write_uuid_quoted(w, nid.as_uuid());
        w.put_byte(b':');
        write_note(w, note);
    }
    w.put_bytes(br#"},"layout":"#);
    write_layout(w, layout);
    w.put_bytes(br#","extensions":"#);
    w.write_extensions(extensions);
    w.put_byte(b'}');
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ids::*;
    use std::collections::BTreeMap;

    #[test]
    fn empty_diagram_hashes_deterministically() {
        let a = Diagram::new(
            DiagramId::from(uuid::Uuid::from_u128(1)),
            "d",
            Dialect::Postgres,
        );
        let b = Diagram::new(
            DiagramId::from(uuid::Uuid::from_u128(1)),
            "d",
            Dialect::Postgres,
        );
        assert_eq!(canonical_hash(&a), canonical_hash(&b));
        assert_eq!(canonical_hash_hex(&a).len(), 64);
    }

    #[test]
    fn hash_changes_when_content_changes() {
        let mut a = Diagram::new(
            DiagramId::from(uuid::Uuid::from_u128(1)),
            "d",
            Dialect::Postgres,
        );
        let b = a.clone();
        a.name = "renamed".to_string();
        assert_ne!(canonical_hash(&a), canonical_hash(&b));
    }

    #[test]
    fn hash_is_invariant_to_extension_object_key_insertion_order() {
        let mut a = Diagram::new(
            DiagramId::from(uuid::Uuid::from_u128(1)),
            "d",
            Dialect::Postgres,
        );
        let mut b = a.clone();

        let mut forward = serde_json::Map::new();
        forward.insert("alpha".to_string(), serde_json::json!(1));
        forward.insert("beta".to_string(), serde_json::json!([{"a": 1, "b": 2}]));
        forward.insert("zeta".to_string(), serde_json::json!(3));

        let mut reverse_inner = serde_json::Map::new();
        reverse_inner.insert("b".to_string(), serde_json::json!(2));
        reverse_inner.insert("a".to_string(), serde_json::json!(1));
        let mut reverse = serde_json::Map::new();
        reverse.insert("zeta".to_string(), serde_json::json!(3));
        reverse.insert(
            "beta".to_string(),
            serde_json::Value::Array(vec![serde_json::Value::Object(reverse_inner)]),
        );
        reverse.insert("alpha".to_string(), serde_json::json!(1));

        a.extensions
            .insert("com.example", "cfg", serde_json::Value::Object(forward))
            .expect("insert forward");
        b.extensions
            .insert("com.example", "cfg", serde_json::Value::Object(reverse))
            .expect("insert reverse");

        assert_eq!(to_json(&a), to_json(&b));
        assert_eq!(canonical_hash(&a), canonical_hash(&b));
    }

    #[test]
    fn direct_canonical_writer_is_byte_identical_to_serde_json_across_all_features() {
        for dialect in Dialect::ALL {
            let mut d = Diagram::new(
                DiagramId::from(uuid::Uuid::from_u128(0xdead_beef)),
                "quoted \" \\ \n \r \t \x08 \x0c \x01 café 日本語",
                dialect,
            );
            let src_id = SourceId::from(uuid::Uuid::from_u128(2));
            let schema_id = SchemaId::from(uuid::Uuid::from_u128(3));
            let e1 = EntityId::from(uuid::Uuid::from_u128(10));
            let e2 = EntityId::from(uuid::Uuid::from_u128(11));
            let c1 = ColumnId::from(uuid::Uuid::from_u128(20));
            let c2 = ColumnId::from(uuid::Uuid::from_u128(21));
            let con1 = ConstraintId::from(uuid::Uuid::from_u128(30));
            let con2 = ConstraintId::from(uuid::Uuid::from_u128(31));
            let idx1 = IndexId::from(uuid::Uuid::from_u128(40));
            let rel1 = RelationshipId::from(uuid::Uuid::from_u128(50));
            let rel2 = RelationshipId::from(uuid::Uuid::from_u128(51));
            let t1 = TypeId::from(uuid::Uuid::from_u128(60));
            let a1 = AreaId::from(uuid::Uuid::from_u128(70));
            let n1 = NoteId::from(uuid::Uuid::from_u128(80));
            let n2 = NoteId::from(uuid::Uuid::from_u128(81));

            d.sources.insert(
                src_id,
                SourceDescriptor {
                    engine: "pg".into(),
                    catalog: "db".into(),
                    connection_ref: Some("ref".into()),
                    snapshot_fingerprint: [0x5a; 32],
                    capabilities: SourceCapabilities::default(),
                },
            );
            d.schemas.insert(
                schema_id,
                Schema {
                    id: schema_id,
                    source: Some(src_id),
                    name: "public".into(),
                    comment: Some("line1\nline2".into()),
                    comparison: NameComparison::CaseInsensitiveAccentInsensitive,
                },
            );
            let mut col_data = BTreeMap::new();
            col_data.insert(
                c1,
                Column {
                    id: c1,
                    name: "id".into(),
                    ordinal: 0,
                    normalized_type: "bigint".into(),
                    raw_type: "int8".into(),
                    length: None,
                    precision: Some(64),
                    scale: Some(-3),
                    nullable: false,
                    default: Some(DefaultExpr::Expression("gen()".into())),
                    generation: Some(GenerationKind::Computed { stored: true }),
                    collation: Some("C".into()),
                    comment: Some("pk".into()),
                },
            );
            col_data.insert(
                c2,
                Column {
                    id: c2,
                    name: "tag".into(),
                    ordinal: 1,
                    normalized_type: "varchar".into(),
                    raw_type: "varchar(10)".into(),
                    length: Some(10),
                    precision: None,
                    scale: None,
                    nullable: true,
                    default: Some(DefaultExpr::Literal("'a'".into())),
                    generation: Some(GenerationKind::Computed { stored: false }),
                    collation: None,
                    comment: None,
                },
            );
            let mut constraints = BTreeMap::new();
            constraints.insert(
                con1,
                Constraint {
                    id: con1,
                    kind: ConstraintKind::PrimaryKey,
                    columns: vec![c1],
                    name: Some("pk".into()),
                    expression: None,
                    enforcement: EnforcementMeta::default(),
                },
            );
            constraints.insert(
                con2,
                Constraint {
                    id: con2,
                    kind: ConstraintKind::ForeignKey {
                        ref_entity: e2,
                        ref_columns: vec![c1],
                        on_delete: Some(ReferentialAction::Cascade),
                        on_update: Some(ReferentialAction::SetDefault),
                    },
                    columns: vec![c2],
                    name: None,
                    expression: Some("x > 0".into()),
                    enforcement: EnforcementMeta {
                        enforced: false,
                        validated: false,
                    },
                },
            );
            let mut indexes = BTreeMap::new();
            indexes.insert(
                idx1,
                Index {
                    id: idx1,
                    name: "idx".into(),
                    method: Some("btree".into()),
                    keys: vec![
                        IndexKey {
                            column: Some(c1),
                            direction: Some(SortDirection::Desc),
                            expression: None,
                        },
                        IndexKey {
                            column: None,
                            direction: None,
                            expression: Some("lower(tag)".into()),
                        },
                    ],
                    includes: vec![c2],
                    predicate: Some("tag IS NOT NULL".into()),
                    unique: true,
                    vendor_properties: [("fillfactor".into(), "70".into())].into_iter().collect(),
                },
            );
            d.entities.insert(
                e1,
                Entity {
                    id: e1,
                    schema: schema_id,
                    kind: EntityKind::MaterializedView,
                    name: "users".into(),
                    columns: vec![c1, c2],
                    column_data: col_data,
                    constraints,
                    indexes,
                    comment: Some("c".into()),
                    definition: Some("SELECT 1".into()),
                    source_identity: Some(SourceIdentity {
                        source: src_id,
                        qualified_name: "public.users".into(),
                        object_ref: Some("42".into()),
                        fingerprint: [9; 32],
                    }),
                },
            );
            d.relationships.insert(
                rel1,
                Relationship {
                    id: rel1,
                    source_entity: e1,
                    target_entity: e2,
                    column_pairs: vec![(c1, c2)],
                    kind: RelationshipKind::ForeignKey,
                    cardinality: Cardinality::ManyToOne,
                    on_delete: Some(ReferentialAction::Restrict),
                    on_update: Some(ReferentialAction::NoAction),
                    provenance: Provenance::Imported {
                        source: src_id,
                        constraint: Some(con2),
                    },
                    constraint_name: Some("fk".into()),
                },
            );
            d.relationships.insert(
                rel2,
                Relationship {
                    id: rel2,
                    source_entity: e2,
                    target_entity: e1,
                    column_pairs: vec![],
                    kind: RelationshipKind::Logical,
                    cardinality: Cardinality::ManyToMany,
                    on_delete: None,
                    on_update: None,
                    provenance: Provenance::Inferred,
                    constraint_name: None,
                },
            );
            d.custom_types.insert(
                t1,
                CustomType {
                    id: t1,
                    schema: Some(schema_id),
                    name: "mood".into(),
                    kind: CustomTypeKind::Enum,
                    definition: Some("'ok'".into()),
                    dependencies: vec![],
                },
            );
            d.areas.insert(
                a1,
                Area {
                    id: a1,
                    parent: None,
                    name: "core".into(),
                    color: Rgba8::new(1, 20, 200, 255),
                    members: vec![e1],
                    rect: Rect::new(
                        Point::new(LogicalPx(-15), LogicalPx(33)),
                        Size::new(LogicalPx(1600), LogicalPx(800)),
                    ),
                    collapsed: true,
                },
            );
            d.notes.insert(
                n1,
                Note {
                    id: n1,
                    text: "hi".into(),
                    anchor: Some(NoteAnchor::Entity(e1)),
                    style: NoteStyle::default(),
                    rect: Rect::new(Point::ORIGIN, Size::new(LogicalPx(16), LogicalPx(16))),
                },
            );
            d.notes.insert(
                n2,
                Note {
                    id: n2,
                    text: "col".into(),
                    anchor: Some(NoteAnchor::Column(e1, c1)),
                    style: NoteStyle::default(),
                    rect: Rect::new(Point::ORIGIN, Size::new(LogicalPx(16), LogicalPx(16))),
                },
            );
            d.layout
                .positions
                .insert(e1, Point::new(LogicalPx(-215), LogicalPx(216)));
            d.layout
                .sizes
                .insert(e1, Size::new(LogicalPx(320), LogicalPx(480)));
            d.layout.display_modes.insert(e1, DisplayMode::Compact);
            d.layout.display_modes.insert(e2, DisplayMode::Expanded);
            d.layout.entity_colors.insert(e1, Rgba8::new(0, 9, 99, 255));
            d.layout
                .edge_waypoints
                .insert(rel1, vec![Point::new(LogicalPx(1), LogicalPx(-1))]);
            d.layout.z_order = vec![e1, e2];
            d.extensions
                .insert("com.example", "pad", serde_json::json!("x".repeat(10_000)))
                .expect("insert");

            let serde_str = to_json(&d);
            let mut direct_buf = Vec::new();
            write_diagram(&mut direct_buf, &d);
            assert_eq!(
                std::str::from_utf8(&direct_buf).unwrap(),
                serde_str,
                "direct canonical writer must be byte-identical to serde_json for {dialect:?}"
            );

            let expected_hash: [u8; 32] = Sha256::digest(serde_str.as_bytes()).into();
            assert_eq!(canonical_hash(&d), expected_hash);
            let expected_hex: String = expected_hash.iter().map(|b| format!("{b:02x}")).collect();
            assert_eq!(canonical_hash_hex(&d), expected_hex);
        }
    }
}
