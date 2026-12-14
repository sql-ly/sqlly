//! Conversions between `wire::Document` (and its record messages) and the
//! canonical `sqlly-diagram-model` types.
//!
//! Encoding goes from `&model` references (the room owns the state, encoding
//! must not clone it) and is fallible only on structurally impossible model
//! values — out-of-range coordinates, oversized extensions. Decoding is
//! fallible with [`ProtocolError`](crate::ProtocolError) on every invalid wire
//! payload: wrong UUID lengths, unknown enum values, duplicate map keys,
//! entry/record id mismatches, missing entry payloads.
//!
//! Canonicality: model maps are `BTreeMap`s, so encoders emit entry lists
//! sorted by ID bytes and decoders rebuild maps (re-sorting anything a
//! foreign sender sent unsorted). Re-encoding a decoded document therefore
//! reproduces the canonical byte order the engine hashes.

use crate::convert::ids::{
    decode_coord, decode_id, decode_rgba, encode_id, encode_rgba, enum_from_raw,
};
use crate::error::{ProtocolError, Result};
use crate::wire;
use sqlly_diagram_model as model;
// These records are not re-exported at the model root yet; the module paths
// are public and stable.
use sqlly_diagram_model::document::{Area, Column, GenerationKind};

// ---------------------------------------------------------------------------
// Enum mappings
// ---------------------------------------------------------------------------

pub(crate) fn dialect_to_wire(value: model::Dialect) -> wire::Dialect {
    match value {
        model::Dialect::SqlServer => wire::Dialect::SqlServer,
        model::Dialect::Postgres => wire::Dialect::Postgres,
        model::Dialect::MySql => wire::Dialect::Mysql,
        model::Dialect::MariaDb => wire::Dialect::Mariadb,
        model::Dialect::Sqlite => wire::Dialect::Sqlite,
        model::Dialect::CockroachDb => wire::Dialect::CockroachDb,
        model::Dialect::ClickHouse => wire::Dialect::ClickHouse,
    }
}

pub(crate) fn dialect_from_wire(raw: i32, field: &'static str) -> Result<model::Dialect> {
    match enum_from_raw::<wire::Dialect>(raw, field)? {
        wire::Dialect::SqlServer => Ok(model::Dialect::SqlServer),
        wire::Dialect::Postgres => Ok(model::Dialect::Postgres),
        wire::Dialect::Mysql => Ok(model::Dialect::MySql),
        wire::Dialect::Mariadb => Ok(model::Dialect::MariaDb),
        wire::Dialect::Sqlite => Ok(model::Dialect::Sqlite),
        wire::Dialect::CockroachDb => Ok(model::Dialect::CockroachDb),
        wire::Dialect::ClickHouse => Ok(model::Dialect::ClickHouse),
        // `enum_from_raw` rejects the sentinel before this match runs.
        wire::Dialect::Unspecified => Err(ProtocolError::UnknownEnumValue { field, value: 0 }),
    }
}

pub(crate) fn entity_kind_to_wire(value: model::EntityKind) -> wire::EntityKind {
    match value {
        model::EntityKind::Table => wire::EntityKind::Table,
        model::EntityKind::View => wire::EntityKind::View,
        model::EntityKind::MaterializedView => wire::EntityKind::MaterializedView,
        model::EntityKind::ExternalPlaceholder => wire::EntityKind::ExternalPlaceholder,
    }
}

pub(crate) fn entity_kind_from_wire(raw: i32, field: &'static str) -> Result<model::EntityKind> {
    Ok(match enum_from_raw::<wire::EntityKind>(raw, field)? {
        wire::EntityKind::Table => model::EntityKind::Table,
        wire::EntityKind::View => model::EntityKind::View,
        wire::EntityKind::MaterializedView => model::EntityKind::MaterializedView,
        wire::EntityKind::ExternalPlaceholder => model::EntityKind::ExternalPlaceholder,
        wire::EntityKind::Unspecified => {
            return Err(ProtocolError::UnknownEnumValue { field, value: 0 });
        }
    })
}

pub(crate) fn relationship_kind_to_wire(value: model::RelationshipKind) -> wire::RelationshipKind {
    match value {
        model::RelationshipKind::ForeignKey => wire::RelationshipKind::ForeignKey,
        model::RelationshipKind::Dependency => wire::RelationshipKind::Dependency,
        model::RelationshipKind::Logical => wire::RelationshipKind::Logical,
    }
}

pub(crate) fn relationship_kind_from_wire(
    raw: i32,
    field: &'static str,
) -> Result<model::RelationshipKind> {
    Ok(match enum_from_raw::<wire::RelationshipKind>(raw, field)? {
        wire::RelationshipKind::ForeignKey => model::RelationshipKind::ForeignKey,
        wire::RelationshipKind::Dependency => model::RelationshipKind::Dependency,
        wire::RelationshipKind::Logical => model::RelationshipKind::Logical,
        wire::RelationshipKind::Unspecified => {
            return Err(ProtocolError::UnknownEnumValue { field, value: 0 });
        }
    })
}

pub(crate) fn cardinality_to_wire(value: model::Cardinality) -> wire::Cardinality {
    match value {
        model::Cardinality::OneToOne => wire::Cardinality::OneToOne,
        model::Cardinality::OneToMany => wire::Cardinality::OneToMany,
        model::Cardinality::ManyToOne => wire::Cardinality::ManyToOne,
        model::Cardinality::ManyToMany => wire::Cardinality::ManyToMany,
    }
}

pub(crate) fn cardinality_from_wire(raw: i32, field: &'static str) -> Result<model::Cardinality> {
    Ok(match enum_from_raw::<wire::Cardinality>(raw, field)? {
        wire::Cardinality::OneToOne => model::Cardinality::OneToOne,
        wire::Cardinality::OneToMany => model::Cardinality::OneToMany,
        wire::Cardinality::ManyToOne => model::Cardinality::ManyToOne,
        wire::Cardinality::ManyToMany => model::Cardinality::ManyToMany,
        wire::Cardinality::Unspecified => {
            return Err(ProtocolError::UnknownEnumValue { field, value: 0 });
        }
    })
}

/// `Option<ReferentialAction>` — the wire field is `optional`, so `None`
/// stays absent and the zero sentinel also reads as the model's `None`.
pub(crate) fn referential_action_to_wire(value: Option<model::ReferentialAction>) -> Option<i32> {
    value.map(|action| match action {
        model::ReferentialAction::NoAction => wire::ReferentialAction::NoAction as i32,
        model::ReferentialAction::Restrict => wire::ReferentialAction::Restrict as i32,
        model::ReferentialAction::Cascade => wire::ReferentialAction::Cascade as i32,
        model::ReferentialAction::SetNull => wire::ReferentialAction::SetNull as i32,
        model::ReferentialAction::SetDefault => wire::ReferentialAction::SetDefault as i32,
    })
}

