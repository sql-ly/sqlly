//! The canonical diagram document: the [`Diagram`] aggregate and every record
//! it carries.
//!
//! Shape rules that the reducer, the interchange format and the canonical
//! hash all lean on:
//!
//! - **Maps are `BTreeMap`s.** Key order (UUID byte order for the typed IDs)
//!   is the canonical serialization order; insertion order is irrelevant.
//! - **Ordered children are explicit `Vec<ID>`s.** A column's position in its
//!   entity, an index key's position, a relationship's column pairs and the
//!   layout z-order are all semantic order, stored as vectors next to the
//!   `BTreeMap` that holds the records themselves.
//! - **No field is skipped in serialization.** Absent data is an explicit
//!   `null`, so the canonical encoding has a stable field set per version.
//! - **No floating point.** Geometry is fixed point ([`crate::LogicalPx`]);
//!   text sizes are fixed point too. The one `f64` in the product,
//!   [`crate::PersonalView`] camera zoom, is local-only state and never
//!   canonical.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::coords::{LogicalPx, Point, Rect, Size};
use crate::dialect::{Dialect, NameComparison};
use crate::extensions::ExtensionBag;
use crate::ids::{
    AreaId, ColumnId, ConstraintId, DiagramId, EntityId, IndexId, NoteId, RelationshipId, SchemaId,
    SourceId, TypeId,
};

/// The current canonical document format version. Files and payloads that
/// claim a higher version are rejected rather than guessed at; migrations
/// bump this constant and the IO crate maps older versions forward.
pub const FORMAT_VERSION: u32 = 1;

/// A database source attached to the diagram (import origin or live sidecar).
///
/// Identifies *where* structure came from; it never carries credentials — the
/// optional `connection_ref` names a credential in the local sidecar's own
/// store, and nothing else here is secret.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SourceDescriptor {
    /// Engine identifier as the source reported itself (e.g. `"postgres"`).
    pub engine: String,
    /// Logical database or catalog name within the engine instance.
    pub catalog: String,
    /// Reference to a local connection sidecar entry, when the diagram is
    /// tied to a live SQLLY connection. `None` for portable imports.
    pub connection_ref: Option<String>,
    /// Fingerprint of the imported snapshot, for refresh comparisons.
    pub snapshot_fingerprint: [u8; 32],
    /// What the source engine supports, so import/export can degrade honestly.
    pub capabilities: SourceCapabilities,
}

/// Capability flags of a source engine, recorded at import time.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SourceCapabilities {
    /// The engine has real schemas/catalog namespaces.
    pub supports_schemas: bool,
    /// The engine supports secondary indexes with methods.
    pub supports_indexes: bool,
    /// The engine supports user-defined types.
    pub supports_custom_types: bool,
    /// The engine supports materialized views.
    pub supports_materialized_views: bool,
    /// The engine supports check constraints.
    pub supports_check_constraints: bool,
    /// The engine supports ON DELETE / ON UPDATE referential actions.
    pub supports_referential_actions: bool,
}

impl Default for SourceCapabilities {
    fn default() -> Self {
        // A conservative source pretends to have nothing beyond tables and
        // columns; importers upgrade the flags they can actually verify.
        Self {
            supports_schemas: true,
            supports_indexes: true,
            supports_custom_types: false,
            supports_materialized_views: false,
            supports_check_constraints: true,
            supports_referential_actions: true,
        }
    }
}

/// Where an imported entity came from in its source catalog.
///
/// Enough for the schema-refresh comparison (imported metadata vs live
/// source) to detect drift without keeping a live connection reference
/// inside the entity itself.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SourceIdentity {
    /// The source the entity was imported from.
    pub source: SourceId,
    /// Schema-qualified name as the source reported it (e.g.
    /// `"dbo.customers"`), preserved exactly for refresh matching.
    pub qualified_name: String,
    /// Engine-specific stable object reference (e.g. a SQL Server
    /// `object_id`), when the engine provides one.
    pub object_ref: Option<String>,
    /// Fingerprint of the imported metadata at import time; a mismatch on
    /// refresh means the source object drifted.
    pub fingerprint: [u8; 32],
}

