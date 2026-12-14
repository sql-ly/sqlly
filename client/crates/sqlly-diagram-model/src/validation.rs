//! Structural validation of a diagram document.
//!
//! [`validate`] checks every invariant the spec lists for the canonical
//! model and returns the findings as deterministic, machine-readable
//! [`Diagnostic`]s: the checks run in a fixed order and every check iterates
//! `BTreeMap`s (or sorted vectors), so the same document always yields the
//! same diagnostics in the same order — clients can diff them, the protocol
//! can map them 1:1, and tests can assert on indexes.
//!
//! Two deliberate semantics worth restating:
//!
//! - **Unknown enum values can never enter the model silently.** Deserialization
//!   of a typed enum with an unrecognized variant fails loudly (that is the
//!   serde contract used by every entry point), so the in-memory model cannot
//!   carry an "unknown" default. The remaining unknown-*value* risk is type
//!   *names* in text columns, which [`check_types`] reports.
//! - **Warnings vs errors.** Warnings are recoverable drift (stale layout
//!   entries, unknown type names, name collisions in advisory scopes);
//!   errors are structural breakage (dangling references, cycles, broken
//!   FKs) that would corrupt round trips or DDL emission.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::coords::LogicalPx;
use crate::dialect::NameComparison;
use crate::document::{
    Constraint, ConstraintKind, DefaultExpr, Diagram, Entity, EntityKind, NoteAnchor, Provenance,
    RelationshipKind,
};
use crate::extensions::{
    MAX_ENTRIES_PER_NAMESPACE, MAX_NAMESPACES, MAX_TOTAL_BYTES, MAX_VALUE_BYTES,
};
use crate::ids::{
    AreaId, ColumnId, ConstraintId, DiagramId, EntityId, IndexId, NoteId, RelationshipId, SchemaId,
    SourceId, TypeId,
};

/// Maximum length of any name (schema, entity, column, type, area, index,
/// constraint, diagram title), in bytes.
pub const MAX_NAME_BYTES: usize = 255;
/// Maximum length of a comment field, in bytes.
pub const MAX_COMMENT_BYTES: usize = 16 * 1024;
/// Maximum length of a SQL definition (view SELECT, type body), in bytes.
pub const MAX_DEFINITION_BYTES: usize = 256 * 1024;
/// Maximum length of a constraint expression or index predicate, in bytes.
pub const MAX_EXPRESSION_BYTES: usize = 16 * 1024;
/// Maximum length of a note's text, in bytes.
pub const MAX_NOTE_TEXT_BYTES: usize = 64 * 1024;
/// Maximum length of a source-qualified object name or external object ref,
/// in bytes.
pub const MAX_IDENTIFIER_PATH_BYTES: usize = 1024;

/// Stable diagnostic codes, one constant per check. The protocol maps these
/// 1:1, so they are part of the wire contract and never renamed.
pub mod codes {
    /// An ID that is still the nil placeholder.
    pub const NIL_ID: &str = "nil_id";
    /// A map entry's key does not match the record's embedded `.id` field.
    pub const ID_MISMATCH: &str = "id_mismatch";
    /// The document claims a format version this build cannot read.
    pub const UNSUPPORTED_FORMAT_VERSION: &str = "unsupported_format_version";
    /// A reference to a source that does not exist.
    pub const DANGLING_SOURCE_REFERENCE: &str = "dangling_source_reference";
    /// A reference to a schema that does not exist.
    pub const DANGLING_SCHEMA_REFERENCE: &str = "dangling_schema_reference";
    /// A reference to a column that does not exist.
    pub const DANGLING_COLUMN_REFERENCE: &str = "dangling_column_reference";
    /// A reference to an entity that does not exist.
    pub const DANGLING_ENTITY_REFERENCE: &str = "dangling_entity_reference";
    /// A reference to a user-defined type that does not exist.
    pub const DANGLING_TYPE_REFERENCE: &str = "dangling_type_reference";
    /// A reference to a constraint that does not exist.
    pub const DANGLING_CONSTRAINT_REFERENCE: &str = "dangling_constraint_reference";
    /// An area's parent does not exist.
    pub const DANGLING_AREA_PARENT: &str = "dangling_area_parent";
    /// A note's anchor points at an entity or column that does not exist.
    pub const DANGLING_NOTE_ANCHOR: &str = "dangling_note_anchor";
    /// A column record exists but is missing from the entity's ordered list.
    pub const UNLISTED_COLUMN: &str = "unlisted_column";
    /// An entity's ordered column list contains the same column ID twice.
    pub const DUPLICATE_COLUMN_ID: &str = "duplicate_column_id";
    /// Layout z-order lists the same entity ID more than once.
    pub const DUPLICATE_Z_ORDER_ENTRY: &str = "duplicate_z_order_entry";
    /// Layout state refers to an object that no longer exists.
    pub const STALE_LAYOUT_ENTRY: &str = "stale_layout_entry";
    /// Two schemas in one source share a name under the comparison policy.
    pub const DUPLICATE_SCHEMA_NAME: &str = "duplicate_schema_name";
    /// Two entities in one schema share a name.
    pub const DUPLICATE_ENTITY_NAME: &str = "duplicate_entity_name";
    /// Two columns in one entity share a name.
    pub const DUPLICATE_COLUMN_NAME: &str = "duplicate_column_name";
    /// Two custom types in one scope share a name.
    pub const DUPLICATE_TYPE_NAME: &str = "duplicate_type_name";
    /// Two constraints on one entity share a name.
    pub const DUPLICATE_CONSTRAINT_NAME: &str = "duplicate_constraint_name";
    /// Two indexes on one entity share a name.
    pub const DUPLICATE_INDEX_NAME: &str = "duplicate_index_name";
    /// Two areas share a name.
    pub const DUPLICATE_AREA_NAME: &str = "duplicate_area_name";
    /// One area lists the same member twice.
    pub const DUPLICATE_AREA_MEMBER: &str = "duplicate_area_member";
    /// An entity is a member of more than one area (one primary group policy).
    pub const ENTITY_MULTIPLE_AREA_MEMBERSHIP: &str = "entity_multiple_area_membership";
    /// A foreign-key relationship has no column pairs.
    pub const FK_EMPTY_COLUMN_PAIRS: &str = "fk_empty_column_pairs";
    /// A relationship pair's source column does not exist.
    pub const FK_UNKNOWN_SOURCE_COLUMN: &str = "fk_unknown_source_column";
    /// A relationship pair's target column does not exist.
    pub const FK_UNKNOWN_TARGET_COLUMN: &str = "fk_unknown_target_column";
    /// A composite foreign key uses the same column twice on one side.
    pub const FK_DUPLICATE_COLUMN: &str = "fk_duplicate_column";
    /// A foreign-key constraint's column and referenced-column lists differ in length.
    pub const CONSTRAINT_FK_ARITY_MISMATCH: &str = "constraint_fk_arity_mismatch";
    /// A relationship and its backing constraint disagree on pair count.
    pub const RELATIONSHIP_CONSTRAINT_ARITY_MISMATCH: &str =
        "relationship_constraint_arity_mismatch";
    /// A relationship and its backing foreign-key constraint disagree on column
    /// pair identity or order.
    pub const RELATIONSHIP_CONSTRAINT_PAIR_MISMATCH: &str = "relationship_constraint_pair_mismatch";
    /// Paired source and target columns of a foreign key have incompatible
    /// normalized types.
    pub const FK_INCOMPATIBLE_COLUMN_TYPES: &str = "fk_incompatible_column_types";
    /// A check constraint has no predicate expression.
    pub const CHECK_CONSTRAINT_MISSING_EXPRESSION: &str = "check_constraint_missing_expression";
    /// The custom-type dependency graph has a cycle.
    pub const CUSTOM_TYPE_CYCLE: &str = "custom_type_cycle";
    /// The area parent graph has a cycle.
    pub const AREA_CYCLE: &str = "area_cycle";
    /// A coordinate is outside the representable range.
    pub const COORDINATE_OUT_OF_RANGE: &str = "coordinate_out_of_range";
    /// A size extent is negative.
    pub const NEGATIVE_SIZE: &str = "negative_size";
    /// A note font size is zero or negative.
    pub const INVALID_FONT_SIZE: &str = "invalid_font_size";
    /// A column's normalized type matches no builtin and no custom type.
    pub const UNKNOWN_TYPE: &str = "unknown_type";
    /// An index key names neither a column nor an expression.
    pub const INDEX_KEY_WITHOUT_TARGET: &str = "index_key_without_target";
    /// An index key sets both a column reference and an expression.
    pub const INDEX_KEY_AMBIGUOUS_TARGET: &str = "index_key_ambiguous_target";
    /// A column's ordinals are not strictly increasing in canonical order.
    pub const COLUMN_ORDINAL_ORDER: &str = "column_ordinal_order";
    /// A name exceeds the length budget.
    pub const NAME_TOO_LONG: &str = "name_too_long";
    /// A text field exceeds the length budget.
    pub const TEXT_TOO_LARGE: &str = "text_too_large";
    /// Extension state exceeded a documented limit.
    pub const EXTENSION_LIMIT_EXCEEDED: &str = "extension_limit_exceeded";
}