pub(crate) fn referential_action_from_wire(
    raw: Option<i32>,
    field: &'static str,
) -> Result<Option<model::ReferentialAction>> {
    match raw {
        None | Some(0) => Ok(None),
        Some(value) => Ok(Some(
            match enum_from_raw::<wire::ReferentialAction>(value, field)? {
                wire::ReferentialAction::NoAction => model::ReferentialAction::NoAction,
                wire::ReferentialAction::Restrict => model::ReferentialAction::Restrict,
                wire::ReferentialAction::Cascade => model::ReferentialAction::Cascade,
                wire::ReferentialAction::SetNull => model::ReferentialAction::SetNull,
                wire::ReferentialAction::SetDefault => model::ReferentialAction::SetDefault,
                wire::ReferentialAction::Unspecified => {
                    return Err(ProtocolError::UnknownEnumValue { field, value });
                }
            },
        )),
    }
}

pub(crate) fn custom_type_kind_to_wire(value: model::CustomTypeKind) -> wire::CustomTypeKind {
    match value {
        model::CustomTypeKind::Enum => wire::CustomTypeKind::Enum,
        model::CustomTypeKind::Domain => wire::CustomTypeKind::Domain,
        model::CustomTypeKind::Composite => wire::CustomTypeKind::Composite,
        model::CustomTypeKind::Opaque => wire::CustomTypeKind::Opaque,
    }
}

pub(crate) fn custom_type_kind_from_wire(
    raw: i32,
    field: &'static str,
) -> Result<model::CustomTypeKind> {
    Ok(match enum_from_raw::<wire::CustomTypeKind>(raw, field)? {
        wire::CustomTypeKind::Enum => model::CustomTypeKind::Enum,
        wire::CustomTypeKind::Domain => model::CustomTypeKind::Domain,
        wire::CustomTypeKind::Composite => model::CustomTypeKind::Composite,
        wire::CustomTypeKind::Opaque => model::CustomTypeKind::Opaque,
        wire::CustomTypeKind::Unspecified => {
            return Err(ProtocolError::UnknownEnumValue { field, value: 0 });
        }
    })
}

pub(crate) fn constraint_kind_to_wire(value: &model::ConstraintKind) -> wire::ConstraintKind {
    match value {
        model::ConstraintKind::PrimaryKey => wire::ConstraintKind::PrimaryKey,
        model::ConstraintKind::ForeignKey { .. } => wire::ConstraintKind::ForeignKey,
        model::ConstraintKind::Unique => wire::ConstraintKind::Unique,
        model::ConstraintKind::Check => wire::ConstraintKind::Check,
    }
}

/// Zero sentinel maps to `None` (the model wraps `SortDirection` in `Option`
/// for "engine default").
pub(crate) fn sort_direction_to_wire(value: Option<model::SortDirection>) -> i32 {
    match value {
        None => 0,
        Some(model::SortDirection::Asc) => wire::SortDirection::Asc as i32,
        Some(model::SortDirection::Desc) => wire::SortDirection::Desc as i32,
    }
}

pub(crate) fn sort_direction_from_wire(
    raw: i32,
    field: &'static str,
) -> Result<Option<model::SortDirection>> {
    Ok(match raw {
        // Absent on the wire is the model's `None`: prost does not serialize
        // a zero-valued implicit-presence enum, so `None` and `0` arrive as
        // the same thing and both mean "engine default".
        0 => None,
        raw => Some(match enum_from_raw::<wire::SortDirection>(raw, field)? {
            wire::SortDirection::Asc => model::SortDirection::Asc,
            wire::SortDirection::Desc => model::SortDirection::Desc,
            // `enum_from_raw` rejects the sentinel before this arm runs.
            wire::SortDirection::Unspecified => {
                return Err(ProtocolError::UnknownEnumValue { field, value: raw });
            }
        }),
    })
}

/// `Option<GenerationKind>`; the model's `Computed { stored }` payload maps to
/// the stored/virtual enum values.
pub(crate) fn generation_to_wire(value: Option<GenerationKind>) -> i32 {
    match value {
        None => 0,
        Some(GenerationKind::Identity) => wire::GenerationKind::Identity as i32,
        Some(GenerationKind::GeneratedAlways) => wire::GenerationKind::GeneratedAlways as i32,
        Some(GenerationKind::Computed { stored: true }) => {
            wire::GenerationKind::ComputedStored as i32
        }
        Some(GenerationKind::Computed { stored: false }) => {
            wire::GenerationKind::ComputedVirtual as i32
        }
    }
}

pub(crate) fn generation_from_wire(
    raw: i32,
    field: &'static str,
) -> Result<Option<GenerationKind>> {
    Ok(match raw {
        // Absent on the wire is the model's `None`: prost does not serialize
        // a zero-valued implicit-presence enum, so `None` and `0` arrive as
        // the same thing and both mean "not a generated column".
        0 => None,
        raw => Some(match enum_from_raw::<wire::GenerationKind>(raw, field)? {
            wire::GenerationKind::Identity => GenerationKind::Identity,
            wire::GenerationKind::GeneratedAlways => GenerationKind::GeneratedAlways,
            wire::GenerationKind::ComputedStored => GenerationKind::Computed { stored: true },
            wire::GenerationKind::ComputedVirtual => GenerationKind::Computed { stored: false },
            // `enum_from_raw` rejects the sentinel before this arm runs.
            wire::GenerationKind::Unspecified => {
                return Err(ProtocolError::UnknownEnumValue { field, value: raw });
            }
        }),
    })
}

pub(crate) fn name_comparison_to_wire(value: model::NameComparison) -> i32 {
    match value {
        model::NameComparison::CaseSensitive => wire::NameComparison::CaseSensitive as i32,
        model::NameComparison::CaseInsensitive => wire::NameComparison::CaseInsensitive as i32,
        model::NameComparison::CaseInsensitiveAccentInsensitive => {
            wire::NameComparison::CaseInsensitiveAccentInsensitive as i32
        }
    }
}

pub(crate) fn name_comparison_from_wire(
    raw: i32,
    field: &'static str,
) -> Result<model::NameComparison> {
    Ok(match enum_from_raw::<wire::NameComparison>(raw, field)? {
        wire::NameComparison::CaseSensitive => model::NameComparison::CaseSensitive,
        wire::NameComparison::CaseInsensitive => model::NameComparison::CaseInsensitive,
        wire::NameComparison::CaseInsensitiveAccentInsensitive => {
            model::NameComparison::CaseInsensitiveAccentInsensitive
        }
        wire::NameComparison::Unspecified => {
            return Err(ProtocolError::UnknownEnumValue { field, value: 0 });
        }
    })
}

// ---------------------------------------------------------------------------
// Geometry
// ---------------------------------------------------------------------------

impl TryFrom<&model::Point> for wire::Point {
    type Error = ProtocolError;

    fn try_from(value: &model::Point) -> Result<Self> {
        Ok(Self {
            x: coord_to_wire(value.x.0, "x")?,
            y: coord_to_wire(value.y.0, "y")?,
        })
    }
}