/// A schema (or, for flat engines, the database/catalog scope) that groups
/// entities.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Schema {
    /// The schema's stable identity.
    pub id: SchemaId,
    /// The source this schema was imported from, when any. Two schemas with
    /// the same name under different sources are distinct objects.
    pub source: Option<SourceId>,
    /// Schema name as the engine spells it.
    pub name: String,
    /// Optional human comment (rendered on canvas and in exports).
    pub comment: Option<String>,
    /// Identifier comparison policy in force inside this schema; duplicate
    /// detection for the schema's own name uses the dialect policy.
    pub comparison: NameComparison,
}

/// What kind of object an entity represents.
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntityKind {
    /// A base table.
    Table,
    /// A view; `definition` carries its SQL where known.
    View,
    /// A materialized view.
    MaterializedView,
    /// A placeholder for an object in an unimported source or schema — its
    /// columns may be incomplete by design, which relieves validation of the
    /// usual "every field resolves" expectations for inbound references.
    ExternalPlaceholder,
}

/// An entity: table, view, materialized view or external placeholder.
///
/// Columns live in a `BTreeMap` keyed by ID plus an ordered ID vector: the
/// map is the record store, the vector is the display/DDL order.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Entity {
    /// The entity's stable identity.
    pub id: EntityId,
    /// The schema this entity belongs to.
    pub schema: SchemaId,
    /// Table, view, materialized view or external placeholder.
    pub kind: EntityKind,
    /// Entity name, unique within its schema under the schema's comparison
    /// policy.
    pub name: String,
    /// Column IDs in their canonical order (ordinal position).
    pub columns: Vec<ColumnId>,
    /// Column records keyed by ID.
    pub column_data: BTreeMap<ColumnId, Column>,
    /// Constraints defined on this entity, keyed by ID.
    pub constraints: BTreeMap<ConstraintId, Constraint>,
    /// Secondary indexes on this entity, keyed by ID.
    pub indexes: BTreeMap<IndexId, Index>,
    /// Optional human comment.
    pub comment: Option<String>,
    /// SQL definition text (e.g. a view's SELECT), when known.
    pub definition: Option<String>,
    /// Where this entity came from, when imported.
    pub source_identity: Option<SourceIdentity>,
}

/// A column of an entity.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Column {
    /// The column's stable identity.
    pub id: ColumnId,
    /// Column name, unique within its entity under the schema's comparison
    /// policy.
    pub name: String,
    /// Position of the column, following the engine's own numbering (SQL
    /// Server is 1-based, Postgres 0-based); only monotonicity is invariant.
    pub ordinal: u32,
    /// Normalized SQLLY type name (e.g. `"character varying"`), the basis for
    /// cross-dialect work.
    pub normalized_type: String,
    /// The vendor type string as imported (e.g. `"varchar(50)"`).
    pub raw_type: String,
    /// Length for length-bounded types (e.g. `varchar(n)`).
    pub length: Option<u32>,
    /// Precision for numeric types.
    pub precision: Option<u32>,
    /// Scale for numeric types (can be negative for some engines).
    pub scale: Option<i32>,
    /// Whether the column accepts NULL.
    pub nullable: bool,
    /// Default value or expression.
    pub default: Option<DefaultExpr>,
    /// Identity/generated-column classification.
    pub generation: Option<GenerationKind>,
    /// Column-level collation, when the engine allows one.
    pub collation: Option<String>,
    /// Optional human comment.
    pub comment: Option<String>,
}

/// The default of a column: a literal value or an expression.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DefaultExpr {
    /// A literal value, spelled as an SQL literal in the column's dialect.
    Literal(String),
    /// An expression (function call, arithmetic, …).
    Expression(String),
}

/// How the database generates the column's value.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GenerationKind {
    /// Auto-increment identity column (IDENTITY, serial, AUTO_INCREMENT).
    Identity,
    /// `GENERATED ALWAYS` column whose expression text is `Column::default`.
    GeneratedAlways,
    /// Computed column; `stored` distinguishes `STORED` from `VIRTUAL`.
    Computed {
        /// Whether the computed value is physically stored.
        stored: bool,
    },
}

/// A constraint on an entity: primary key, foreign key, unique or check.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Constraint {
    /// The constraint's stable identity.
    pub id: ConstraintId,
    /// What kind of constraint this is; foreign keys carry their target here.
    pub kind: ConstraintKind,
    /// Constrained columns, in declared order.
    pub columns: Vec<ColumnId>,
    /// Constraint name; anonymous inline constraints have `None`.
    pub name: Option<String>,
    /// SQL expression, required for check constraints, optional elsewhere
    /// (e.g. an index-backed unique constraint).
    pub expression: Option<String>,
    /// Whether and how the engine enforces the constraint.
    pub enforcement: EnforcementMeta,
}

