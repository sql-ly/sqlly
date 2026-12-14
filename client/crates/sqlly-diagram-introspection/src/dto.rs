//! Normalized import records: the engine-independent shape every provider
//! populates, with source provenance per object.
//!
//! These DTOs are deliberately ID-free — stable diagram IDs are allocated
//! later, at commit time (Spec §8 "User workflow" step 5). References
//! between objects are qualified names, positional where the engine makes
//! order semantic (composite key members, index keys). Reused model types
//! ([`DefaultExpr`](sqlly_diagram_model::DefaultExpr),
//! [`GenerationKind`](sqlly_diagram_model::GenerationKind), …) are the
//! ID-free value enums from `sqlly-diagram-model`, so adapters cannot
//! smuggle in half-built diagram records.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use sqlly_diagram_model::{
    CustomTypeKind, DefaultExpr, EnforcementMeta, GenerationKind, ReferentialAction, SortDirection,
};

use crate::scope::qualified_name;

/// Per-object source provenance, the values Spec §8's refresh section says
/// to store: "provider stable identifier if reliable, qualified name,
/// source fingerprint" — plus the DDL line when the provider read text.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceProvenance {
    /// The provider's own stable identifier for the object (SQL Server
    /// `object_id`, Postgres OID, `sqlite_schema` rowid), when reliable.
    /// `None` means identity is qualified-name-only, and refresh matching
    /// must not pretend otherwise.
    pub provider_id: Option<String>,
    /// Schema-qualified name as the source reported it (`dbo.customers`).
    pub qualified_name: String,
    /// Fingerprint of this object's metadata as imported: SHA-256 over the
    /// canonical JSON of the normalized record. The refresh comparison
    /// treats a mismatch as "the source object drifted".
    pub fingerprint: [u8; 32],
    /// 1-based line in the DDL/definition text this object was read from,
    /// when the provider parsed text (SQLite pragmas/DDL, view bodies).
    /// `None` for catalog-query providers, which have no line to point at.
    pub source_line: Option<u32>,
}

impl SourceProvenance {
    /// Provenance for an object fingerprinted from its normalized record.
    #[must_use]
    pub fn fingerprinted(
        provider_id: Option<String>,
        schema: Option<&str>,
        name: &str,
        record: &impl Serialize,
    ) -> Self {
        Self {
            provider_id,
            qualified_name: qualified_name(schema, name),
            fingerprint: crate::result::fingerprint_value(record),
            source_line: None,
        }
    }

    /// Attaches a DDL line to this provenance.
    #[must_use]
    pub const fn at_line(mut self, line: u32) -> Self {
        self.source_line = Some(line);
        self
    }
}

/// Which parts of an object's metadata the import could actually read.
///
/// Spec §8: "Track partial metadata; distinguish missing permissions from
/// genuinely absent constraints." A table with `Complete` constraints has
/// none because the source has none; `Partial` with
/// [`MetadataGapCause::PermissionDenied`] means the import could not ask.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MetadataCoverage {
    /// Everything the request asked for was read.
    Complete,
    /// Some requested metadata could not be read: `missing` names the
    /// areas, `cause` says why.
    Partial {
        /// Areas of metadata that are absent-but-requested.
        missing: BTreeSet<MetadataArea>,
        /// Why those areas are absent.
        cause: MetadataGapCause,
    },
}

impl MetadataCoverage {
    /// True when nothing was withheld.
    #[must_use]
    pub const fn is_complete(&self) -> bool {
        matches!(self, MetadataCoverage::Complete)
    }
}

/// An area of metadata an import can read or fail to read.
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MetadataArea {
    /// Column list of the object.
    Columns,
    /// Constraints (PK/FK/unique/check).
    Constraints,
    /// Secondary indexes.
    Indexes,
    /// Comments/extended properties.
    Comments,
    /// User-defined types.
    Types,
    /// View-to-base-object dependency edges.
    ViewDependencies,
}

/// Why a metadata area is absent from an import.
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MetadataGapCause {
    /// The connection's principal was not allowed to read the catalog
    /// (permission denied), as opposed to the source genuinely having none.
    PermissionDenied,
    /// The engine does not expose this metadata through its catalogs.
    EngineDoesNotExpose,
    /// The user cancelled the import before this area completed.
    Cancelled,
    /// The catalog query for this area exceeded its budget.
    TimedOut,
}

