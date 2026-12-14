//! Direct streaming protobuf codec for [`model::Diagram`].
//!
//! Encodes `&model::Diagram` straight to protobuf wire bytes and decodes wire
//! bytes straight into `model::Diagram` using `prost::encoding` — bypassing the
//! intermediate `wire::Document` AST and avoiding per-UUID `Vec<u8>` heap
//! allocations.
//!
//! Encoding output is guaranteed **byte-for-byte identical** to
//! `wire::Document::try_from(diagram)?.encode_to_vec()`. Decoding enforces the
//! exact same validation and error contracts as `wire::Document::decode` +
//! `model::Diagram::try_from`.

use std::collections::{BTreeMap, HashSet};

use prost::encoding::{
    DecodeContext, WireType, check_wire_type, decode_key, decode_varint, encode_key, encode_varint,
    encoded_len_varint, key_len, skip_field,
};
use sqlly_diagram_model as model;
use sqlly_diagram_model::document::{Area, Column};

use crate::convert::ids::{decode_coord, decode_id, decode_rgba, encode_rgba, enum_from_raw};
use crate::convert::model::{
    cardinality_from_wire, cardinality_to_wire, constraint_kind_to_wire, coord_to_wire,
    custom_type_kind_from_wire, custom_type_kind_to_wire, dialect_from_wire, dialect_to_wire,
    display_mode_from_wire, display_mode_to_wire, entity_kind_from_wire, entity_kind_to_wire,
    generation_from_wire, generation_to_wire, name_comparison_from_wire, name_comparison_to_wire,
    referential_action_from_wire, referential_action_to_wire, relationship_kind_from_wire,
    relationship_kind_to_wire, required_message, sort_direction_from_wire, sort_direction_to_wire,
};
use crate::error::{ProtocolError, Result};
use crate::wire;

// ---------------------------------------------------------------------------
// Public entry points
// ---------------------------------------------------------------------------

/// Directly encode a canonical [`model::Diagram`] to `sqlly.diagram.v1.Document`
/// protobuf wire bytes without allocating an intermediate `wire::Document`.
///
/// The emitted bytes are byte-for-byte identical to
/// `wire::Document::try_from(diagram)?.encode_to_vec()`.
pub fn encode_document_bytes(diagram: &model::Diagram) -> Result<Vec<u8>> {
    // Pre-encode extensions into a small buffer once (zero alloc when empty).
    let ext_bytes = encode_extension_bag_inner(&diagram.extensions)?;
    let total_len = document_encoded_len(diagram, ext_bytes.len())?;
    let mut buf = Vec::with_capacity(total_len);
    write_document(diagram, &ext_bytes, &mut buf)?;
    debug_assert_eq!(buf.len(), total_len);
    Ok(buf)
}

/// Directly decode `sqlly.diagram.v1.Document` protobuf wire bytes into a
/// canonical [`model::Diagram`] without allocating an intermediate
/// `wire::Document`.
pub fn decode_document_bytes(mut bytes: &[u8]) -> Result<model::Diagram> {
    let ctx = 100u8;
    let mut id_bytes: &[u8] = &[];
    let mut format_version: u32 = 0;
    let mut name = String::new();
    let mut dialect_raw: i32 = 0;
    let mut sources: BTreeMap<model::SourceId, model::SourceDescriptor> = BTreeMap::new();
    let mut schemas: BTreeMap<model::SchemaId, model::Schema> = BTreeMap::new();
    let mut entities: BTreeMap<model::EntityId, model::Entity> = BTreeMap::new();
    let mut relationships: BTreeMap<model::RelationshipId, model::Relationship> = BTreeMap::new();
    let mut custom_types: BTreeMap<model::TypeId, model::CustomType> = BTreeMap::new();
    let mut areas: BTreeMap<model::AreaId, Area> = BTreeMap::new();
    let mut notes: BTreeMap<model::NoteId, model::Note> = BTreeMap::new();
    let mut layout: Option<model::DiagramLayout> = None;
    let mut extensions_raw: Option<RawExtensionBag<'_>> = None;

    while !bytes.is_empty() {
        let (tag, wire_type) = decode_tag(&mut bytes)?;
        match tag {
            1 => id_bytes = take_bytes(wire_type, &mut bytes)?,
            2 => format_version = take_uint32(wire_type, &mut bytes)?,
            3 => name = take_string(wire_type, &mut bytes)?,
            4 => dialect_raw = take_int32(wire_type, &mut bytes)?,
            5 => {
                let sub = take_bytes(wire_type, &mut bytes)?;
                let (entry_id, descriptor) = decode_source_entry(sub, enter(&ctx)?)?;
                if sources.insert(entry_id, descriptor).is_some() {
                    return Err(ProtocolError::DuplicateKey { field: "sources" });
                }
            }
            6 => {
                let sub = take_bytes(wire_type, &mut bytes)?;
                let schema = decode_schema_entry(sub, enter(&ctx)?)?;
                if schemas.insert(schema.id, schema).is_some() {
                    return Err(ProtocolError::DuplicateKey { field: "schemas" });
                }
            }
            7 => {
                let sub = take_bytes(wire_type, &mut bytes)?;
                let entity = decode_entity_entry(sub, enter(&ctx)?)?;
                if entities.insert(entity.id, entity).is_some() {
                    return Err(ProtocolError::DuplicateKey { field: "entities" });
                }
            }
            8 => {
                let sub = take_bytes(wire_type, &mut bytes)?;
                let rel = decode_relationship_entry(sub, enter(&ctx)?)?;
                if relationships.insert(rel.id, rel).is_some() {
                    return Err(ProtocolError::DuplicateKey {
                        field: "relationships",
                    });
                }
            }
            9 => {
                let sub = take_bytes(wire_type, &mut bytes)?;
                let custom_type = decode_type_entry(sub, enter(&ctx)?)?;
                if custom_types.insert(custom_type.id, custom_type).is_some() {
                    return Err(ProtocolError::DuplicateKey {
                        field: "custom_types",
                    });
                }
            }
            10 => {
                let sub = take_bytes(wire_type, &mut bytes)?;
                let area = decode_area_entry(sub, enter(&ctx)?)?;
                if areas.insert(area.id, area).is_some() {
                    return Err(ProtocolError::DuplicateKey { field: "areas" });
                }
            }
            11 => {
                let sub = take_bytes(wire_type, &mut bytes)?;
                let note = decode_note_entry(sub, enter(&ctx)?)?;
                if notes.insert(note.id, note).is_some() {
                    return Err(ProtocolError::DuplicateKey { field: "notes" });
                }
            }
            12 => {
                let sub = take_bytes(wire_type, &mut bytes)?;
                let target = layout.get_or_insert_with(model::DiagramLayout::default);
                merge_layout(target, sub, enter(&ctx)?)?;
            }
            13 => {
                let sub = take_bytes(wire_type, &mut bytes)?;
                let target = extensions_raw.get_or_insert_with(RawExtensionBag::default);
                merge_raw_extension_bag(target, sub, enter(&ctx)?)?;
            }
            _ => skip_unknown(wire_type, tag, &mut bytes, &ctx)?,
        }
    }

    let id = decode_id(id_bytes, "id")?;
    let dialect = dialect_from_wire(dialect_raw, "dialect")?;
    let layout = required_message(layout, "layout")?;
    let extensions = match extensions_raw {
        Some(raw) => raw.into_bag()?,
        None => model::ExtensionBag::new(),
    };

    Ok(model::Diagram {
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
    })
}

// ---------------------------------------------------------------------------
// Low-level encode primitives
// ---------------------------------------------------------------------------

#[inline]
fn uuid_len(tag: u32) -> usize {
    key_len(tag) + 17 // 1 byte varint(16) + 16 payload bytes
}

#[inline]
fn write_uuid<T: Into<uuid::Uuid> + Copy>(tag: u32, id: T, buf: &mut Vec<u8>) {
    encode_key(tag, WireType::LengthDelimited, buf);
    buf.push(16);
    let u: uuid::Uuid = id.into();
    buf.extend_from_slice(u.as_bytes());
}

#[inline]
fn hash32_len(tag: u32) -> usize {
    key_len(tag) + 33 // 1 byte varint(32) + 32 payload bytes
}

#[inline]
fn write_hash32(tag: u32, hash: &[u8; 32], buf: &mut Vec<u8>) {
    encode_key(tag, WireType::LengthDelimited, buf);
    buf.push(32);
    buf.extend_from_slice(hash);
}

#[inline]
fn str_len(tag: u32, s: &str) -> usize {
    if s.is_empty() {
        0
    } else {
        key_len(tag) + encoded_len_varint(s.len() as u64) + s.len()
    }
}

#[inline]
fn write_str(tag: u32, s: &str, buf: &mut Vec<u8>) {
    if !s.is_empty() {
        encode_key(tag, WireType::LengthDelimited, buf);
        encode_varint(s.len() as u64, buf);
        buf.extend_from_slice(s.as_bytes());
    }
}

#[inline]
fn opt_str_len(tag: u32, s: Option<&str>) -> usize {
    match s {
        Some(s) => key_len(tag) + encoded_len_varint(s.len() as u64) + s.len(),
        None => 0,
    }
}

#[inline]
fn write_opt_str(tag: u32, s: Option<&str>, buf: &mut Vec<u8>) {
    if let Some(s) = s {
        encode_key(tag, WireType::LengthDelimited, buf);
        encode_varint(s.len() as u64, buf);
        buf.extend_from_slice(s.as_bytes());
    }
}

#[inline]
fn bytes_len(tag: u32, data: &[u8]) -> usize {
    if data.is_empty() {
        0
    } else {
        key_len(tag) + encoded_len_varint(data.len() as u64) + data.len()
    }
}

#[inline]
fn write_bytes(tag: u32, data: &[u8], buf: &mut Vec<u8>) {
    if !data.is_empty() {
        encode_key(tag, WireType::LengthDelimited, buf);
        encode_varint(data.len() as u64, buf);
        buf.extend_from_slice(data);
    }
}

#[inline]
fn uint32_len(tag: u32, v: u32) -> usize {
    if v == 0 {
        0
    } else {
        key_len(tag) + encoded_len_varint(u64::from(v))
    }
}

#[inline]
fn write_uint32(tag: u32, v: u32, buf: &mut Vec<u8>) {
    if v != 0 {
        encode_key(tag, WireType::Varint, buf);
        encode_varint(u64::from(v), buf);
    }
}

#[inline]
fn opt_uint32_len(tag: u32, v: Option<u32>) -> usize {
    match v {
        Some(v) => key_len(tag) + encoded_len_varint(u64::from(v)),
        None => 0,
    }
}

#[inline]
fn write_opt_uint32(tag: u32, v: Option<u32>, buf: &mut Vec<u8>) {
    if let Some(v) = v {
        encode_key(tag, WireType::Varint, buf);
        encode_varint(u64::from(v), buf);
    }
}

#[inline]
fn int32_len(tag: u32, v: i32) -> usize {
    if v == 0 {
        0
    } else {
        key_len(tag) + encoded_len_varint(v as i64 as u64)
    }
}

#[inline]
fn write_int32(tag: u32, v: i32, buf: &mut Vec<u8>) {
    if v != 0 {
        encode_key(tag, WireType::Varint, buf);
        encode_varint(v as i64 as u64, buf);
    }
}

#[inline]
fn opt_int32_len(tag: u32, v: Option<i32>) -> usize {
    match v {
        Some(v) => key_len(tag) + encoded_len_varint(v as i64 as u64),
        None => 0,
    }
}

#[inline]
fn write_opt_int32(tag: u32, v: Option<i32>, buf: &mut Vec<u8>) {
    if let Some(v) = v {
        encode_key(tag, WireType::Varint, buf);
        encode_varint(v as i64 as u64, buf);
    }
}

#[inline]
fn zigzag_i64(v: i64) -> u64 {
    ((v << 1) ^ (v >> 63)) as u64
}

#[inline]
fn sint64_len(tag: u32, v: i64) -> usize {
    if v == 0 {
        0
    } else {
        key_len(tag) + encoded_len_varint(zigzag_i64(v))
    }
}

#[inline]
fn write_sint64(tag: u32, v: i64, buf: &mut Vec<u8>) {
    if v != 0 {
        encode_key(tag, WireType::Varint, buf);
        encode_varint(zigzag_i64(v), buf);
    }
}

#[inline]
fn bool_len(tag: u32, v: bool) -> usize {
    if v { key_len(tag) + 1 } else { 0 }
}

#[inline]
fn write_bool(tag: u32, v: bool, buf: &mut Vec<u8>) {
    if v {
        encode_key(tag, WireType::Varint, buf);
        buf.push(1);
    }
}

#[inline]
fn fixed32_len(tag: u32, v: u32) -> usize {
    if v == 0 { 0 } else { key_len(tag) + 4 }
}

#[inline]
fn write_fixed32(tag: u32, v: u32, buf: &mut Vec<u8>) {
    if v != 0 {
        encode_key(tag, WireType::ThirtyTwoBit, buf);
        buf.extend_from_slice(&v.to_le_bytes());
    }
}

#[inline]
fn msg_field_len(tag: u32, inner_len: usize) -> usize {
    key_len(tag) + encoded_len_varint(inner_len as u64) + inner_len
}

#[inline]
fn write_msg_header(tag: u32, inner_len: usize, buf: &mut Vec<u8>) {
    encode_key(tag, WireType::LengthDelimited, buf);
    encode_varint(inner_len as u64, buf);
}

#[inline]
fn entry_wrapper_len(outer_tag: u32, value_len: usize) -> usize {
    let entry_len = uuid_len(1) + msg_field_len(2, value_len);
    msg_field_len(outer_tag, entry_len)
}

#[inline]
fn write_entry_header<T: Into<uuid::Uuid> + Copy>(
    outer_tag: u32,
    id: T,
    value_len: usize,
    buf: &mut Vec<u8>,
) {
    let entry_len = uuid_len(1) + msg_field_len(2, value_len);
    write_msg_header(outer_tag, entry_len, buf);
    write_uuid(1, id, buf);
    write_msg_header(2, value_len, buf);
}