/// The kind of a constraint; foreign keys carry their referenced side.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConstraintKind {
    /// Primary key.
    PrimaryKey,
    /// Foreign key into `ref_entity`; `ref_columns` pair positionally with
    /// the constraint's own `columns` (matching arity is a validation rule).
    ForeignKey {
        /// The referenced entity.
        ref_entity: EntityId,
        /// Referenced columns, in the same order as `Constraint::columns`.
        ref_columns: Vec<ColumnId>,
        /// ON DELETE action, when the engine/model specifies one.
        on_delete: Option<ReferentialAction>,
        /// ON UPDATE action, when the engine/model specifies one.
        on_update: Option<ReferentialAction>,
    },
    /// Unique constraint.
    Unique,
    /// Check constraint; the predicate is `Constraint::expression`.
    Check,
}

/// Whether and how an engine enforces a constraint.
#[derive(Copy, Clone, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
pub struct EnforcementMeta {
    /// The engine actively enforces the constraint (false for `NOT ENFORCED`
    /// or purely informational constraints).
    pub enforced: bool,
    /// Existing rows were/are validated (false for Postgres `NOT VALID`).
    pub validated: bool,
}

impl Default for EnforcementMeta {
    fn default() -> Self {
        // Constraints are assumed real unless an import says otherwise.
        Self {
            enforced: true,
            validated: true,
        }
    }
}

/// One key member of an index: a column reference or an expression, with an
/// optional sort direction.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexKey {
    /// The indexed column; `None` when the key is an expression.
    pub column: Option<ColumnId>,
    /// Sort direction; `None` means the engine default (ascending).
    pub direction: Option<SortDirection>,
    /// Key expression text, required when `column` is `None` (e.g.
    /// `lower(email)`), and always `None` for plain column keys.
    pub expression: Option<String>,
}

/// Index key sort direction.
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SortDirection {
    /// Ascending (the default).
    Asc,
    /// Descending.
    Desc,
}

/// A secondary index.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Index {
    /// The index's stable identity.
    pub id: IndexId,
    /// Index name, unique within its entity under the schema's policy.
    pub name: String,
    /// Index method (e.g. `btree`, `gin`, `hash`), where the engine has one.
    pub method: Option<String>,
    /// Key members in declared order.
    pub keys: Vec<IndexKey>,
    /// Covering (INCLUDE) columns.
    pub includes: Vec<ColumnId>,
    /// Partial-index predicate (e.g. `WHERE deleted_at IS NULL`).
    pub predicate: Option<String>,
    /// Whether the index enforces uniqueness.
    pub unique: bool,
    /// Vendor-specific properties (e.g. `fillfactor`), preserved verbatim.
    pub vendor_properties: BTreeMap<String, String>,
}

/// A relationship edge drawn between two entities.
///
/// Foreign-key edges mirror the constraint's data so the canvas can render
/// and edit them without joining through `ConstraintKind::ForeignKey`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Relationship {
    /// The relationship's stable identity.
    pub id: RelationshipId,
    /// The "many"/child side for foreign keys; the edge's start point.
    pub source_entity: EntityId,
    /// The "one"/parent side for foreign keys; the edge's end point.
    pub target_entity: EntityId,
    /// Ordered `(source column, target column)` pairs; a foreign key's pairs
    /// must all resolve, and a composite foreign key's order is semantic.
    pub column_pairs: Vec<(ColumnId, ColumnId)>,
    /// Why this edge exists.
    pub kind: RelationshipKind,
    /// Declared cardinality.
    pub cardinality: Cardinality,
    /// ON DELETE action, for foreign keys.
    pub on_delete: Option<ReferentialAction>,
    /// ON UPDATE action, for foreign keys.
    pub on_update: Option<ReferentialAction>,
    /// Where the edge came from.
    pub provenance: Provenance,
    /// Name of the backing constraint, when there is one.
    pub constraint_name: Option<String>,
}