/// One kind of constraint, in name-based form.
///
/// Diagram-level constraint records carry typed IDs; this DTO carries the
/// source's names, and the FK target is kept as a qualified table name plus
/// positional column list until commit pairs them with real entities.
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImportedConstraintKind {
    /// Primary key.
    PrimaryKey,
    /// Foreign key; `ImportedConstraint::references` carries the target.
    ForeignKey,
    /// Unique constraint.
    Unique,
    /// Check constraint; the predicate is `ImportedConstraint::expression`.
    Check,
}

/// A foreign key's referenced side: target table (qualified) and columns,
/// positional with the constraint's own `columns`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportedReference {
    /// Referenced table, schema-qualified as the source spelled it.
    pub table: String,
    /// Referenced columns, in the same order as the FK's own columns.
    pub columns: Vec<String>,
}

/// A constraint on an imported table or view, name-based.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportedConstraint {
    /// Constraint name; anonymous inline constraints have `None`.
    pub name: Option<String>,
    /// What kind of constraint this is.
    pub kind: ImportedConstraintKind,
    /// Constrained columns by name, in declared order — composite order is
    /// semantic and preserved (Spec §8 step 4).
    pub columns: Vec<String>,
    /// Foreign key target. `None` for every other kind — and `None` with a
    /// diagnostic when the provider could not read it.
    pub references: Option<ImportedReference>,
    /// Check predicate, or any constraint expression the source reports.
    pub expression: Option<String>,
    /// ON DELETE / ON UPDATE actions, when the source reports them.
    pub on_delete: Option<ReferentialAction>,
    pub on_update: Option<ReferentialAction>,
    /// Whether and how the engine enforces this constraint (ClickHouse
    /// informational constraints report `enforced: false`).
    pub enforcement: EnforcementMeta,
    /// DDL line the constraint was parsed from, when known.
    pub source_line: Option<u32>,
}

/// One key member of an imported index: a column or an expression.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportedIndexKey {
    /// The indexed column name; `None` when the key is an expression.
    pub column: Option<String>,
    /// Sort direction; `None` means the engine default (ascending).
    pub direction: Option<SortDirection>,
    /// Key expression text, required when `column` is `None`.
    pub expression: Option<String>,
}

/// A secondary (or primary-backing) index on an imported table.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportedIndex {
    /// Index name as the source spells it.
    pub name: String,
    /// True when this index backs the table's primary key.
    pub primary: bool,
    /// Index method (`btree`, `gin`, `hash`), where the engine has one.
    pub method: Option<String>,
    /// Key members in declared order.
    pub keys: Vec<ImportedIndexKey>,
    /// Covering (INCLUDE) columns.
    pub includes: Vec<String>,
    /// Partial-index predicate (`WHERE deleted_at IS NULL`).
    pub predicate: Option<String>,
    /// Whether the index enforces uniqueness.
    pub unique: bool,
    /// Vendor-specific properties, preserved verbatim.
    pub vendor_properties: BTreeMap<String, String>,
    /// DDL line the index was parsed from, when known.
    pub source_line: Option<u32>,
}

/// One column of an imported table or view.
///
/// Mirrors the diagram's [`sqlly_diagram_model::Column`] shape minus IDs,
/// so adapters map field-for-field and the refresh diff can compare them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportedColumn {
    /// Column name as the source spells it — original case preserved
    /// (Spec §8 step 4: "Preserve composite order, original case and
    /// quoted identifiers").
    pub name: String,
    /// Position in the source's own numbering; only monotonicity is
    /// invariant across engines.
    pub ordinal: u32,
    /// Normalized SQLLY type name, the cross-dialect basis.
    pub normalized_type: String,
    /// Vendor type string as imported (`varchar(50)`).
    pub raw_type: String,
    /// Length for length-bounded types.
    pub length: Option<u32>,
    /// Numeric precision.
    pub precision: Option<u32>,
    /// Numeric scale; can be negative on some engines.
    pub scale: Option<i32>,
    /// Whether the column accepts NULL.
    pub nullable: bool,
    /// Default literal or expression.
    pub default: Option<DefaultExpr>,
    /// Identity/generated classification.
    pub generation: Option<GenerationKind>,
    /// Column-level collation, when the engine allows one.
    pub collation: Option<String>,
    /// Column comment, when the source has one.
    pub comment: Option<String>,
    /// DDL line the column was parsed from, when known.
    pub source_line: Option<u32>,
}

