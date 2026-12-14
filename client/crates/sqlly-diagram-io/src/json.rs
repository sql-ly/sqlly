//! The `.sqllydiagram.json` interchange file (Spec §11): a readable,
//! Git-friendly rendering of the canonical document encoding.
//!
//! Writing goes through the model's canonical serde rules — BTreeMap order,
//! struct fields in declaration order, explicit `null`s, fixed-point
//! coordinates as exact decimal strings — pretty-printed with two-space
//! indentation and LF line endings, ending in exactly one trailing newline.
//! Because pretty and compact encodings of one document share one canonical
//! hash (`sqlly_diagram_model::canonical`), the file needs no embedded
//! timestamp or hash to stay diff-stable.
//!
//! Reading is strict. Syntactic errors carry line/column. Structural rules
//! are checked before the model is built:
//!
//! - The document must be a JSON object with only the known top-level
//!   fields; extension data belongs in the `extensions` bag, so an unknown
//!   top-level field means corruption or a writer that ignored the schema.
//! - `format_version` must be present and equal to the model's
//!   [`FORMAT_VERSION`]; other versions fail with a clear error (the
//!   compatibility policy's "unsupported major opens as a clear error").
//! - Required fields must be present; `Option` fields may be explicit
//!   `null` **or absent** — the canonical form writes `null`, hand-edited
//!   files may drop the line, and both load identically.
//! - Coordinates must decode to the model's fixed-point grid. The canonical
//!   writer emits exact decimal strings only; the reader additionally
//!   tolerates JSON numbers (the model serde's documented JS-interop
//!   tolerance, quantized onto the 1/16 px grid).
//!
//! Duplicate JSON object keys follow serde_json semantics (last wins); the
//! canonical writer never emits duplicates, and the protobuf path in
//! [`crate::container`] rejects them outright.

use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::Value;
use sqlly_diagram_model::{
    Area, AreaId, CustomType, Diagram, DiagramId, DiagramLayout, Dialect, Entity, EntityId,
    ExtensionBag, FORMAT_VERSION, Note, NoteId, Relationship, RelationshipId, Schema, SchemaId,
    SourceDescriptor, SourceId, TypeId,
};

use crate::IoError;
use crate::migrations::{
    MigrationOutcome, MigrationRegistry, migrate_document_value_with_registry,
};

/// Strict single-pass mirror of [`Diagram`] that rejects any unknown top-level
/// field during direct deserialization, avoiding an intermediate `Value` DOM
/// for valid current-version documents.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StrictDiagram {
    id: DiagramId,
    format_version: u32,
    name: String,
    dialect: Dialect,
    sources: BTreeMap<SourceId, SourceDescriptor>,
    schemas: BTreeMap<SchemaId, Schema>,
    entities: BTreeMap<EntityId, Entity>,
    relationships: BTreeMap<RelationshipId, Relationship>,
    custom_types: BTreeMap<TypeId, CustomType>,
    areas: BTreeMap<AreaId, Area>,
    notes: BTreeMap<NoteId, Note>,
    layout: DiagramLayout,
    extensions: ExtensionBag,
}

impl From<StrictDiagram> for Diagram {
    fn from(s: StrictDiagram) -> Self {
        Self {
            id: s.id,
            format_version: s.format_version,
            name: s.name,
            dialect: s.dialect,
            sources: s.sources,
            schemas: s.schemas,
            entities: s.entities,
            relationships: s.relationships,
            custom_types: s.custom_types,
            areas: s.areas,
            notes: s.notes,
            layout: s.layout,
            extensions: s.extensions,
        }
    }
}

/// Maximum JSON interchange payload accepted by [`from_pretty_json`] (64 MiB).
pub const MAX_JSON_BYTES: usize = 64 * 1024 * 1024;

/// The top-level fields of the document schema — exactly [`Diagram`]'s
/// serde fields. Anything else is rejected on read.
const KNOWN_TOP_LEVEL_FIELDS: [&str; 13] = [
    "areas",
    "custom_types",
    "dialect",
    "entities",
    "extensions",
    "format_version",
    "id",
    "layout",
    "name",
    "notes",
    "relationships",
    "schemas",
    "sources",
];

/// Renders `diagram` as the `.sqllydiagram.json` interchange text: UTF-8,
/// LF line endings, two-space indent, stable ordering, one trailing newline.
///
/// Portable exports strip all local `SourceDescriptor::connection_ref` values
/// (Spec §§4, 8, 11).
pub fn to_pretty_json(diagram: &Diagram) -> String {
    let portable = crate::portable_diagram_cow(diagram);
    // Serialization cannot fail for model values (no floats, no maps with
    // non-string keys) — same guarantee the canonical compact writer relies on.
    let mut text = serde_json::to_string_pretty(portable.as_ref())
        .expect("canonical JSON serialization cannot fail for model values");
    text.push('\n');
    text
}