/// Why a relationship edge exists.
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RelationshipKind {
    /// Backed by a real foreign key constraint.
    ForeignKey,
    /// A dependency (e.g. a view depending on its base tables), drawn
    /// differently from FK edges per the parity contract.
    Dependency,
    /// A purely logical/user-drawn association with no constraint.
    Logical,
}

/// Edge cardinality, as declared by the user or derived from the constraint.
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Cardinality {
    /// 1:1.
    OneToOne,
    /// 1:N (parent on the target side).
    OneToMany,
    /// N:1 (parent on the target side).
    ManyToOne,
    /// N:M.
    ManyToMany,
}

/// A referential action on a foreign key.
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReferentialAction {
    /// `ON DELETE/UPDATE CASCADE`.
    Cascade,
    /// `ON DELETE/UPDATE RESTRICT`.
    Restrict,
    /// `ON DELETE/UPDATE NO ACTION`.
    NoAction,
    /// `ON DELETE/UPDATE SET NULL`.
    SetNull,
    /// `ON DELETE/UPDATE SET DEFAULT`.
    SetDefault,
}

/// Where a relationship came from — drives refresh and conflict behavior.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Provenance {
    /// Imported from a source, optionally backed by a specific constraint.
    Imported {
        /// The source the edge was imported from.
        source: SourceId,
        /// The backing constraint, when the source reported one.
        constraint: Option<ConstraintId>,
    },
    /// Drawn or added by a user in the editor.
    UserCreated,
    /// Suggested by analysis (e.g. name heuristics); never silently promoted
    /// to a real constraint.
    Inferred,
}

/// A user-defined type.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustomType {
    /// The type's stable identity.
    pub id: TypeId,
    /// The schema the type lives in; `None` for engines without schema
    /// scoping of types.
    pub schema: Option<SchemaId>,
    /// Type name, unique within its schema under the schema's policy.
    pub name: String,
    /// What kind of user-defined type this is.
    pub kind: CustomTypeKind,
    /// Definition text: enum values, domain predicate, member list —
    /// dialect-shaped and never reinterpreted.
    pub definition: Option<String>,
    /// Other user-defined types this one depends on (e.g. a composite over a
    /// domain), as a dependency-ordered list.
    pub dependencies: Vec<TypeId>,
}

/// The kind of a user-defined type.
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CustomTypeKind {
    /// Enumerated type with named values (in `definition`).
    Enum,
    /// Domain: a base type plus constraint (in `definition`).
    Domain,
    /// Composite/record type with named members (in `definition`).
    Composite,
    /// An opaque vendor type preserved as-is.
    Opaque,
}

/// An 8-bit RGBA color.
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Serialize, Deserialize)]
pub struct Rgba8 {
    /// Red channel.
    pub r: u8,
    /// Green channel.
    pub g: u8,
    /// Blue channel.
    pub b: u8,
    /// Alpha channel (255 = opaque).
    pub a: u8,
}

impl Rgba8 {
    /// The neutral tint used when a color was never chosen.
    pub const NEUTRAL: Self = Self {
        r: 128,
        g: 128,
        b: 128,
        a: 255,
    };

    /// Builds a color from its channels.
    #[must_use]
    pub const fn new(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }

    /// Parses `#RRGGBB` or `#RRGGBBAA` (with or without the `#`).
    #[must_use]
    pub fn from_hex(text: &str) -> Option<Self> {
        let digits = text.strip_prefix('#').unwrap_or(text);
        if digits.len() != 6 && digits.len() != 8 {
            return None;
        }
        if !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let channel = |i: usize| u8::from_str_radix(&digits[i..i + 2], 16).ok();
        let (r, g, b) = (channel(0)?, channel(2)?, channel(4)?);
        let a = if digits.len() == 8 { channel(6)? } else { 255 };
        Some(Self { r, g, b, a })
    }

    /// Formats as `#rrggbb`, or `#rrggbbaa` when not fully opaque.
    #[must_use]
    pub fn to_hex(&self) -> String {
        if self.a == 255 {
            format!("#{:02x}{:02x}{:02x}", self.r, self.g, self.b)
        } else {
            format!("#{:02x}{:02x}{:02x}{:02x}", self.r, self.g, self.b, self.a)
        }
    }
}

impl std::fmt::Display for Rgba8 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.to_hex())
    }
}