/// How severe a diagnostic is.
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    /// Recoverable drift; the document still round trips and renders.
    Warning,
    /// Structural breakage that would corrupt round trips or DDL emission.
    Error,
}

/// Which object a diagnostic is about.
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubjectId {
    /// The diagram document itself.
    Diagram(DiagramId),
    /// A source descriptor.
    Source(SourceId),
    /// A schema.
    Schema(SchemaId),
    /// An entity.
    Entity(EntityId),
    /// A column.
    Column(ColumnId),
    /// A constraint.
    Constraint(ConstraintId),
    /// An index.
    Index(IndexId),
    /// A user-defined type.
    Type(TypeId),
    /// An area.
    Area(AreaId),
    /// A note.
    Note(NoteId),
    /// A relationship edge.
    Relationship(RelationshipId),
}

/// One validation finding: severity, stable code, human message and the
/// object it is about.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct Diagnostic {
    /// How severe the finding is.
    pub severity: Severity,
    /// Stable machine-readable code; see the [`codes`] module.
    pub code: &'static str,
    /// Human-readable explanation, safe to show in the UI or a report.
    pub message: String,
    /// The object the finding is about, when there is one.
    pub subject: Option<SubjectId>,
}

impl Diagnostic {
    /// An error-severity diagnostic.
    pub fn error(
        code: &'static str,
        message: impl Into<String>,
        subject: Option<SubjectId>,
    ) -> Self {
        Self {
            severity: Severity::Error,
            code,
            message: message.into(),
            subject,
        }
    }

    /// A warning-severity diagnostic.
    pub fn warning(
        code: &'static str,
        message: impl Into<String>,
        subject: Option<SubjectId>,
    ) -> Self {
        Self {
            severity: Severity::Warning,
            code,
            message: message.into(),
            subject,
        }
    }
}

/// Validates a diagram against every model invariant, in a deterministic
/// order: identity, references, duplicate names, relationships, areas,
/// coordinates, types, text bounds, extensions.
#[must_use = "validation results are only useful when inspected"]
pub fn validate(diagram: &Diagram) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();
    check_identity_into(diagram, &mut diagnostics);
    check_references_into(diagram, true, &mut diagnostics);
    check_duplicate_names_into(diagram, true, &mut diagnostics);
    check_relationships_into(diagram, true, &mut diagnostics);
    check_areas_into(diagram, true, &mut diagnostics);
    check_coordinates_into(diagram, &mut diagnostics);
    check_types_into(diagram, &mut diagnostics);
    check_text_bounds_into(diagram, &mut diagnostics);
    check_extensions_into(diagram, &mut diagnostics);
    diagnostics
}

/// Validates a diagram against error-producing invariants only, skipping all
/// warning-only passes (unknown types, stale layout entries, duplicate z-order,
/// FK type compatibility warnings, column ordinal monotonicity, area membership
/// advisories, duplicate area names).
///
/// The returned diagnostics are identical in content and order to
/// `validate(diagram).into_iter().filter(|d| d.severity == Severity::Error)`.
#[must_use = "validation results are only useful when inspected"]
pub fn validate_errors(diagram: &Diagram) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();
    check_identity_into(diagram, &mut diagnostics);
    check_references_into(diagram, false, &mut diagnostics);
    check_duplicate_names_into(diagram, false, &mut diagnostics);
    check_relationships_into(diagram, false, &mut diagnostics);
    check_areas_into(diagram, false, &mut diagnostics);
    check_coordinates_into(diagram, &mut diagnostics);
    check_text_bounds_into(diagram, &mut diagnostics);
    check_extensions_into(diagram, &mut diagnostics);
    diagnostics
}

/// Nil IDs, map-key vs embedded `.id` mismatches, and unsupported format versions.
pub fn check_identity(diagram: &Diagram) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();
    check_identity_into(diagram, &mut diagnostics);
    diagnostics
}

fn check_identity_into(diagram: &Diagram, diagnostics: &mut Vec<Diagnostic>) {
    if diagram.format_version != crate::document::FORMAT_VERSION {
        diagnostics.push(Diagnostic::error(
            codes::UNSUPPORTED_FORMAT_VERSION,
            format!(
                "document format version {} is not supported by this build (expected {})",
                diagram.format_version,
                crate::document::FORMAT_VERSION
            ),
            Some(SubjectId::Diagram(diagram.id)),
        ));
    }
    if diagram.id.is_nil() {
        diagnostics.push(Diagnostic::error(
            codes::NIL_ID,
            "diagram id is the nil placeholder; assign a real id before persisting",
            Some(SubjectId::Diagram(diagram.id)),
        ));
    }
    for id in diagram.sources.keys() {
        push_nil_id(diagnostics, id.is_nil(), SubjectId::Source(*id));
    }
    for (id, schema) in &diagram.schemas {
        push_nil_id(diagnostics, id.is_nil(), SubjectId::Schema(*id));
        if schema.id != *id {
            push_id_mismatch(
                diagnostics,
                "schema",
                id,
                &schema.id,
                SubjectId::Schema(*id),
            );
            push_nil_id(
                diagnostics,
                schema.id.is_nil(),
                SubjectId::Schema(schema.id),
            );
        }
    }
    for (id, entity) in &diagram.entities {
        push_nil_id(diagnostics, id.is_nil(), SubjectId::Entity(*id));
        if entity.id != *id {
            push_id_mismatch(
                diagnostics,
                "entity",
                id,
                &entity.id,
                SubjectId::Entity(*id),
            );
            push_nil_id(
                diagnostics,
                entity.id.is_nil(),
                SubjectId::Entity(entity.id),
            );
        }
        let mut reported_nil = false;
        for column_id in &entity.columns {
            if column_id.is_nil() && !reported_nil {
                reported_nil = true;
                push_nil_id(diagnostics, true, SubjectId::Column(*column_id));
            }
        }
        for (column_id, column) in &entity.column_data {
            if column_id.is_nil() && !reported_nil {
                reported_nil = true;
                push_nil_id(diagnostics, true, SubjectId::Column(*column_id));
            }
            if column.id != *column_id {
                push_id_mismatch(
                    diagnostics,
                    "column",
                    column_id,
                    &column.id,
                    SubjectId::Column(*column_id),
                );
                push_nil_id(
                    diagnostics,
                    column.id.is_nil(),
                    SubjectId::Column(column.id),
                );
            }
        }
        for (constraint_id, constraint) in &entity.constraints {
            push_nil_id(
                diagnostics,
                constraint_id.is_nil(),
                SubjectId::Constraint(*constraint_id),
            );
            if constraint.id != *constraint_id {
                push_id_mismatch(
                    diagnostics,
                    "constraint",
                    constraint_id,
                    &constraint.id,
                    SubjectId::Constraint(*constraint_id),
                );
                push_nil_id(
                    diagnostics,
                    constraint.id.is_nil(),
                    SubjectId::Constraint(constraint.id),
                );
            }
        }
        for (index_id, index) in &entity.indexes {
            push_nil_id(diagnostics, index_id.is_nil(), SubjectId::Index(*index_id));
            if index.id != *index_id {
                push_id_mismatch(
                    diagnostics,
                    "index",
                    index_id,
                    &index.id,
                    SubjectId::Index(*index_id),
                );
                push_nil_id(diagnostics, index.id.is_nil(), SubjectId::Index(index.id));
            }
        }
    }
    for (id, relationship) in &diagram.relationships {
        push_nil_id(diagnostics, id.is_nil(), SubjectId::Relationship(*id));
        if relationship.id != *id {
            push_id_mismatch(
                diagnostics,
                "relationship",
                id,
                &relationship.id,
                SubjectId::Relationship(*id),
            );
            push_nil_id(
                diagnostics,
                relationship.id.is_nil(),
                SubjectId::Relationship(relationship.id),
            );
        }
    }
    for (id, custom_type) in &diagram.custom_types {
        push_nil_id(diagnostics, id.is_nil(), SubjectId::Type(*id));
        if custom_type.id != *id {
            push_id_mismatch(
                diagnostics,
                "custom type",
                id,
                &custom_type.id,
                SubjectId::Type(*id),
            );
            push_nil_id(
                diagnostics,
                custom_type.id.is_nil(),
                SubjectId::Type(custom_type.id),
            );
        }
    }
    for (id, area) in &diagram.areas {
        push_nil_id(diagnostics, id.is_nil(), SubjectId::Area(*id));
        if area.id != *id {
            push_id_mismatch(diagnostics, "area", id, &area.id, SubjectId::Area(*id));
            push_nil_id(diagnostics, area.id.is_nil(), SubjectId::Area(area.id));
        }
    }
    for (id, note) in &diagram.notes {
        push_nil_id(diagnostics, id.is_nil(), SubjectId::Note(*id));
        if note.id != *id {
            push_id_mismatch(diagnostics, "note", id, &note.id, SubjectId::Note(*id));
            push_nil_id(diagnostics, note.id.is_nil(), SubjectId::Note(note.id));
        }
    }
}

fn push_nil_id(diagnostics: &mut Vec<Diagnostic>, is_nil: bool, subject: SubjectId) {
    if is_nil {
        diagnostics.push(Diagnostic::error(
            codes::NIL_ID,
            "object still carries the nil placeholder id; assign a real id",
            Some(subject),
        ));
    }
}