// ---------------------------------------------------------------------------
// Per-message length calculation and encoding
// ---------------------------------------------------------------------------

fn point_len(p: &model::Point) -> Result<usize> {
    let x = coord_to_wire(p.x.0, "x")?;
    let y = coord_to_wire(p.y.0, "y")?;
    Ok(sint64_len(1, x) + sint64_len(2, y))
}

fn write_point(p: &model::Point, buf: &mut Vec<u8>) {
    write_sint64(1, p.x.0, buf);
    write_sint64(2, p.y.0, buf);
}

fn size_len(s: &model::Size) -> Result<usize> {
    let w = coord_to_wire(s.w.0, "w")?;
    let h = coord_to_wire(s.h.0, "h")?;
    Ok(sint64_len(1, w) + sint64_len(2, h))
}

fn write_size(s: &model::Size, buf: &mut Vec<u8>) {
    write_sint64(1, s.w.0, buf);
    write_sint64(2, s.h.0, buf);
}

fn rect_len(r: &model::Rect) -> Result<usize> {
    Ok(msg_field_len(1, point_len(&r.origin)?) + msg_field_len(2, size_len(&r.size)?))
}

fn write_rect(r: &model::Rect, buf: &mut Vec<u8>) -> Result<()> {
    write_msg_header(1, point_len(&r.origin)?, buf);
    write_point(&r.origin, buf);
    write_msg_header(2, size_len(&r.size)?, buf);
    write_size(&r.size, buf);
    Ok(())
}

fn capabilities_len(c: &model::SourceCapabilities) -> usize {
    bool_len(1, c.supports_schemas)
        + bool_len(2, c.supports_indexes)
        + bool_len(3, c.supports_custom_types)
        + bool_len(4, c.supports_materialized_views)
        + bool_len(5, c.supports_check_constraints)
        + bool_len(6, c.supports_referential_actions)
}

fn write_capabilities(c: &model::SourceCapabilities, buf: &mut Vec<u8>) {
    write_bool(1, c.supports_schemas, buf);
    write_bool(2, c.supports_indexes, buf);
    write_bool(3, c.supports_custom_types, buf);
    write_bool(4, c.supports_materialized_views, buf);
    write_bool(5, c.supports_check_constraints, buf);
    write_bool(6, c.supports_referential_actions, buf);
}

fn source_identity_len(si: &model::SourceIdentity) -> usize {
    uuid_len(1)
        + str_len(2, &si.qualified_name)
        + opt_str_len(3, si.object_ref.as_deref())
        + hash32_len(4)
}

fn write_source_identity(si: &model::SourceIdentity, buf: &mut Vec<u8>) {
    write_uuid(1, si.source, buf);
    write_str(2, &si.qualified_name, buf);
    write_opt_str(3, si.object_ref.as_deref(), buf);
    write_hash32(4, &si.fingerprint, buf);
}

fn enforcement_len(e: &model::EnforcementMeta) -> usize {
    bool_len(1, e.enforced) + bool_len(2, e.validated)
}

fn write_enforcement(e: &model::EnforcementMeta, buf: &mut Vec<u8>) {
    write_bool(1, e.enforced, buf);
    write_bool(2, e.validated, buf);
}

fn default_expr_len(d: &model::DefaultExpr) -> usize {
    match d {
        // Proto3 oneof strings always emit even if empty.
        model::DefaultExpr::Literal(s) => key_len(1) + encoded_len_varint(s.len() as u64) + s.len(),
        model::DefaultExpr::Expression(s) => {
            key_len(2) + encoded_len_varint(s.len() as u64) + s.len()
        }
    }
}

fn write_default_expr(d: &model::DefaultExpr, buf: &mut Vec<u8>) {
    match d {
        model::DefaultExpr::Literal(s) => write_opt_str(1, Some(s.as_str()), buf),
        model::DefaultExpr::Expression(s) => write_opt_str(2, Some(s.as_str()), buf),
    }
}

fn provenance_len(p: &model::Provenance) -> usize {
    match p {
        model::Provenance::Imported { constraint, .. } => {
            let inner = uuid_len(1) + if constraint.is_some() { uuid_len(2) } else { 0 };
            msg_field_len(1, inner)
        }
        model::Provenance::UserCreated => msg_field_len(2, 0),
        model::Provenance::Inferred => msg_field_len(3, 0),
    }
}

fn write_provenance(p: &model::Provenance, buf: &mut Vec<u8>) {
    match p {
        model::Provenance::Imported { source, constraint } => {
            let inner = uuid_len(1) + if constraint.is_some() { uuid_len(2) } else { 0 };
            write_msg_header(1, inner, buf);
            write_uuid(1, *source, buf);
            if let Some(c) = constraint {
                write_uuid(2, *c, buf);
            }
        }
        model::Provenance::UserCreated => write_msg_header(2, 0, buf),
        model::Provenance::Inferred => write_msg_header(3, 0, buf),
    }
}

fn note_anchor_len(a: &model::NoteAnchor) -> usize {
    match a {
        model::NoteAnchor::Entity(_) => msg_field_len(1, uuid_len(1)),
        model::NoteAnchor::Column(_, _) => msg_field_len(2, uuid_len(1) + uuid_len(2)),
    }
}

fn write_note_anchor(a: &model::NoteAnchor, buf: &mut Vec<u8>) {
    match a {
        model::NoteAnchor::Entity(entity_id) => {
            write_msg_header(1, uuid_len(1), buf);
            write_uuid(1, *entity_id, buf);
        }
        model::NoteAnchor::Column(entity_id, column_id) => {
            write_msg_header(2, uuid_len(1) + uuid_len(2), buf);
            write_uuid(1, *entity_id, buf);
            write_uuid(2, *column_id, buf);
        }
    }
}

fn note_style_len(s: &model::NoteStyle) -> Result<usize> {
    let font_size = coord_to_wire(s.font_size.0, "font_size")?;
    Ok(fixed32_len(1, encode_rgba(&s.color)) + sint64_len(2, font_size))
}

fn write_note_style(s: &model::NoteStyle, buf: &mut Vec<u8>) {
    write_fixed32(1, encode_rgba(&s.color), buf);
    write_sint64(2, s.font_size.0, buf);
}

fn source_descriptor_len(s: &model::SourceDescriptor) -> usize {
    str_len(1, &s.engine)
        + str_len(2, &s.catalog)
        + opt_str_len(3, s.connection_ref.as_deref())
        + hash32_len(4)
        + msg_field_len(5, capabilities_len(&s.capabilities))
}

fn write_source_descriptor(s: &model::SourceDescriptor, buf: &mut Vec<u8>) {
    write_str(1, &s.engine, buf);
    write_str(2, &s.catalog, buf);
    write_opt_str(3, s.connection_ref.as_deref(), buf);
    write_hash32(4, &s.snapshot_fingerprint, buf);
    write_msg_header(5, capabilities_len(&s.capabilities), buf);
    write_capabilities(&s.capabilities, buf);
}

fn schema_len(s: &model::Schema) -> usize {
    uuid_len(1)
        + if s.source.is_some() { uuid_len(2) } else { 0 }
        + str_len(3, &s.name)
        + opt_str_len(4, s.comment.as_deref())
        + int32_len(5, name_comparison_to_wire(s.comparison))
}

fn write_schema(s: &model::Schema, buf: &mut Vec<u8>) {
    write_uuid(1, s.id, buf);
    if let Some(src) = s.source {
        write_uuid(2, src, buf);
    }
    write_str(3, &s.name, buf);
    write_opt_str(4, s.comment.as_deref(), buf);
    write_int32(5, name_comparison_to_wire(s.comparison), buf);
}

fn column_len(c: &Column) -> usize {
    uuid_len(1)
        + str_len(2, &c.name)
        + uint32_len(3, c.ordinal)
        + str_len(4, &c.normalized_type)
        + str_len(5, &c.raw_type)
        + opt_uint32_len(6, c.length)
        + opt_uint32_len(7, c.precision)
        + opt_int32_len(8, c.scale)
        + bool_len(9, c.nullable)
        + c.default
            .as_ref()
            .map_or(0, |d| msg_field_len(10, default_expr_len(d)))
        + int32_len(11, generation_to_wire(c.generation))
        + opt_str_len(12, c.collation.as_deref())
        + opt_str_len(13, c.comment.as_deref())
}

fn write_column(c: &Column, buf: &mut Vec<u8>) {
    write_uuid(1, c.id, buf);
    write_str(2, &c.name, buf);
    write_uint32(3, c.ordinal, buf);
    write_str(4, &c.normalized_type, buf);
    write_str(5, &c.raw_type, buf);
    write_opt_uint32(6, c.length, buf);
    write_opt_uint32(7, c.precision, buf);
    write_opt_int32(8, c.scale, buf);
    write_bool(9, c.nullable, buf);
    if let Some(d) = &c.default {
        write_msg_header(10, default_expr_len(d), buf);
        write_default_expr(d, buf);
    }
    write_int32(11, generation_to_wire(c.generation), buf);
    write_opt_str(12, c.collation.as_deref(), buf);
    write_opt_str(13, c.comment.as_deref(), buf);
}

fn constraint_len(c: &model::Constraint) -> usize {
    let (fk_ref_entity, fk_ref_cols, fk_del, fk_upd) = match &c.kind {
        model::ConstraintKind::ForeignKey {
            ref_columns,
            on_delete,
            on_update,
            ..
        } => (
            uuid_len(7),
            ref_columns.len() * uuid_len(8),
            opt_int32_len(9, referential_action_to_wire(*on_delete)),
            opt_int32_len(10, referential_action_to_wire(*on_update)),
        ),
        _ => (0, 0, 0, 0),
    };
    uuid_len(1)
        + int32_len(2, constraint_kind_to_wire(&c.kind) as i32)
        + c.columns.len() * uuid_len(3)
        + opt_str_len(4, c.name.as_deref())
        + opt_str_len(5, c.expression.as_deref())
        + msg_field_len(6, enforcement_len(&c.enforcement))
        + fk_ref_entity
        + fk_ref_cols
        + fk_del
        + fk_upd
}

fn write_constraint(c: &model::Constraint, buf: &mut Vec<u8>) {
    write_uuid(1, c.id, buf);
    write_int32(2, constraint_kind_to_wire(&c.kind) as i32, buf);
    for &col in &c.columns {
        write_uuid(3, col, buf);
    }
    write_opt_str(4, c.name.as_deref(), buf);
    write_opt_str(5, c.expression.as_deref(), buf);
    write_msg_header(6, enforcement_len(&c.enforcement), buf);
    write_enforcement(&c.enforcement, buf);
    if let model::ConstraintKind::ForeignKey {
        ref_entity,
        ref_columns,
        on_delete,
        on_update,
    } = &c.kind
    {
        write_uuid(7, *ref_entity, buf);
        for &col in ref_columns {
            write_uuid(8, col, buf);
        }
        write_opt_int32(9, referential_action_to_wire(*on_delete), buf);
        write_opt_int32(10, referential_action_to_wire(*on_update), buf);
    }
}

fn index_key_len(k: &model::IndexKey) -> usize {
    (if k.column.is_some() { uuid_len(1) } else { 0 })
        + int32_len(2, sort_direction_to_wire(k.direction))
        + opt_str_len(3, k.expression.as_deref())
}

fn write_index_key(k: &model::IndexKey, buf: &mut Vec<u8>) {
    if let Some(col) = k.column {
        write_uuid(1, col, buf);
    }
    write_int32(2, sort_direction_to_wire(k.direction), buf);
    write_opt_str(3, k.expression.as_deref(), buf);
}

fn index_len(idx: &model::Index) -> usize {
    let mut len = uuid_len(1)
        + str_len(2, &idx.name)
        + opt_str_len(3, idx.method.as_deref())
        + idx.includes.len() * uuid_len(5)
        + opt_str_len(6, idx.predicate.as_deref())
        + bool_len(7, idx.unique);
    for k in &idx.keys {
        len += msg_field_len(4, index_key_len(k));
    }
    for (k, v) in &idx.vendor_properties {
        let entry_len = str_len(1, k) + str_len(2, v);
        len += msg_field_len(8, entry_len);
    }
    len
}

fn write_index(idx: &model::Index, buf: &mut Vec<u8>) {
    write_uuid(1, idx.id, buf);
    write_str(2, &idx.name, buf);
    write_opt_str(3, idx.method.as_deref(), buf);
    for k in &idx.keys {
        write_msg_header(4, index_key_len(k), buf);
        write_index_key(k, buf);
    }
    for &col in &idx.includes {
        write_uuid(5, col, buf);
    }
    write_opt_str(6, idx.predicate.as_deref(), buf);
    write_bool(7, idx.unique, buf);
    for (k, v) in &idx.vendor_properties {
        let entry_len = str_len(1, k) + str_len(2, v);
        write_msg_header(8, entry_len, buf);
        write_str(1, k, buf);
        write_str(2, v, buf);
    }
}

fn entity_len(e: &model::Entity) -> usize {
    let mut len = uuid_len(1)
        + uuid_len(2)
        + int32_len(3, entity_kind_to_wire(e.kind) as i32)
        + str_len(4, &e.name)
        + e.columns.len() * uuid_len(5)
        + opt_str_len(9, e.comment.as_deref())
        + opt_str_len(10, e.definition.as_deref())
        + e.source_identity
            .as_ref()
            .map_or(0, |si| msg_field_len(11, source_identity_len(si)));
    for col in e.column_data.values() {
        len += entry_wrapper_len(6, column_len(col));
    }
    for con in e.constraints.values() {
        len += entry_wrapper_len(7, constraint_len(con));
    }
    for idx in e.indexes.values() {
        len += entry_wrapper_len(8, index_len(idx));
    }
    len
}