/// A named colored area grouping entities on the canvas. Areas nest through
/// `parent` (the graph must stay acyclic) and own a member list.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Area {
    /// The area's stable identity.
    pub id: AreaId,
    /// Enclosing area, if nested.
    pub parent: Option<AreaId>,
    /// Area name.
    pub name: String,
    /// Fill/tint color.
    pub color: Rgba8,
    /// Member entities. Policy: an entity has one primary group, so
    /// membership in two areas is a validation warning.
    pub members: Vec<EntityId>,
    /// The area's rectangle in world coordinates.
    pub rect: Rect,
    /// Whether nested content is collapsed.
    pub collapsed: bool,
}

/// What a note is pinned to, if anything.
#[derive(Copy, Clone, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoteAnchor {
    /// Pinned to an entity.
    Entity(EntityId),
    /// Pinned to one column of an entity.
    Column(EntityId, ColumnId),
}

/// Visual styling of a note. All fixed point — nothing here is a float.
#[derive(Copy, Clone, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
pub struct NoteStyle {
    /// Note background tint.
    pub color: Rgba8,
    /// Text size in logical pixels.
    pub font_size: LogicalPx,
}

impl Default for NoteStyle {
    fn default() -> Self {
        Self {
            color: Rgba8::NEUTRAL,
            font_size: LogicalPx(208), // 13 px — the app's default text size.
        }
    }
}

/// A free-standing note on the canvas.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Note {
    /// The note's stable identity.
    pub id: NoteId,
    /// Note text.
    pub text: String,
    /// What the note is pinned to, if anything.
    pub anchor: Option<NoteAnchor>,
    /// Visual styling.
    pub style: NoteStyle,
    /// The note's rectangle in world coordinates.
    pub rect: Rect,
}

/// Shared presentation state of the diagram (canonical, collaborative):
/// positions, sizes, display modes, shared colors, manual edge waypoints and
/// z-order. Personal viewport/camera state lives in [`PersonalView`], which
/// is never canonical.
#[derive(Clone, Debug, PartialEq, Default, Serialize, Deserialize)]
pub struct DiagramLayout {
    /// Entity positions.
    pub positions: BTreeMap<EntityId, Point>,
    /// Entity card sizes.
    pub sizes: BTreeMap<EntityId, Size>,
    /// Per-entity display mode (compact vs expanded).
    pub display_modes: BTreeMap<EntityId, DisplayMode>,
    /// Shared entity colors (visible to all collaborators).
    pub entity_colors: BTreeMap<EntityId, Rgba8>,
    /// Manual waypoints per relationship edge, in path order.
    pub edge_waypoints: BTreeMap<RelationshipId, Vec<Point>>,
    /// Entity draw order, back to front. Entities absent from the list draw
    /// on top in map order; derived state, stored for layout round trips.
    pub z_order: Vec<EntityId>,
}

/// How much detail an entity card shows.
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DisplayMode {
    /// Header only.
    Compact,
    /// All fields.
    Expanded,
}

/// The canonical diagram document: structure, shared presentation and
/// extensions. Personal viewport state is deliberately not part of it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Diagram {
    /// The diagram's identity — stable across renames and moves.
    pub id: DiagramId,
    /// Canonical format version; see [`FORMAT_VERSION`].
    pub format_version: u32,
    /// Diagram name.
    pub name: String,
    /// The dialect the diagram designs for.
    pub dialect: Dialect,
    /// Attached sources, keyed by ID.
    pub sources: BTreeMap<SourceId, SourceDescriptor>,
    /// Schemas, keyed by ID.
    pub schemas: BTreeMap<SchemaId, Schema>,
    /// Entities, keyed by ID.
    pub entities: BTreeMap<EntityId, Entity>,
    /// Relationships (edges), keyed by ID.
    pub relationships: BTreeMap<RelationshipId, Relationship>,
    /// User-defined types, keyed by ID.
    pub custom_types: BTreeMap<TypeId, CustomType>,
    /// Areas, keyed by ID.
    pub areas: BTreeMap<AreaId, Area>,
    /// Notes, keyed by ID.
    pub notes: BTreeMap<NoteId, Note>,
    /// Shared presentation state.
    pub layout: DiagramLayout,
    /// Namespaced extension fields.
    pub extensions: ExtensionBag,
}