fn push_id_mismatch(
    diagnostics: &mut Vec<Diagnostic>,
    kind: &str,
    map_key: &impl std::fmt::Display,
    record_id: &impl std::fmt::Display,
    subject: SubjectId,
) {
    diagnostics.push(Diagnostic::error(
        codes::ID_MISMATCH,
        format!("{kind} entry keyed by {map_key} holds a record whose embedded id is {record_id}"),
        Some(subject),
    ));
}

/// Every dangling ID reference: schema sources, entity schemas, column
/// lists, constraint members, index keys, relationship endpoints, type
/// dependencies, area parents and members, note anchors, layout entries.
pub fn check_references(diagram: &Diagram) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();
    check_references_into(diagram, true, &mut diagnostics);
    diagnostics
}

fn check_references_into(
    diagram: &Diagram,
    include_warnings: bool,
    diagnostics: &mut Vec<Diagnostic>,
) {
    for (schema_id, schema) in &diagram.schemas {
        if let Some(source) = schema.source
            && !diagram.sources.contains_key(&source)
        {
            diagnostics.push(Diagnostic::error(
                codes::DANGLING_SOURCE_REFERENCE,
                format!("schema {schema_id} references missing source {source}"),
                Some(SubjectId::Schema(*schema_id)),
            ));
        }
    }

    let mut column_ids: HashSet<ColumnId> = HashSet::new();
    for (entity_id, entity) in &diagram.entities {
        if !diagram.schemas.contains_key(&entity.schema) {
            diagnostics.push(Diagnostic::error(
                codes::DANGLING_SCHEMA_REFERENCE,
                format!(
                    "entity {entity_id} references missing schema {}",
                    entity.schema
                ),
                Some(SubjectId::Entity(*entity_id)),
            ));
        }
        if let Some(identity) = &entity.source_identity
            && !diagram.sources.contains_key(&identity.source)
        {
            diagnostics.push(Diagnostic::error(
                codes::DANGLING_SOURCE_REFERENCE,
                format!(
                    "entity {entity_id} source_identity references missing source {}",
                    identity.source
                ),
                Some(SubjectId::Entity(*entity_id)),
            ));
        }
        column_ids.clear();
        for column_id in &entity.columns {
            if !column_ids.insert(*column_id) {
                diagnostics.push(Diagnostic::error(
                    codes::DUPLICATE_COLUMN_ID,
                    format!("entity {entity_id} lists column {column_id} more than once"),
                    Some(SubjectId::Column(*column_id)),
                ));
            }
            if !entity.column_data.contains_key(column_id) {
                diagnostics.push(Diagnostic::error(
                    codes::DANGLING_COLUMN_REFERENCE,
                    format!("entity {entity_id} lists column {column_id} in order but has no record for it"),
                    Some(SubjectId::Column(*column_id)),
                ));
            }
        }
        if include_warnings {
            for column_id in entity.column_data.keys() {
                if !column_ids.contains(column_id) {
                    diagnostics.push(Diagnostic::warning(
                        codes::UNLISTED_COLUMN,
                        format!("column {column_id} of entity {entity_id} has a record but is absent from the ordered column list"),
                        Some(SubjectId::Column(*column_id)),
                    ));
                }
            }
        }

        for (constraint_id, constraint) in &entity.constraints {
            check_constraint_references(
                diagram,
                *entity_id,
                entity,
                *constraint_id,
                constraint,
                diagnostics,
            );
        }
        for (index_id, index) in &entity.indexes {
            for key in &index.keys {
                match (key.column, key.expression.as_ref()) {
                    (Some(_), Some(_)) => {
                        diagnostics.push(Diagnostic::error(
                            codes::INDEX_KEY_AMBIGUOUS_TARGET,
                            format!("index {index_id} of entity {entity_id} has a key specifying both a column and an expression"),
                            Some(SubjectId::Index(*index_id)),
                        ));
                    }
                    (Some(column_id), None) => {
                        if !entity.column_data.contains_key(&column_id) {
                            diagnostics.push(Diagnostic::error(
                                codes::DANGLING_COLUMN_REFERENCE,
                                format!("index {index_id} of entity {entity_id} keys missing column {column_id}"),
                                Some(SubjectId::Index(*index_id)),
                            ));
                        }
                    }
                    (None, None) => {
                        if include_warnings {
                            diagnostics.push(Diagnostic::warning(
                                codes::INDEX_KEY_WITHOUT_TARGET,
                                format!("index {index_id} of entity {entity_id} has a key that names neither a column nor an expression"),
                                Some(SubjectId::Index(*index_id)),
                            ));
                        }
                    }
                    (None, Some(_)) => {}
                }
            }
            for column_id in &index.includes {
                if !entity.column_data.contains_key(column_id) {
                    diagnostics.push(Diagnostic::error(
                        codes::DANGLING_COLUMN_REFERENCE,
                        format!("index {index_id} of entity {entity_id} includes missing column {column_id}"),
                        Some(SubjectId::Index(*index_id)),
                    ));
                }
            }
        }
    }

    for (relationship_id, relationship) in &diagram.relationships {
        if !diagram.entities.contains_key(&relationship.source_entity) {
            diagnostics.push(Diagnostic::error(
                codes::DANGLING_ENTITY_REFERENCE,
                format!(
                    "relationship {relationship_id} starts at missing entity {}",
                    relationship.source_entity
                ),
                Some(SubjectId::Relationship(*relationship_id)),
            ));
        }
        if !diagram.entities.contains_key(&relationship.target_entity) {
            diagnostics.push(Diagnostic::error(
                codes::DANGLING_ENTITY_REFERENCE,
                format!(
                    "relationship {relationship_id} ends at missing entity {}",
                    relationship.target_entity
                ),
                Some(SubjectId::Relationship(*relationship_id)),
            ));
        }
        if let Provenance::Imported { source, constraint } = &relationship.provenance {
            if !diagram.sources.contains_key(source) {
                diagnostics.push(Diagnostic::error(
                    codes::DANGLING_SOURCE_REFERENCE,
                    format!(
                        "relationship {relationship_id} provenance references missing source {source}"
                    ),
                    Some(SubjectId::Relationship(*relationship_id)),
                ));
            }
            if include_warnings && let Some(constraint_id) = constraint {
                let known = diagram
                    .entities
                    .get(&relationship.source_entity)
                    .is_some_and(|entity| entity.constraints.contains_key(constraint_id))
                    || diagram
                        .entities
                        .get(&relationship.target_entity)
                        .is_some_and(|entity| entity.constraints.contains_key(constraint_id));
                if !known {
                    diagnostics.push(Diagnostic::warning(
                        codes::DANGLING_CONSTRAINT_REFERENCE,
                        format!("relationship {relationship_id} cites provenance constraint {constraint_id}, which exists on neither endpoint"),
                        Some(SubjectId::Relationship(*relationship_id)),
                    ));
                }
            }
        }
    }

    if !diagram.custom_types.is_empty() {
        for (type_id, custom_type) in &diagram.custom_types {
            if let Some(schema_id) = custom_type.schema
                && !diagram.schemas.contains_key(&schema_id)
            {
                diagnostics.push(Diagnostic::error(
                    codes::DANGLING_SCHEMA_REFERENCE,
                    format!("custom type {type_id} references missing schema {schema_id}"),
                    Some(SubjectId::Type(*type_id)),
                ));
            }
            for dependency in &custom_type.dependencies {
                if !diagram.custom_types.contains_key(dependency) {
                    diagnostics.push(Diagnostic::error(
                        codes::DANGLING_TYPE_REFERENCE,
                        format!("custom type {type_id} depends on missing type {dependency}"),
                        Some(SubjectId::Type(*type_id)),
                    ));
                }
            }
        }
        check_custom_type_cycles(diagram, diagnostics);
    }

    for (area_id, area) in &diagram.areas {
        if let Some(parent_id) = area.parent
            && !diagram.areas.contains_key(&parent_id)
        {
            diagnostics.push(Diagnostic::error(
                codes::DANGLING_AREA_PARENT,
                format!("area {area_id} has missing parent {parent_id}"),
                Some(SubjectId::Area(*area_id)),
            ));
        }
        for member in &area.members {
            if !diagram.entities.contains_key(member) {
                diagnostics.push(Diagnostic::error(
                    codes::DANGLING_ENTITY_REFERENCE,
                    format!("area {area_id} lists missing entity {member} as a member"),
                    Some(SubjectId::Area(*area_id)),
                ));
            }
        }
    }

    for (note_id, note) in &diagram.notes {
        match note.anchor {
            Some(NoteAnchor::Entity(entity_id)) => {
                if !diagram.entities.contains_key(&entity_id) {
                    diagnostics.push(Diagnostic::error(
                        codes::DANGLING_NOTE_ANCHOR,
                        format!("note {note_id} is anchored to missing entity {entity_id}"),
                        Some(SubjectId::Note(*note_id)),
                    ));
                }
            }
            Some(NoteAnchor::Column(entity_id, column_id)) => {
                let column_exists = diagram
                    .entities
                    .get(&entity_id)
                    .is_some_and(|entity| entity.column_data.contains_key(&column_id));
                if !column_exists {
                    diagnostics.push(Diagnostic::error(
                        codes::DANGLING_NOTE_ANCHOR,
                        format!("note {note_id} is anchored to missing column {column_id} of entity {entity_id}"),
                        Some(SubjectId::Note(*note_id)),
                    ));
                }
            }
            None => {}
        }
    }

    if include_warnings {
        let layout = &diagram.layout;
        for key in layout
            .positions
            .keys()
            .chain(layout.sizes.keys())
            .chain(layout.display_modes.keys())
            .chain(layout.entity_colors.keys())
        {
            if !diagram.entities.contains_key(key) {
                diagnostics.push(Diagnostic::warning(
                    codes::STALE_LAYOUT_ENTRY,
                    format!("layout still carries state for entity {key}, which no longer exists"),
                    Some(SubjectId::Entity(*key)),
                ));
            }
        }
        for relationship_id in layout.edge_waypoints.keys() {
            if !diagram.relationships.contains_key(relationship_id) {
                diagnostics.push(Diagnostic::warning(
                    codes::STALE_LAYOUT_ENTRY,
                    format!("layout still carries waypoints for relationship {relationship_id}, which no longer exists"),
                    Some(SubjectId::Relationship(*relationship_id)),
                ));
            }
        }
        let mut seen_z_order: HashSet<EntityId> = HashSet::with_capacity(layout.z_order.len());
        for entity_id in &layout.z_order {
            if !seen_z_order.insert(*entity_id) {
                diagnostics.push(Diagnostic::warning(
                    codes::DUPLICATE_Z_ORDER_ENTRY,
                    format!("layout z-order lists entity {entity_id} more than once"),
                    Some(SubjectId::Entity(*entity_id)),
                ));
            }
            if !diagram.entities.contains_key(entity_id) {
                diagnostics.push(Diagnostic::warning(
                    codes::STALE_LAYOUT_ENTRY,
                    format!(
                        "layout z-order still lists entity {entity_id}, which no longer exists"
                    ),
                    Some(SubjectId::Entity(*entity_id)),
                ));
            }
        }
    }
}