impl TryFrom<wire::Point> for model::Point {
    type Error = ProtocolError;

    fn try_from(value: wire::Point) -> Result<Self> {
        Ok(Self {
            x: decode_coord(value.x, "x")?,
            y: decode_coord(value.y, "y")?,
        })
    }
}

pub(crate) fn coord_to_wire(raw: i64, field: &'static str) -> Result<i64> {
    if sqlly_diagram_model::LogicalPx::units_in_range(raw) {
        Ok(raw)
    } else {
        Err(ProtocolError::CoordinateOutOfRange {
            field,
            value: raw,
            max: crate::limits::MAX_COORDINATE_RAW,
        })
    }
}

impl TryFrom<&model::Size> for wire::Size {
    type Error = ProtocolError;

    fn try_from(value: &model::Size) -> Result<Self> {
        Ok(Self {
            w: coord_to_wire(value.w.0, "w")?,
            h: coord_to_wire(value.h.0, "h")?,
        })
    }
}

impl TryFrom<wire::Size> for model::Size {
    type Error = ProtocolError;

    fn try_from(value: wire::Size) -> Result<Self> {
        let w = decode_coord(value.w, "w")?;
        let h = decode_coord(value.h, "h")?;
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
        Ok(Self { w, h })
    }
}

impl TryFrom<&model::Rect> for wire::Rect {
    type Error = ProtocolError;

    fn try_from(value: &model::Rect) -> Result<Self> {
        Ok(Self {
            origin: Some(wire::Point::try_from(&value.origin)?),
            size: Some(wire::Size::try_from(&value.size)?),
        })
    }
}

impl TryFrom<wire::Rect> for model::Rect {
    type Error = ProtocolError;

    fn try_from(value: wire::Rect) -> Result<Self> {
        Ok(Self {
            origin: required_message(value.origin, "origin")?.try_into()?,
            size: required_message(value.size, "size")?.try_into()?,
        })
    }
}

/// A required nested message: absent means the sender dropped or never wrote
/// a field the model needs.
pub(crate) fn required_message<T>(value: Option<T>, field: &'static str) -> Result<T> {
    value.ok_or(ProtocolError::InvalidField {
        field,
        reason: "required message is missing".into(),
    })
}

// ---------------------------------------------------------------------------
// Shared value types
// ---------------------------------------------------------------------------

impl TryFrom<&model::SourceCapabilities> for wire::SourceCapabilities {
    type Error = ProtocolError;

    fn try_from(value: &model::SourceCapabilities) -> Result<Self> {
        Ok(Self {
            supports_schemas: value.supports_schemas,
            supports_indexes: value.supports_indexes,
            supports_custom_types: value.supports_custom_types,
            supports_materialized_views: value.supports_materialized_views,
            supports_check_constraints: value.supports_check_constraints,
            supports_referential_actions: value.supports_referential_actions,
        })
    }
}

impl TryFrom<wire::SourceCapabilities> for model::SourceCapabilities {
    type Error = ProtocolError;

    fn try_from(value: wire::SourceCapabilities) -> Result<Self> {
        Ok(Self {
            supports_schemas: value.supports_schemas,
            supports_indexes: value.supports_indexes,
            supports_custom_types: value.supports_custom_types,
            supports_materialized_views: value.supports_materialized_views,
            supports_check_constraints: value.supports_check_constraints,
            supports_referential_actions: value.supports_referential_actions,
        })
    }
}

impl TryFrom<&model::SourceIdentity> for wire::SourceIdentity {
    type Error = ProtocolError;

    fn try_from(value: &model::SourceIdentity) -> Result<Self> {
        Ok(Self {
            source: encode_id(value.source),
            qualified_name: value.qualified_name.clone(),
            object_ref: value.object_ref.clone(),
            fingerprint: crate::uuid::hash_to_bytes(&value.fingerprint),
        })
    }
}

impl TryFrom<wire::SourceIdentity> for model::SourceIdentity {
    type Error = ProtocolError;

    fn try_from(value: wire::SourceIdentity) -> Result<Self> {
        if value.qualified_name.is_empty() {
            return Err(ProtocolError::InvalidField {
                field: "qualified_name",
                reason: "source identity needs the source-reported qualified name".into(),
            });
        }
        Ok(Self {
            source: decode_id(&value.source, "source")?,
            qualified_name: value.qualified_name,
            object_ref: value.object_ref,
            fingerprint: crate::uuid::hash_from_bytes(&value.fingerprint, "fingerprint")?,
        })
    }
}

impl TryFrom<&model::EnforcementMeta> for wire::EnforcementMeta {
    type Error = ProtocolError;

    fn try_from(value: &model::EnforcementMeta) -> Result<Self> {
        Ok(Self {
            enforced: value.enforced,
            validated: value.validated,
        })
    }
}

impl TryFrom<wire::EnforcementMeta> for model::EnforcementMeta {
    type Error = ProtocolError;

    fn try_from(value: wire::EnforcementMeta) -> Result<Self> {
        Ok(Self {
            enforced: value.enforced,
            validated: value.validated,
        })
    }
}

impl TryFrom<&model::DefaultExpr> for wire::DefaultExpr {
    type Error = ProtocolError;

    fn try_from(value: &model::DefaultExpr) -> Result<Self> {
        let kind = match value {
            model::DefaultExpr::Literal(text) => wire::default_expr::Kind::Literal(text.clone()),
            model::DefaultExpr::Expression(text) => {
                wire::default_expr::Kind::Expression(text.clone())
            }
        };
        Ok(Self { kind: Some(kind) })
    }
}

impl TryFrom<wire::DefaultExpr> for model::DefaultExpr {
    type Error = ProtocolError;

    fn try_from(value: wire::DefaultExpr) -> Result<Self> {
        match value.kind {
            Some(wire::default_expr::Kind::Literal(text)) => Ok(Self::Literal(text)),
            Some(wire::default_expr::Kind::Expression(text)) => Ok(Self::Expression(text)),
            None => Err(ProtocolError::UnknownVariant {
                message: "DefaultExpr",
            }),
        }
    }
}

impl TryFrom<&model::Provenance> for wire::Provenance {
    type Error = ProtocolError;

    fn try_from(value: &model::Provenance) -> Result<Self> {
        let kind = match value {
            model::Provenance::Imported { source, constraint } => {
                wire::provenance::Kind::Imported(wire::ImportedProvenance {
                    source: encode_id(*source),
                    constraint: constraint.map(encode_id),
                })
            }
            model::Provenance::UserCreated => {
                wire::provenance::Kind::UserCreated(wire::UserCreatedProvenance {})
            }
            model::Provenance::Inferred => {
                wire::provenance::Kind::Inferred(wire::InferredProvenance {})
            }
        };
        Ok(Self { kind: Some(kind) })
    }
}

impl TryFrom<wire::Provenance> for model::Provenance {
    type Error = ProtocolError;