impl Diagram {
    /// A new, empty diagram at the current format version.
    #[must_use]
    pub fn new(id: DiagramId, name: impl Into<String>, dialect: Dialect) -> Self {
        Self {
            id,
            format_version: FORMAT_VERSION,
            name: name.into(),
            dialect,
            sources: BTreeMap::new(),
            schemas: BTreeMap::new(),
            entities: BTreeMap::new(),
            relationships: BTreeMap::new(),
            custom_types: BTreeMap::new(),
            areas: BTreeMap::new(),
            notes: BTreeMap::new(),
            layout: DiagramLayout::default(),
            extensions: ExtensionBag::new(),
        }
    }

    /// One entity, if present.
    #[must_use]
    pub fn entity(&self, id: EntityId) -> Option<&Entity> {
        self.entities.get(&id)
    }

    /// Looks up a column anywhere in the diagram.
    ///
    /// This scans the entities; a hot path (rendering, hit testing) should
    /// build a derived ID→column index instead of calling this per frame.
    #[must_use]
    pub fn find_column(&self, id: ColumnId) -> Option<(&Entity, &Column)> {
        self.entities
            .values()
            .find_map(|entity| entity.column_data.get(&id).map(|column| (entity, column)))
    }

    /// The columns of an entity, in the entity's declared order, skipping
    /// any ID that lost its record (validation reports those separately).
    #[must_use]
    pub fn columns_in_order<'a>(&'a self, entity: &'a Entity) -> Vec<&'a Column> {
        entity
            .columns
            .iter()
            .filter_map(|id| entity.column_data.get(id))
            .collect()
    }