fn write_entity(e: &model::Entity, buf: &mut Vec<u8>) {
    write_uuid(1, e.id, buf);
    write_uuid(2, e.schema, buf);
    write_int32(3, entity_kind_to_wire(e.kind) as i32, buf);
    write_str(4, &e.name, buf);
    for &col_id in &e.columns {
        write_uuid(5, col_id, buf);
    }
    for (&col_id, col) in &e.column_data {
        write_entry_header(6, col_id, column_len(col), buf);
        write_column(col, buf);
    }
    for (&con_id, con) in &e.constraints {
        write_entry_header(7, con_id, constraint_len(con), buf);
        write_constraint(con, buf);
    }
    for (&idx_id, idx) in &e.indexes {
        write_entry_header(8, idx_id, index_len(idx), buf);
        write_index(idx, buf);
    }
    write_opt_str(9, e.comment.as_deref(), buf);
    write_opt_str(10, e.definition.as_deref(), buf);
    if let Some(si) = &e.source_identity {
        write_msg_header(11, source_identity_len(si), buf);
        write_source_identity(si, buf);
    }
}

fn relationship_len(r: &model::Relationship) -> usize {
    let pair_inner = uuid_len(1) + uuid_len(2);
    uuid_len(1)
        + uuid_len(2)
        + uuid_len(3)
        + r.column_pairs.len() * msg_field_len(4, pair_inner)
        + int32_len(5, relationship_kind_to_wire(r.kind) as i32)
        + int32_len(6, cardinality_to_wire(r.cardinality) as i32)
        + opt_int32_len(7, referential_action_to_wire(r.on_delete))
        + opt_int32_len(8, referential_action_to_wire(r.on_update))
        + msg_field_len(9, provenance_len(&r.provenance))
        + opt_str_len(10, r.constraint_name.as_deref())
}

fn write_relationship(r: &model::Relationship, buf: &mut Vec<u8>) {
    write_uuid(1, r.id, buf);
    write_uuid(2, r.source_entity, buf);
    write_uuid(3, r.target_entity, buf);
    let pair_inner = uuid_len(1) + uuid_len(2);
    for &(src, tgt) in &r.column_pairs {
        write_msg_header(4, pair_inner, buf);
        write_uuid(1, src, buf);
        write_uuid(2, tgt, buf);
    }
    write_int32(5, relationship_kind_to_wire(r.kind) as i32, buf);
    write_int32(6, cardinality_to_wire(r.cardinality) as i32, buf);
    write_opt_int32(7, referential_action_to_wire(r.on_delete), buf);
    write_opt_int32(8, referential_action_to_wire(r.on_update), buf);
    write_msg_header(9, provenance_len(&r.provenance), buf);
    write_provenance(&r.provenance, buf);
    write_opt_str(10, r.constraint_name.as_deref(), buf);
}

fn custom_type_len(t: &model::CustomType) -> usize {
    uuid_len(1)
        + if t.schema.is_some() { uuid_len(2) } else { 0 }
        + str_len(3, &t.name)
        + int32_len(4, custom_type_kind_to_wire(t.kind) as i32)
        + opt_str_len(5, t.definition.as_deref())
        + t.dependencies.len() * uuid_len(6)
}

fn write_custom_type(t: &model::CustomType, buf: &mut Vec<u8>) {
    write_uuid(1, t.id, buf);
    if let Some(s) = t.schema {
        write_uuid(2, s, buf);
    }
    write_str(3, &t.name, buf);
    write_int32(4, custom_type_kind_to_wire(t.kind) as i32, buf);
    write_opt_str(5, t.definition.as_deref(), buf);
    for &dep in &t.dependencies {
        write_uuid(6, dep, buf);
    }
}

fn area_len(a: &Area) -> Result<usize> {
    Ok(uuid_len(1)
        + if a.parent.is_some() { uuid_len(2) } else { 0 }
        + str_len(3, &a.name)
        + fixed32_len(4, encode_rgba(&a.color))
        + a.members.len() * uuid_len(5)
        + msg_field_len(6, rect_len(&a.rect)?)
        + bool_len(7, a.collapsed))
}

fn write_area(a: &Area, buf: &mut Vec<u8>) -> Result<()> {
    write_uuid(1, a.id, buf);
    if let Some(p) = a.parent {
        write_uuid(2, p, buf);
    }
    write_str(3, &a.name, buf);
    write_fixed32(4, encode_rgba(&a.color), buf);
    for &m in &a.members {
        write_uuid(5, m, buf);
    }
    write_msg_header(6, rect_len(&a.rect)?, buf);
    write_rect(&a.rect, buf)?;
    write_bool(7, a.collapsed, buf);
    Ok(())
}

fn note_len(n: &model::Note) -> Result<usize> {
    Ok(uuid_len(1)
        + str_len(2, &n.text)
        + n.anchor
            .as_ref()
            .map_or(0, |a| msg_field_len(3, note_anchor_len(a)))
        + msg_field_len(4, note_style_len(&n.style)?)
        + msg_field_len(5, rect_len(&n.rect)?))
}

fn write_note(n: &model::Note, buf: &mut Vec<u8>) -> Result<()> {
    write_uuid(1, n.id, buf);
    write_str(2, &n.text, buf);
    if let Some(a) = &n.anchor {
        write_msg_header(3, note_anchor_len(a), buf);
        write_note_anchor(a, buf);
    }
    write_msg_header(4, note_style_len(&n.style)?, buf);
    write_note_style(&n.style, buf);
    write_msg_header(5, rect_len(&n.rect)?, buf);
    write_rect(&n.rect, buf)?;
    Ok(())
}

fn layout_len(l: &model::DiagramLayout) -> Result<usize> {
    let mut len = 0usize;
    for pt in l.positions.values() {
        let inner = uuid_len(1) + msg_field_len(2, point_len(pt)?);
        len += msg_field_len(1, inner);
    }
    for sz in l.sizes.values() {
        let inner = uuid_len(1) + msg_field_len(2, size_len(sz)?);
        len += msg_field_len(2, inner);
    }
    for &mode in l.display_modes.values() {
        let inner = uuid_len(1) + int32_len(2, display_mode_to_wire(mode) as i32);
        len += msg_field_len(3, inner);
    }
    for color in l.entity_colors.values() {
        let inner = uuid_len(1) + fixed32_len(2, encode_rgba(color));
        len += msg_field_len(4, inner);
    }
    for pts in l.edge_waypoints.values() {
        let mut inner = uuid_len(1);
        for pt in pts {
            inner += msg_field_len(2, point_len(pt)?);
        }
        len += msg_field_len(5, inner);
    }
    len += l.z_order.len() * uuid_len(6);
    Ok(len)
}

fn write_layout(l: &model::DiagramLayout, buf: &mut Vec<u8>) -> Result<()> {
    for (&entity_id, pt) in &l.positions {
        let pt_len = point_len(pt)?;
        let inner = uuid_len(1) + msg_field_len(2, pt_len);
        write_msg_header(1, inner, buf);
        write_uuid(1, entity_id, buf);
        write_msg_header(2, pt_len, buf);
        write_point(pt, buf);
    }
    for (&entity_id, sz) in &l.sizes {
        let sz_len = size_len(sz)?;
        let inner = uuid_len(1) + msg_field_len(2, sz_len);
        write_msg_header(2, inner, buf);
        write_uuid(1, entity_id, buf);
        write_msg_header(2, sz_len, buf);
        write_size(sz, buf);
    }
    for (&entity_id, &mode) in &l.display_modes {
        let mode_raw = display_mode_to_wire(mode) as i32;
        let inner = uuid_len(1) + int32_len(2, mode_raw);
        write_msg_header(3, inner, buf);
        write_uuid(1, entity_id, buf);
        write_int32(2, mode_raw, buf);
    }
    for (&entity_id, color) in &l.entity_colors {
        let rgba = encode_rgba(color);
        let inner = uuid_len(1) + fixed32_len(2, rgba);
        write_msg_header(4, inner, buf);
        write_uuid(1, entity_id, buf);
        write_fixed32(2, rgba, buf);
    }
    for (&rel_id, pts) in &l.edge_waypoints {
        let mut inner = uuid_len(1);
        for pt in pts {
            inner += msg_field_len(2, point_len(pt)?);
        }
        write_msg_header(5, inner, buf);
        write_uuid(1, rel_id, buf);
        for pt in pts {
            let pt_len = point_len(pt)?;
            write_msg_header(2, pt_len, buf);
            write_point(pt, buf);
        }
    }
    for &entity_id in &l.z_order {
        write_uuid(6, entity_id, buf);
    }
    Ok(())
}

fn encode_extension_bag_inner(bag: &model::ExtensionBag) -> Result<Vec<u8>> {
    if bag.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    let mut ns_buf = Vec::new();
    for namespace in bag.namespaces() {
        ns_buf.clear();
        write_str(1, namespace, &mut ns_buf);
        if let Some(entries) = bag.entries(namespace) {
            for (key, json) in entries {
                let encoded =
                    serde_json::to_vec(json).map_err(|err| ProtocolError::InvalidField {
                        field: "extensions",
                        reason: format!("extension {namespace}/{key} is not serializable: {err}"),
                    })?;
                let field_len = str_len(1, key) + bytes_len(2, &encoded);
                write_msg_header(2, field_len, &mut ns_buf);
                write_str(1, key, &mut ns_buf);
                write_bytes(2, &encoded, &mut ns_buf);
            }
        }
        write_msg_header(1, ns_buf.len(), &mut out);
        out.extend_from_slice(&ns_buf);
    }
    Ok(out)
}

fn document_encoded_len(d: &model::Diagram, ext_inner_len: usize) -> Result<usize> {
    let mut len = uuid_len(1)
        + uint32_len(2, d.format_version)
        + str_len(3, &d.name)
        + int32_len(4, dialect_to_wire(d.dialect) as i32);
    for src in d.sources.values() {
        len += entry_wrapper_len(5, source_descriptor_len(src));
    }
    for s in d.schemas.values() {
        len += entry_wrapper_len(6, schema_len(s));
    }
    for e in d.entities.values() {
        len += entry_wrapper_len(7, entity_len(e));
    }
    for r in d.relationships.values() {
        len += entry_wrapper_len(8, relationship_len(r));
    }
    for t in d.custom_types.values() {
        len += entry_wrapper_len(9, custom_type_len(t));
    }
    for a in d.areas.values() {
        len += entry_wrapper_len(10, area_len(a)?);
    }
    for n in d.notes.values() {
        len += entry_wrapper_len(11, note_len(n)?);
    }
    len += msg_field_len(12, layout_len(&d.layout)?);
    len += msg_field_len(13, ext_inner_len);
    Ok(len)
}

fn write_document(d: &model::Diagram, ext_bytes: &[u8], buf: &mut Vec<u8>) -> Result<()> {
    write_uuid(1, d.id, buf);
    write_uint32(2, d.format_version, buf);
    write_str(3, &d.name, buf);
    write_int32(4, dialect_to_wire(d.dialect) as i32, buf);
    for (&id, src) in &d.sources {
        write_entry_header(5, id, source_descriptor_len(src), buf);
        write_source_descriptor(src, buf);
    }
    for (&id, s) in &d.schemas {
        write_entry_header(6, id, schema_len(s), buf);
        write_schema(s, buf);
    }
    for (&id, e) in &d.entities {
        write_entry_header(7, id, entity_len(e), buf);
        write_entity(e, buf);
    }
    for (&id, r) in &d.relationships {
        write_entry_header(8, id, relationship_len(r), buf);
        write_relationship(r, buf);
    }
    for (&id, t) in &d.custom_types {
        write_entry_header(9, id, custom_type_len(t), buf);
        write_custom_type(t, buf);
    }
    for (&id, a) in &d.areas {
        write_entry_header(10, id, area_len(a)?, buf);
        write_area(a, buf)?;
    }
    for (&id, n) in &d.notes {
        write_entry_header(11, id, note_len(n)?, buf);
        write_note(n, buf)?;
    }
    write_msg_header(12, layout_len(&d.layout)?, buf);
    write_layout(&d.layout, buf)?;
    write_msg_header(13, ext_bytes.len(), buf);
    buf.extend_from_slice(ext_bytes);
    Ok(())
}

// ---------------------------------------------------------------------------
// Low-level decode primitives
// ---------------------------------------------------------------------------

#[inline]
fn decode_err(err: impl std::fmt::Display) -> ProtocolError {
    ProtocolError::InvalidField {
        field: "document",
        reason: err.to_string(),
    }
}

#[inline]
fn enter(depth: &u8) -> Result<u8> {
    depth
        .checked_sub(1)
        .ok_or_else(|| decode_err("recursion limit reached"))
}

#[inline]
fn decode_tag(buf: &mut &[u8]) -> Result<(u32, WireType)> {
    decode_key(buf).map_err(decode_err)
}

#[inline]
fn skip_unknown(wire_type: WireType, tag: u32, buf: &mut &[u8], _depth: &u8) -> Result<()> {
    skip_field(wire_type, tag, buf, DecodeContext::default()).map_err(decode_err)
}

#[inline]
fn take_bytes<'a>(wire_type: WireType, buf: &mut &'a [u8]) -> Result<&'a [u8]> {
    check_wire_type(WireType::LengthDelimited, wire_type).map_err(decode_err)?;
    let len_u64 = decode_varint(buf).map_err(decode_err)?;
    let len = usize::try_from(len_u64).map_err(|_| decode_err("length overflow"))?;
    if len > buf.len() {
        return Err(decode_err("buffer underflow"));
    }
    let (head, tail) = buf.split_at(len);
    *buf = tail;
    Ok(head)
}

#[inline]
fn take_str<'a>(wire_type: WireType, buf: &mut &'a [u8]) -> Result<&'a str> {
    let raw = take_bytes(wire_type, buf)?;
    std::str::from_utf8(raw).map_err(|_| decode_err("invalid UTF-8 string"))
}

#[inline]
fn take_string(wire_type: WireType, buf: &mut &[u8]) -> Result<String> {
    Ok(take_str(wire_type, buf)?.to_owned())
}

#[inline]
fn take_uint32(wire_type: WireType, buf: &mut &[u8]) -> Result<u32> {
    check_wire_type(WireType::Varint, wire_type).map_err(decode_err)?;
    Ok(decode_varint(buf).map_err(decode_err)? as u32)
}