/// Detects cycles in the custom-type dependency graph (deterministic DFS over
/// `BTreeMap` key order).
fn check_custom_type_cycles(diagram: &Diagram, diagnostics: &mut Vec<Diagnostic>) {
    const UNVISITED: u8 = 0;
    const IN_STACK: u8 = 1;
    const DONE: u8 = 2;

    fn dfs(
        id: TypeId,
        diagram: &Diagram,
        state: &mut BTreeMap<TypeId, u8>,
        reported: &mut HashSet<TypeId>,
        diagnostics: &mut Vec<Diagnostic>,
    ) {
        state.insert(id, IN_STACK);
        if let Some(custom_type) = diagram.custom_types.get(&id) {
            for &dep in &custom_type.dependencies {
                if !diagram.custom_types.contains_key(&dep) {
                    continue;
                }
                match state.get(&dep).copied().unwrap_or(UNVISITED) {
                    UNVISITED => dfs(dep, diagram, state, reported, diagnostics),
                    IN_STACK if reported.insert(dep) => {
                        diagnostics.push(Diagnostic::error(
                            codes::CUSTOM_TYPE_CYCLE,
                            format!(
                                "custom type {dep} participates in a dependency cycle; type dependencies must be acyclic"
                            ),
                            Some(SubjectId::Type(dep)),
                        ));
                    }
                    _ => {}
                }
            }
        }
        state.insert(id, DONE);
    }

    let mut state: BTreeMap<TypeId, u8> = BTreeMap::new();
    let mut reported: HashSet<TypeId> = HashSet::new();
    for &type_id in diagram.custom_types.keys() {
        if state.get(&type_id).copied().unwrap_or(UNVISITED) == UNVISITED {
            dfs(type_id, diagram, &mut state, &mut reported, diagnostics);
        }
    }
}

/// Constraint-level reference checks: member columns, check expressions and,
/// for foreign keys, the referenced entity and columns.
fn check_constraint_references(
    diagram: &Diagram,
    entity_id: EntityId,
    entity: &Entity,
    constraint_id: ConstraintId,
    constraint: &Constraint,
    diagnostics: &mut Vec<Diagnostic>,
) {
    if entity.kind != EntityKind::ExternalPlaceholder {
        for column_id in &constraint.columns {
            if !entity.column_data.contains_key(column_id) {
                diagnostics.push(Diagnostic::error(
                    codes::DANGLING_COLUMN_REFERENCE,
                    format!("constraint {constraint_id} of entity {entity_id} constrains missing column {column_id}"),
                    Some(SubjectId::Constraint(constraint_id)),
                ));
            }
        }
    }
    match &constraint.kind {
        ConstraintKind::Check => {
            let missing_expr = constraint
                .expression
                .as_deref()
                .is_none_or(|expr| expr.trim().is_empty());
            if missing_expr {
                diagnostics.push(Diagnostic::error(
                    codes::CHECK_CONSTRAINT_MISSING_EXPRESSION,
                    format!(
                        "check constraint {constraint_id} of entity {entity_id} has no expression"
                    ),
                    Some(SubjectId::Constraint(constraint_id)),
                ));
            }
        }
        ConstraintKind::ForeignKey {
            ref_entity,
            ref_columns,
            ..
        } => {
            let Some(ref_entity) = diagram.entities.get(ref_entity) else {
                diagnostics.push(Diagnostic::error(
                    codes::DANGLING_ENTITY_REFERENCE,
                    format!("foreign key {constraint_id} of entity {entity_id} references missing entity {ref_entity}"),
                    Some(SubjectId::Constraint(constraint_id)),
                ));
                return;
            };
            // External placeholders may have incomplete columns by design (Spec §4).
            if ref_entity.kind != EntityKind::ExternalPlaceholder {
                for column_id in ref_columns {
                    if !ref_entity.column_data.contains_key(column_id) {
                        diagnostics.push(Diagnostic::error(
                            codes::DANGLING_COLUMN_REFERENCE,
                            format!(
                                "foreign key {constraint_id} of entity {entity_id} references missing column {column_id} of entity {}",
                                ref_entity.id
                            ),
                            Some(SubjectId::Constraint(constraint_id)),
                        ));
                    }
                }
            }
        }
        ConstraintKind::PrimaryKey | ConstraintKind::Unique => {}
    }
}

/// Duplicate names wherever uniqueness is an invariant, each under the
/// comparison policy of its scope. Sources and catalogs stay distinct: two
/// schemas named `sales` under different sources never collide.
pub fn check_duplicate_names(diagram: &Diagram) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();
    check_duplicate_names_into(diagram, true, &mut diagnostics);
    diagnostics
}