/// Parses `.sqllydiagram.json` text back into a [`Diagram`].
///
/// Accepts the pretty form this crate writes and the compact canonical form
/// (they differ in whitespace only). Enforces [`MAX_JSON_BYTES`], runs the
/// sequential migration pipeline when needed, and validates all canonical
/// model invariants. Malformed input produces an [`IoError`], never a panic.
pub fn from_pretty_json(text: &str) -> Result<Diagram, IoError> {
    from_pretty_json_with_limit(text, MAX_JSON_BYTES)
}

/// Same as [`from_pretty_json`] with an explicit byte-size limit.
pub fn from_pretty_json_with_limit(text: &str, max_bytes: usize) -> Result<Diagram, IoError> {
    let registry = MigrationRegistry::default_registry();
    let (diagram, _migration) = from_pretty_json_with_migrations(text, max_bytes, &registry)?;
    Ok(diagram)
}

/// Parses `.sqllydiagram.json` text with an explicit byte limit and
/// [`MigrationRegistry`], returning both the validated [`Diagram`] and its
/// [`MigrationOutcome`] metadata (Spec §11).
pub fn from_pretty_json_with_migrations(
    text: &str,
    max_bytes: usize,
    registry: &MigrationRegistry,
) -> Result<(Diagram, MigrationOutcome), IoError> {
    if text.len() > max_bytes {
        return Err(IoError::PayloadTooLarge {
            len: text.len() as u64,
            max: max_bytes,
        });
    }

    // Fast single-pass path: directly deserialize into `StrictDiagram` (which
    // enforces `deny_unknown_fields` on the exact 13 top-level keys). Only fall
    // back to the `Value` DOM on version mismatch (migration) or error (to
    // produce exact `UnknownTopLevelField` / `JsonNotAnObject` / `JsonSemantic`
    // / `UnsupportedFormatVersion` diagnostics).
    if let Ok(strict) = serde_json::from_str::<StrictDiagram>(text)
        && strict.format_version == FORMAT_VERSION
    {
        let diagram = Diagram::from(strict);
        crate::validate_decoded_diagram(&diagram)?;
        let outcome = MigrationOutcome {
            value: Value::Null,
            original_version: FORMAT_VERSION,
            target_version: FORMAT_VERSION,
            steps_applied: Vec::new(),
            migrated: false,
            backup_required: false,
            read_only_recommended: false,
        };
        return Ok((diagram, outcome));
    }

    let value: Value = serde_json::from_str(text).map_err(json_syntax_error)?;

    let object = match value.as_object() {
        Some(object) => object,
        None => {
            return Err(IoError::JsonNotAnObject {
                found: json_type_name(&value).to_string(),
            });
        }
    };

    for field in object.keys() {
        if !KNOWN_TOP_LEVEL_FIELDS.contains(&field.as_str()) {
            return Err(IoError::UnknownTopLevelField {
                field: field.clone(),
            });
        }
    }

    let found_version = read_format_version(object)?;
    let outcome =
        migrate_document_value_with_registry(registry, found_version, FORMAT_VERSION, value)?;

    // When no migration ran, parse directly from `text` so serde's type
    // errors carry exact line/column numbers; after migration, decode the
    // migrated JSON value.
    let diagram = if outcome.migrated {
        serde_json::from_value::<Diagram>(outcome.value.clone()).map_err(|e| {
            IoError::MigrationFailed {
                from: outcome.original_version,
                to: outcome.target_version,
                message: e.to_string(),
            }
        })?
    } else {
        serde_json::from_str::<Diagram>(text).map_err(json_syntax_error)?
    };

    crate::validate_decoded_diagram(&diagram)?;
    Ok((diagram, outcome))
}

/// Extracts and validates the `format_version` header field.
fn read_format_version(object: &serde_json::Map<String, Value>) -> Result<u32, IoError> {
    let value = object
        .get("format_version")
        .ok_or_else(|| IoError::JsonSemantic {
            path: "format_version".to_string(),
            message: "required field is absent".to_string(),
        })?;
    let found = value.as_u64().ok_or_else(|| IoError::JsonSemantic {
        path: "format_version".to_string(),
        message: format!("expected an unsigned integer, found {value}"),
    })?;
    if found > u64::from(u32::MAX) {
        return Err(IoError::UnsupportedFormatVersion {
            found: u32::MAX,
            supported: FORMAT_VERSION,
        });
    }
    Ok(found as u32)
}

/// Wraps a `serde_json` error with its line/column context.
fn json_syntax_error(error: serde_json::Error) -> IoError {
    IoError::JsonSyntax {
        line: error.line(),
        column: error.column(),
        message: error.to_string(),
    }
}

/// Names a JSON value's type for error messages.
fn json_type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}