#[inline]
fn take_int32(wire_type: WireType, buf: &mut &[u8]) -> Result<i32> {
    check_wire_type(WireType::Varint, wire_type).map_err(decode_err)?;
    Ok(decode_varint(buf).map_err(decode_err)? as i32)
}

#[inline]
fn take_sint64(wire_type: WireType, buf: &mut &[u8]) -> Result<i64> {
    check_wire_type(WireType::Varint, wire_type).map_err(decode_err)?;
    let zz = decode_varint(buf).map_err(decode_err)?;
    Ok(((zz >> 1) as i64) ^ (-((zz & 1) as i64)))
}

#[inline]
fn take_bool(wire_type: WireType, buf: &mut &[u8]) -> Result<bool> {
    check_wire_type(WireType::Varint, wire_type).map_err(decode_err)?;
    Ok(decode_varint(buf).map_err(decode_err)? != 0)
}

#[inline]
fn take_fixed32(wire_type: WireType, buf: &mut &[u8]) -> Result<u32> {
    check_wire_type(WireType::ThirtyTwoBit, wire_type).map_err(decode_err)?;
    if buf.len() < 4 {
        return Err(decode_err("buffer underflow"));
    }
    let val = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
    *buf = &buf[4..];
    Ok(val)
}

fn check_entry_id_slice<T: Copy + Into<uuid::Uuid>>(
    entry_id: &[u8],
    record_id: &T,
    field: &'static str,
) -> Result<()> {
    let entry_uuid = crate::uuid::uuid_from_bytes(entry_id, field)?;
    let record_uuid: uuid::Uuid = (*record_id).into();
    if entry_uuid != record_uuid {
        return Err(ProtocolError::InvalidField {
            field,
            reason: format!("entry key {entry_uuid} does not match the record id {record_uuid}"),
        });
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Per-message decoders
// ---------------------------------------------------------------------------

#[derive(Default)]
struct RawPoint {
    x: i64,
    y: i64,
}

fn merge_raw_point(target: &mut RawPoint, mut buf: &[u8], ctx: u8) -> Result<()> {
    while !buf.is_empty() {
        let (tag, wire_type) = decode_tag(&mut buf)?;
        match tag {
            1 => target.x = take_sint64(wire_type, &mut buf)?,
            2 => target.y = take_sint64(wire_type, &mut buf)?,
            _ => skip_unknown(wire_type, tag, &mut buf, &ctx)?,
        }
    }
    Ok(())
}

fn finish_point(raw: RawPoint) -> Result<model::Point> {
    Ok(model::Point {
        x: decode_coord(raw.x, "x")?,
        y: decode_coord(raw.y, "y")?,
    })
}

#[derive(Default)]
struct RawSize {
    w: i64,
    h: i64,
}

fn merge_raw_size(target: &mut RawSize, mut buf: &[u8], ctx: u8) -> Result<()> {
    while !buf.is_empty() {
        let (tag, wire_type) = decode_tag(&mut buf)?;
        match tag {
            1 => target.w = take_sint64(wire_type, &mut buf)?,
            2 => target.h = take_sint64(wire_type, &mut buf)?,
            _ => skip_unknown(wire_type, tag, &mut buf, &ctx)?,
        }
    }
    Ok(())
}

fn finish_size(raw: RawSize) -> Result<model::Size> {
    let w = decode_coord(raw.w, "w")?;
    let h = decode_coord(raw.h, "h")?;
    if w.0 < 0 {
        return Err(ProtocolError::InvalidField {
            field: "w",
            reason: "size width cannot be negative".into(),
        });
    }
    if h.0 < 0 {
        return Err(ProtocolError::InvalidField {
            field: "h",
            reason: "size height cannot be negative".into(),
        });
    }
    Ok(model::Size { w, h })
}

#[derive(Default)]
struct RawRect {
    origin: Option<RawPoint>,
    size: Option<RawSize>,
}

fn merge_raw_rect(target: &mut RawRect, mut buf: &[u8], ctx: u8) -> Result<()> {
    while !buf.is_empty() {
        let (tag, wire_type) = decode_tag(&mut buf)?;
        match tag {
            1 => {
                let sub = take_bytes(wire_type, &mut buf)?;
                merge_raw_point(
                    target.origin.get_or_insert_with(Default::default),
                    sub,
                    enter(&ctx)?,
                )?;
            }
            2 => {
                let sub = take_bytes(wire_type, &mut buf)?;
                merge_raw_size(
                    target.size.get_or_insert_with(Default::default),
                    sub,
                    enter(&ctx)?,
                )?;
            }
            _ => skip_unknown(wire_type, tag, &mut buf, &ctx)?,
        }
    }
    Ok(())
}

fn finish_rect(raw: RawRect) -> Result<model::Rect> {
    Ok(model::Rect {
        origin: finish_point(required_message(raw.origin, "origin")?)?,
        size: finish_size(required_message(raw.size, "size")?)?,
    })
}

fn merge_capabilities(
    target: &mut model::SourceCapabilities,
    mut buf: &[u8],
    ctx: u8,
) -> Result<()> {
    while !buf.is_empty() {
        let (tag, wire_type) = decode_tag(&mut buf)?;
        match tag {
            1 => target.supports_schemas = take_bool(wire_type, &mut buf)?,
            2 => target.supports_indexes = take_bool(wire_type, &mut buf)?,
            3 => target.supports_custom_types = take_bool(wire_type, &mut buf)?,
            4 => target.supports_materialized_views = take_bool(wire_type, &mut buf)?,
            5 => target.supports_check_constraints = take_bool(wire_type, &mut buf)?,
            6 => target.supports_referential_actions = take_bool(wire_type, &mut buf)?,
            _ => skip_unknown(wire_type, tag, &mut buf, &ctx)?,
        }
    }
    Ok(())
}

#[derive(Default)]
struct RawSourceIdentity<'a> {
    source: &'a [u8],
    qualified_name: String,
    object_ref: Option<String>,
    fingerprint: &'a [u8],
}

fn merge_raw_source_identity<'a>(
    target: &mut RawSourceIdentity<'a>,
    mut buf: &'a [u8],
    ctx: u8,
) -> Result<()> {
    while !buf.is_empty() {
        let (tag, wire_type) = decode_tag(&mut buf)?;
        match tag {
            1 => target.source = take_bytes(wire_type, &mut buf)?,
            2 => target.qualified_name = take_string(wire_type, &mut buf)?,
            3 => target.object_ref = Some(take_string(wire_type, &mut buf)?),
            4 => target.fingerprint = take_bytes(wire_type, &mut buf)?,
            _ => skip_unknown(wire_type, tag, &mut buf, &ctx)?,
        }
    }
    Ok(())
}

fn finish_source_identity(raw: RawSourceIdentity<'_>) -> Result<model::SourceIdentity> {
    if raw.qualified_name.is_empty() {
        return Err(ProtocolError::InvalidField {
            field: "qualified_name",
            reason: "source identity needs the source-reported qualified name".into(),
        });
    }
    Ok(model::SourceIdentity {
        source: decode_id(raw.source, "source")?,
        qualified_name: raw.qualified_name,
        object_ref: raw.object_ref,
        fingerprint: crate::uuid::hash_from_bytes(raw.fingerprint, "fingerprint")?,
    })
}

fn merge_enforcement(target: &mut model::EnforcementMeta, mut buf: &[u8], ctx: u8) -> Result<()> {
    while !buf.is_empty() {
        let (tag, wire_type) = decode_tag(&mut buf)?;
        match tag {
            1 => target.enforced = take_bool(wire_type, &mut buf)?,
            2 => target.validated = take_bool(wire_type, &mut buf)?,
            _ => skip_unknown(wire_type, tag, &mut buf, &ctx)?,
        }
    }
    Ok(())
}

#[derive(Default)]
struct RawDefaultExpr {
    kind: Option<model::DefaultExpr>,
}

fn merge_raw_default_expr(target: &mut RawDefaultExpr, mut buf: &[u8], ctx: u8) -> Result<()> {
    while !buf.is_empty() {
        let (tag, wire_type) = decode_tag(&mut buf)?;
        match tag {
            1 => {
                target.kind = Some(model::DefaultExpr::Literal(take_string(
                    wire_type, &mut buf,
                )?))
            }
            2 => {
                target.kind = Some(model::DefaultExpr::Expression(take_string(
                    wire_type, &mut buf,
                )?))
            }
            _ => skip_unknown(wire_type, tag, &mut buf, &ctx)?,
        }
    }
    Ok(())
}

fn finish_default_expr(raw: RawDefaultExpr) -> Result<model::DefaultExpr> {
    raw.kind.ok_or(ProtocolError::UnknownVariant {
        message: "DefaultExpr",
    })
}

#[derive(Default)]
struct RawImportedProvenance<'a> {
    source: &'a [u8],
    constraint: Option<&'a [u8]>,
}

enum RawProvenanceKind<'a> {
    Imported(RawImportedProvenance<'a>),
    UserCreated,
    Inferred,
}

#[derive(Default)]
struct RawProvenance<'a> {
    kind: Option<RawProvenanceKind<'a>>,
}

fn merge_raw_provenance<'a>(
    target: &mut RawProvenance<'a>,
    mut buf: &'a [u8],
    ctx: u8,
) -> Result<()> {
    while !buf.is_empty() {
        let (tag, wire_type) = decode_tag(&mut buf)?;
        match tag {
            1 => {
                let mut sub = take_bytes(wire_type, &mut buf)?;
                let sub_ctx = enter(&ctx)?;
                let imp = match &mut target.kind {
                    Some(RawProvenanceKind::Imported(imp)) => imp,
                    slot => {
                        *slot = Some(RawProvenanceKind::Imported(RawImportedProvenance::default()));
                        match slot {
                            Some(RawProvenanceKind::Imported(imp)) => imp,
                            _ => unreachable!(),
                        }
                    }
                };
                while !sub.is_empty() {
                    let (t, wt) = decode_tag(&mut sub)?;
                    match t {
                        1 => imp.source = take_bytes(wt, &mut sub)?,
                        2 => imp.constraint = Some(take_bytes(wt, &mut sub)?),
                        _ => skip_unknown(wt, t, &mut sub, &sub_ctx)?,
                    }
                }
            }
            2 => {
                let mut sub = take_bytes(wire_type, &mut buf)?;
                let sub_ctx = enter(&ctx)?;
                while !sub.is_empty() {
                    let (t, wt) = decode_tag(&mut sub)?;
                    skip_unknown(wt, t, &mut sub, &sub_ctx)?;
                }
                target.kind = Some(RawProvenanceKind::UserCreated);
            }
            3 => {
                let mut sub = take_bytes(wire_type, &mut buf)?;
                let sub_ctx = enter(&ctx)?;
                while !sub.is_empty() {
                    let (t, wt) = decode_tag(&mut sub)?;
                    skip_unknown(wt, t, &mut sub, &sub_ctx)?;
                }
                target.kind = Some(RawProvenanceKind::Inferred);
            }
            _ => skip_unknown(wire_type, tag, &mut buf, &ctx)?,
        }
    }
    Ok(())
}

fn finish_provenance(raw: RawProvenance<'_>) -> Result<model::Provenance> {
    match raw.kind {
        Some(RawProvenanceKind::Imported(imp)) => {
            let constraint = match imp.constraint {
                Some(b) => Some(decode_id(b, "constraint")?),
                None => None,
            };
            Ok(model::Provenance::Imported {
                source: decode_id(imp.source, "source")?,
                constraint,
            })
        }
        Some(RawProvenanceKind::UserCreated) => Ok(model::Provenance::UserCreated),
        Some(RawProvenanceKind::Inferred) => Ok(model::Provenance::Inferred),
        None => Err(ProtocolError::UnknownVariant {
            message: "Provenance",
        }),
    }
}

enum RawNoteAnchorKind<'a> {
    Entity(&'a [u8]),
    Column(&'a [u8], &'a [u8]),
}

#[derive(Default)]
struct RawNoteAnchor<'a> {
    kind: Option<RawNoteAnchorKind<'a>>,
}

fn merge_raw_note_anchor<'a>(
    target: &mut RawNoteAnchor<'a>,
    mut buf: &'a [u8],
    ctx: u8,
) -> Result<()> {
    while !buf.is_empty() {
        let (tag, wire_type) = decode_tag(&mut buf)?;
        match tag {
            1 => {
                let mut sub = take_bytes(wire_type, &mut buf)?;
                let sub_ctx = enter(&ctx)?;
                let eid = match &mut target.kind {
                    Some(RawNoteAnchorKind::Entity(eid)) => eid,
                    slot => {
                        *slot = Some(RawNoteAnchorKind::Entity(&[]));
                        match slot {
                            Some(RawNoteAnchorKind::Entity(eid)) => eid,
                            _ => unreachable!(),
                        }
                    }
                };
                while !sub.is_empty() {
                    let (t, wt) = decode_tag(&mut sub)?;
                    match t {
                        1 => *eid = take_bytes(wt, &mut sub)?,
                        _ => skip_unknown(wt, t, &mut sub, &sub_ctx)?,
                    }
                }
            }
            2 => {
                let mut sub = take_bytes(wire_type, &mut buf)?;
                let sub_ctx = enter(&ctx)?;
                let (eid, cid) = match &mut target.kind {
                    Some(RawNoteAnchorKind::Column(e, c)) => (e, c),
                    slot => {
                        *slot = Some(RawNoteAnchorKind::Column(&[], &[]));
                        match slot {
                            Some(RawNoteAnchorKind::Column(e, c)) => (e, c),
                            _ => unreachable!(),
                        }
                    }
                };
                while !sub.is_empty() {
                    let (t, wt) = decode_tag(&mut sub)?;
                    match t {
                        1 => *eid = take_bytes(wt, &mut sub)?,
                        2 => *cid = take_bytes(wt, &mut sub)?,
                        _ => skip_unknown(wt, t, &mut sub, &sub_ctx)?,
                    }
                }
            }
            _ => skip_unknown(wire_type, tag, &mut buf, &ctx)?,
        }
    }
    Ok(())
}