fn check_duplicate_names_into(
    diagram: &Diagram,
    include_warnings: bool,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let dialect_policy = diagram.dialect.identifier_policy();
    let mut seen: HashSet<Cow<'_, str>> = HashSet::new();

    // Schema names are database-level objects: compared under the dialect
    // policy, scoped by source.
    let mut schemas_by_source: BTreeMap<Option<SourceId>, Vec<(SchemaId, &str)>> = BTreeMap::new();
    for (schema_id, schema) in &diagram.schemas {
        schemas_by_source
            .entry(schema.source)
            .or_default()
            .push((*schema_id, schema.name.as_str()));
    }
    for (source, schema_entries) in &schemas_by_source {
        if schema_entries.len() <= 1 {
            continue;
        }
        seen.clear();
        for &(id, name) in schema_entries {
            if !seen.insert(dialect_policy.fold_cow(name)) {
                let scope = match source {
                    Some(source) => format!("source {source}"),
                    None => "the diagram's own scope".to_string(),
                };
                diagnostics.push(Diagnostic::error(
                    codes::DUPLICATE_SCHEMA_NAME,
                    format!("two schemas named {name:?} exist in {scope}"),
                    Some(SubjectId::Schema(id)),
                ));
            }
        }
    }

    // Entities, columns, constraints and indexes compare under their
    // schema's recorded policy (falling back to the dialect default when the
    // schema itself is missing — that dangling reference is reported where
    // it belongs).
    let comparison_of = |schema_id: Option<SchemaId>| -> NameComparison {
        schema_id
            .and_then(|id| diagram.schemas.get(&id))
            .map(|schema| schema.comparison)
            .unwrap_or_else(|| NameComparison::from_dialect(diagram.dialect))
    };

    let mut entities_by_schema: BTreeMap<SchemaId, Vec<(EntityId, &str)>> = BTreeMap::new();
    for (entity_id, entity) in &diagram.entities {
        entities_by_schema
            .entry(entity.schema)
            .or_default()
            .push((*entity_id, entity.name.as_str()));
    }
    for (schema_id, entity_entries) in &entities_by_schema {
        if entity_entries.len() <= 1 {
            continue;
        }
        let policy = comparison_of(Some(*schema_id));
        seen.clear();
        for &(id, name) in entity_entries {
            if !seen.insert(policy.fold_cow(name)) {
                diagnostics.push(Diagnostic::error(
                    codes::DUPLICATE_ENTITY_NAME,
                    format!("two entities named {name:?} exist in schema {schema_id}"),
                    Some(SubjectId::Entity(id)),
                ));
            }
        }
    }

    for (entity_id, entity) in &diagram.entities {
        let policy = comparison_of(Some(entity.schema));
        if entity.columns.len() > 1 {
            seen.clear();
            for id in &entity.columns {
                if let Some(column) = entity.column_data.get(id)
                    && !seen.insert(policy.fold_cow(&column.name))
                {
                    diagnostics.push(Diagnostic::error(
                        codes::DUPLICATE_COLUMN_NAME,
                        format!(
                            "two columns named {:?} exist in entity {entity_id}",
                            column.name
                        ),
                        Some(SubjectId::Column(*id)),
                    ));
                }
            }
        }

        if entity.constraints.len() > 1 {
            seen.clear();
            for (id, constraint) in &entity.constraints {
                if let Some(name) = constraint.name.as_deref()
                    && !seen.insert(policy.fold_cow(name))
                {
                    diagnostics.push(Diagnostic::error(
                        codes::DUPLICATE_CONSTRAINT_NAME,
                        format!("two constraints named {name:?} exist in entity {entity_id}"),
                        Some(SubjectId::Constraint(*id)),
                    ));
                }
            }
        }

        if entity.indexes.len() > 1 {
            seen.clear();
            for (id, index) in &entity.indexes {
                if !seen.insert(policy.fold_cow(&index.name)) {
                    diagnostics.push(Diagnostic::error(
                        codes::DUPLICATE_INDEX_NAME,
                        format!(
                            "two indexes named {:?} exist in entity {entity_id}",
                            index.name
                        ),
                        Some(SubjectId::Index(*id)),
                    ));
                }
            }
        }
    }

    if diagram.custom_types.len() > 1 {
        let mut types_by_schema: BTreeMap<Option<SchemaId>, Vec<(TypeId, &str)>> = BTreeMap::new();
        for (type_id, custom_type) in &diagram.custom_types {
            types_by_schema
                .entry(custom_type.schema)
                .or_default()
                .push((*type_id, custom_type.name.as_str()));
        }
        for (schema_id, type_entries) in &types_by_schema {
            if type_entries.len() <= 1 {
                continue;
            }
            let policy = comparison_of(*schema_id);
            seen.clear();
            for &(id, name) in type_entries {
                if !seen.insert(policy.fold_cow(name)) {
                    diagnostics.push(Diagnostic::error(
                        codes::DUPLICATE_TYPE_NAME,
                        format!(
                            "two custom types named {name:?} exist in schema scope {schema_id:?}"
                        ),
                        Some(SubjectId::Type(id)),
                    ));
                }
            }
        }
    }

    if include_warnings && diagram.areas.len() > 1 {
        seen.clear();
        for (id, area) in &diagram.areas {
            if !seen.insert(dialect_policy.fold_cow(&area.name)) {
                diagnostics.push(Diagnostic::warning(
                    codes::DUPLICATE_AREA_NAME,
                    format!(
                        "two areas named {:?} exist; area names are advisory but confusing duplicates are flagged",
                        area.name
                    ),
                    Some(SubjectId::Area(*id)),
                ));
            }
        }
    }
}

/// Relationship checks beyond dangling endpoints: FK pair resolution and
/// ordering, composite arity, duplicate pair members, and arity agreement
/// with a cited backing constraint.
pub fn check_relationships(diagram: &Diagram) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();
    check_relationships_into(diagram, true, &mut diagnostics);
    diagnostics
}

fn check_relationships_into(
    diagram: &Diagram,
    include_warnings: bool,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let mut large_seen_src: HashSet<ColumnId> = HashSet::new();
    let mut large_seen_tgt: HashSet<ColumnId> = HashSet::new();

    for (relationship_id, relationship) in &diagram.relationships {
        let source = diagram.entities.get(&relationship.source_entity);
        let target = diagram.entities.get(&relationship.target_entity);
        if relationship.kind == RelationshipKind::ForeignKey && relationship.column_pairs.is_empty()
        {
            diagnostics.push(Diagnostic::error(
                codes::FK_EMPTY_COLUMN_PAIRS,
                format!("foreign-key relationship {relationship_id} has no column pairs"),
                Some(SubjectId::Relationship(*relationship_id)),
            ));
        }
        let pair_count = relationship.column_pairs.len();
        let use_hash = pair_count > 8;
        if use_hash {
            large_seen_src.clear();
            large_seen_tgt.clear();
        }
        for (idx, (source_column, target_column)) in relationship.column_pairs.iter().enumerate() {
            let source_col = source.and_then(|entity| entity.column_data.get(source_column));
            let target_col = target.and_then(|entity| entity.column_data.get(target_column));
            let source_ok = source_col.is_some()
                || source.is_some_and(|entity| entity.kind == EntityKind::ExternalPlaceholder);
            if !source_ok {
                diagnostics.push(Diagnostic::error(
                    codes::FK_UNKNOWN_SOURCE_COLUMN,
                    format!(
                        "relationship {relationship_id} pairs source column {source_column}, which is not a column of entity {}",
                        relationship.source_entity
                    ),
                    Some(SubjectId::Relationship(*relationship_id)),
                ));
            }
            let target_ok = target_col.is_some()
                || target.is_some_and(|entity| entity.kind == EntityKind::ExternalPlaceholder);
            if !target_ok {
                diagnostics.push(Diagnostic::error(
                    codes::FK_UNKNOWN_TARGET_COLUMN,
                    format!(
                        "relationship {relationship_id} pairs target column {target_column}, which is not a column of entity {}",
                        relationship.target_entity
                    ),
                    Some(SubjectId::Relationship(*relationship_id)),
                ));
            }
            if pair_count > 1 {
                let dup_src = if use_hash {
                    !large_seen_src.insert(*source_column)
                } else {
                    relationship.column_pairs[..idx]
                        .iter()
                        .any(|(prev, _)| prev == source_column)
                };
                if dup_src {
                    diagnostics.push(Diagnostic::error(
                        codes::FK_DUPLICATE_COLUMN,
                        format!(
                            "relationship {relationship_id} pairs source column {source_column} twice"
                        ),
                        Some(SubjectId::Relationship(*relationship_id)),
                    ));
                }
                let dup_tgt = if use_hash {
                    !large_seen_tgt.insert(*target_column)
                } else {
                    relationship.column_pairs[..idx]
                        .iter()
                        .any(|(_, prev)| prev == target_column)
                };
                if dup_tgt {
                    diagnostics.push(Diagnostic::error(
                        codes::FK_DUPLICATE_COLUMN,
                        format!(
                            "relationship {relationship_id} pairs target column {target_column} twice"
                        ),
                        Some(SubjectId::Relationship(*relationship_id)),
                    ));
                }
            }
            if include_warnings
                && relationship.kind == RelationshipKind::ForeignKey
                && let (Some(src), Some(tgt)) = (source_col, target_col)
                && !are_fk_types_compatible(&src.normalized_type, &tgt.normalized_type)
            {
                diagnostics.push(Diagnostic::warning(
                    codes::FK_INCOMPATIBLE_COLUMN_TYPES,
                    format!(
                        "foreign-key relationship {relationship_id} pairs column {:?} ({:?}) with incompatible column {:?} ({:?})",
                        src.name, src.normalized_type, tgt.name, tgt.normalized_type
                    ),
                    Some(SubjectId::Relationship(*relationship_id)),
                ));
            }
        }
        // A composite FK keeps its pair order aligned with its backing
        // constraint; disagreeing arity or pair order means one of them drifted.
        if include_warnings
            && let Provenance::Imported {
                constraint: Some(constraint_id),
                ..
            } = &relationship.provenance
            && let Some(entity) = source
            && let Some(constraint) = entity.constraints.get(constraint_id)
            && let ConstraintKind::ForeignKey {
                ref_entity,
                ref_columns,
                ..
            } = &constraint.kind
        {
            if ref_columns.len() != relationship.column_pairs.len() {
                diagnostics.push(Diagnostic::warning(
                    codes::RELATIONSHIP_CONSTRAINT_ARITY_MISMATCH,
                    format!(
                        "relationship {relationship_id} has {} column pair(s) but its backing constraint {} has {} column(s)",
                        relationship.column_pairs.len(),
                        constraint_id,
                        ref_columns.len()
                    ),
                    Some(SubjectId::Relationship(*relationship_id)),
                ));
            } else if constraint.columns.len() == ref_columns.len() {
                let pairs_match = *ref_entity == relationship.target_entity
                    && relationship
                        .column_pairs
                        .iter()
                        .zip(constraint.columns.iter().zip(ref_columns.iter()))
                        .all(|((rel_src, rel_tgt), (con_src, con_tgt))| {
                            rel_src == con_src && rel_tgt == con_tgt
                        });
                if !pairs_match {
                    diagnostics.push(Diagnostic::warning(
                        codes::RELATIONSHIP_CONSTRAINT_PAIR_MISMATCH,
                        format!(
                            "relationship {relationship_id} column pairs disagree with backing foreign-key constraint {constraint_id}"
                        ),
                        Some(SubjectId::Relationship(*relationship_id)),
                    ));
                }
            }
        }
    }

    // Constraint-side checks: FK arity, non-empty columns, no duplicate
    // columns, and paired normalized type compatibility.
    for (entity_id, entity) in &diagram.entities {
        for (constraint_id, constraint) in &entity.constraints {
            if let ConstraintKind::ForeignKey {
                ref_entity,
                ref_columns,
                ..
            } = &constraint.kind
            {
                if constraint.columns.is_empty() && ref_columns.is_empty() {
                    diagnostics.push(Diagnostic::error(
                        codes::FK_EMPTY_COLUMN_PAIRS,
                        format!(
                            "foreign key {constraint_id} of entity {entity_id} has no column pairs"
                        ),
                        Some(SubjectId::Constraint(*constraint_id)),
                    ));
                }
                if constraint.columns.len() != ref_columns.len() {
                    diagnostics.push(Diagnostic::error(
                        codes::CONSTRAINT_FK_ARITY_MISMATCH,
                        format!(
                            "foreign key {constraint_id} of entity {entity_id} constrains {} column(s) but references {} column(s)",
                            constraint.columns.len(),
                            ref_columns.len()
                        ),
                        Some(SubjectId::Constraint(*constraint_id)),
                    ));
                }
                if constraint.columns.len() > 1 {
                    let use_hash = constraint.columns.len() > 8;
                    if use_hash {
                        large_seen_src.clear();
                    }
                    for (idx, col) in constraint.columns.iter().enumerate() {
                        let dup = if use_hash {
                            !large_seen_src.insert(*col)
                        } else {
                            constraint.columns[..idx].contains(col)
                        };
                        if dup {
                            diagnostics.push(Diagnostic::error(
                                codes::FK_DUPLICATE_COLUMN,
                                format!(
                                    "foreign key {constraint_id} of entity {entity_id} constrains column {col} twice"
                                ),
                                Some(SubjectId::Constraint(*constraint_id)),
                            ));
                        }
                    }
                }
                if ref_columns.len() > 1 {
                    let use_hash = ref_columns.len() > 8;
                    if use_hash {
                        large_seen_tgt.clear();
                    }
                    for (idx, col) in ref_columns.iter().enumerate() {
                        let dup = if use_hash {
                            !large_seen_tgt.insert(*col)
                        } else {
                            ref_columns[..idx].contains(col)
                        };
                        if dup {
                            diagnostics.push(Diagnostic::error(
                                codes::FK_DUPLICATE_COLUMN,
                                format!(
                                    "foreign key {constraint_id} of entity {entity_id} references column {col} twice"
                                ),
                                Some(SubjectId::Constraint(*constraint_id)),
                            ));
                        }
                    }
                }
                if include_warnings && let Some(target_entity) = diagram.entities.get(ref_entity) {
                    for (src_id, tgt_id) in constraint.columns.iter().zip(ref_columns.iter()) {
                        if let (Some(src), Some(tgt)) = (
                            entity.column_data.get(src_id),
                            target_entity.column_data.get(tgt_id),
                        ) && !are_fk_types_compatible(&src.normalized_type, &tgt.normalized_type)
                        {
                            diagnostics.push(Diagnostic::warning(
                                codes::FK_INCOMPATIBLE_COLUMN_TYPES,
                                format!(
                                    "foreign key {constraint_id} of entity {entity_id} pairs column {:?} ({:?}) with incompatible column {:?} ({:?})",
                                    src.name, src.normalized_type, tgt.name, tgt.normalized_type
                                ),
                                Some(SubjectId::Constraint(*constraint_id)),
                            ));
                        }
                    }
                }
            }
        }
    }

    // Column ordinals must be strictly increasing in canonical order; the
    // explicit vector is the display/DDL order, so a monotonicity violation
    // means the vector and the ordinals disagree.
    if include_warnings {
        for (entity_id, entity) in &diagram.entities {
            let mut prev_ordinal: Option<u32> = None;
            for column_id in &entity.columns {
                let current = entity.column_data.get(column_id).map(|c| c.ordinal);
                if let (Some(left), Some(right)) = (prev_ordinal, current)
                    && left >= right
                {
                    diagnostics.push(Diagnostic::warning(
                        codes::COLUMN_ORDINAL_ORDER,
                        format!(
                            "entity {entity_id} column ordinals are not strictly increasing at column {column_id}"
                        ),
                        Some(SubjectId::Entity(*entity_id)),
                    ));
                    break;
                }
                prev_ordinal = current;
            }
        }
    }
}