/// An imported base table.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportedTable {
    /// Owning schema; `None` for flat engines (SQLite/D1).
    pub schema: Option<String>,
    /// Table name as the source spells it.
    pub name: String,
    /// Source provenance: provider id, qualified name, fingerprint, line.
    pub provenance: SourceProvenance,
    /// Columns in source ordinal order.
    pub columns: Vec<ImportedColumn>,
    /// Constraints, deterministically ordered by the importing adapter.
    pub constraints: Vec<ImportedConstraint>,
    /// Indexes, deterministically ordered by the importing adapter.
    pub indexes: Vec<ImportedIndex>,
    /// Table comment, when the source has one.
    pub comment: Option<String>,
    /// What metadata could be read for this table.
    pub coverage: MetadataCoverage,
}

impl ImportedTable {
    /// The schema-qualified table name (`dbo.customers`).
    #[must_use]
    pub fn qualified_name(&self) -> String {
        qualified_name(self.schema.as_deref(), &self.name)
    }
}

/// An imported view or materialized view.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportedView {
    /// Owning schema; `None` for flat engines.
    pub schema: Option<String>,
    /// View name as the source spells it.
    pub name: String,
    /// True for materialized views.
    pub materialized: bool,
    /// The view's SQL definition, when the source exposes one.
    pub definition: Option<String>,
    /// Result columns of the view, in source order.
    pub columns: Vec<ImportedColumn>,
    /// Base objects this view reads (SQL Server
    /// `sql_expression_dependencies`, Postgres `pg_depend`, …) as qualified
    /// names — the "available view dependencies" of Spec §8 step 4.
    pub dependencies: Vec<String>,
    /// View comment, when the source has one.
    pub comment: Option<String>,
    /// Source provenance: provider id, qualified name, fingerprint, line.
    pub provenance: SourceProvenance,
    /// What metadata could be read for this view.
    pub coverage: MetadataCoverage,
}

impl ImportedView {
    /// The schema-qualified view name.
    #[must_use]
    pub fn qualified_name(&self) -> String {
        qualified_name(self.schema.as_deref(), &self.name)
    }
}

/// An imported user-defined type (Postgres enum/domain, alias type, …).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportedCustomType {
    /// Owning schema; `None` when the engine does not scope types.
    pub schema: Option<String>,
    /// Type name as the source spells it.
    pub name: String,
    /// What kind of user-defined type this is.
    pub kind: CustomTypeKind,
    /// Definition text: enum values, domain predicate, member list.
    pub definition: Option<String>,
    /// Other user-defined types this one depends on, as qualified names.
    pub dependencies: Vec<String>,
    /// Source provenance: provider id, qualified name, fingerprint, line.
    pub provenance: SourceProvenance,
}

impl ImportedCustomType {
    /// The schema-qualified type name.
    #[must_use]
    pub fn qualified_name(&self) -> String {
        qualified_name(self.schema.as_deref(), &self.name)
    }
}

/// A referenced-but-not-imported object materialized per the boundary
/// policy as an external placeholder (Spec §8 step 3: "Default to
/// placeholders for external FK endpoints, with clear missing-schema
/// labels").
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportedPlaceholder {
    /// Owning schema; `None` for flat engines.
    pub schema: Option<String>,
    /// Object name as the source spells it.
    pub name: String,
    /// Qualified names of the imported objects that reference this one —
    /// the "expand/import" justification shown in the UI.
    pub referenced_by: Vec<String>,
    /// How many boundary hops away this sits: 0 for a direct reference from
    /// an in-scope object, 1 when reached through one expanded table, …
    pub hop: u32,
    /// Source provenance for the placeholder (fingerprint over what the
    /// source could tell us about an unimported object — often just its
    /// name).
    pub provenance: SourceProvenance,
}

impl ImportedPlaceholder {
    /// The schema-qualified placeholder name.
    #[must_use]
    pub fn qualified_name(&self) -> String {
        qualified_name(self.schema.as_deref(), &self.name)
    }
}