fn finish_note_anchor(raw: RawNoteAnchor<'_>) -> Result<model::NoteAnchor> {
    match raw.kind {
        Some(RawNoteAnchorKind::Entity(eid)) => {
            Ok(model::NoteAnchor::Entity(decode_id(eid, "entity_id")?))
        }
        Some(RawNoteAnchorKind::Column(eid, cid)) => Ok(model::NoteAnchor::Column(
            decode_id(eid, "entity_id")?,
            decode_id(cid, "column_id")?,
        )),
        None => Err(ProtocolError::UnknownVariant {
            message: "NoteAnchor",
        }),
    }
}

#[derive(Default)]
struct RawNoteStyle {
    color_rgba: u32,
    font_size: i64,
}

fn merge_raw_note_style(target: &mut RawNoteStyle, mut buf: &[u8], ctx: u8) -> Result<()> {
    while !buf.is_empty() {
        let (tag, wire_type) = decode_tag(&mut buf)?;
        match tag {
            1 => target.color_rgba = take_fixed32(wire_type, &mut buf)?,
            2 => target.font_size = take_sint64(wire_type, &mut buf)?,
            _ => skip_unknown(wire_type, tag, &mut buf, &ctx)?,
        }
    }
    Ok(())
}

fn finish_note_style(raw: RawNoteStyle) -> Result<model::NoteStyle> {
    let font_size = decode_coord(raw.font_size, "font_size")?;
    if font_size.0 <= 0 {
        return Err(ProtocolError::InvalidField {
            field: "font_size",
            reason: "note font_size must be positive".into(),
        });
    }
    Ok(model::NoteStyle {
        color: decode_rgba(raw.color_rgba),
        font_size,
    })
}

fn decode_source_entry(
    mut buf: &[u8],
    ctx: u8,
) -> Result<(model::SourceId, model::SourceDescriptor)> {
    let mut entry_id: &[u8] = &[];
    let mut has_value = false;
    let mut engine = String::new();
    let mut catalog = String::new();
    let mut connection_ref: Option<String> = None;
    let mut snapshot_fingerprint: &[u8] = &[];
    let mut capabilities: Option<model::SourceCapabilities> = None;

    while !buf.is_empty() {
        let (tag, wire_type) = decode_tag(&mut buf)?;
        match tag {
            1 => entry_id = take_bytes(wire_type, &mut buf)?,
            2 => {
                has_value = true;
                let mut sub = take_bytes(wire_type, &mut buf)?;
                let sub_ctx = enter(&ctx)?;
                while !sub.is_empty() {
                    let (t, wt) = decode_tag(&mut sub)?;
                    match t {
                        1 => engine = take_string(wt, &mut sub)?,
                        2 => catalog = take_string(wt, &mut sub)?,
                        3 => connection_ref = Some(take_string(wt, &mut sub)?),
                        4 => snapshot_fingerprint = take_bytes(wt, &mut sub)?,
                        5 => {
                            let csub = take_bytes(wt, &mut sub)?;
                            let caps = capabilities.get_or_insert(model::SourceCapabilities {
                                supports_schemas: false,
                                supports_indexes: false,
                                supports_custom_types: false,
                                supports_materialized_views: false,
                                supports_check_constraints: false,
                                supports_referential_actions: false,
                            });
                            merge_capabilities(caps, csub, enter(&sub_ctx)?)?;
                        }
                        _ => skip_unknown(wt, t, &mut sub, &sub_ctx)?,
                    }
                }
            }
            _ => skip_unknown(wire_type, tag, &mut buf, &ctx)?,
        }
    }

    if !has_value {
        return Err(ProtocolError::InvalidField {
            field: "value",
            reason: "required message is missing".into(),
        });
    }
    if engine.is_empty() {
        return Err(ProtocolError::InvalidField {
            field: "engine",
            reason: "source descriptor needs an engine identifier".into(),
        });
    }
    let descriptor = model::SourceDescriptor {
        engine,
        catalog,
        connection_ref,
        snapshot_fingerprint: crate::uuid::hash_from_bytes(
            snapshot_fingerprint,
            "snapshot_fingerprint",
        )?,
        capabilities: required_message(capabilities, "capabilities")?,
    };
    Ok((decode_id(entry_id, "id")?, descriptor))
}

fn decode_schema_entry(mut buf: &[u8], ctx: u8) -> Result<model::Schema> {
    let mut entry_id: &[u8] = &[];
    let mut has_value = false;
    let mut id_bytes: &[u8] = &[];
    let mut source: Option<&[u8]> = None;
    let mut name = String::new();
    let mut comment: Option<String> = None;
    let mut comparison_raw: i32 = 0;

    while !buf.is_empty() {
        let (tag, wire_type) = decode_tag(&mut buf)?;
        match tag {
            1 => entry_id = take_bytes(wire_type, &mut buf)?,
            2 => {
                has_value = true;
                let mut sub = take_bytes(wire_type, &mut buf)?;
                let sub_ctx = enter(&ctx)?;
                while !sub.is_empty() {
                    let (t, wt) = decode_tag(&mut sub)?;
                    match t {
                        1 => id_bytes = take_bytes(wt, &mut sub)?,
                        2 => source = Some(take_bytes(wt, &mut sub)?),
                        3 => name = take_string(wt, &mut sub)?,
                        4 => comment = Some(take_string(wt, &mut sub)?),
                        5 => comparison_raw = take_int32(wt, &mut sub)?,
                        _ => skip_unknown(wt, t, &mut sub, &sub_ctx)?,
                    }
                }
            }
            _ => skip_unknown(wire_type, tag, &mut buf, &ctx)?,
        }
    }

    if !has_value {
        return Err(ProtocolError::InvalidField {
            field: "value",
            reason: "required message is missing".into(),
        });
    }
    let schema = model::Schema {
        id: decode_id(id_bytes, "id")?,
        source: match source {
            Some(b) => Some(decode_id(b, "source")?),
            None => None,
        },
        name,
        comment,
        comparison: name_comparison_from_wire(comparison_raw, "comparison")?,
    };
    check_entry_id_slice(entry_id, &schema.id, "schemas")?;
    Ok(schema)
}

fn decode_column_entry(mut buf: &[u8], ctx: u8) -> Result<Column> {
    let mut entry_id: &[u8] = &[];
    let mut has_value = false;
    let mut id_bytes: &[u8] = &[];
    let mut name = String::new();
    let mut ordinal: u32 = 0;
    let mut normalized_type = String::new();
    let mut raw_type = String::new();
    let mut length: Option<u32> = None;
    let mut precision: Option<u32> = None;
    let mut scale: Option<i32> = None;
    let mut nullable = false;
    let mut default_expr: Option<RawDefaultExpr> = None;
    let mut generation_raw: i32 = 0;
    let mut collation: Option<String> = None;
    let mut comment: Option<String> = None;

    while !buf.is_empty() {
        let (tag, wire_type) = decode_tag(&mut buf)?;
        match tag {
            1 => entry_id = take_bytes(wire_type, &mut buf)?,
            2 => {
                has_value = true;
                let mut sub = take_bytes(wire_type, &mut buf)?;
                let sub_ctx = enter(&ctx)?;
                while !sub.is_empty() {
                    let (t, wt) = decode_tag(&mut sub)?;
                    match t {
                        1 => id_bytes = take_bytes(wt, &mut sub)?,
                        2 => name = take_string(wt, &mut sub)?,
                        3 => ordinal = take_uint32(wt, &mut sub)?,
                        4 => normalized_type = take_string(wt, &mut sub)?,
                        5 => raw_type = take_string(wt, &mut sub)?,
                        6 => length = Some(take_uint32(wt, &mut sub)?),
                        7 => precision = Some(take_uint32(wt, &mut sub)?),
                        8 => scale = Some(take_int32(wt, &mut sub)?),
                        9 => nullable = take_bool(wt, &mut sub)?,
                        10 => {
                            let dsub = take_bytes(wt, &mut sub)?;
                            merge_raw_default_expr(
                                default_expr.get_or_insert_with(Default::default),
                                dsub,
                                enter(&sub_ctx)?,
                            )?;
                        }
                        11 => generation_raw = take_int32(wt, &mut sub)?,
                        12 => collation = Some(take_string(wt, &mut sub)?),
                        13 => comment = Some(take_string(wt, &mut sub)?),
                        _ => skip_unknown(wt, t, &mut sub, &sub_ctx)?,
                    }
                }
            }
            _ => skip_unknown(wire_type, tag, &mut buf, &ctx)?,
        }
    }

    if !has_value {
        return Err(ProtocolError::InvalidField {
            field: "value",
            reason: "required message is missing".into(),
        });
    }
    let column = Column {
        id: decode_id(id_bytes, "id")?,
        name,
        ordinal,
        normalized_type,
        raw_type,
        length,
        precision,
        scale,
        nullable,
        default: default_expr.map(finish_default_expr).transpose()?,
        generation: generation_from_wire(generation_raw, "generation")?,
        collation,
        comment,
    };
    check_entry_id_slice(entry_id, &column.id, "column_data")?;
    Ok(column)
}

fn decode_constraint_entry(mut buf: &[u8], ctx: u8) -> Result<model::Constraint> {
    let mut entry_id: &[u8] = &[];
    let mut has_value = false;
    let mut id_bytes: &[u8] = &[];
    let mut kind_raw: i32 = 0;
    let mut columns: Vec<model::ColumnId> = Vec::new();
    let mut name: Option<String> = None;
    let mut expression: Option<String> = None;
    let mut enforcement: Option<model::EnforcementMeta> = None;
    let mut referenced_entity: Option<&[u8]> = None;
    let mut referenced_columns_raw: Vec<&[u8]> = Vec::new();
    let mut on_delete: Option<i32> = None;
    let mut on_update: Option<i32> = None;

    while !buf.is_empty() {
        let (tag, wire_type) = decode_tag(&mut buf)?;
        match tag {
            1 => entry_id = take_bytes(wire_type, &mut buf)?,
            2 => {
                has_value = true;
                let mut sub = take_bytes(wire_type, &mut buf)?;
                let sub_ctx = enter(&ctx)?;
                while !sub.is_empty() {
                    let (t, wt) = decode_tag(&mut sub)?;
                    match t {
                        1 => id_bytes = take_bytes(wt, &mut sub)?,
                        2 => kind_raw = take_int32(wt, &mut sub)?,
                        3 => columns.push(decode_id(take_bytes(wt, &mut sub)?, "columns")?),
                        4 => name = Some(take_string(wt, &mut sub)?),
                        5 => expression = Some(take_string(wt, &mut sub)?),
                        6 => {
                            let esub = take_bytes(wt, &mut sub)?;
                            let enf = enforcement.get_or_insert(model::EnforcementMeta {
                                enforced: false,
                                validated: false,
                            });
                            merge_enforcement(enf, esub, enter(&sub_ctx)?)?;
                        }
                        7 => referenced_entity = Some(take_bytes(wt, &mut sub)?),
                        8 => referenced_columns_raw.push(take_bytes(wt, &mut sub)?),
                        9 => on_delete = Some(take_int32(wt, &mut sub)?),
                        10 => on_update = Some(take_int32(wt, &mut sub)?),
                        _ => skip_unknown(wt, t, &mut sub, &sub_ctx)?,
                    }
                }
            }
            _ => skip_unknown(wire_type, tag, &mut buf, &ctx)?,
        }
    }

    if !has_value {
        return Err(ProtocolError::InvalidField {
            field: "value",
            reason: "required message is missing".into(),
        });
    }
    let id = decode_id(id_bytes, "id")?;
    let kind = match enum_from_raw::<wire::ConstraintKind>(kind_raw, "kind")? {
        wire::ConstraintKind::PrimaryKey => model::ConstraintKind::PrimaryKey,
        wire::ConstraintKind::Unique => model::ConstraintKind::Unique,
        wire::ConstraintKind::Check => model::ConstraintKind::Check,
        wire::ConstraintKind::ForeignKey => {
            let ref_entity = match referenced_entity {
                Some(b) => decode_id(b, "referenced_entity")?,
                None => {
                    return Err(ProtocolError::InvalidField {
                        field: "referenced_entity",
                        reason: "a foreign key constraint needs its referenced entity".into(),
                    });
                }
            };
            let mut ref_columns = Vec::with_capacity(referenced_columns_raw.len());
            for b in referenced_columns_raw {
                ref_columns.push(decode_id(b, "referenced_columns")?);
            }
            model::ConstraintKind::ForeignKey {
                ref_entity,
                ref_columns,
                on_delete: referential_action_from_wire(on_delete, "on_delete")?,
                on_update: referential_action_from_wire(on_update, "on_update")?,
            }
        }
        wire::ConstraintKind::Unspecified => {
            return Err(ProtocolError::UnknownEnumValue {
                field: "kind",
                value: kind_raw,
            });
        }
    };
    let constraint = model::Constraint {
        id,
        kind,
        columns,
        name,
        expression,
        enforcement: required_message(enforcement, "enforcement")?,
    };
    check_entry_id_slice(entry_id, &constraint.id, "constraints")?;
    Ok(constraint)
}

fn decode_index_key(mut buf: &[u8], ctx: u8) -> Result<model::IndexKey> {
    let mut column_id: Option<&[u8]> = None;
    let mut direction_raw: i32 = 0;
    let mut expression: Option<String> = None;
    while !buf.is_empty() {
        let (tag, wire_type) = decode_tag(&mut buf)?;
        match tag {
            1 => column_id = Some(take_bytes(wire_type, &mut buf)?),
            2 => direction_raw = take_int32(wire_type, &mut buf)?,
            3 => expression = Some(take_string(wire_type, &mut buf)?),
            _ => skip_unknown(wire_type, tag, &mut buf, &ctx)?,
        }
    }
    let column = match column_id {
        Some(b) => Some(decode_id(b, "column_id")?),
        None => None,
    };
    if column.is_none() && expression.is_none() {
        return Err(ProtocolError::InvalidField {
            field: "column_id",
            reason: "an index key needs a column reference or an expression".into(),
        });
    }
    if column.is_some() && expression.is_some() {
        return Err(ProtocolError::InvalidField {
            field: "column_id",
            reason: "an index key cannot be both a column reference and an expression".into(),
        });
    }
    Ok(model::IndexKey {
        column,
        direction: sort_direction_from_wire(direction_raw, "direction")?,
        expression,
    })
}