/// Area-graph checks: the parent graph must be acyclic, membership lists
/// must not repeat a member, and the one-primary-group policy holds.
pub fn check_areas(diagram: &Diagram) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();
    check_areas_into(diagram, true, &mut diagnostics);
    diagnostics
}

fn check_areas_into(diagram: &Diagram, include_warnings: bool, diagnostics: &mut Vec<Diagnostic>) {
    if diagram.areas.is_empty() {
        return;
    }

    // Out-degree is one (a single optional parent), so cycle detection is a
    // parent-chain walk per unvisited area with in-stack marking.
    let mut state: BTreeMap<AreaId, u8> = BTreeMap::new();
    const UNVISITED: u8 = 0;
    const IN_STACK: u8 = 1;
    const DONE: u8 = 2;
    let mut path: Vec<AreaId> = Vec::new();
    for area_id in diagram.areas.keys() {
        if state.get(area_id).copied().unwrap_or(UNVISITED) != UNVISITED {
            continue;
        }
        path.clear();
        let mut current = Some(*area_id);
        while let Some(id) = current {
            let entered = state.entry(id).or_insert(UNVISITED);
            if *entered == IN_STACK {
                diagnostics.push(Diagnostic::error(
                    codes::AREA_CYCLE,
                    format!("area {id} is part of a parent cycle; area nesting must form a forest"),
                    Some(SubjectId::Area(id)),
                ));
                break;
            }
            if *entered == DONE {
                break;
            }
            *entered = IN_STACK;
            path.push(id);
            current = diagram.areas.get(&id).and_then(|area| area.parent);
        }
        for &id in &path {
            state.insert(id, DONE);
        }
    }

    if include_warnings {
        let mut membership: BTreeMap<EntityId, usize> = BTreeMap::new();
        let mut seen_members: HashSet<EntityId> = HashSet::new();
        for (area_id, area) in &diagram.areas {
            seen_members.clear();
            for member in &area.members {
                if !seen_members.insert(*member) {
                    diagnostics.push(Diagnostic::warning(
                        codes::DUPLICATE_AREA_MEMBER,
                        format!("area {area_id} lists entity {member} as a member twice"),
                        Some(SubjectId::Area(*area_id)),
                    ));
                }
                *membership.entry(*member).or_insert(0) += 1;
            }
        }
        for (entity_id, count) in &membership {
            if *count > 1 {
                diagnostics.push(Diagnostic::warning(
                    codes::ENTITY_MULTIPLE_AREA_MEMBERSHIP,
                    format!(
                        "entity {entity_id} belongs to {count} areas; the policy is one primary group"
                    ),
                    Some(SubjectId::Entity(*entity_id)),
                ));
            }
        }
    }
}

/// Coordinate bounds: every stored position, size and rectangle must sit in
/// the representable fixed-point range, and sizes must not be negative.
pub fn check_coordinates(diagram: &Diagram) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();
    check_coordinates_into(diagram, &mut diagnostics);
    diagnostics
}

fn check_coordinates_into(diagram: &Diagram, diagnostics: &mut Vec<Diagnostic>) {
    let check_point = |diagnostics: &mut Vec<Diagnostic>,
                       point: crate::coords::Point,
                       subject: SubjectId,
                       what: &str| {
        if !point.x.is_in_range() || !point.y.is_in_range() {
            diagnostics.push(Diagnostic::error(
                codes::COORDINATE_OUT_OF_RANGE,
                format!(
                    "{what} carries a coordinate outside the representable range of ±{} logical px",
                    LogicalPx::MAX_LOGICAL_PX
                ),
                Some(subject),
            ));
        }
    };
    let check_size = |diagnostics: &mut Vec<Diagnostic>,
                      size: crate::coords::Size,
                      subject: SubjectId,
                      what: &str| {
        if !size.w.is_in_range() || !size.h.is_in_range() {
            diagnostics.push(Diagnostic::error(
                codes::COORDINATE_OUT_OF_RANGE,
                format!(
                    "{what} carries a size outside the representable range of ±{} logical px",
                    LogicalPx::MAX_LOGICAL_PX
                ),
                Some(subject),
            ));
        }
        if size.w.0 < 0 || size.h.0 < 0 {
            diagnostics.push(Diagnostic::error(
                codes::NEGATIVE_SIZE,
                format!("{what} carries a negative size; extents must be non-negative"),
                Some(subject),
            ));
        }
    };
    let check_rect = |diagnostics: &mut Vec<Diagnostic>,
                      rect: crate::coords::Rect,
                      subject: SubjectId,
                      what: &str| {
        check_point(diagnostics, rect.origin, subject, what);
        check_size(diagnostics, rect.size, subject, what);
    };

    let layout = &diagram.layout;
    for (entity_id, point) in &layout.positions {
        check_point(
            diagnostics,
            *point,
            SubjectId::Entity(*entity_id),
            "entity position",
        );
    }
    for (entity_id, size) in &layout.sizes {
        check_size(
            diagnostics,
            *size,
            SubjectId::Entity(*entity_id),
            "entity size",
        );
    }
    for (relationship_id, waypoints) in &layout.edge_waypoints {
        for point in waypoints {
            check_point(
                diagnostics,
                *point,
                SubjectId::Relationship(*relationship_id),
                "edge waypoint",
            );
        }
    }
    for (area_id, area) in &diagram.areas {
        check_rect(
            diagnostics,
            area.rect,
            SubjectId::Area(*area_id),
            "area rectangle",
        );
    }
    for (note_id, note) in &diagram.notes {
        check_rect(
            diagnostics,
            note.rect,
            SubjectId::Note(*note_id),
            "note rectangle",
        );
        if !note.style.font_size.is_in_range() {
            diagnostics.push(Diagnostic::error(
                codes::COORDINATE_OUT_OF_RANGE,
                format!(
                    "note font size carries a coordinate outside the representable range of ±{} logical px",
                    LogicalPx::MAX_LOGICAL_PX
                ),
                Some(SubjectId::Note(*note_id)),
            ));
        } else if note.style.font_size.0 <= 0 {
            diagnostics.push(Diagnostic::error(
                codes::INVALID_FONT_SIZE,
                "note font size must be strictly positive",
                Some(SubjectId::Note(*note_id)),
            ));
        }
    }
}