    /// A duplicate of this diagram whose every ID is new, derived
    /// deterministically from the old IDs via UUIDv5 under `namespace`
    /// (no entropy, so the same inputs always produce the same clone —
    /// reproducible and testable). The top-level ID is `new_id` verbatim.
    ///
    /// This is the "duplicate with new identity" primitive the library and
    /// import flows need: nothing in the clone collides with the original,
    /// yet the mapping from old to new ID is a pure function.
    #[must_use]
    pub fn with_fresh_identity(&self, new_id: DiagramId, namespace: uuid::Uuid) -> Self {
        let estimated_ids = self.sources.len()
            + self.schemas.len()
            + self.entities.len() * 8
            + self.relationships.len()
            + self.custom_types.len()
            + self.areas.len()
            + self.notes.len();
        let mut fresh = FreshIds::new(namespace, estimated_ids);
        let mut clone = Self::new(new_id, self.name.clone(), self.dialect);
        clone.format_version = self.format_version;
        clone.sources = self
            .sources
            .iter()
            .map(|(id, source)| (fresh.source(*id), source.clone()))
            .collect();
        clone.schemas = self
            .schemas
            .iter()
            .map(|(id, schema)| {
                let fresh_id = fresh.schema(*id);
                let fresh_schema = Schema {
                    id: fresh_id,
                    source: schema.source.map(|s| fresh.source(s)),
                    name: schema.name.clone(),
                    comment: schema.comment.clone(),
                    comparison: schema.comparison,
                };
                (fresh_id, fresh_schema)
            })
            .collect();
        clone.entities = self
            .entities
            .iter()
            .map(|(id, entity)| {
                let fresh_entity_id = fresh.entity(*id);
                let fresh_schema = fresh.schema(entity.schema);
                let source_identity =
                    entity
                        .source_identity
                        .as_ref()
                        .map(|identity| SourceIdentity {
                            source: fresh.source(identity.source),
                            qualified_name: identity.qualified_name.clone(),
                            object_ref: identity.object_ref.clone(),
                            fingerprint: identity.fingerprint,
                        });
                let column_data = entity
                    .column_data
                    .iter()
                    .map(|(column_id, column)| {
                        let fresh_col_id = fresh.column(*column_id);
                        let mut fresh_col = column.clone();
                        fresh_col.id = fresh_col_id;
                        (fresh_col_id, fresh_col)
                    })
                    .collect();
                let columns = entity.columns.iter().map(|c| fresh.column(*c)).collect();
                let constraints = entity
                    .constraints
                    .iter()
                    .map(|(constraint_id, constraint)| {
                        let fresh_cid = fresh.constraint(*constraint_id);
                        let kind = match &constraint.kind {
                            ConstraintKind::PrimaryKey => ConstraintKind::PrimaryKey,
                            ConstraintKind::Unique => ConstraintKind::Unique,
                            ConstraintKind::Check => ConstraintKind::Check,
                            ConstraintKind::ForeignKey {
                                ref_entity,
                                ref_columns,
                                on_delete,
                                on_update,
                            } => ConstraintKind::ForeignKey {
                                ref_entity: fresh.entity(*ref_entity),
                                ref_columns: ref_columns.iter().map(|c| fresh.column(*c)).collect(),
                                on_delete: *on_delete,
                                on_update: *on_update,
                            },
                        };
                        let fresh_constraint = Constraint {
                            id: fresh_cid,
                            kind,
                            columns: constraint
                                .columns
                                .iter()
                                .map(|c| fresh.column(*c))
                                .collect(),
                            name: constraint.name.clone(),
                            expression: constraint.expression.clone(),
                            enforcement: constraint.enforcement,
                        };
                        (fresh_cid, fresh_constraint)
                    })
                    .collect();
                let indexes = entity
                    .indexes
                    .iter()
                    .map(|(index_id, index)| {
                        let fresh_idx_id = fresh.index(*index_id);
                        let keys = index
                            .keys
                            .iter()
                            .map(|key| IndexKey {
                                column: key.column.map(|c| fresh.column(c)),
                                direction: key.direction,
                                expression: key.expression.clone(),
                            })
                            .collect();
                        let fresh_index = Index {
                            id: fresh_idx_id,
                            name: index.name.clone(),
                            method: index.method.clone(),
                            keys,
                            includes: index.includes.iter().map(|c| fresh.column(*c)).collect(),
                            predicate: index.predicate.clone(),
                            unique: index.unique,
                            vendor_properties: index.vendor_properties.clone(),
                        };
                        (fresh_idx_id, fresh_index)
                    })
                    .collect();
                let fresh_entity = Entity {
                    id: fresh_entity_id,
                    schema: fresh_schema,
                    kind: entity.kind,
                    name: entity.name.clone(),
                    columns,
                    column_data,
                    constraints,
                    indexes,
                    comment: entity.comment.clone(),
                    definition: entity.definition.clone(),
                    source_identity,
                };
                // The new map is keyed by the fresh identity; the diagram ID
                // itself stays whatever the caller passed.
                (fresh_entity_id, fresh_entity)
            })
            .collect();
        clone.relationships = self
            .relationships
            .iter()
            .map(|(id, relationship)| {
                let fresh_rel_id = fresh.relationship(*id);
                let provenance = match &relationship.provenance {
                    Provenance::Imported { source, constraint } => Provenance::Imported {
                        source: fresh.source(*source),
                        constraint: constraint.map(|c| fresh.constraint(c)),
                    },
                    Provenance::UserCreated => Provenance::UserCreated,
                    Provenance::Inferred => Provenance::Inferred,
                };
                let fresh_rel = Relationship {
                    id: fresh_rel_id,
                    source_entity: fresh.entity(relationship.source_entity),
                    target_entity: fresh.entity(relationship.target_entity),
                    column_pairs: relationship
                        .column_pairs
                        .iter()
                        .map(|(source, target)| (fresh.column(*source), fresh.column(*target)))
                        .collect(),
                    kind: relationship.kind,
                    cardinality: relationship.cardinality,
                    on_delete: relationship.on_delete,
                    on_update: relationship.on_update,
                    provenance,
                    constraint_name: relationship.constraint_name.clone(),
                };
                (fresh_rel_id, fresh_rel)
            })
            .collect();
        clone.custom_types = self
            .custom_types
            .iter()
            .map(|(id, custom_type)| {
                let fresh_type_id = fresh.custom_type(*id);
                let fresh_type = CustomType {
                    id: fresh_type_id,
                    schema: custom_type.schema.map(|s| fresh.schema(s)),
                    name: custom_type.name.clone(),
                    kind: custom_type.kind,
                    definition: custom_type.definition.clone(),
                    dependencies: custom_type
                        .dependencies
                        .iter()
                        .map(|t| fresh.custom_type(*t))
                        .collect(),
                };
                (fresh_type_id, fresh_type)
            })
            .collect();
        clone.areas = self
            .areas
            .iter()
            .map(|(id, area)| {
                let fresh_area_id = fresh.area(*id);
                let fresh_area = Area {
                    id: fresh_area_id,
                    name: area.name.clone(),
                    color: area.color,
                    rect: area.rect,
                    parent: area.parent.map(|p| fresh.area(p)),
                    members: area.members.iter().map(|e| fresh.entity(*e)).collect(),
                    collapsed: area.collapsed,
                };
                (fresh_area_id, fresh_area)
            })
            .collect();
        clone.notes = self
            .notes
            .iter()
            .map(|(id, note)| {
                let fresh_note_id = fresh.note(*id);
                let anchor = note.anchor.map(|anchor| match anchor {
                    NoteAnchor::Entity(entity) => NoteAnchor::Entity(fresh.entity(entity)),
                    NoteAnchor::Column(entity, column) => {
                        NoteAnchor::Column(fresh.entity(entity), fresh.column(column))
                    }
                });
                let fresh_note = Note {
                    id: fresh_note_id,
                    text: note.text.clone(),
                    rect: note.rect,
                    anchor,
                    style: note.style,
                };
                (fresh_note_id, fresh_note)
            })
            .collect();
        let layout = &self.layout;
        clone.layout = DiagramLayout {
            positions: layout
                .positions
                .iter()
                .map(|(id, point)| (fresh.entity(*id), *point))
                .collect(),
            sizes: layout
                .sizes
                .iter()
                .map(|(id, size)| (fresh.entity(*id), *size))
                .collect(),
            display_modes: layout
                .display_modes
                .iter()
                .map(|(id, mode)| (fresh.entity(*id), *mode))
                .collect(),
            entity_colors: layout
                .entity_colors
                .iter()
                .map(|(id, color)| (fresh.entity(*id), *color))
                .collect(),
            edge_waypoints: layout
                .edge_waypoints
                .iter()
                .map(|(id, points)| (fresh.relationship(*id), points.clone()))
                .collect(),
            z_order: layout.z_order.iter().map(|e| fresh.entity(*e)).collect(),
        };
        // Extension values are opaque; preserving the bag verbatim keeps
        // vendor data attached to the clone without reinterpretation.
        clone.extensions = self.extensions.clone();
        clone
    }
}