fn decode_index_entry(mut buf: &[u8], ctx: u8) -> Result<model::Index> {
    let mut entry_id: &[u8] = &[];
    let mut has_value = false;
    let mut id_bytes: &[u8] = &[];
    let mut name = String::new();
    let mut method: Option<String> = None;
    let mut keys: Vec<model::IndexKey> = Vec::new();
    let mut includes: Vec<model::ColumnId> = Vec::new();
    let mut predicate: Option<String> = None;
    let mut unique = false;
    let mut vendor_properties: BTreeMap<String, String> = BTreeMap::new();

    while !buf.is_empty() {
        let (tag, wire_type) = decode_tag(&mut buf)?;
        match tag {
            1 => entry_id = take_bytes(wire_type, &mut buf)?,
            2 => {
                has_value = true;
                let mut sub = take_bytes(wire_type, &mut buf)?;
                let sub_ctx = enter(&ctx)?;
                while !sub.is_empty() {
                    let (t, wt) = decode_tag(&mut sub)?;
                    match t {
                        1 => id_bytes = take_bytes(wt, &mut sub)?,
                        2 => name = take_string(wt, &mut sub)?,
                        3 => method = Some(take_string(wt, &mut sub)?),
                        4 => {
                            let ksub = take_bytes(wt, &mut sub)?;
                            keys.push(decode_index_key(ksub, enter(&sub_ctx)?)?);
                        }
                        5 => includes.push(decode_id(take_bytes(wt, &mut sub)?, "includes")?),
                        6 => predicate = Some(take_string(wt, &mut sub)?),
                        7 => unique = take_bool(wt, &mut sub)?,
                        8 => {
                            let mut msub = take_bytes(wt, &mut sub)?;
                            let m_ctx = enter(&sub_ctx)?;
                            let mut k = String::new();
                            let mut v = String::new();
                            while !msub.is_empty() {
                                let (mt, mwt) = decode_tag(&mut msub)?;
                                match mt {
                                    1 => k = take_string(mwt, &mut msub)?,
                                    2 => v = take_string(mwt, &mut msub)?,
                                    _ => skip_unknown(mwt, mt, &mut msub, &m_ctx)?,
                                }
                            }
                            vendor_properties.insert(k, v);
                        }
                        _ => skip_unknown(wt, t, &mut sub, &sub_ctx)?,
                    }
                }
            }
            _ => skip_unknown(wire_type, tag, &mut buf, &ctx)?,
        }
    }

    if !has_value {
        return Err(ProtocolError::InvalidField {
            field: "value",
            reason: "required message is missing".into(),
        });
    }
    let index = model::Index {
        id: decode_id(id_bytes, "id")?,
        name,
        method,
        keys,
        includes,
        predicate,
        unique,
        vendor_properties,
    };
    check_entry_id_slice(entry_id, &index.id, "indexes")?;
    Ok(index)
}

fn decode_entity_entry(mut buf: &[u8], ctx: u8) -> Result<model::Entity> {
    let mut entry_id: &[u8] = &[];
    let mut has_value = false;
    let mut id_bytes: &[u8] = &[];
    let mut schema_bytes: &[u8] = &[];
    let mut kind_raw: i32 = 0;
    let mut name = String::new();
    let mut columns: Vec<model::ColumnId> = Vec::new();
    let mut column_data: BTreeMap<model::ColumnId, Column> = BTreeMap::new();
    let mut constraints: BTreeMap<model::ConstraintId, model::Constraint> = BTreeMap::new();
    let mut indexes: BTreeMap<model::IndexId, model::Index> = BTreeMap::new();
    let mut comment: Option<String> = None;
    let mut definition: Option<String> = None;
    let mut source_identity: Option<RawSourceIdentity<'_>> = None;

    while !buf.is_empty() {
        let (tag, wire_type) = decode_tag(&mut buf)?;
        match tag {
            1 => entry_id = take_bytes(wire_type, &mut buf)?,
            2 => {
                has_value = true;
                let mut sub = take_bytes(wire_type, &mut buf)?;
                let sub_ctx = enter(&ctx)?;
                while !sub.is_empty() {
                    let (t, wt) = decode_tag(&mut sub)?;
                    match t {
                        1 => id_bytes = take_bytes(wt, &mut sub)?,
                        2 => schema_bytes = take_bytes(wt, &mut sub)?,
                        3 => kind_raw = take_int32(wt, &mut sub)?,
                        4 => name = take_string(wt, &mut sub)?,
                        5 => columns.push(decode_id(take_bytes(wt, &mut sub)?, "columns")?),
                        6 => {
                            let csub = take_bytes(wt, &mut sub)?;
                            let col = decode_column_entry(csub, enter(&sub_ctx)?)?;
                            if column_data.insert(col.id, col).is_some() {
                                return Err(ProtocolError::DuplicateKey {
                                    field: "column_data",
                                });
                            }
                        }
                        7 => {
                            let csub = take_bytes(wt, &mut sub)?;
                            let con = decode_constraint_entry(csub, enter(&sub_ctx)?)?;
                            if constraints.insert(con.id, con).is_some() {
                                return Err(ProtocolError::DuplicateKey {
                                    field: "constraints",
                                });
                            }
                        }
                        8 => {
                            let isub = take_bytes(wt, &mut sub)?;
                            let idx = decode_index_entry(isub, enter(&sub_ctx)?)?;
                            if indexes.insert(idx.id, idx).is_some() {
                                return Err(ProtocolError::DuplicateKey { field: "indexes" });
                            }
                        }
                        9 => comment = Some(take_string(wt, &mut sub)?),
                        10 => definition = Some(take_string(wt, &mut sub)?),
                        11 => {
                            let sisub = take_bytes(wt, &mut sub)?;
                            merge_raw_source_identity(
                                source_identity.get_or_insert_with(Default::default),
                                sisub,
                                enter(&sub_ctx)?,
                            )?;
                        }
                        _ => skip_unknown(wt, t, &mut sub, &sub_ctx)?,
                    }
                }
            }
            _ => skip_unknown(wire_type, tag, &mut buf, &ctx)?,
        }
    }

    if !has_value {
        return Err(ProtocolError::InvalidField {
            field: "value",
            reason: "required message is missing".into(),
        });
    }
    if name.is_empty() {
        return Err(ProtocolError::InvalidField {
            field: "name",
            reason: "an entity needs a name".into(),
        });
    }
    let entity = model::Entity {
        id: decode_id(id_bytes, "id")?,
        schema: decode_id(schema_bytes, "schema")?,
        kind: entity_kind_from_wire(kind_raw, "kind")?,
        name,
        columns,
        column_data,
        constraints,
        indexes,
        comment,
        definition,
        source_identity: source_identity.map(finish_source_identity).transpose()?,
    };
    check_entry_id_slice(entry_id, &entity.id, "entities")?;
    Ok(entity)
}

fn decode_relationship_entry(mut buf: &[u8], ctx: u8) -> Result<model::Relationship> {
    let mut entry_id: &[u8] = &[];
    let mut has_value = false;
    let mut id_bytes: &[u8] = &[];
    let mut source_entity: &[u8] = &[];
    let mut target_entity: &[u8] = &[];
    let mut column_pairs: Vec<(model::ColumnId, model::ColumnId)> = Vec::new();
    let mut kind_raw: i32 = 0;
    let mut cardinality_raw: i32 = 0;
    let mut on_delete: Option<i32> = None;
    let mut on_update: Option<i32> = None;
    let mut provenance: Option<RawProvenance<'_>> = None;
    let mut constraint_name: Option<String> = None;

    while !buf.is_empty() {
        let (tag, wire_type) = decode_tag(&mut buf)?;
        match tag {
            1 => entry_id = take_bytes(wire_type, &mut buf)?,
            2 => {
                has_value = true;
                let mut sub = take_bytes(wire_type, &mut buf)?;
                let sub_ctx = enter(&ctx)?;
                while !sub.is_empty() {
                    let (t, wt) = decode_tag(&mut sub)?;
                    match t {
                        1 => id_bytes = take_bytes(wt, &mut sub)?,
                        2 => source_entity = take_bytes(wt, &mut sub)?,
                        3 => target_entity = take_bytes(wt, &mut sub)?,
                        4 => {
                            let mut psub = take_bytes(wt, &mut sub)?;
                            let p_ctx = enter(&sub_ctx)?;
                            let mut src: &[u8] = &[];
                            let mut tgt: &[u8] = &[];
                            while !psub.is_empty() {
                                let (pt, pwt) = decode_tag(&mut psub)?;
                                match pt {
                                    1 => src = take_bytes(pwt, &mut psub)?,
                                    2 => tgt = take_bytes(pwt, &mut psub)?,
                                    _ => skip_unknown(pwt, pt, &mut psub, &p_ctx)?,
                                }
                            }
                            column_pairs.push((
                                decode_id(src, "source_column")?,
                                decode_id(tgt, "target_column")?,
                            ));
                        }
                        5 => kind_raw = take_int32(wt, &mut sub)?,
                        6 => cardinality_raw = take_int32(wt, &mut sub)?,
                        7 => on_delete = Some(take_int32(wt, &mut sub)?),
                        8 => on_update = Some(take_int32(wt, &mut sub)?),
                        9 => {
                            let psub = take_bytes(wt, &mut sub)?;
                            merge_raw_provenance(
                                provenance.get_or_insert_with(Default::default),
                                psub,
                                enter(&sub_ctx)?,
                            )?;
                        }
                        10 => constraint_name = Some(take_string(wt, &mut sub)?),
                        _ => skip_unknown(wt, t, &mut sub, &sub_ctx)?,
                    }
                }
            }
            _ => skip_unknown(wire_type, tag, &mut buf, &ctx)?,
        }
    }

    if !has_value {
        return Err(ProtocolError::InvalidField {
            field: "value",
            reason: "required message is missing".into(),
        });
    }
    let rel = model::Relationship {
        id: decode_id(id_bytes, "id")?,
        source_entity: decode_id(source_entity, "source_entity")?,
        target_entity: decode_id(target_entity, "target_entity")?,
        column_pairs,
        kind: relationship_kind_from_wire(kind_raw, "kind")?,
        cardinality: cardinality_from_wire(cardinality_raw, "cardinality")?,
        on_delete: referential_action_from_wire(on_delete, "on_delete")?,
        on_update: referential_action_from_wire(on_update, "on_update")?,
        provenance: finish_provenance(required_message(provenance, "provenance")?)?,
        constraint_name,
    };
    check_entry_id_slice(entry_id, &rel.id, "relationships")?;
    Ok(rel)
}

fn decode_type_entry(mut buf: &[u8], ctx: u8) -> Result<model::CustomType> {
    let mut entry_id: &[u8] = &[];
    let mut has_value = false;
    let mut id_bytes: &[u8] = &[];
    let mut schema: Option<&[u8]> = None;
    let mut name = String::new();
    let mut kind_raw: i32 = 0;
    let mut definition: Option<String> = None;
    let mut dependencies: Vec<model::TypeId> = Vec::new();

    while !buf.is_empty() {
        let (tag, wire_type) = decode_tag(&mut buf)?;
        match tag {
            1 => entry_id = take_bytes(wire_type, &mut buf)?,
            2 => {
                has_value = true;
                let mut sub = take_bytes(wire_type, &mut buf)?;
                let sub_ctx = enter(&ctx)?;
                while !sub.is_empty() {
                    let (t, wt) = decode_tag(&mut sub)?;
                    match t {
                        1 => id_bytes = take_bytes(wt, &mut sub)?,
                        2 => schema = Some(take_bytes(wt, &mut sub)?),
                        3 => name = take_string(wt, &mut sub)?,
                        4 => kind_raw = take_int32(wt, &mut sub)?,
                        5 => definition = Some(take_string(wt, &mut sub)?),
                        6 => {
                            dependencies.push(decode_id(take_bytes(wt, &mut sub)?, "dependencies")?)
                        }
                        _ => skip_unknown(wt, t, &mut sub, &sub_ctx)?,
                    }
                }
            }
            _ => skip_unknown(wire_type, tag, &mut buf, &ctx)?,
        }
    }

    if !has_value {
        return Err(ProtocolError::InvalidField {
            field: "value",
            reason: "required message is missing".into(),
        });
    }
    let custom_type = model::CustomType {
        id: decode_id(id_bytes, "id")?,
        schema: match schema {
            Some(b) => Some(decode_id(b, "schema")?),
            None => None,
        },
        name,
        kind: custom_type_kind_from_wire(kind_raw, "kind")?,
        definition,
        dependencies,
    };
    check_entry_id_slice(entry_id, &custom_type.id, "custom_types")?;
    Ok(custom_type)
}