/// Unknown type names: a column whose normalized base type is neither a
/// builtin of the diagram's dialect nor a custom type declared in the
/// diagram. Such a column cannot be emitted as DDL without guessing, so it
/// is reported per the "no silent reinterpretation of unknown types" rule.
pub fn check_types(diagram: &Diagram) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();
    check_types_into(diagram, &mut diagnostics);
    diagnostics
}

fn check_types_into(diagram: &Diagram, diagnostics: &mut Vec<Diagnostic>) {
    let policy = diagram.dialect.identifier_policy();
    let custom_type_names: HashSet<Cow<'_, str>> = if diagram.custom_types.is_empty() {
        HashSet::new()
    } else {
        diagram
            .custom_types
            .values()
            .map(|custom_type| policy.fold_cow(&custom_type.name))
            .collect()
    };
    for (entity_id, entity) in &diagram.entities {
        for column_id in &entity.columns {
            let Some(column) = entity.column_data.get(column_id) else {
                continue;
            };
            let base = base_type_name(&column.normalized_type);
            if diagram.dialect.is_known_builtin_type(base) {
                continue;
            }
            let declared =
                !custom_type_names.is_empty() && custom_type_names.contains(&policy.fold_cow(base));
            if !declared {
                diagnostics.push(Diagnostic::warning(
                    codes::UNKNOWN_TYPE,
                    format!(
                        "column {} of entity {entity_id} has type {:?}, which is neither a builtin {} type nor a declared custom type",
                        column_id,
                        column.normalized_type,
                        diagram.dialect.display_name()
                    ),
                    Some(SubjectId::Column(*column_id)),
                ));
            }
        }
    }
}

/// Strips type arguments and array markers: `varchar(50)` → `varchar`,
/// `integer[]` → `integer`.
fn base_type_name(normalized_type: &str) -> &str {
    let base = normalized_type.split('(').next().unwrap_or(normalized_type);
    base.trim().trim_end_matches("[]").trim()
}

/// Broad SQL type family for foreign-key compatibility warnings (Spec §4).
#[derive(Copy, Clone, PartialEq, Eq)]
enum FkTypeFamily {
    Integer,
    Decimal,
    Float,
    String,
    Binary,
    Boolean,
    Uuid,
    Date,
    Time,
    Timestamp,
    Json,
}

fn fk_type_family(base_lower: &str) -> Option<FkTypeFamily> {
    match base_lower {
        "tinyint" | "smallint" | "mediumint" | "int" | "int2" | "int4" | "int8" | "int16"
        | "int32" | "int64" | "int128" | "int256" | "uint8" | "uint16" | "uint32" | "uint64"
        | "uint128" | "uint256" | "integer" | "bigint" | "serial" | "smallserial" | "bigserial"
        | "year" => Some(FkTypeFamily::Integer),
        "decimal" | "dec" | "numeric" | "fixed" | "money" | "smallmoney" => {
            Some(FkTypeFamily::Decimal)
        }
        "real" | "float" | "float32" | "float64" | "double" | "double precision" => {
            Some(FkTypeFamily::Float)
        }
        "char" | "character" | "bpchar" | "nchar" | "varchar" | "character varying"
        | "nvarchar" | "text" | "ntext" | "tinytext" | "mediumtext" | "longtext" | "string"
        | "fixedstring" | "sysname" => Some(FkTypeFamily::String),
        "binary" | "varbinary" | "bytea" | "blob" | "tinyblob" | "mediumblob" | "longblob"
        | "image" => Some(FkTypeFamily::Binary),
        "bool" | "boolean" | "bit" => Some(FkTypeFamily::Boolean),
        "uuid" | "uniqueidentifier" => Some(FkTypeFamily::Uuid),
        "date" | "date32" => Some(FkTypeFamily::Date),
        "time" | "timetz" => Some(FkTypeFamily::Time),
        "timestamp" | "timestamptz" | "datetime" | "datetime2" | "datetime64" | "smalldatetime"
        | "datetimeoffset" => Some(FkTypeFamily::Timestamp),
        "json" | "jsonb" => Some(FkTypeFamily::Json),
        _ => None,
    }
}

fn fk_type_family_ignore_ascii_case(base: &str) -> Option<FkTypeFamily> {
    if base.is_empty() || base.len() > 32 || !base.is_ascii() {
        return None;
    }
    let mut buf = [0_u8; 32];
    for (dst, src) in buf.iter_mut().zip(base.bytes()) {
        *dst = src.to_ascii_lowercase();
    }
    let lowered = std::str::from_utf8(&buf[..base.len()]).expect("ASCII bytes are valid UTF-8");
    fk_type_family(lowered)
}

/// True when two normalized column types belong to the same compatible family
/// (or match identically after stripping parameters and lowercasing).
fn are_fk_types_compatible(source_type: &str, target_type: &str) -> bool {
    let a = base_type_name(source_type);
    let b = base_type_name(target_type);
    if a.eq_ignore_ascii_case(b) {
        return true;
    }
    match (
        fk_type_family_ignore_ascii_case(a),
        fk_type_family_ignore_ascii_case(b),
    ) {
        (Some(fa), Some(fb)) => fa == fb,
        _ => false,
    }
}

/// Text-length budgets. Serialization and the protocol have real limits;
/// text over them would fail downstream, so it fails here with a precise
/// subject instead.
pub fn check_text_bounds(diagram: &Diagram) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();
    check_text_bounds_into(diagram, &mut diagnostics);
    diagnostics
}