    fn try_from(value: wire::Provenance) -> Result<Self> {
        match value.kind {
            Some(wire::provenance::Kind::Imported(imported)) => {
                let constraint = match imported.constraint {
                    Some(bytes) => Some(decode_id(&bytes, "constraint")?),
                    None => None,
                };
                Ok(Self::Imported {
                    source: decode_id(&imported.source, "source")?,
                    constraint,
                })
            }
            Some(wire::provenance::Kind::UserCreated(_)) => Ok(Self::UserCreated),
            Some(wire::provenance::Kind::Inferred(_)) => Ok(Self::Inferred),
            None => Err(ProtocolError::UnknownVariant {
                message: "Provenance",
            }),
        }
    }
}

impl TryFrom<&model::NoteAnchor> for wire::NoteAnchor {
    type Error = ProtocolError;

    fn try_from(value: &model::NoteAnchor) -> Result<Self> {
        let kind = match value {
            model::NoteAnchor::Entity(entity_id) => {
                wire::note_anchor::Kind::Entity(wire::note_anchor::EntityAnchor {
                    entity_id: encode_id(*entity_id),
                })
            }
            model::NoteAnchor::Column(entity_id, column_id) => {
                wire::note_anchor::Kind::Column(wire::note_anchor::ColumnAnchor {
                    entity_id: encode_id(*entity_id),
                    column_id: encode_id(*column_id),
                })
            }
        };
        Ok(Self { kind: Some(kind) })
    }
}

impl TryFrom<wire::NoteAnchor> for model::NoteAnchor {
    type Error = ProtocolError;

    fn try_from(value: wire::NoteAnchor) -> Result<Self> {
        match value.kind {
            Some(wire::note_anchor::Kind::Entity(anchor)) => {
                Ok(Self::Entity(decode_id(&anchor.entity_id, "entity_id")?))
            }
            Some(wire::note_anchor::Kind::Column(anchor)) => Ok(Self::Column(
                decode_id(&anchor.entity_id, "entity_id")?,
                decode_id(&anchor.column_id, "column_id")?,
            )),
            None => Err(ProtocolError::UnknownVariant {
                message: "NoteAnchor",
            }),
        }
    }
}

impl TryFrom<&model::NoteStyle> for wire::NoteStyle {
    type Error = ProtocolError;

    fn try_from(value: &model::NoteStyle) -> Result<Self> {
        Ok(Self {
            color_rgba: encode_rgba(&value.color),
            font_size: coord_to_wire(value.font_size.0, "font_size")?,
        })
    }
}

impl TryFrom<wire::NoteStyle> for model::NoteStyle {
    type Error = ProtocolError;

    fn try_from(value: wire::NoteStyle) -> Result<Self> {
        let font_size = decode_coord(value.font_size, "font_size")?;
        if font_size.0 <= 0 {
            return Err(ProtocolError::InvalidField {
                field: "font_size",
                reason: "note font_size must be positive".into(),
            });
        }
        Ok(Self {
            color: decode_rgba(value.color_rgba),
            font_size,
        })
    }
}

// ---------------------------------------------------------------------------
// Records
// ---------------------------------------------------------------------------

impl TryFrom<&model::SourceDescriptor> for wire::SourceDescriptor {
    type Error = ProtocolError;

    fn try_from(value: &model::SourceDescriptor) -> Result<Self> {
        Ok(Self {
            engine: value.engine.clone(),
            catalog: value.catalog.clone(),
            connection_ref: value.connection_ref.clone(),
            snapshot_fingerprint: crate::uuid::hash_to_bytes(&value.snapshot_fingerprint),
            capabilities: Some(wire::SourceCapabilities::try_from(&value.capabilities)?),
        })
    }
}

impl TryFrom<wire::SourceDescriptor> for model::SourceDescriptor {
    type Error = ProtocolError;

    fn try_from(value: wire::SourceDescriptor) -> Result<Self> {
        if value.engine.is_empty() {
            return Err(ProtocolError::InvalidField {
                field: "engine",
                reason: "source descriptor needs an engine identifier".into(),
            });
        }
        Ok(Self {
            engine: value.engine,
            catalog: value.catalog,
            connection_ref: value.connection_ref,
            snapshot_fingerprint: crate::uuid::hash_from_bytes(
                &value.snapshot_fingerprint,
                "snapshot_fingerprint",
            )?,
            capabilities: required_message(value.capabilities, "capabilities")?.try_into()?,
        })
    }
}

impl TryFrom<&model::Schema> for wire::Schema {
    type Error = ProtocolError;

    fn try_from(value: &model::Schema) -> Result<Self> {
        Ok(Self {
            id: encode_id(value.id),
            source: value.source.map(encode_id),
            name: value.name.clone(),
            comment: value.comment.clone(),
            comparison: name_comparison_to_wire(value.comparison),
        })
    }
}

impl TryFrom<wire::Schema> for model::Schema {
    type Error = ProtocolError;

    fn try_from(value: wire::Schema) -> Result<Self> {
        Ok(Self {
            id: decode_id(&value.id, "id")?,
            source: match value.source {
                Some(bytes) => Some(decode_id(&bytes, "source")?),
                None => None,
            },
            name: value.name,
            comment: value.comment,
            comparison: name_comparison_from_wire(value.comparison, "comparison")?,
        })
    }
}

impl TryFrom<&Column> for wire::Column {
    type Error = ProtocolError;

    fn try_from(value: &Column) -> Result<Self> {
        Ok(Self {
            id: encode_id(value.id),
            name: value.name.clone(),
            ordinal: value.ordinal,
            normalized_type: value.normalized_type.clone(),
            raw_type: value.raw_type.clone(),
            length: value.length,
            precision: value.precision,
            scale: value.scale,
            nullable: value.nullable,
            default_expr: value.default.as_ref().map(TryInto::try_into).transpose()?,
            generation: generation_to_wire(value.generation),
            collation: value.collation.clone(),
            comment: value.comment.clone(),
        })
    }
}

impl TryFrom<wire::Column> for Column {
    type Error = ProtocolError;

    fn try_from(value: wire::Column) -> Result<Self> {
        Ok(Self {
            id: decode_id(&value.id, "id")?,
            name: value.name,
            ordinal: value.ordinal,
            normalized_type: value.normalized_type,
            raw_type: value.raw_type,
            length: value.length,
            precision: value.precision,
            scale: value.scale,
            nullable: value.nullable,
            default: match value.default_expr {
                Some(expr) => Some(expr.try_into()?),
                None => None,
            },
            generation: generation_from_wire(value.generation, "generation")?,
            collation: value.collation,
            comment: value.comment,
        })
    }
}

impl TryFrom<&model::Constraint> for wire::Constraint {
    type Error = ProtocolError;