fn decode_area_entry(mut buf: &[u8], ctx: u8) -> Result<Area> {
    let mut entry_id: &[u8] = &[];
    let mut has_value = false;
    let mut id_bytes: &[u8] = &[];
    let mut parent: Option<&[u8]> = None;
    let mut name = String::new();
    let mut color_rgba: u32 = 0;
    let mut members: Vec<model::EntityId> = Vec::new();
    let mut rect: Option<RawRect> = None;
    let mut collapsed = false;

    while !buf.is_empty() {
        let (tag, wire_type) = decode_tag(&mut buf)?;
        match tag {
            1 => entry_id = take_bytes(wire_type, &mut buf)?,
            2 => {
                has_value = true;
                let mut sub = take_bytes(wire_type, &mut buf)?;
                let sub_ctx = enter(&ctx)?;
                while !sub.is_empty() {
                    let (t, wt) = decode_tag(&mut sub)?;
                    match t {
                        1 => id_bytes = take_bytes(wt, &mut sub)?,
                        2 => parent = Some(take_bytes(wt, &mut sub)?),
                        3 => name = take_string(wt, &mut sub)?,
                        4 => color_rgba = take_fixed32(wt, &mut sub)?,
                        5 => members.push(decode_id(take_bytes(wt, &mut sub)?, "members")?),
                        6 => {
                            let rsub = take_bytes(wt, &mut sub)?;
                            merge_raw_rect(
                                rect.get_or_insert_with(Default::default),
                                rsub,
                                enter(&sub_ctx)?,
                            )?;
                        }
                        7 => collapsed = take_bool(wt, &mut sub)?,
                        _ => skip_unknown(wt, t, &mut sub, &sub_ctx)?,
                    }
                }
            }
            _ => skip_unknown(wire_type, tag, &mut buf, &ctx)?,
        }
    }

    if !has_value {
        return Err(ProtocolError::InvalidField {
            field: "value",
            reason: "required message is missing".into(),
        });
    }
    let area = Area {
        id: decode_id(id_bytes, "id")?,
        parent: match parent {
            Some(b) => Some(decode_id(b, "parent")?),
            None => None,
        },
        name,
        color: decode_rgba(color_rgba),
        members,
        rect: finish_rect(required_message(rect, "rect")?)?,
        collapsed,
    };
    check_entry_id_slice(entry_id, &area.id, "areas")?;
    Ok(area)
}

fn decode_note_entry(mut buf: &[u8], ctx: u8) -> Result<model::Note> {
    let mut entry_id: &[u8] = &[];
    let mut has_value = false;
    let mut id_bytes: &[u8] = &[];
    let mut text = String::new();
    let mut anchor: Option<RawNoteAnchor<'_>> = None;
    let mut style: Option<RawNoteStyle> = None;
    let mut rect: Option<RawRect> = None;

    while !buf.is_empty() {
        let (tag, wire_type) = decode_tag(&mut buf)?;
        match tag {
            1 => entry_id = take_bytes(wire_type, &mut buf)?,
            2 => {
                has_value = true;
                let mut sub = take_bytes(wire_type, &mut buf)?;
                let sub_ctx = enter(&ctx)?;
                while !sub.is_empty() {
                    let (t, wt) = decode_tag(&mut sub)?;
                    match t {
                        1 => id_bytes = take_bytes(wt, &mut sub)?,
                        2 => text = take_string(wt, &mut sub)?,
                        3 => {
                            let asub = take_bytes(wt, &mut sub)?;
                            merge_raw_note_anchor(
                                anchor.get_or_insert_with(Default::default),
                                asub,
                                enter(&sub_ctx)?,
                            )?;
                        }
                        4 => {
                            let ssub = take_bytes(wt, &mut sub)?;
                            merge_raw_note_style(
                                style.get_or_insert_with(Default::default),
                                ssub,
                                enter(&sub_ctx)?,
                            )?;
                        }
                        5 => {
                            let rsub = take_bytes(wt, &mut sub)?;
                            merge_raw_rect(
                                rect.get_or_insert_with(Default::default),
                                rsub,
                                enter(&sub_ctx)?,
                            )?;
                        }
                        _ => skip_unknown(wt, t, &mut sub, &sub_ctx)?,
                    }
                }
            }
            _ => skip_unknown(wire_type, tag, &mut buf, &ctx)?,
        }
    }

    if !has_value {
        return Err(ProtocolError::InvalidField {
            field: "value",
            reason: "required message is missing".into(),
        });
    }
    let note = model::Note {
        id: decode_id(id_bytes, "id")?,
        text,
        anchor: anchor.map(finish_note_anchor).transpose()?,
        style: finish_note_style(required_message(style, "style")?)?,
        rect: finish_rect(required_message(rect, "rect")?)?,
    };
    check_entry_id_slice(entry_id, &note.id, "notes")?;
    Ok(note)
}

fn merge_layout(target: &mut model::DiagramLayout, mut buf: &[u8], ctx: u8) -> Result<()> {
    while !buf.is_empty() {
        let (tag, wire_type) = decode_tag(&mut buf)?;
        match tag {
            1 => {
                let mut sub = take_bytes(wire_type, &mut buf)?;
                let sub_ctx = enter(&ctx)?;
                let mut eid: &[u8] = &[];
                let mut pos: Option<RawPoint> = None;
                while !sub.is_empty() {
                    let (t, wt) = decode_tag(&mut sub)?;
                    match t {
                        1 => eid = take_bytes(wt, &mut sub)?,
                        2 => {
                            let psub = take_bytes(wt, &mut sub)?;
                            merge_raw_point(
                                pos.get_or_insert_with(Default::default),
                                psub,
                                enter(&sub_ctx)?,
                            )?;
                        }
                        _ => skip_unknown(wt, t, &mut sub, &sub_ctx)?,
                    }
                }
                let point = finish_point(required_message(pos, "position")?)?;
                let entity_id = decode_id(eid, "entity_id")?;
                if target.positions.insert(entity_id, point).is_some() {
                    return Err(ProtocolError::DuplicateKey { field: "positions" });
                }
            }
            2 => {
                let mut sub = take_bytes(wire_type, &mut buf)?;
                let sub_ctx = enter(&ctx)?;
                let mut eid: &[u8] = &[];
                let mut sz: Option<RawSize> = None;
                while !sub.is_empty() {
                    let (t, wt) = decode_tag(&mut sub)?;
                    match t {
                        1 => eid = take_bytes(wt, &mut sub)?,
                        2 => {
                            let ssub = take_bytes(wt, &mut sub)?;
                            merge_raw_size(
                                sz.get_or_insert_with(Default::default),
                                ssub,
                                enter(&sub_ctx)?,
                            )?;
                        }
                        _ => skip_unknown(wt, t, &mut sub, &sub_ctx)?,
                    }
                }
                let size = finish_size(required_message(sz, "size")?)?;
                let entity_id = decode_id(eid, "entity_id")?;
                if target.sizes.insert(entity_id, size).is_some() {
                    return Err(ProtocolError::DuplicateKey { field: "sizes" });
                }
            }
            3 => {
                let mut sub = take_bytes(wire_type, &mut buf)?;
                let sub_ctx = enter(&ctx)?;
                let mut eid: &[u8] = &[];
                let mut mode_raw: i32 = 0;
                while !sub.is_empty() {
                    let (t, wt) = decode_tag(&mut sub)?;
                    match t {
                        1 => eid = take_bytes(wt, &mut sub)?,
                        2 => mode_raw = take_int32(wt, &mut sub)?,
                        _ => skip_unknown(wt, t, &mut sub, &sub_ctx)?,
                    }
                }
                let entity_id = decode_id(eid, "entity_id")?;
                let mode = display_mode_from_wire(mode_raw, "mode")?;
                if target.display_modes.insert(entity_id, mode).is_some() {
                    return Err(ProtocolError::DuplicateKey {
                        field: "display_modes",
                    });
                }
            }
            4 => {
                let mut sub = take_bytes(wire_type, &mut buf)?;
                let sub_ctx = enter(&ctx)?;
                let mut eid: &[u8] = &[];
                let mut rgba: u32 = 0;
                while !sub.is_empty() {
                    let (t, wt) = decode_tag(&mut sub)?;
                    match t {
                        1 => eid = take_bytes(wt, &mut sub)?,
                        2 => rgba = take_fixed32(wt, &mut sub)?,
                        _ => skip_unknown(wt, t, &mut sub, &sub_ctx)?,
                    }
                }
                let entity_id = decode_id(eid, "entity_id")?;
                if target
                    .entity_colors
                    .insert(entity_id, decode_rgba(rgba))
                    .is_some()
                {
                    return Err(ProtocolError::DuplicateKey {
                        field: "entity_colors",
                    });
                }
            }
            5 => {
                let mut sub = take_bytes(wire_type, &mut buf)?;
                let sub_ctx = enter(&ctx)?;
                let mut rid: &[u8] = &[];
                let mut pts: Vec<model::Point> = Vec::new();
                while !sub.is_empty() {
                    let (t, wt) = decode_tag(&mut sub)?;
                    match t {
                        1 => rid = take_bytes(wt, &mut sub)?,
                        2 => {
                            let psub = take_bytes(wt, &mut sub)?;
                            let mut raw = RawPoint::default();
                            merge_raw_point(&mut raw, psub, enter(&sub_ctx)?)?;
                            pts.push(finish_point(raw)?);
                        }
                        _ => skip_unknown(wt, t, &mut sub, &sub_ctx)?,
                    }
                }
                let rel_id = decode_id(rid, "relationship_id")?;
                if target.edge_waypoints.insert(rel_id, pts).is_some() {
                    return Err(ProtocolError::DuplicateKey {
                        field: "edge_waypoints",
                    });
                }
            }
            6 => target
                .z_order
                .push(decode_id(take_bytes(wire_type, &mut buf)?, "z_order")?),
            _ => skip_unknown(wire_type, tag, &mut buf, &ctx)?,
        }
    }
    Ok(())
}

type RawExtensionField<'a> = (&'a str, &'a [u8]);
type RawExtensionNamespace<'a> = (&'a str, Vec<RawExtensionField<'a>>);

#[derive(Default)]
struct RawExtensionBag<'a> {
    namespaces: Vec<RawExtensionNamespace<'a>>,
}

fn merge_raw_extension_bag<'a>(
    target: &mut RawExtensionBag<'a>,
    mut buf: &'a [u8],
    ctx: u8,
) -> Result<()> {
    while !buf.is_empty() {
        let (tag, wire_type) = decode_tag(&mut buf)?;
        match tag {
            1 => {
                let mut nsub = take_bytes(wire_type, &mut buf)?;
                let n_ctx = enter(&ctx)?;
                let mut ns_name: &'a str = "";
                let mut fields: Vec<(&'a str, &'a [u8])> = Vec::new();
                while !nsub.is_empty() {
                    let (t, wt) = decode_tag(&mut nsub)?;
                    match t {
                        1 => ns_name = take_str(wt, &mut nsub)?,
                        2 => {
                            let mut fsub = take_bytes(wt, &mut nsub)?;
                            let f_ctx = enter(&n_ctx)?;
                            let mut key: &'a str = "";
                            let mut val: &'a [u8] = &[];
                            while !fsub.is_empty() {
                                let (ft, fwt) = decode_tag(&mut fsub)?;
                                match ft {
                                    1 => key = take_str(fwt, &mut fsub)?,
                                    2 => val = take_bytes(fwt, &mut fsub)?,
                                    _ => skip_unknown(fwt, ft, &mut fsub, &f_ctx)?,
                                }
                            }
                            fields.push((key, val));
                        }
                        _ => skip_unknown(wt, t, &mut nsub, &n_ctx)?,
                    }
                }
                target.namespaces.push((ns_name, fields));
            }
            _ => skip_unknown(wire_type, tag, &mut buf, &ctx)?,
        }
    }
    Ok(())
}