fn check_text_bounds_into(diagram: &Diagram, diagnostics: &mut Vec<Diagnostic>) {
    fn name(diagnostics: &mut Vec<Diagnostic>, text: &str, subject: SubjectId, what: &str) {
        if text.len() > MAX_NAME_BYTES {
            diagnostics.push(Diagnostic::error(
                codes::NAME_TOO_LONG,
                format!(
                    "{what} name is {} bytes, over the {MAX_NAME_BYTES}-byte limit",
                    text.len()
                ),
                Some(subject),
            ));
        }
    }
    fn text(
        diagnostics: &mut Vec<Diagnostic>,
        text: &str,
        limit: usize,
        code: &'static str,
        subject: SubjectId,
        what: &str,
    ) {
        if text.len() > limit {
            diagnostics.push(Diagnostic::error(
                code,
                format!(
                    "{what} is {} bytes, over the {limit}-byte limit",
                    text.len()
                ),
                Some(subject),
            ));
        }
    }

    name(
        diagnostics,
        &diagram.name,
        SubjectId::Diagram(diagram.id),
        "diagram",
    );
    for (source_id, source) in &diagram.sources {
        text(
            diagnostics,
            &source.engine,
            MAX_NAME_BYTES,
            codes::TEXT_TOO_LARGE,
            SubjectId::Source(*source_id),
            "source engine",
        );
        text(
            diagnostics,
            &source.catalog,
            MAX_NAME_BYTES,
            codes::TEXT_TOO_LARGE,
            SubjectId::Source(*source_id),
            "source catalog",
        );
        if let Some(connection_ref) = &source.connection_ref {
            text(
                diagnostics,
                connection_ref,
                MAX_NAME_BYTES,
                codes::TEXT_TOO_LARGE,
                SubjectId::Source(*source_id),
                "source connection_ref",
            );
        }
    }
    for (schema_id, schema) in &diagram.schemas {
        name(
            diagnostics,
            &schema.name,
            SubjectId::Schema(*schema_id),
            "schema",
        );
        text(
            diagnostics,
            schema.comment.as_deref().unwrap_or(""),
            MAX_COMMENT_BYTES,
            codes::TEXT_TOO_LARGE,
            SubjectId::Schema(*schema_id),
            "schema comment",
        );
    }
    for (entity_id, entity) in &diagram.entities {
        name(
            diagnostics,
            &entity.name,
            SubjectId::Entity(*entity_id),
            "entity",
        );
        text(
            diagnostics,
            entity.comment.as_deref().unwrap_or(""),
            MAX_COMMENT_BYTES,
            codes::TEXT_TOO_LARGE,
            SubjectId::Entity(*entity_id),
            "entity comment",
        );
        text(
            diagnostics,
            entity.definition.as_deref().unwrap_or(""),
            MAX_DEFINITION_BYTES,
            codes::TEXT_TOO_LARGE,
            SubjectId::Entity(*entity_id),
            "entity definition",
        );
        if let Some(identity) = &entity.source_identity {
            text(
                diagnostics,
                &identity.qualified_name,
                MAX_IDENTIFIER_PATH_BYTES,
                codes::TEXT_TOO_LARGE,
                SubjectId::Entity(*entity_id),
                "entity source qualified_name",
            );
            if let Some(object_ref) = &identity.object_ref {
                text(
                    diagnostics,
                    object_ref,
                    MAX_IDENTIFIER_PATH_BYTES,
                    codes::TEXT_TOO_LARGE,
                    SubjectId::Entity(*entity_id),
                    "entity source object_ref",
                );
            }
        }
        for (column_id, column) in &entity.column_data {
            name(
                diagnostics,
                &column.name,
                SubjectId::Column(*column_id),
                "column",
            );
            text(
                diagnostics,
                &column.normalized_type,
                MAX_NAME_BYTES,
                codes::TEXT_TOO_LARGE,
                SubjectId::Column(*column_id),
                "column normalized_type",
            );
            text(
                diagnostics,
                &column.raw_type,
                MAX_EXPRESSION_BYTES,
                codes::TEXT_TOO_LARGE,
                SubjectId::Column(*column_id),
                "column raw_type",
            );
            if let Some(collation) = &column.collation {
                text(
                    diagnostics,
                    collation,
                    MAX_NAME_BYTES,
                    codes::TEXT_TOO_LARGE,
                    SubjectId::Column(*column_id),
                    "column collation",
                );
            }
            if let Some(default) = &column.default {
                let expr = match default {
                    DefaultExpr::Literal(s) | DefaultExpr::Expression(s) => s.as_str(),
                };
                text(
                    diagnostics,
                    expr,
                    MAX_EXPRESSION_BYTES,
                    codes::TEXT_TOO_LARGE,
                    SubjectId::Column(*column_id),
                    "column default",
                );
            }
            text(
                diagnostics,
                column.comment.as_deref().unwrap_or(""),
                MAX_COMMENT_BYTES,
                codes::TEXT_TOO_LARGE,
                SubjectId::Column(*column_id),
                "column comment",
            );
        }
        for (constraint_id, constraint) in &entity.constraints {
            if let Some(constraint_name) = &constraint.name {
                name(
                    diagnostics,
                    constraint_name,
                    SubjectId::Constraint(*constraint_id),
                    "constraint",
                );
            }
            text(
                diagnostics,
                constraint.expression.as_deref().unwrap_or(""),
                MAX_EXPRESSION_BYTES,
                codes::TEXT_TOO_LARGE,
                SubjectId::Constraint(*constraint_id),
                "constraint expression",
            );
        }
        for (index_id, index) in &entity.indexes {
            name(
                diagnostics,
                &index.name,
                SubjectId::Index(*index_id),
                "index",
            );
            if let Some(method) = &index.method {
                text(
                    diagnostics,
                    method,
                    MAX_NAME_BYTES,
                    codes::TEXT_TOO_LARGE,
                    SubjectId::Index(*index_id),
                    "index method",
                );
            }
            for key in &index.keys {
                if let Some(expr) = &key.expression {
                    text(
                        diagnostics,
                        expr,
                        MAX_EXPRESSION_BYTES,
                        codes::TEXT_TOO_LARGE,
                        SubjectId::Index(*index_id),
                        "index key expression",
                    );
                }
            }
            text(
                diagnostics,
                index.predicate.as_deref().unwrap_or(""),
                MAX_EXPRESSION_BYTES,
                codes::TEXT_TOO_LARGE,
                SubjectId::Index(*index_id),
                "index predicate",
            );
            if index.vendor_properties.len() > MAX_ENTRIES_PER_NAMESPACE {
                diagnostics.push(Diagnostic::error(
                    codes::TEXT_TOO_LARGE,
                    format!(
                        "index vendor_properties has {} entries, over the {MAX_ENTRIES_PER_NAMESPACE}-entry limit",
                        index.vendor_properties.len()
                    ),
                    Some(SubjectId::Index(*index_id)),
                ));
            }
            for (k, v) in &index.vendor_properties {
                text(
                    diagnostics,
                    k,
                    MAX_NAME_BYTES,
                    codes::TEXT_TOO_LARGE,
                    SubjectId::Index(*index_id),
                    "index vendor property key",
                );
                text(
                    diagnostics,
                    v,
                    MAX_EXPRESSION_BYTES,
                    codes::TEXT_TOO_LARGE,
                    SubjectId::Index(*index_id),
                    "index vendor property value",
                );
            }
        }
    }
    for (relationship_id, relationship) in &diagram.relationships {
        if let Some(constraint_name) = &relationship.constraint_name {
            name(
                diagnostics,
                constraint_name,
                SubjectId::Relationship(*relationship_id),
                "relationship constraint",
            );
        }
    }
    for (type_id, custom_type) in &diagram.custom_types {
        name(
            diagnostics,
            &custom_type.name,
            SubjectId::Type(*type_id),
            "custom type",
        );
        text(
            diagnostics,
            custom_type.definition.as_deref().unwrap_or(""),
            MAX_DEFINITION_BYTES,
            codes::TEXT_TOO_LARGE,
            SubjectId::Type(*type_id),
            "custom type definition",
        );
    }
    for (area_id, area) in &diagram.areas {
        name(diagnostics, &area.name, SubjectId::Area(*area_id), "area");
    }
    for (note_id, note) in &diagram.notes {
        text(
            diagnostics,
            &note.text,
            MAX_NOTE_TEXT_BYTES,
            codes::TEXT_TOO_LARGE,
            SubjectId::Note(*note_id),
            "note text",
        );
    }
}

/// Extension limits, re-verified defensively. The bag enforces these on
/// every write and on deserialization, so tripping here would mean the bag
/// was mutated through a path that skipped enforcement.
pub fn check_extensions(diagram: &Diagram) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();
    check_extensions_into(diagram, &mut diagnostics);
    diagnostics
}

fn check_extensions_into(diagram: &Diagram, diagnostics: &mut Vec<Diagnostic>) {
    let bag = &diagram.extensions;
    if bag.total_bytes() > MAX_TOTAL_BYTES
        || bag.namespace_count() > MAX_NAMESPACES
        || bag.entry_count() > MAX_NAMESPACES * MAX_ENTRIES_PER_NAMESPACE
    {
        diagnostics.push(Diagnostic::error(
            codes::EXTENSION_LIMIT_EXCEEDED,
            format!(
                "extensions exceed a documented limit ({} bytes, {} namespaces; limits: {MAX_TOTAL_BYTES} bytes, {MAX_NAMESPACES} namespaces, {MAX_VALUE_BYTES} bytes per value, {MAX_ENTRIES_PER_NAMESPACE} entries per namespace)",
                bag.total_bytes(),
                bag.namespace_count()
            ),
            Some(SubjectId::Diagram(diagram.id)),
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_type_name_strips_arguments_and_arrays() {
        assert_eq!(base_type_name("varchar(50)"), "varchar");
        assert_eq!(base_type_name("integer[]"), "integer");
        assert_eq!(base_type_name("numeric(10, 2)"), "numeric");
        assert_eq!(base_type_name("text"), "text");
    }

    #[test]
    fn validate_errors_matches_filtered_validate_exactly() {
        let mut d = Diagram::new(
            DiagramId::from(uuid::Uuid::from_u128(1)),
            "d",
            crate::dialect::Dialect::Postgres,
        );
        // Add a warning (stale layout entry) and an error (nil entity id).
        d.layout.positions.insert(
            EntityId::from(uuid::Uuid::from_u128(99)),
            crate::coords::Point::ORIGIN,
        );
        d.areas.insert(
            AreaId::from(uuid::Uuid::from_u128(10)),
            crate::document::Area {
                id: AreaId::from(uuid::Uuid::from_u128(10)),
                name: "a".to_string(),
                color: crate::document::Rgba8::NEUTRAL,
                rect: crate::coords::Rect::new(
                    crate::coords::Point::ORIGIN,
                    crate::coords::Size::new(LogicalPx(-16), LogicalPx(16)),
                ),
                parent: None,
                members: vec![],
                collapsed: false,
            },
        );
        let full = validate(&d);
        let expected: Vec<Diagnostic> = full
            .iter()
            .filter(|diag| diag.severity == Severity::Error)
            .cloned()
            .collect();
        assert!(full.iter().any(|diag| diag.severity == Severity::Warning));
        assert!(!expected.is_empty());
        assert_eq!(validate_errors(&d), expected);
    }
}