    fn try_from(value: &model::Constraint) -> Result<Self> {
        let (referenced_entity, referenced_columns, on_delete, on_update) = match &value.kind {
            model::ConstraintKind::ForeignKey {
                ref_entity,
                ref_columns,
                on_delete,
                on_update,
            } => (
                Some(encode_id(*ref_entity)),
                ref_columns
                    .iter()
                    .map(|id| encode_id(*id))
                    .collect::<Vec<_>>(),
                referential_action_to_wire(*on_delete),
                referential_action_to_wire(*on_update),
            ),
            _ => (None, Vec::new(), None, None),
        };
        Ok(Self {
            id: encode_id(value.id),
            kind: constraint_kind_to_wire(&value.kind).into(),
            columns: value.columns.iter().map(|id| encode_id(*id)).collect(),
            name: value.name.clone(),
            expression: value.expression.clone(),
            enforcement: Some(wire::EnforcementMeta::try_from(&value.enforcement)?),
            referenced_entity,
            referenced_columns,
            on_delete,
            on_update,
        })
    }
}

impl TryFrom<wire::Constraint> for model::Constraint {
    type Error = ProtocolError;

    fn try_from(value: wire::Constraint) -> Result<Self> {
        let id = decode_id(&value.id, "id")?;
        let columns = decode_id_list(&value.columns, "columns")?;
        let kind = match enum_from_raw::<wire::ConstraintKind>(value.kind, "kind")? {
            wire::ConstraintKind::PrimaryKey => model::ConstraintKind::PrimaryKey,
            wire::ConstraintKind::Unique => model::ConstraintKind::Unique,
            wire::ConstraintKind::Check => model::ConstraintKind::Check,
            wire::ConstraintKind::ForeignKey => {
                let referenced_entity = match value.referenced_entity {
                    Some(bytes) => decode_id(&bytes, "referenced_entity")?,
                    None => {
                        return Err(ProtocolError::InvalidField {
                            field: "referenced_entity",
                            reason: "a foreign key constraint needs its referenced entity".into(),
                        });
                    }
                };
                let referenced_columns =
                    decode_id_list(&value.referenced_columns, "referenced_columns")?;
                model::ConstraintKind::ForeignKey {
                    ref_entity: referenced_entity,
                    ref_columns: referenced_columns,
                    on_delete: referential_action_from_wire(value.on_delete, "on_delete")?,
                    on_update: referential_action_from_wire(value.on_update, "on_update")?,
                }
            }
            wire::ConstraintKind::Unspecified => {
                return Err(ProtocolError::UnknownEnumValue {
                    field: "kind",
                    value: value.kind,
                });
            }
        };
        Ok(Self {
            id,
            kind,
            columns,
            name: value.name,
            expression: value.expression,
            enforcement: required_message(value.enforcement, "enforcement")?.try_into()?,
        })
    }
}

/// Decode a list of 16-byte ID payloads, naming the first bad one.
pub(crate) fn decode_id_list<T: From<uuid::Uuid>>(
    bytes_list: &[Vec<u8>],
    field: &'static str,
) -> Result<Vec<T>> {
    bytes_list
        .iter()
        .map(|bytes| decode_id(bytes, field))
        .collect()
}

impl TryFrom<&model::IndexKey> for wire::IndexKey {
    type Error = ProtocolError;

    fn try_from(value: &model::IndexKey) -> Result<Self> {
        Ok(Self {
            column_id: value.column.map(encode_id),
            direction: sort_direction_to_wire(value.direction),
            expression: value.expression.clone(),
        })
    }
}

impl TryFrom<wire::IndexKey> for model::IndexKey {
    type Error = ProtocolError;

    fn try_from(value: wire::IndexKey) -> Result<Self> {
        let column = match value.column_id {
            Some(bytes) => Some(decode_id(&bytes, "column_id")?),
            None => None,
        };
        if column.is_none() && value.expression.is_none() {
            return Err(ProtocolError::InvalidField {
                field: "column_id",
                reason: "an index key needs a column reference or an expression".into(),
            });
        }
        if column.is_some() && value.expression.is_some() {
            return Err(ProtocolError::InvalidField {
                field: "column_id",
                reason: "an index key cannot be both a column reference and an expression".into(),
            });
        }
        Ok(Self {
            column,
            direction: sort_direction_from_wire(value.direction, "direction")?,
            expression: value.expression,
        })
    }
}

impl TryFrom<&model::Index> for wire::Index {
    type Error = ProtocolError;

    fn try_from(value: &model::Index) -> Result<Self> {
        Ok(Self {
            id: encode_id(value.id),
            name: value.name.clone(),
            method: value.method.clone(),
            keys: value
                .keys
                .iter()
                .map(TryInto::try_into)
                .collect::<Result<Vec<_>>>()?,
            includes: value.includes.iter().map(|id| encode_id(*id)).collect(),
            predicate: value.predicate.clone(),
            unique: value.unique,
            vendor_properties: value.vendor_properties.clone(),
        })
    }
}

impl TryFrom<wire::Index> for model::Index {
    type Error = ProtocolError;

    fn try_from(value: wire::Index) -> Result<Self> {
        Ok(Self {
            id: decode_id(&value.id, "id")?,
            name: value.name,
            method: value.method,
            keys: value
                .keys
                .into_iter()
                .map(TryInto::try_into)
                .collect::<Result<Vec<_>>>()?,
            includes: decode_id_list(&value.includes, "includes")?,
            predicate: value.predicate,
            unique: value.unique,
            vendor_properties: value.vendor_properties,
        })
    }
}

impl TryFrom<&model::Relationship> for wire::Relationship {
    type Error = ProtocolError;

    fn try_from(value: &model::Relationship) -> Result<Self> {
        let column_pairs = value
            .column_pairs
            .iter()
            .map(|(source, target)| wire::ColumnPair {
                source_column: encode_id(*source),
                target_column: encode_id(*target),
            })
            .collect();
        Ok(Self {
            id: encode_id(value.id),
            source_entity: encode_id(value.source_entity),
            target_entity: encode_id(value.target_entity),
            column_pairs,
            kind: relationship_kind_to_wire(value.kind).into(),
            cardinality: cardinality_to_wire(value.cardinality).into(),
            on_delete: referential_action_to_wire(value.on_delete),
            on_update: referential_action_to_wire(value.on_update),
            provenance: Some(wire::Provenance::try_from(&value.provenance)?),
            constraint_name: value.constraint_name.clone(),
        })
    }
}

impl TryFrom<wire::Relationship> for model::Relationship {
    type Error = ProtocolError;

    fn try_from(value: wire::Relationship) -> Result<Self> {
        let mut column_pairs = Vec::with_capacity(value.column_pairs.len());
        for pair in value.column_pairs {
            column_pairs.push((
                decode_id(&pair.source_column, "source_column")?,
                decode_id(&pair.target_column, "target_column")?,
            ));
        }
        Ok(Self {
            id: decode_id(&value.id, "id")?,
            source_entity: decode_id(&value.source_entity, "source_entity")?,
            target_entity: decode_id(&value.target_entity, "target_entity")?,
            column_pairs,
            kind: relationship_kind_from_wire(value.kind, "kind")?,
            cardinality: cardinality_from_wire(value.cardinality, "cardinality")?,
            on_delete: referential_action_from_wire(value.on_delete, "on_delete")?,
            on_update: referential_action_from_wire(value.on_update, "on_update")?,
            provenance: required_message(value.provenance, "provenance")?.try_into()?,
            constraint_name: value.constraint_name,
        })
    }
}