impl RawExtensionBag<'_> {
    fn into_bag(self) -> Result<model::ExtensionBag> {
        let mut bag = model::ExtensionBag::new();
        let mut seen_namespaces: HashSet<&str> = HashSet::with_capacity(self.namespaces.len());
        let mut seen_keys: HashSet<&str> = HashSet::new();
        for (ns_name, fields) in self.namespaces {
            if ns_name.is_empty() {
                return Err(ProtocolError::InvalidField {
                    field: "namespace",
                    reason: "extension namespaces cannot be empty".into(),
                });
            }
            if !seen_namespaces.insert(ns_name) {
                return Err(ProtocolError::DuplicateKey {
                    field: "namespaces",
                });
            }
            seen_keys.clear();
            for (key, value_json) in fields {
                if key.is_empty() {
                    return Err(ProtocolError::InvalidField {
                        field: "key",
                        reason: "extension keys cannot be empty".into(),
                    });
                }
                if !seen_keys.insert(key) {
                    return Err(ProtocolError::DuplicateKey { field: "fields" });
                }
                if value_json.len() > model::extensions::MAX_VALUE_BYTES {
                    return Err(ProtocolError::TooLarge {
                        message: "ExtensionField.value_json",
                        limit: model::extensions::MAX_VALUE_BYTES,
                        actual: value_json.len(),
                    });
                }
                let json: serde_json::Value =
                    serde_json::from_slice(value_json).map_err(|err| {
                        ProtocolError::InvalidField {
                            field: "value_json",
                            reason: format!("extension {ns_name}/{key} is not valid JSON: {err}"),
                        }
                    })?;
                bag.insert(ns_name, key, json)
                    .map_err(|err| ProtocolError::InvalidField {
                        field: "extensions",
                        reason: err.to_string(),
                    })?;
            }
        }
        Ok(bag)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use prost::Message as _;
    use sqlly_diagram_model::document::{
        Area, Column, Constraint, ConstraintKind, CustomType, CustomTypeKind, DefaultExpr, Diagram,
        DiagramLayout, DisplayMode, EnforcementMeta, Entity, EntityKind, GenerationKind, Index,
        IndexKey, Note, NoteAnchor, NoteStyle, Provenance, ReferentialAction, Relationship,
        RelationshipKind, Rgba8, Schema, SortDirection, SourceCapabilities, SourceDescriptor,
        SourceIdentity,
    };
    use sqlly_diagram_model::{
        AreaId, Cardinality, ColumnId, ConstraintId, DiagramId, Dialect, EntityId, IndexId,
        LogicalPx, NameComparison, NoteId, Point, Rect, RelationshipId, SchemaId, Size, SourceId,
        TypeId,
    };
    use uuid::Uuid;

    fn rich_diagram() -> Diagram {
        let diag_id = DiagramId::from(Uuid::from_u128(1));
        let src_id = SourceId::from(Uuid::from_u128(2));
        let schema_id = SchemaId::from(Uuid::from_u128(3));
        let e1_id = EntityId::from(Uuid::from_u128(10));
        let e2_id = EntityId::from(Uuid::from_u128(11));
        let c1_id = ColumnId::from(Uuid::from_u128(20));
        let c2_id = ColumnId::from(Uuid::from_u128(21));
        let c3_id = ColumnId::from(Uuid::from_u128(22));
        let c4_id = ColumnId::from(Uuid::from_u128(23));
        let pk_id = ConstraintId::from(Uuid::from_u128(30));
        let fk_id = ConstraintId::from(Uuid::from_u128(31));
        let chk_id = ConstraintId::from(Uuid::from_u128(32));
        let idx_id = IndexId::from(Uuid::from_u128(40));
        let rel1_id = RelationshipId::from(Uuid::from_u128(50));
        let rel2_id = RelationshipId::from(Uuid::from_u128(51));
        let rel3_id = RelationshipId::from(Uuid::from_u128(52));
        let t1_id = TypeId::from(Uuid::from_u128(60));
        let t2_id = TypeId::from(Uuid::from_u128(61));
        let a1_id = AreaId::from(Uuid::from_u128(70));
        let a2_id = AreaId::from(Uuid::from_u128(71));
        let n1_id = NoteId::from(Uuid::from_u128(80));
        let n2_id = NoteId::from(Uuid::from_u128(81));
        let n3_id = NoteId::from(Uuid::from_u128(82));

        let mut d = Diagram::new(diag_id, "rich-diagram", Dialect::Postgres);
        d.sources.insert(
            src_id,
            SourceDescriptor {
                engine: "postgres".into(),
                catalog: "app".into(),
                connection_ref: Some("conn-1".into()),
                snapshot_fingerprint: [0xAB; 32],
                capabilities: SourceCapabilities {
                    supports_schemas: true,
                    supports_indexes: true,
                    supports_custom_types: true,
                    supports_materialized_views: false,
                    supports_check_constraints: true,
                    supports_referential_actions: true,
                },
            },
        );
        d.schemas.insert(
            schema_id,
            Schema {
                id: schema_id,
                source: Some(src_id),
                name: "public".into(),
                comment: Some("main schema".into()),
                comparison: NameComparison::CaseInsensitiveAccentInsensitive,
            },
        );

        let mut e1_cols = BTreeMap::new();
        e1_cols.insert(
            c1_id,
            Column {
                id: c1_id,
                name: "id".into(),
                ordinal: 0,
                normalized_type: "bigint".into(),
                raw_type: "int8".into(),
                length: None,
                precision: Some(64),
                scale: Some(-2),
                nullable: false,
                default: Some(DefaultExpr::Expression("nextval('seq')".into())),
                generation: Some(GenerationKind::Identity),
                collation: None,
                comment: Some("pk".into()),
            },
        );
        e1_cols.insert(
            c2_id,
            Column {
                id: c2_id,
                name: "code".into(),
                ordinal: 1,
                normalized_type: "varchar".into(),
                raw_type: "varchar(32)".into(),
                length: Some(32),
                precision: None,
                scale: None,
                nullable: true,
                default: Some(DefaultExpr::Literal("".into())), // empty literal edge case!
                generation: Some(GenerationKind::Computed { stored: false }),
                collation: Some("C".into()),
                comment: Some("".into()), // empty optional string edge case!
            },
        );
        let mut e1_constraints = BTreeMap::new();
        e1_constraints.insert(
            pk_id,
            Constraint {
                id: pk_id,
                kind: ConstraintKind::PrimaryKey,
                columns: vec![c1_id],
                name: Some("users_pkey".into()),
                expression: None,
                enforcement: EnforcementMeta {
                    enforced: true,
                    validated: true,
                },
            },
        );
        e1_constraints.insert(
            chk_id,
            Constraint {
                id: chk_id,
                kind: ConstraintKind::Check,
                columns: vec![c2_id],
                name: None,
                expression: Some("length(code) > 0".into()),
                enforcement: EnforcementMeta {
                    enforced: false,
                    validated: false,
                },
            },
        );
        let mut vendor_props = BTreeMap::new();
        vendor_props.insert("fillfactor".into(), "80".into());
        vendor_props.insert("empty_val".into(), "".into());
        let mut e1_indexes = BTreeMap::new();
        e1_indexes.insert(
            idx_id,
            Index {
                id: idx_id,
                name: "idx_users_code".into(),
                method: Some("btree".into()),
                keys: vec![
                    IndexKey {
                        column: Some(c2_id),
                        direction: Some(SortDirection::Desc),
                        expression: None,
                    },
                    IndexKey {
                        column: None,
                        direction: None,
                        expression: Some("lower(code)".into()),
                    },
                ],
                includes: vec![c1_id],
                predicate: Some("code IS NOT NULL".into()),
                unique: true,
                vendor_properties: vendor_props,
            },
        );
        d.entities.insert(
            e1_id,
            Entity {
                id: e1_id,
                schema: schema_id,
                kind: EntityKind::Table,
                name: "users".into(),
                columns: vec![c1_id, c2_id],
                column_data: e1_cols,
                constraints: e1_constraints,
                indexes: e1_indexes,
                comment: Some("accounts".into()),
                definition: None,
                source_identity: Some(SourceIdentity {
                    source: src_id,
                    qualified_name: "public.users".into(),
                    object_ref: Some("16384".into()),
                    fingerprint: [0x11; 32],
                }),
            },
        );

        let mut e2_cols = BTreeMap::new();
        e2_cols.insert(
            c3_id,
            Column {
                id: c3_id,
                name: "id".into(),
                ordinal: 0,
                normalized_type: "bigint".into(),
                raw_type: "bigint".into(),
                length: None,
                precision: None,
                scale: None,
                nullable: false,
                default: None,
                generation: Some(GenerationKind::GeneratedAlways),
                collation: None,
                comment: None,
            },
        );
        e2_cols.insert(
            c4_id,
            Column {
                id: c4_id,
                name: "user_id".into(),
                ordinal: 1,
                normalized_type: "bigint".into(),
                raw_type: "bigint".into(),
                length: None,
                precision: None,
                scale: None,
                nullable: false,
                default: None,
                generation: Some(GenerationKind::Computed { stored: true }),
                collation: None,
                comment: None,
            },
        );
        let mut e2_constraints = BTreeMap::new();
        e2_constraints.insert(
            fk_id,
            Constraint {
                id: fk_id,
                kind: ConstraintKind::ForeignKey {
                    ref_entity: e1_id,
                    ref_columns: vec![c1_id],
                    on_delete: Some(ReferentialAction::Cascade),
                    on_update: Some(ReferentialAction::SetNull),
                },
                columns: vec![c4_id],
                name: Some("orders_user_fk".into()),
                expression: None,
                enforcement: EnforcementMeta::default(),
            },
        );
        d.entities.insert(
            e2_id,
            Entity {
                id: e2_id,
                schema: schema_id,
                kind: EntityKind::MaterializedView,
                name: "orders".into(),
                columns: vec![c3_id, c4_id],
                column_data: e2_cols,
                constraints: e2_constraints,
                indexes: BTreeMap::new(),
                comment: None,
                definition: Some("SELECT 1".into()),
                source_identity: None,
            },
        );

        d.relationships.insert(
            rel1_id,
            Relationship {
                id: rel1_id,
                source_entity: e2_id,
                target_entity: e1_id,
                column_pairs: vec![(c4_id, c1_id)],
                kind: RelationshipKind::ForeignKey,
                cardinality: Cardinality::ManyToOne,
                on_delete: Some(ReferentialAction::Cascade),
                on_update: Some(ReferentialAction::NoAction),
                provenance: Provenance::Imported {
                    source: src_id,
                    constraint: Some(fk_id),
                },
                constraint_name: Some("orders_user_fk".into()),
            },
        );
        d.relationships.insert(
            rel2_id,
            Relationship {
                id: rel2_id,
                source_entity: e2_id,
                target_entity: e1_id,
                column_pairs: vec![],
                kind: RelationshipKind::Dependency,
                cardinality: Cardinality::OneToMany,
                on_delete: None,
                on_update: None,
                provenance: Provenance::UserCreated,
                constraint_name: None,
            },
        );
        d.relationships.insert(
            rel3_id,
            Relationship {
                id: rel3_id,
                source_entity: e1_id,
                target_entity: e2_id,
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
            t1_id,
            CustomType {
                id: t1_id,
                schema: Some(schema_id),
                name: "status".into(),
                kind: CustomTypeKind::Enum,
                definition: Some("'open','closed'".into()),
                dependencies: vec![],
            },
        );
        d.custom_types.insert(
            t2_id,
            CustomType {
                id: t2_id,
                schema: None,
                name: "order_info".into(),
                kind: CustomTypeKind::Composite,
                definition: None,
                dependencies: vec![t1_id],
            },
        );

        d.areas.insert(
            a1_id,
            Area {
                id: a1_id,
                name: "core".into(),
                color: Rgba8::new(10, 20, 30, 255),
                rect: Rect::new(
                    Point::new(LogicalPx(-160), LogicalPx(320)),
                    Size::new(LogicalPx(8000), LogicalPx(6400)),
                ),
                parent: None,
                members: vec![e1_id],
                collapsed: false,
            },
        );
        d.areas.insert(
            a2_id,
            Area {
                id: a2_id,
                name: "sub".into(),
                color: Rgba8::new(0, 0, 0, 0),
                rect: Rect::new(Point::ORIGIN, Size::new(LogicalPx(0), LogicalPx(0))),
                parent: Some(a1_id),
                members: vec![e2_id],
                collapsed: true,
            },
        );

        d.notes.insert(
            n1_id,
            Note {
                id: n1_id,
                text: "entity note".into(),
                rect: Rect::new(
                    Point::new(LogicalPx(16), LogicalPx(-32)),
                    Size::new(LogicalPx(200), LogicalPx(100)),
                ),
                anchor: Some(NoteAnchor::Entity(e1_id)),
                style: NoteStyle {
                    color: Rgba8::new(255, 240, 180, 255),
                    font_size: LogicalPx(224),
                },
            },
        );
        d.notes.insert(
            n2_id,
            Note {
                id: n2_id,
                text: "column note".into(),
                rect: Rect::new(Point::ORIGIN, Size::new(LogicalPx(16), LogicalPx(16))),
                anchor: Some(NoteAnchor::Column(e1_id, c1_id)),
                style: NoteStyle {
                    color: Rgba8::new(0, 0, 0, 0),
                    font_size: LogicalPx(160),
                },
            },
        );
        d.notes.insert(
            n3_id,
            Note {
                id: n3_id,
                text: "".into(),
                rect: Rect::new(Point::ORIGIN, Size::new(LogicalPx(16), LogicalPx(16))),
                anchor: None,
                style: NoteStyle {
                    color: Rgba8::NEUTRAL,
                    font_size: LogicalPx(192),
                },
            },
        );

        let mut layout = DiagramLayout::default();
        layout
            .positions
            .insert(e1_id, Point::new(LogicalPx(-400), LogicalPx(0)));
        layout
            .positions
            .insert(e2_id, Point::new(LogicalPx(0), LogicalPx(0)));
        layout
            .sizes
            .insert(e1_id, Size::new(LogicalPx(3200), LogicalPx(1600)));
        layout.display_modes.insert(e1_id, DisplayMode::Compact);
        layout.display_modes.insert(e2_id, DisplayMode::Expanded);
        layout.entity_colors.insert(e1_id, Rgba8::new(1, 2, 3, 4));
        layout.entity_colors.insert(e2_id, Rgba8::new(0, 0, 0, 0));
        layout.edge_waypoints.insert(
            rel1_id,
            vec![
                Point::new(LogicalPx(100), LogicalPx(-50)),
                Point::new(LogicalPx(200), LogicalPx(300)),
            ],
        );
        layout.z_order = vec![e1_id, e2_id];
        d.layout = layout;

        d.extensions
            .insert(
                "com.example.studio",
                "layout_hint",
                serde_json::json!({"mode": "dagre", "rank": [1, 2, 3]}),
            )
            .expect("ext1");
        d.extensions
            .insert("io.sqlly.web", "pinned", serde_json::json!(true))
            .expect("ext2");
        d
    }

    #[test]
    fn streaming_codec_is_byte_identical_to_prost_ast_for_empty_and_rich_diagrams() {
        let empty = Diagram::new(DiagramId::from(Uuid::from_u128(99)), "", Dialect::Sqlite);
        let rich = rich_diagram();

        for diagram in [&empty, &rich] {
            let expected_bytes = wire::Document::try_from(diagram)
                .expect("ast convert")
                .encode_to_vec();
            let direct_bytes = encode_document_bytes(diagram).expect("direct encode");
            assert_eq!(
                direct_bytes, expected_bytes,
                "streaming encoder must be byte-for-byte identical to prost AST encoder"
            );

            let decoded = decode_document_bytes(&direct_bytes).expect("direct decode");
            assert_eq!(&decoded, diagram);

            let ast_decoded: Diagram = wire::Document::decode(direct_bytes.as_slice())
                .expect("prost decode")
                .try_into()
                .expect("ast try_from");
            assert_eq!(decoded, ast_decoded);
        }
    }

    #[test]
    fn streaming_decoder_rejects_malformed_inputs_matching_ast() {
        // Missing layout
        let mut doc = wire::Document::try_from(&rich_diagram()).unwrap();
        doc.layout = None;
        let bytes = doc.encode_to_vec();
        assert_eq!(
            decode_document_bytes(&bytes).unwrap_err(),
            Diagram::try_from(doc).unwrap_err()
        );

        // Bad entity UUID
        let mut doc = wire::Document::try_from(&rich_diagram()).unwrap();
        doc.entities[0].id = vec![1, 2, 3];
        let bytes = doc.encode_to_vec();
        assert_eq!(
            decode_document_bytes(&bytes).unwrap_err(),
            Diagram::try_from(doc).unwrap_err()
        );

        // Duplicate entity key
        let mut doc = wire::Document::try_from(&rich_diagram()).unwrap();
        let dup = doc.entities[0].clone();
        doc.entities.push(dup);
        let bytes = doc.encode_to_vec();
        assert_eq!(
            decode_document_bytes(&bytes).unwrap_err(),
            Diagram::try_from(doc).unwrap_err()
        );

        // Truncated wire payload
        assert!(decode_document_bytes(&[0x0a, 0x10, 0x01, 0x02]).is_err());
    }
}