/// Pure-function ID mapper used by [`Diagram::with_fresh_identity`]: every
/// new ID is UUIDv5 of the old ID's 16 bytes under the caller's namespace,
/// memoized so each source UUID is hashed at most once.
struct FreshIds {
    namespace: uuid::Uuid,
    cache: std::collections::HashMap<uuid::Uuid, uuid::Uuid>,
}

impl FreshIds {
    fn new(namespace: uuid::Uuid, capacity: usize) -> Self {
        Self {
            namespace,
            cache: std::collections::HashMap::with_capacity(capacity),
        }
    }

    fn derive(&mut self, old: uuid::Uuid) -> uuid::Uuid {
        *self
            .cache
            .entry(old)
            .or_insert_with(|| uuid::Uuid::new_v5(&self.namespace, old.as_bytes()))
    }

    fn source(&mut self, old: SourceId) -> SourceId {
        SourceId::from(self.derive(old.as_uuid()))
    }

    fn schema(&mut self, old: SchemaId) -> SchemaId {
        SchemaId::from(self.derive(old.as_uuid()))
    }

    fn entity(&mut self, old: EntityId) -> EntityId {
        EntityId::from(self.derive(old.as_uuid()))
    }

    fn column(&mut self, old: ColumnId) -> ColumnId {
        ColumnId::from(self.derive(old.as_uuid()))
    }

    fn constraint(&mut self, old: ConstraintId) -> ConstraintId {
        ConstraintId::from(self.derive(old.as_uuid()))
    }

    fn index(&mut self, old: IndexId) -> IndexId {
        IndexId::from(self.derive(old.as_uuid()))
    }

    fn custom_type(&mut self, old: TypeId) -> TypeId {
        TypeId::from(self.derive(old.as_uuid()))
    }

    fn area(&mut self, old: AreaId) -> AreaId {
        AreaId::from(self.derive(old.as_uuid()))
    }

    fn note(&mut self, old: NoteId) -> NoteId {
        NoteId::from(self.derive(old.as_uuid()))
    }

    fn relationship(&mut self, old: RelationshipId) -> RelationshipId {
        RelationshipId::from(self.derive(old.as_uuid()))
    }
}