impl TryFrom<&model::CustomType> for wire::CustomType {
    type Error = ProtocolError;

    fn try_from(value: &model::CustomType) -> Result<Self> {
        Ok(Self {
            id: encode_id(value.id),
            schema: value.schema.map(encode_id),
            name: value.name.clone(),
            kind: custom_type_kind_to_wire(value.kind).into(),
            definition: value.definition.clone(),
            dependencies: value.dependencies.iter().map(|id| encode_id(*id)).collect(),
        })
    }
}

impl TryFrom<wire::CustomType> for model::CustomType {
    type Error = ProtocolError;

    fn try_from(value: wire::CustomType) -> Result<Self> {
        Ok(Self {
            id: decode_id(&value.id, "id")?,
            schema: match value.schema {
                Some(bytes) => Some(decode_id(&bytes, "schema")?),
                None => None,
            },
            name: value.name,
            kind: custom_type_kind_from_wire(value.kind, "kind")?,
            definition: value.definition,
            dependencies: decode_id_list(&value.dependencies, "dependencies")?,
        })
    }
}

impl TryFrom<&Area> for wire::Area {
    type Error = ProtocolError;

    fn try_from(value: &Area) -> Result<Self> {
        Ok(Self {
            id: encode_id(value.id),
            parent: value.parent.map(encode_id),
            name: value.name.clone(),
            color_rgba: encode_rgba(&value.color),
            members: value.members.iter().map(|id| encode_id(*id)).collect(),
            rect: Some(wire::Rect::try_from(&value.rect)?),
            collapsed: value.collapsed,
        })
    }
}

impl TryFrom<wire::Area> for Area {
    type Error = ProtocolError;

    fn try_from(value: wire::Area) -> Result<Self> {
        Ok(Self {
            id: decode_id(&value.id, "id")?,
            parent: match value.parent {
                Some(bytes) => Some(decode_id(&bytes, "parent")?),
                None => None,
            },
            name: value.name,
            color: decode_rgba(value.color_rgba),
            members: decode_id_list(&value.members, "members")?,
            rect: required_message(value.rect, "rect")?.try_into()?,
            collapsed: value.collapsed,
        })
    }
}

impl TryFrom<&model::Note> for wire::Note {
    type Error = ProtocolError;

    fn try_from(value: &model::Note) -> Result<Self> {
        Ok(Self {
            id: encode_id(value.id),
            text: value.text.clone(),
            anchor: value.anchor.as_ref().map(TryInto::try_into).transpose()?,
            style: Some(wire::NoteStyle::try_from(&value.style)?),
            rect: Some(wire::Rect::try_from(&value.rect)?),
        })
    }
}

impl TryFrom<wire::Note> for model::Note {
    type Error = ProtocolError;

    fn try_from(value: wire::Note) -> Result<Self> {
        Ok(Self {
            id: decode_id(&value.id, "id")?,
            text: value.text,
            anchor: match value.anchor {
                Some(anchor) => Some(anchor.try_into()?),
                None => None,
            },
            style: required_message(value.style, "style")?.try_into()?,
            rect: required_message(value.rect, "rect")?.try_into()?,
        })
    }
}

impl TryFrom<&model::DiagramLayout> for wire::DiagramLayout {
    type Error = ProtocolError;

    fn try_from(value: &model::DiagramLayout) -> Result<Self> {
        Ok(Self {
            positions: value
                .positions
                .iter()
                .map(|(entity_id, point)| -> Result<wire::PositionEntry> {
                    Ok(wire::PositionEntry {
                        entity_id: encode_id(*entity_id),
                        position: Some(wire::Point::try_from(point)?),
                    })
                })
                .collect::<Result<Vec<_>>>()?,
            sizes: value
                .sizes
                .iter()
                .map(|(entity_id, size)| -> Result<wire::SizeEntry> {
                    Ok(wire::SizeEntry {
                        entity_id: encode_id(*entity_id),
                        size: Some(wire::Size::try_from(size)?),
                    })
                })
                .collect::<Result<Vec<_>>>()?,
            display_modes: value
                .display_modes
                .iter()
                .map(|(entity_id, mode)| wire::DisplayModeEntry {
                    entity_id: encode_id(*entity_id),
                    mode: display_mode_to_wire(*mode) as i32,
                })
                .collect(),
            entity_colors: value
                .entity_colors
                .iter()
                .map(|(entity_id, color)| wire::EntityColorEntry {
                    entity_id: encode_id(*entity_id),
                    rgba: encode_rgba(color),
                })
                .collect(),
            edge_waypoints: value
                .edge_waypoints
                .iter()
                .map(
                    |(relationship_id, points)| -> Result<wire::WaypointsEntry> {
                        Ok(wire::WaypointsEntry {
                            relationship_id: encode_id(*relationship_id),
                            points: points
                                .iter()
                                .map(wire::Point::try_from)
                                .collect::<Result<Vec<_>>>()?,
                        })
                    },
                )
                .collect::<Result<Vec<_>>>()?,
            z_order: value.z_order.iter().map(|id| encode_id(*id)).collect(),
        })
    }
}

pub(crate) fn display_mode_to_wire(value: model::DisplayMode) -> wire::DisplayMode {
    match value {
        model::DisplayMode::Compact => wire::DisplayMode::Compact,
        model::DisplayMode::Expanded => wire::DisplayMode::Expanded,
    }
}

pub(crate) fn display_mode_from_wire(raw: i32, field: &'static str) -> Result<model::DisplayMode> {
    Ok(match enum_from_raw::<wire::DisplayMode>(raw, field)? {
        wire::DisplayMode::Compact => model::DisplayMode::Compact,
        wire::DisplayMode::Expanded => model::DisplayMode::Expanded,
        wire::DisplayMode::Unspecified => {
            return Err(ProtocolError::UnknownEnumValue { field, value: 0 });
        }
    })
}

impl TryFrom<wire::DiagramLayout> for model::DiagramLayout {
    type Error = ProtocolError;

    fn try_from(value: wire::DiagramLayout) -> Result<Self> {
        Ok(Self {
            positions: decode_entries(value.positions, "positions", |entry| {
                let position: model::Point =
                    required_message(entry.position, "position")?.try_into()?;
                Ok((decode_id(&entry.entity_id, "entity_id")?, position))
            })?,
            sizes: decode_entries(value.sizes, "sizes", |entry| {
                let size: model::Size = required_message(entry.size, "size")?.try_into()?;
                Ok((decode_id(&entry.entity_id, "entity_id")?, size))
            })?,
            display_modes: decode_entries(value.display_modes, "display_modes", |entry| {
                Ok((
                    decode_id(&entry.entity_id, "entity_id")?,
                    display_mode_from_wire(entry.mode, "mode")?,
                ))
            })?,
            entity_colors: decode_entries(value.entity_colors, "entity_colors", |entry| {
                Ok((
                    decode_id(&entry.entity_id, "entity_id")?,
                    decode_rgba(entry.rgba),
                ))
            })?,
            edge_waypoints: decode_entries(
                value.edge_waypoints,
                "edge_waypoints",
                |entry: wire::WaypointsEntry| {
                    let points = entry
                        .points
                        .into_iter()
                        .map(model::Point::try_from)
                        .collect::<Result<Vec<_>>>()?;
                    Ok((
                        decode_id(&entry.relationship_id, "relationship_id")?,
                        points,
                    ))
                },
            )?,
            z_order: decode_id_list(&value.z_order, "z_order")?,
        })
    }
}

/// Decode a wire entry list into a `BTreeMap`, rejecting duplicate keys.
pub(crate) fn decode_entries<K: Ord, V, E>(
    entries: Vec<E>,
    field: &'static str,
    mut unpack: impl FnMut(E) -> Result<(K, V)>,
) -> Result<std::collections::BTreeMap<K, V>> {
    let mut map = std::collections::BTreeMap::new();
    for entry in entries {
        let (key, value) = unpack(entry)?;
        if map.insert(key, value).is_some() {
            return Err(ProtocolError::DuplicateKey { field });
        }
    }
    Ok(map)
}

// ---------------------------------------------------------------------------
// Extension bag
// ---------------------------------------------------------------------------

impl TryFrom<&model::ExtensionBag> for wire::ExtensionBag {
    type Error = ProtocolError;

    fn try_from(value: &model::ExtensionBag) -> Result<Self> {
        let mut namespaces: Vec<wire::ExtensionNamespace> = Vec::new();
        // `iter` yields namespaces and keys in ascending order, which is the
        // canonical extension order.
        for (namespace, key, json) in value.iter() {
            let encoded = serde_json::to_vec(json).map_err(|err| ProtocolError::InvalidField {
                field: "extensions",
                reason: format!("extension {namespace}/{key} is not serializable: {err}"),
            })?;
            match namespaces.last_mut() {
                Some(last) if last.name == namespace => last.fields.push(wire::ExtensionField {
                    key: key.to_owned(),
                    value_json: encoded,
                }),
                _ => namespaces.push(wire::ExtensionNamespace {
                    name: namespace.to_owned(),
                    fields: vec![wire::ExtensionField {
                        key: key.to_owned(),
                        value_json: encoded,
                    }],
                }),
            }
        }
        Ok(Self { namespaces })
    }
}

impl TryFrom<wire::ExtensionBag> for model::ExtensionBag {
    type Error = ProtocolError;

    fn try_from(value: wire::ExtensionBag) -> Result<Self> {
        let mut bag = model::ExtensionBag::new();
        let mut seen_namespaces: std::collections::HashSet<&str> =
            std::collections::HashSet::with_capacity(value.namespaces.len());
        let mut seen_keys: std::collections::HashSet<&str> = std::collections::HashSet::new();
        for namespace in &value.namespaces {
            if namespace.name.is_empty() {
                return Err(ProtocolError::InvalidField {
                    field: "namespace",
                    reason: "extension namespaces cannot be empty".into(),
                });
            }
            if !seen_namespaces.insert(namespace.name.as_str()) {
                return Err(ProtocolError::DuplicateKey {
                    field: "namespaces",
                });
            }
            seen_keys.clear();
            for field in &namespace.fields {
                if field.key.is_empty() {
                    return Err(ProtocolError::InvalidField {
                        field: "key",
                        reason: "extension keys cannot be empty".into(),
                    });
                }
                if !seen_keys.insert(field.key.as_str()) {
                    return Err(ProtocolError::DuplicateKey { field: "fields" });
                }
                if field.value_json.len() > model::extensions::MAX_VALUE_BYTES {
                    return Err(ProtocolError::TooLarge {
                        message: "ExtensionField.value_json",
                        limit: model::extensions::MAX_VALUE_BYTES,
                        actual: field.value_json.len(),
                    });
                }
                let json: serde_json::Value =
                    serde_json::from_slice(&field.value_json).map_err(|err| {
                        ProtocolError::InvalidField {
                            field: "value_json",
                            reason: format!(
                                "extension {}/{} is not valid JSON: {err}",
                                namespace.name, field.key
                            ),
                        }
                    })?;
                bag.insert(&namespace.name, &field.key, json)
                    .map_err(|err| ProtocolError::InvalidField {
                        field: "extensions",
                        reason: err.to_string(),
                    })?;
            }
        }
        Ok(bag)
    }
}

// ---------------------------------------------------------------------------
// Document root
// ---------------------------------------------------------------------------

impl TryFrom<&model::Diagram> for wire::Document {
    type Error = ProtocolError;

    fn try_from(value: &model::Diagram) -> Result<Self> {
        Ok(Self {
            id: encode_id(value.id),
            format_version: value.format_version,
            name: value.name.clone(),
            dialect: dialect_to_wire(value.dialect) as i32,
            sources: value
                .sources
                .iter()
                .map(|(id, descriptor)| -> Result<wire::SourceEntry> {
                    Ok(wire::SourceEntry {
                        id: encode_id(*id),
                        value: Some(wire::SourceDescriptor::try_from(descriptor)?),
                    })
                })
                .collect::<Result<Vec<_>>>()?,
            schemas: value
                .schemas
                .iter()
                .map(|(id, schema)| -> Result<wire::SchemaEntry> {
                    Ok(wire::SchemaEntry {
                        id: encode_id(*id),
                        value: Some(wire::Schema::try_from(schema)?),
                    })
                })
                .collect::<Result<Vec<_>>>()?,
            entities: value
                .entities
                .iter()
                .map(|(id, entity)| -> Result<wire::EntityEntry> {
                    Ok(wire::EntityEntry {
                        id: encode_id(*id),
                        value: Some(wire::Entity::try_from(entity)?),
                    })
                })
                .collect::<Result<Vec<_>>>()?,
            relationships: value
                .relationships
                .iter()
                .map(|(id, relationship)| -> Result<wire::RelationshipEntry> {
                    Ok(wire::RelationshipEntry {
                        id: encode_id(*id),
                        value: Some(wire::Relationship::try_from(relationship)?),
                    })
                })
                .collect::<Result<Vec<_>>>()?,
            custom_types: value
                .custom_types
                .iter()
                .map(|(id, custom_type)| -> Result<wire::TypeEntry> {
                    Ok(wire::TypeEntry {
                        id: encode_id(*id),
                        value: Some(wire::CustomType::try_from(custom_type)?),
                    })
                })
                .collect::<Result<Vec<_>>>()?,
            areas: value
                .areas
                .iter()
                .map(|(id, area)| -> Result<wire::AreaEntry> {
                    Ok(wire::AreaEntry {
                        id: encode_id(*id),
                        value: Some(wire::Area::try_from(area)?),
                    })
                })
                .collect::<Result<Vec<_>>>()?,
            notes: value
                .notes
                .iter()
                .map(|(id, note)| -> Result<wire::NoteEntry> {
                    Ok(wire::NoteEntry {
                        id: encode_id(*id),
                        value: Some(wire::Note::try_from(note)?),
                    })
                })
                .collect::<Result<Vec<_>>>()?,
            layout: Some(wire::DiagramLayout::try_from(&value.layout)?),
            extensions: Some(wire::ExtensionBag::try_from(&value.extensions)?),
        })
    }
}

impl TryFrom<&model::Entity> for wire::Entity {
    type Error = ProtocolError;

    fn try_from(value: &model::Entity) -> Result<Self> {
        Ok(Self {
            id: encode_id(value.id),
            schema: encode_id(value.schema),
            kind: entity_kind_to_wire(value.kind) as i32,
            name: value.name.clone(),
            columns: value.columns.iter().map(|id| encode_id(*id)).collect(),
            column_data: value
                .column_data
                .iter()
                .map(|(id, column)| -> Result<wire::ColumnEntry> {
                    Ok(wire::ColumnEntry {
                        id: encode_id(*id),
                        value: Some(wire::Column::try_from(column)?),
                    })
                })
                .collect::<Result<Vec<_>>>()?,
            constraints: value
                .constraints
                .iter()
                .map(|(id, constraint)| -> Result<wire::ConstraintEntry> {
                    Ok(wire::ConstraintEntry {
                        id: encode_id(*id),
                        value: Some(wire::Constraint::try_from(constraint)?),
                    })
                })
                .collect::<Result<Vec<_>>>()?,
            indexes: value
                .indexes
                .iter()
                .map(|(id, index)| -> Result<wire::IndexEntry> {
                    Ok(wire::IndexEntry {
                        id: encode_id(*id),
                        value: Some(wire::Index::try_from(index)?),
                    })
                })
                .collect::<Result<Vec<_>>>()?,
            comment: value.comment.clone(),
            definition: value.definition.clone(),
            source_identity: value
                .source_identity
                .as_ref()
                .map(TryInto::try_into)
                .transpose()?,
        })
    }
}

impl TryFrom<wire::Entity> for model::Entity {
    type Error = ProtocolError;

    fn try_from(value: wire::Entity) -> Result<Self> {
        if value.name.is_empty() {
            return Err(ProtocolError::InvalidField {
                field: "name",
                reason: "an entity needs a name".into(),
            });
        }
        Ok(Self {
            id: decode_id(&value.id, "id")?,
            schema: decode_id(&value.schema, "schema")?,
            kind: entity_kind_from_wire(value.kind, "kind")?,
            name: value.name,
            columns: decode_id_list(&value.columns, "columns")?,
            column_data: decode_entries(value.column_data, "column_data", |entry| {
                let column: Column = required_message(entry.value, "value")?.try_into()?;
                check_entry_id(entry.id, &column.id, "column_data")?;
                Ok((column.id, column))
            })?,
            constraints: decode_entries(value.constraints, "constraints", |entry| {
                let constraint: model::Constraint =
                    required_message(entry.value, "value")?.try_into()?;
                check_entry_id(entry.id, &constraint.id, "constraints")?;
                Ok((constraint.id, constraint))
            })?,
            indexes: decode_entries(value.indexes, "indexes", |entry| {
                let index: model::Index = required_message(entry.value, "value")?.try_into()?;
                check_entry_id(entry.id, &index.id, "indexes")?;
                Ok((index.id, index))
            })?,
            comment: value.comment,
            definition: value.definition,
            source_identity: match value.source_identity {
                Some(identity) => Some(identity.try_into()?),
                None => None,
            },
        })
    }
}

/// Entry keys and record ids are the same fact stated twice on the wire; both
/// must agree or the document is malformed.
fn check_entry_id<T: Copy + Into<uuid::Uuid>>(
    entry_id: Vec<u8>,
    record_id: &T,
    field: &'static str,
) -> Result<()> {
    let entry_uuid = crate::uuid::uuid_from_bytes(&entry_id, field)?;
    let record_uuid: uuid::Uuid = (*record_id).into();
    if entry_uuid != record_uuid {
        return Err(ProtocolError::InvalidField {
            field,
            reason: format!("entry key {entry_uuid} does not match the record id {record_uuid}"),
        });
    }
    Ok(())
}

impl TryFrom<wire::Document> for model::Diagram {
    type Error = ProtocolError;

    fn try_from(value: wire::Document) -> Result<Self> {
        Ok(Self {
            id: decode_id(&value.id, "id")?,
            format_version: value.format_version,
            name: value.name,
            dialect: dialect_from_wire(value.dialect, "dialect")?,
            sources: decode_entries(value.sources, "sources", |entry| {
                let descriptor: model::SourceDescriptor =
                    required_message(entry.value, "value")?.try_into()?;
                Ok((decode_id(&entry.id, "id")?, descriptor))
            })?,
            schemas: decode_entries(value.schemas, "schemas", |entry| {
                let schema: model::Schema = required_message(entry.value, "value")?.try_into()?;
                check_entry_id(entry.id, &schema.id, "schemas")?;
                Ok((schema.id, schema))
            })?,
            entities: decode_entries(value.entities, "entities", |entry| {
                let entity: model::Entity = required_message(entry.value, "value")?.try_into()?;
                check_entry_id(entry.id, &entity.id, "entities")?;
                Ok((entity.id, entity))
            })?,
            relationships: decode_entries(value.relationships, "relationships", |entry| {
                let relationship: model::Relationship =
                    required_message(entry.value, "value")?.try_into()?;
                check_entry_id(entry.id, &relationship.id, "relationships")?;
                Ok((relationship.id, relationship))
            })?,
            custom_types: decode_entries(value.custom_types, "custom_types", |entry| {
                let custom_type: model::CustomType =
                    required_message(entry.value, "value")?.try_into()?;
                check_entry_id(entry.id, &custom_type.id, "custom_types")?;
                Ok((custom_type.id, custom_type))
            })?,
            areas: decode_entries(value.areas, "areas", |entry| {
                let area: Area = required_message(entry.value, "value")?.try_into()?;
                check_entry_id(entry.id, &area.id, "areas")?;
                Ok((area.id, area))
            })?,
            notes: decode_entries(value.notes, "notes", |entry| {
                let note: model::Note = required_message(entry.value, "value")?.try_into()?;
                check_entry_id(entry.id, &note.id, "notes")?;
                Ok((note.id, note))
            })?,
            layout: required_message(value.layout, "layout")?.try_into()?,
            extensions: match value.extensions {
                Some(bag) => bag.try_into()?,
                None => model::ExtensionBag::new(),
            },
        })
    }
}
