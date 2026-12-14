//! Native adapter (feature `native`): maps SQLLY's existing metadata
//! objects — `sqlly-core`'s object model — into this crate's normalized
//! DTOs.
//!
//! This is a *mapping* layer, deliberately: it never queries databases and
//! never reaches into `sqlly-engines` or any driver. When `sqlly-core`'s
//! object model lacks metadata a DTO needs, the adapter maps what exists
//! and reports the gap as an `adapter-gap` diagnostic (the task's rule:
//! "If sqlly-core's object model lacks something the DTO needs, report
//! it").
//!
//! Known gaps in `sqlly-core`'s object model, reported at mapping time:
//!
//! - [`ColumnInfo`] has no generated/stored flag (`is_computed` maps to
//!   `Computed { stored: false }` with a gap diagnostic).
//! - [`ColumnInfo::max_length`] is a byte length on several engines, not a
//!   character length; the adapter copies it into `length` only for
//!   length-bounded type-name families and reports the heuristic.
//! - [`ConstraintInfo`] carries no referenced table/columns, so foreign
//!   keys map without their target (gap diagnostic per FK).
//! - [`IndexInfo::columns`] carries no per-key sort direction; keys map
//!   direction-less (gap diagnostic per index).
//! - [`ObjectNode`] carries no engine-stable object id (the `ObjectId` is
//!   SQLLY-generated), no comments and no view definitions.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use sqlly_core::object_model::{
    ColumnInfo, ConstraintInfo, DatabaseInfo, IndexInfo, ObjectKind, ObjectNode,
};
use sqlly_diagram_model::{CustomTypeKind, Dialect, EnforcementMeta, ReferentialAction};

use crate::dto::{
    ImportedColumn, ImportedConstraint, ImportedConstraintKind, ImportedCustomType, ImportedIndex,
    ImportedIndexKey, ImportedPlaceholder, ImportedReference, ImportedTable, ImportedView,
    MetadataArea, MetadataCoverage, MetadataGapCause, SourceProvenance,
};
use crate::result::{ImportDiagnostic, ImportDiagnostics};
use crate::scope::{CatalogRef, fold_qualified_name, qualified_name};

/// The adapter's output for one table: the normalized record plus the
/// diagnostics the mapping generated.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MappedTable {
    /// The mapped table.
    pub table: ImportedTable,
    /// Diagnostics from the mapping itself (engine metadata the object
    /// model cannot express).
    pub gaps: Vec<ImportDiagnostic>,
}

/// Maps a `DatabaseInfo` into a catalog reference. `connection_ref` is a
/// reference to SQLLY's local connection-store entry — never a credential.
#[must_use]
pub fn map_database(
    info: &DatabaseInfo,
    dialect: Dialect,
    connection_ref: Option<String>,
) -> CatalogRef {
    CatalogRef::new(dialect, info.name.clone()).with_connection_ref(connection_ref)
}

/// Maps one column. `ordinal` is the column's position in the source's
/// numbering; `gaps` receives the heuristics the mapping had to apply.
#[must_use]
pub fn map_column(
    info: &ColumnInfo,
    ordinal: u32,
    gaps: &mut Vec<ImportDiagnostic>,
) -> ImportedColumn {
    let base = info
        .type_name
        .split('(')
        .next()
        .unwrap_or(&info.type_name)
        .trim()
        .to_ascii_lowercase();

    // max_length is a byte count on SQL Server-style metadata; treat it as
    // a character/byte length only for length-bounded type families.
    let length_bounded = is_length_bounded_base(&base);
    let length = if length_bounded && info.max_length > 0 {
        u32::try_from(info.max_length).ok()
    } else {
        None
    };
    if !length_bounded && info.max_length > 0 {
        let floor = if info.type_name.contains('(') {
            0
        } else {
            storage_size_floor_lower(&base)
        };
        if info.max_length != floor {
            gaps.push(ImportDiagnostic::adapter_gap(
                format!(
                    "max_length {} on non-length-bounded type {} treated as storage size and dropped",
                    info.max_length, info.type_name
                ),
                info.name.clone(),
            ));
        }
    }

    // Precision 0 is meaningless in the engines' catalogs; treat it as
    // absent, same for scale.
    let precision = if info.precision > 0 {
        Some(u32::from(info.precision))
    } else {
        None
    };
    let scale = if info.scale > 0 || precision.is_some() {
        Some(i32::from(info.scale))
    } else {
        None
    };

    let generation = if info.is_identity {
        Some(sqlly_diagram_model::GenerationKind::Identity)
    } else if info.is_computed {
        gaps.push(ImportDiagnostic::adapter_gap(
            "sqlly-core ColumnInfo does not expose whether a computed column is STORED; mapped as virtual",
            info.name.clone(),
        ));
        Some(sqlly_diagram_model::GenerationKind::Computed { stored: false })
    } else {
        None
    };

    ImportedColumn {
        name: info.name.clone(),
        ordinal,
        normalized_type: normalize_type_base(base),
        raw_type: info.type_name.clone(),
        length,
        precision,
        scale,
        nullable: info.is_nullable,
        default: info
            .default_value
            .clone()
            .map(sqlly_diagram_model::DefaultExpr::Expression),
        generation,
        collation: info.collation.clone(),
        comment: None,
        source_line: None,
    }
}

/// Maps one index. `gaps` receives a per-index diagnostic when the source
/// carries no per-key direction.
#[must_use]
pub fn map_index(info: &IndexInfo, gaps: &mut Vec<ImportDiagnostic>) -> ImportedIndex {
    if !info.columns.is_empty() {
        gaps.push(ImportDiagnostic::adapter_gap(
            "sqlly-core IndexInfo carries no per-key sort direction; keys mapped direction-less",
            info.name.clone(),
        ));
    }
    ImportedIndex {
        name: info.name.clone(),
        primary: info.is_primary_key,
        method: if info.type_desc.is_empty() {
            None
        } else {
            Some(info.type_desc.clone())
        },
        keys: info
            .columns
            .iter()
            .map(|column| ImportedIndexKey {
                column: Some(column.clone()),
                direction: None,
                expression: None,
            })
            .collect(),
        includes: info.included_columns.clone(),
        predicate: info
            .filter_definition
            .clone()
            .filter(|text| !text.is_empty()),
        unique: info.is_unique,
        vendor_properties: BTreeMap::new(),
        source_line: None,
    }
}

fn contains_ascii_ci(haystack: &str, needle_upper: &str) -> bool {
    let hay = haystack.as_bytes();
    let needle = needle_upper.as_bytes();
    if needle.is_empty() {
        return true;
    }
    if hay.len() < needle.len() {
        return false;
    }
    hay.windows(needle.len()).any(|window| {
        window
            .iter()
            .zip(needle.iter())
            .all(|(h, n)| h.to_ascii_uppercase() == *n)
    })
}

fn constraint_kind_debug_str(kind: ImportedConstraintKind) -> &'static str {
    match kind {
        ImportedConstraintKind::PrimaryKey => "PrimaryKey",
        ImportedConstraintKind::ForeignKey => "ForeignKey",
        ImportedConstraintKind::Unique => "Unique",
        ImportedConstraintKind::Check => "Check",
    }
}

fn sort_constraints(constraints: &mut [ImportedConstraint]) {
    constraints.sort_by(|a, b| {
        a.name
            .as_deref()
            .unwrap_or("")
            .cmp(b.name.as_deref().unwrap_or(""))
            .then_with(|| constraint_kind_debug_str(a.kind).cmp(constraint_kind_debug_str(b.kind)))
    });
}

/// Maps one constraint. Foreign keys map without their target — the
/// object model's `ConstraintInfo` has no referenced table/columns — and
/// the gap is reported per constraint.
#[must_use]
pub fn map_constraint(
    info: &ConstraintInfo,
    gaps: &mut Vec<ImportDiagnostic>,
) -> Option<ImportedConstraint> {
    let kind = if contains_ascii_ci(&info.type_desc, "PRIMARY KEY") {
        ImportedConstraintKind::PrimaryKey
    } else if contains_ascii_ci(&info.type_desc, "FOREIGN KEY") {
        ImportedConstraintKind::ForeignKey
    } else if contains_ascii_ci(&info.type_desc, "UNIQUE") {
        ImportedConstraintKind::Unique
    } else if contains_ascii_ci(&info.type_desc, "CHECK") {
        ImportedConstraintKind::Check
    } else {
        let other = info.type_desc.to_ascii_uppercase();
        gaps.push(ImportDiagnostic::adapter_gap(
            format!("unrecognized constraint type_desc {other:?}; constraint skipped"),
            info.name.clone(),
        ));
        return None;
    };
    if kind == ImportedConstraintKind::ForeignKey {
        gaps.push(ImportDiagnostic::adapter_gap(
            "sqlly-core ConstraintInfo carries no referenced table/columns; foreign key mapped without its target",
            info.name.clone(),
        ));
    }
    Some(ImportedConstraint {
        name: if info.name.is_empty() {
            None
        } else {
            Some(info.name.clone())
        },
        kind,
        columns: info.columns.clone(),
        references: None,
        expression: info.definition.clone(),
        on_delete: None,
        on_update: None,
        enforcement: sqlly_diagram_model::EnforcementMeta::default(),
        source_line: None,
    })
}

/// The kinds of source node the diagram importer accepts.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum SourceEntityKind {
    /// A base table.
    Table,
    /// A plain view.
    View,
    /// A materialized view.
    MaterializedView,
}

/// Which source node kinds the diagram importer accepts — everything else
/// (procedures, functions, triggers, …) is out of scope for entity import
/// and gated by the boundary rules instead.
#[must_use]
pub const fn mappable_kind(kind: &ObjectKind) -> Option<SourceEntityKind> {
    match kind {
        ObjectKind::Table => Some(SourceEntityKind::Table),
        ObjectKind::View => Some(SourceEntityKind::View),
        ObjectKind::MaterializedView => Some(SourceEntityKind::MaterializedView),
        _ => None,
    }
}

/// One source table with the metadata rows that hang off it.
pub struct NativeTableInput<'a> {
    /// The table/view node (kind `Table`, `View` or `MaterializedView`).
    pub node: &'a ObjectNode,
    /// The table's columns, in any order (output is sorted by ordinal).
    pub columns: &'a [ColumnInfo],
    /// The table's indexes, in any order (output is sorted by name).
    pub indexes: &'a [IndexInfo],
    /// The table's constraints, in any order (output is sorted by name).
    pub constraints: &'a [ConstraintInfo],
    /// Table comment from extended properties, when the caller has them.
    pub comment: Option<String>,
    /// Metadata the caller could not read, with the reason.
    pub coverage: MetadataCoverage,
}

/// Maps one source table (or view) into a normalized record. Columns are
/// ordered by (ordinal, name), constraints and indexes by name — the
/// deterministic order every consumer can rely on.
#[must_use]
pub fn map_table(input: &NativeTableInput<'_>) -> MappedTable {
    let mut gaps: Vec<ImportDiagnostic> = Vec::new();

    let mut columns: Vec<ImportedColumn> = input
        .columns
        .iter()
        .enumerate()
        .map(|(index, info)| {
            let ordinal = u32::try_from(info.ordinal.max(0)).unwrap_or(index as u32);
            map_column(info, ordinal, &mut gaps)
        })
        .collect();
    columns.sort_by(|a, b| (a.ordinal, &a.name).cmp(&(b.ordinal, &b.name)));

    let mut constraints: Vec<ImportedConstraint> = input
        .constraints
        .iter()
        .filter_map(|info| map_constraint(info, &mut gaps))
        .collect();
    sort_constraints(&mut constraints);

    let mut indexes: Vec<ImportedIndex> = input
        .indexes
        .iter()
        .map(|info| map_index(info, &mut gaps))
        .collect();
    indexes.sort_by(|a, b| a.name.cmp(&b.name));

    let name = input.node.name.clone();
    let schema = input.node.schema.clone();
    for diagnostic in &mut gaps {
        if diagnostic.object.is_none() {
            diagnostic.object = Some(qualified_name(schema.as_deref(), &name));
        }
    }

    let record = TableRecord {
        schema: schema.as_deref(),
        name: &name,
        columns: &columns,
        constraints: &constraints,
        indexes: &indexes,
        comment: input.comment.as_deref(),
        coverage: &input.coverage,
    };
    let provenance = SourceProvenance::fingerprinted(None, schema.as_deref(), &name, &record);

    MappedTable {
        table: ImportedTable {
            schema,
            name,
            provenance,
            columns,
            constraints,
            indexes,
            comment: input.comment.clone(),
            coverage: input.coverage.clone(),
        },
        gaps,
    }
}

#[derive(serde::Serialize)]
struct TableRecord<'a> {
    schema: Option<&'a str>,
    name: &'a str,
    columns: &'a [ImportedColumn],
    constraints: &'a [ImportedConstraint],
    indexes: &'a [ImportedIndex],
    comment: Option<&'a str>,
    coverage: &'a MetadataCoverage,
}

/// Type-name families whose `max_length` is a real length (characters or
/// bytes of payload, not of storage).
fn is_length_bounded_base(base_lower: &str) -> bool {
    matches!(
        base_lower,
        "char"
            | "varchar"
            | "nchar"
            | "nvarchar"
            | "binary"
            | "varbinary"
            | "text"
            | "ntext"
            | "character"
            | "character varying"
            | "bit varying"
    )
}

/// The fixed storage sizes engines report for fixed-width types (SQL
/// Server's `max_length` for `int` is 4, `bigint` 8, …); used to avoid
/// noising up logs when the caller's metadata is consistent.
fn storage_size_floor_lower(trimmed_lower: &str) -> i32 {
    match trimmed_lower {
        "tinyint" | "bit" => 1,
        "smallint" => 2,
        "int" | "real" | "smalldatetime" => 4,
        "bigint" | "float" | "datetime" | "money" => 8,
        "uniqueidentifier" => 16,
        "datetime2" | "datetimeoffset" | "time" => 7,
        _ => 0,
    }
}

fn normalize_type_base(base_lower: String) -> String {
    match base_lower.as_str() {
        "nvarchar" | "varchar" => "character varying".to_owned(),
        "nchar" | "char" => "character".to_owned(),
        "varbinary" | "binary" => "bytea".to_owned(),
        "bit" => "boolean".to_owned(),
        "datetime" | "datetime2" | "smalldatetime" => "timestamp".to_owned(),
        "datetimeoffset" => "timestamp with time zone".to_owned(),
        "int" | "integer" => "integer".to_owned(),
        "bigint" => "bigint".to_owned(),
        "smallint" | "tinyint" => "smallint".to_owned(),
        "float" => "double precision".to_owned(),
        _ => base_lower,
    }
}

/// Normalizes a vendor type name to SQLLY's cross-dialect basis. The
/// object model's `type_name` is already the engine's canonical spelling
/// (e.g. `"nvarchar"`); SQLLY's normalized names are the spelled-out SQL
/// standard forms, so the common vendor shortforms map over and unknown
/// names pass through unchanged.
#[must_use]
pub fn normalize_type_name(type_name: &str) -> String {
    let base = type_name
        .split('(')
        .next()
        .unwrap_or(type_name)
        .trim()
        .to_ascii_lowercase();
    normalize_type_base(base)
}

/// Coverage for metadata the caller could not read because of
/// permissions — the spec's "distinguish missing permissions from
/// genuinely absent constraints".
#[must_use]
pub fn permission_limited(area: MetadataArea) -> MetadataCoverage {
    let mut missing = std::collections::BTreeSet::new();
    missing.insert(area);
    MetadataCoverage::Partial {
        missing,
        cause: MetadataGapCause::PermissionDenied,
    }
}

/// Coverage for metadata the engine simply does not expose.
#[must_use]
pub fn not_exposed(area: MetadataArea) -> MetadataCoverage {
    let mut missing = std::collections::BTreeSet::new();
    missing.insert(area);
    MetadataCoverage::Partial {
        missing,
        cause: MetadataGapCause::EngineDoesNotExpose,
    }
}

/// Merges mapped tables into an [`ImportResult`]: collects every table's
/// gap diagnostics, fingerprints and sorts everything. This is the one
/// entry point providers call when their catalog walk completes.
#[must_use]
pub fn build_import_result(
    source: CatalogRef,
    tables: &[MappedTable],
) -> crate::result::ImportResult {
    let mut diagnostics = ImportDiagnostics::default();
    let mut mapped: Vec<ImportedTable> = Vec::with_capacity(tables.len());
    for table in tables {
        diagnostics.entries.extend(table.gaps.iter().cloned());
        mapped.push(table.table.clone());
    }
    crate::result::ImportResult::new(
        source,
        mapped,
        Vec::new(),
        Vec::new(),
        Vec::new(),
        diagnostics,
    )
}

// ---------------------------------------------------------------------------
// Supplemental bulk catalog inputs (FKs, views, custom types)
// ---------------------------------------------------------------------------

/// One column-pair row of a bulk foreign-key listing (matching
/// `sqlly-services`'s `MetadataService::list_foreign_keys` plus optional
/// ordinal, referential actions and enforcement metadata).
///
/// Composite foreign keys yield one row per column pair sharing
/// `constraint_name` and `(from_schema, from_table)`. Supplying these
/// alongside `sqlly-core` records eliminates N+1 queries and fills in
/// `ImportedConstraint::references`, `on_delete`, and `on_update` without
/// `adapter-gap` diagnostics.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativeForeignKeyRow {
    /// Backing constraint name (empty string maps to anonymous `None`).
    pub constraint_name: String,
    /// Owning schema of the referencing (child) table; `None` or empty for
    /// flat engines such as SQLite.
    pub from_schema: Option<String>,
    /// Referencing (child) table name.
    pub from_table: String,
    /// Referencing (child) column name.
    pub from_column: String,
    /// Owning schema of the referenced (parent) table; `None` or empty for
    /// flat engines.
    pub to_schema: Option<String>,
    /// Referenced (parent) table name.
    pub to_table: String,
    /// Referenced (parent) column name.
    pub to_column: String,
    /// Position of this column pair within a composite foreign key (0- or
    /// 1-based). When `None`, input row order is preserved.
    pub key_ordinal: Option<u32>,
    /// Optional `ON DELETE` referential action.
    pub on_delete: Option<ReferentialAction>,
    /// Optional `ON UPDATE` referential action.
    pub on_update: Option<ReferentialAction>,
    /// Whether and how the engine enforces this foreign key.
    pub enforcement: EnforcementMeta,
}

impl NativeForeignKeyRow {
    /// Builds a foreign-key column-pair row with default enforcement and no
    /// explicit ordinal or referential actions.
    #[must_use]
    pub fn new(
        constraint_name: impl Into<String>,
        from_schema: Option<String>,
        from_table: impl Into<String>,
        from_column: impl Into<String>,
        to_schema: Option<String>,
        to_table: impl Into<String>,
        to_column: impl Into<String>,
    ) -> Self {
        Self {
            constraint_name: constraint_name.into(),
            from_schema,
            from_table: from_table.into(),
            from_column: from_column.into(),
            to_schema,
            to_table: to_table.into(),
            to_column: to_column.into(),
            key_ordinal: None,
            on_delete: None,
            on_update: None,
            enforcement: EnforcementMeta::default(),
        }
    }

    /// Sets the composite key ordinal.
    #[must_use]
    pub const fn with_ordinal(mut self, ordinal: u32) -> Self {
        self.key_ordinal = Some(ordinal);
        self
    }

    /// Sets `ON DELETE` / `ON UPDATE` referential actions.
    #[must_use]
    pub const fn with_actions(
        mut self,
        on_delete: Option<ReferentialAction>,
        on_update: Option<ReferentialAction>,
    ) -> Self {
        self.on_delete = on_delete;
        self.on_update = on_update;
        self
    }

    /// Sets the constraint enforcement metadata.
    #[must_use]
    pub const fn with_enforcement(mut self, enforcement: EnforcementMeta) -> Self {
        self.enforcement = enforcement;
        self
    }
}

/// Parses an engine catalog string (`"CASCADE"`, `"SET NULL"`, `"NO_ACTION"`,
/// `"RESTRICT"`, `"SET DEFAULT"`, or Postgres single-letter codes `c`/`r`/`a`/`n`/`d`)
/// into a [`ReferentialAction`].
#[must_use]
pub fn parse_referential_action(raw: &str) -> Option<ReferentialAction> {
    let normalized = raw.trim().to_ascii_uppercase().replace('_', " ");
    match normalized.as_str() {
        "CASCADE" | "C" => Some(ReferentialAction::Cascade),
        "RESTRICT" | "R" => Some(ReferentialAction::Restrict),
        "NO ACTION" | "A" => Some(ReferentialAction::NoAction),
        "SET NULL" | "N" => Some(ReferentialAction::SetNull),
        "SET DEFAULT" | "D" => Some(ReferentialAction::SetDefault),
        _ => None,
    }
}

/// One view (or materialized view) supplied by a native host alongside its
/// SQL definition, columns and base-object dependencies.
#[derive(Clone, Debug)]
pub struct NativeViewRow {
    /// Owning schema; `None` or empty for flat engines.
    pub schema: Option<String>,
    /// View name as the source spells it.
    pub name: String,
    /// True for materialized views.
    pub materialized: bool,
    /// View SQL definition (`SELECT ...`), when available.
    pub definition: Option<String>,
    /// Result columns of the view, in any order (output is sorted by ordinal).
    pub columns: Vec<ColumnInfo>,
    /// Qualified names of base tables/views this view reads.
    pub dependencies: Vec<String>,
    /// Optional view comment.
    pub comment: Option<String>,
    /// Engine-stable provider identifier (e.g. Postgres OID, SQL Server `object_id`).
    pub provider_id: Option<String>,
    /// What metadata could be read for this view.
    pub coverage: MetadataCoverage,
}

/// The adapter's output for one view: the normalized record plus any mapping
/// diagnostics.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MappedView {
    /// The mapped view.
    pub view: ImportedView,
    /// Mapping diagnostics (e.g. column type heuristics).
    pub gaps: Vec<ImportDiagnostic>,
}

/// One user-defined type (enum, domain, composite, or opaque vendor type)
/// supplied by a native host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativeCustomTypeRow {
    /// Owning schema; `None` or empty when the engine does not scope types.
    pub schema: Option<String>,
    /// Type name as the source spells it.
    pub name: String,
    /// Kind of user-defined type.
    pub kind: CustomTypeKind,
    /// Dialect-shaped definition text (enum values, domain predicate, members).
    pub definition: Option<String>,
    /// Qualified names of other custom types this type depends on.
    pub dependencies: Vec<String>,
    /// Engine-stable provider identifier, when known.
    pub provider_id: Option<String>,
}

/// Complete native catalog snapshot combining `sqlly-core` table inputs with
/// bulk supplemental foreign keys, views, custom types, placeholders and
/// extra diagnostics.
pub struct NativeCatalogSnapshot<'a> {
    /// Catalog the snapshot was read from.
    pub source: CatalogRef,
    /// Base tables (from `sqlly-core` object model).
    pub tables: &'a [NativeTableInput<'a>],
    /// Bulk foreign-key rows (e.g. from `MetadataService::list_foreign_keys`).
    pub foreign_keys: &'a [NativeForeignKeyRow],
    /// Views and materialized views with their dependencies.
    pub views: &'a [NativeViewRow],
    /// User-defined types (enums, domains, composites, aliases).
    pub custom_types: &'a [NativeCustomTypeRow],
    /// Boundary placeholders resolved by the host, if any.
    pub placeholders: &'a [ImportedPlaceholder],
    /// Additional provider diagnostics to carry into the result.
    pub extra_diagnostics: &'a [ImportDiagnostic],
}

fn normalize_optional_schema(schema: Option<&str>) -> Option<String> {
    schema
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn build_foreign_key_constraints(
    rows: &[(usize, &NativeForeignKeyRow)],
    dialect: Dialect,
) -> (Vec<ImportedConstraint>, BTreeSet<String>) {
    // Group rows by folded constraint name (or target table for anonymous FKs)
    // while keeping original input indices for tie-breaking composite order.
    let policy = dialect.identifier_policy();
    let mut groups: BTreeMap<String, Vec<(usize, &NativeForeignKeyRow)>> = BTreeMap::new();
    let mut covered_names: BTreeSet<String> = BTreeSet::new();

    for &(input_idx, row) in rows {
        let trimmed_name = row.constraint_name.trim();
        let group_key = if trimmed_name.is_empty() {
            let to_schema = normalize_optional_schema(row.to_schema.as_deref());
            format!(
                "anon:{}",
                fold_qualified_name(dialect, to_schema.as_deref(), &row.to_table)
            )
        } else {
            let folded = policy.fold(trimmed_name);
            covered_names.insert(folded.clone());
            format!("named:{folded}")
        };
        groups.entry(group_key).or_default().push((input_idx, row));
    }

    let mut constraints = Vec::with_capacity(groups.len());
    for mut group in groups.into_values() {
        group.sort_by_key(|(input_idx, row)| {
            (row.key_ordinal.unwrap_or(*input_idx as u32), *input_idx)
        });
        let Some(&(_, first)) = group.first() else {
            continue;
        };
        let to_schema = normalize_optional_schema(first.to_schema.as_deref());
        let target_table = qualified_name(to_schema.as_deref(), &first.to_table);
        let source_columns: Vec<String> =
            group.iter().map(|(_, r)| r.from_column.clone()).collect();
        let target_columns: Vec<String> = group.iter().map(|(_, r)| r.to_column.clone()).collect();
        let on_delete = group.iter().find_map(|(_, r)| r.on_delete);
        let on_update = group.iter().find_map(|(_, r)| r.on_update);
        let enforcement = first.enforcement;
        let name = if first.constraint_name.trim().is_empty() {
            None
        } else {
            Some(first.constraint_name.clone())
        };
        constraints.push(ImportedConstraint {
            name,
            kind: ImportedConstraintKind::ForeignKey,
            columns: source_columns,
            references: Some(ImportedReference {
                table: target_table,
                columns: target_columns,
            }),
            expression: None,
            on_delete,
            on_update,
            enforcement,
            source_line: None,
        });
    }

    (constraints, covered_names)
}

/// Maps one source table while enriching foreign keys from bulk
/// [`NativeForeignKeyRow`] records.
///
/// Any `FOREIGN KEY` entry in `input.constraints` whose name matches a
/// supplemental `NativeForeignKeyRow` for this table is replaced by the
/// complete supplemental foreign key (with `references`, ordered composite
/// columns, `on_delete`, and `on_update`) without emitting an `adapter-gap`
/// diagnostic. Supplemental foreign keys not present in `input.constraints`
/// are also attached directly.
#[must_use]
pub fn map_table_with_foreign_keys(
    input: &NativeTableInput<'_>,
    dialect: Dialect,
    foreign_keys: &[NativeForeignKeyRow],
) -> MappedTable {
    let table_schema = normalize_optional_schema(input.node.schema.as_deref());
    let table_key = fold_qualified_name(dialect, table_schema.as_deref(), &input.node.name);
    let matching: Vec<(usize, &NativeForeignKeyRow)> = foreign_keys
        .iter()
        .enumerate()
        .filter(|(_, row)| {
            let from_schema = normalize_optional_schema(row.from_schema.as_deref());
            fold_qualified_name(dialect, from_schema.as_deref(), &row.from_table) == table_key
        })
        .collect();
    map_table_with_indexed_fks(input, dialect, &matching)
}

fn map_table_with_indexed_fks(
    input: &NativeTableInput<'_>,
    dialect: Dialect,
    matching_fks: &[(usize, &NativeForeignKeyRow)],
) -> MappedTable {
    let mut gaps: Vec<ImportDiagnostic> = Vec::new();
    let policy = dialect.identifier_policy();

    let mut columns: Vec<ImportedColumn> = input
        .columns
        .iter()
        .enumerate()
        .map(|(index, info)| {
            let ordinal = u32::try_from(info.ordinal.max(0)).unwrap_or(index as u32);
            map_column(info, ordinal, &mut gaps)
        })
        .collect();
    columns.sort_by(|a, b| (a.ordinal, &a.name).cmp(&(b.ordinal, &b.name)));

    let (supplemental_fks, covered_fk_names) = build_foreign_key_constraints(matching_fks, dialect);

    let mut constraints: Vec<ImportedConstraint> = input
        .constraints
        .iter()
        .filter_map(|info| {
            let is_fk = contains_ascii_ci(&info.type_desc, "FOREIGN KEY");
            if is_fk
                && !covered_fk_names.is_empty()
                && !info.name.trim().is_empty()
                && covered_fk_names.contains(&policy.fold(info.name.trim()))
            {
                return None;
            }
            map_constraint(info, &mut gaps)
        })
        .collect();
    constraints.extend(supplemental_fks);
    sort_constraints(&mut constraints);

    let mut indexes: Vec<ImportedIndex> = input
        .indexes
        .iter()
        .map(|info| map_index(info, &mut gaps))
        .collect();
    indexes.sort_by(|a, b| a.name.cmp(&b.name));

    let name = input.node.name.clone();
    let schema = normalize_optional_schema(input.node.schema.as_deref());
    for diagnostic in &mut gaps {
        if diagnostic.object.is_none() {
            diagnostic.object = Some(qualified_name(schema.as_deref(), &name));
        }
    }

    let record = TableRecord {
        schema: schema.as_deref(),
        name: &name,
        columns: &columns,
        constraints: &constraints,
        indexes: &indexes,
        comment: input.comment.as_deref(),
        coverage: &input.coverage,
    };
    let provenance = SourceProvenance::fingerprinted(None, schema.as_deref(), &name, &record);

    MappedTable {
        table: ImportedTable {
            schema,
            name,
            provenance,
            columns,
            constraints,
            indexes,
            comment: input.comment.clone(),
            coverage: input.coverage.clone(),
        },
        gaps,
    }
}

/// Maps one view or materialized view into an [`ImportedView`] with sorted
/// columns, deduplicated dependencies and deterministic provenance.
#[must_use]
pub fn map_view(row: &NativeViewRow) -> MappedView {
    let mut gaps: Vec<ImportDiagnostic> = Vec::new();
    let schema = normalize_optional_schema(row.schema.as_deref());

    let mut columns: Vec<ImportedColumn> = row
        .columns
        .iter()
        .enumerate()
        .map(|(index, info)| {
            let ordinal = u32::try_from(info.ordinal.max(0)).unwrap_or(index as u32);
            map_column(info, ordinal, &mut gaps)
        })
        .collect();
    columns.sort_by(|a, b| (a.ordinal, &a.name).cmp(&(b.ordinal, &b.name)));

    let mut dependencies: Vec<String> = row
        .dependencies
        .iter()
        .map(|dep| dep.trim().to_owned())
        .filter(|dep| !dep.is_empty())
        .collect();
    dependencies.sort();
    dependencies.dedup();

    for diagnostic in &mut gaps {
        if diagnostic.object.is_none() {
            diagnostic.object = Some(qualified_name(schema.as_deref(), &row.name));
        }
    }

    let record = ViewRecord {
        schema: schema.as_deref(),
        name: &row.name,
        materialized: row.materialized,
        definition: row.definition.as_deref(),
        columns: &columns,
        dependencies: &dependencies,
        comment: row.comment.as_deref(),
        coverage: &row.coverage,
    };
    let provenance = SourceProvenance::fingerprinted(
        row.provider_id.clone(),
        schema.as_deref(),
        &row.name,
        &record,
    );

    MappedView {
        view: ImportedView {
            schema,
            name: row.name.clone(),
            materialized: row.materialized,
            definition: row.definition.clone(),
            columns,
            dependencies,
            comment: row.comment.clone(),
            provenance,
            coverage: row.coverage.clone(),
        },
        gaps,
    }
}

#[derive(serde::Serialize)]
struct ViewRecord<'a> {
    schema: Option<&'a str>,
    name: &'a str,
    materialized: bool,
    definition: Option<&'a str>,
    columns: &'a [ImportedColumn],
    dependencies: &'a [String],
    comment: Option<&'a str>,
    coverage: &'a MetadataCoverage,
}

/// Maps one user-defined type into an [`ImportedCustomType`] with sorted,
/// deduplicated dependencies and deterministic provenance.
#[must_use]
pub fn map_custom_type(row: &NativeCustomTypeRow) -> ImportedCustomType {
    let schema = normalize_optional_schema(row.schema.as_deref());
    let mut dependencies: Vec<String> = row
        .dependencies
        .iter()
        .map(|dep| dep.trim().to_owned())
        .filter(|dep| !dep.is_empty())
        .collect();
    dependencies.sort();
    dependencies.dedup();

    let record = CustomTypeRecord {
        schema: schema.as_deref(),
        name: &row.name,
        kind: row.kind,
        definition: row.definition.as_deref(),
        dependencies: &dependencies,
    };
    let provenance = SourceProvenance::fingerprinted(
        row.provider_id.clone(),
        schema.as_deref(),
        &row.name,
        &record,
    );

    ImportedCustomType {
        schema,
        name: row.name.clone(),
        kind: row.kind,
        definition: row.definition.clone(),
        dependencies,
        provenance,
    }
}

#[derive(serde::Serialize)]
struct CustomTypeRecord<'a> {
    schema: Option<&'a str>,
    name: &'a str,
    kind: CustomTypeKind,
    definition: Option<&'a str>,
    dependencies: &'a [String],
}

/// Maps a complete [`NativeCatalogSnapshot`] into an [`ImportResult`] in a
/// single pass over the bulk foreign keys (no N+1 lookups).
#[must_use]
pub fn map_catalog_snapshot(snapshot: &NativeCatalogSnapshot<'_>) -> crate::result::ImportResult {
    let dialect = snapshot.source.dialect;

    // Pre-index bulk FK rows by folded (from_schema, from_table) once.
    let mut fks_by_table: HashMap<String, Vec<(usize, &NativeForeignKeyRow)>> =
        HashMap::with_capacity(snapshot.tables.len());
    for (idx, row) in snapshot.foreign_keys.iter().enumerate() {
        let from_schema = normalize_optional_schema(row.from_schema.as_deref());
        let key = fold_qualified_name(dialect, from_schema.as_deref(), &row.from_table);
        fks_by_table.entry(key).or_default().push((idx, row));
    }

    let mut diagnostics = ImportDiagnostics::default();
    diagnostics
        .entries
        .extend(snapshot.extra_diagnostics.iter().cloned());

    let mut tables = Vec::with_capacity(snapshot.tables.len());
    for table_input in snapshot.tables {
        let table_schema = normalize_optional_schema(table_input.node.schema.as_deref());
        let key = fold_qualified_name(dialect, table_schema.as_deref(), &table_input.node.name);
        let matching = fks_by_table.get(&key).map(Vec::as_slice).unwrap_or(&[]);
        let mapped = map_table_with_indexed_fks(table_input, dialect, matching);
        diagnostics.entries.extend(mapped.gaps);
        tables.push(mapped.table);
    }

    let mut views = Vec::with_capacity(snapshot.views.len());
    for view_row in snapshot.views {
        let mapped = map_view(view_row);
        diagnostics.entries.extend(mapped.gaps);
        views.push(mapped.view);
    }

    let custom_types: Vec<ImportedCustomType> =
        snapshot.custom_types.iter().map(map_custom_type).collect();

    crate::result::ImportResult::new(
        snapshot.source.clone(),
        tables,
        views,
        custom_types,
        snapshot.placeholders.to_vec(),
        diagnostics,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_core::object_model::{
        ColumnInfo, ConstraintInfo, DatabaseInfo, IndexInfo, ObjectKind, ObjectNode, ObjectState,
    };
    use sqlly_diagram_model::Dialect;

    fn column(name: &str, ordinal: i32, type_name: &str) -> ColumnInfo {
        ColumnInfo {
            name: name.to_owned(),
            ordinal,
            type_name: type_name.to_owned(),
            max_length: 0,
            precision: 0,
            scale: 0,
            is_nullable: true,
            is_identity: false,
            is_computed: false,
            default_value: None,
            collation: None,
        }
    }

    fn database() -> DatabaseInfo {
        DatabaseInfo {
            name: "shop".to_owned(),
            id: 1,
            state: ObjectState::Online,
            create_date: chrono::DateTime::<chrono::Utc>::UNIX_EPOCH,
            collation: None,
            size_mb: None,
            is_system: false,
        }
    }

    #[test]
    fn maps_columns_deterministically_and_reports_gaps() {
        let mut gaps = Vec::new();
        let mut computed = column("total", 3, "int");
        computed.is_computed = true;
        let mut identity = column("id", 1, "int");
        identity.is_identity = true;
        let mut name = column("name", 2, "nvarchar(50)");
        name.max_length = 100;

        let mapped = [
            map_column(&identity, 1, &mut gaps),
            map_column(&name, 2, &mut gaps),
            map_column(&computed, 3, &mut gaps),
        ];
        // Ordinals preserved; heuristics applied.
        assert_eq!(
            mapped[0].generation,
            Some(sqlly_diagram_model::GenerationKind::Identity)
        );
        assert_eq!(mapped[1].length, Some(100));
        assert_eq!(mapped[1].normalized_type, "character varying");
        assert_eq!(
            mapped[2].generation,
            Some(sqlly_diagram_model::GenerationKind::Computed { stored: false })
        );
        // The computed-stored gap is reported with object provenance.
        assert!(
            gaps.iter()
                .any(|gap| gap.code == "adapter-gap" && gap.object.as_deref() == Some("total"))
        );
    }

    #[test]
    fn maps_foreign_keys_without_targets_and_reports_it() {
        let mut gaps = Vec::new();
        let info = ConstraintInfo {
            name: "fk_orders_customers".to_owned(),
            type_desc: "FOREIGN KEY".to_owned(),
            columns: vec!["customer_id".to_owned()],
            definition: None,
        };
        let mapped = map_constraint(&info, &mut gaps).expect("foreign key maps");
        assert_eq!(mapped.kind, ImportedConstraintKind::ForeignKey);
        assert!(mapped.references.is_none());
        assert!(
            gaps.iter().any(|gap| gap.code == "adapter-gap"
                && gap.object.as_deref() == Some("fk_orders_customers"))
        );
    }

    #[test]
    fn skips_unknown_constraint_kinds_with_a_diagnostic() {
        let mut gaps = Vec::new();
        let info = ConstraintInfo {
            name: "mystery".to_owned(),
            type_desc: "DEFAULT".to_owned(),
            columns: vec![],
            definition: None,
        };
        assert!(map_constraint(&info, &mut gaps).is_none());
        assert_eq!(gaps.len(), 1);
    }

    #[test]
    fn maps_indexes_directionless_and_reports() {
        let mut gaps = Vec::new();
        let info = IndexInfo {
            name: "ix_email".to_owned(),
            type_desc: "nonclustered".to_owned(),
            is_unique: true,
            is_primary_key: false,
            columns: vec!["email".to_owned()],
            included_columns: vec!["name".to_owned()],
            filter_definition: Some("deleted_at IS NULL".to_owned()),
        };
        let mapped = map_index(&info, &mut gaps);
        assert!(mapped.unique);
        assert_eq!(mapped.predicate.as_deref(), Some("deleted_at IS NULL"));
        assert_eq!(mapped.keys[0].column.as_deref(), Some("email"));
        assert!(mapped.keys[0].direction.is_none());
        assert!(gaps.iter().any(|gap| gap.code == "adapter-gap"));
    }

    #[test]
    fn orders_tables_and_columns_deterministically() {
        let mut orders = ObjectNode::new(ObjectKind::Table, "orders".to_owned());
        orders.schema = Some("dbo".to_owned());
        let columns = vec![column("zeta", 2, "int"), column("alpha", 1, "int")];
        let mapped = map_table(&NativeTableInput {
            node: &orders,
            columns: &columns,
            indexes: &[],
            constraints: &[],
            comment: None,
            coverage: MetadataCoverage::Complete,
        });
        assert_eq!(mapped.table.columns[0].name, "alpha");
        assert_eq!(mapped.table.columns[1].name, "zeta");
        assert_eq!(mapped.table.provenance.qualified_name, "dbo.orders");
        assert!(mapped.table.provenance.fingerprint != [0u8; 32]);
    }

    #[test]
    fn build_import_result_is_stable_across_input_order() {
        let source = map_database(&database(), Dialect::SqlServer, None);

        let mut customers = ObjectNode::new(ObjectKind::Table, "customers".to_owned());
        customers.schema = Some("dbo".to_owned());
        let mut orders = ObjectNode::new(ObjectKind::Table, "orders".to_owned());
        orders.schema = Some("dbo".to_owned());

        let customer_columns = vec![column("id", 1, "int")];
        let order_columns = vec![column("id", 1, "int")];
        let a = map_table(&NativeTableInput {
            node: &customers,
            columns: &customer_columns,
            indexes: &[],
            constraints: &[],
            comment: None,
            coverage: MetadataCoverage::Complete,
        });
        let b = map_table(&NativeTableInput {
            node: &orders,
            columns: &order_columns,
            indexes: &[],
            constraints: &[],
            comment: None,
            coverage: MetadataCoverage::Complete,
        });

        let one = build_import_result(source.clone(), &[a.clone(), b.clone()]);
        let two = build_import_result(source, &[b, a]);
        assert_eq!(one.snapshot_fingerprint, two.snapshot_fingerprint);
        assert_eq!(
            one.tables
                .iter()
                .map(|t| t.name.clone())
                .collect::<Vec<_>>(),
            vec!["customers".to_owned(), "orders".to_owned()]
        );
    }

    #[test]
    fn coverage_helpers_flag_areas() {
        let limited = permission_limited(MetadataArea::Constraints);
        assert!(!limited.is_complete());
        match limited {
            MetadataCoverage::Partial { missing, cause } => {
                assert!(missing.contains(&MetadataArea::Constraints));
                assert_eq!(cause, MetadataGapCause::PermissionDenied);
            }
            MetadataCoverage::Complete => panic!("should be partial"),
        }
        let missing_area = not_exposed(MetadataArea::ViewDependencies);
        assert!(!missing_area.is_complete());
    }

    #[test]
    fn parses_referential_actions_across_dialect_spellings() {
        assert_eq!(
            parse_referential_action("CASCADE"),
            Some(ReferentialAction::Cascade)
        );
        assert_eq!(
            parse_referential_action("c"),
            Some(ReferentialAction::Cascade)
        );
        assert_eq!(
            parse_referential_action("SET_NULL"),
            Some(ReferentialAction::SetNull)
        );
        assert_eq!(
            parse_referential_action("NO ACTION"),
            Some(ReferentialAction::NoAction)
        );
        assert_eq!(
            parse_referential_action("r"),
            Some(ReferentialAction::Restrict)
        );
        assert_eq!(
            parse_referential_action("SET DEFAULT"),
            Some(ReferentialAction::SetDefault)
        );
        assert_eq!(parse_referential_action("UNKNOWN"), None);
    }

    #[test]
    fn supplemental_foreign_keys_preserve_composite_order_and_suppress_adapter_gap() {
        let mut items = ObjectNode::new(ObjectKind::Table, "order_items".to_owned());
        items.schema = Some("dbo".to_owned());
        let cols = vec![
            column("tenant_id", 1, "int"),
            column("order_id", 2, "int"),
            column("line_no", 3, "int"),
        ];
        // Include a ConstraintInfo FK stub that would normally emit an adapter-gap.
        let constraints = vec![
            ConstraintInfo {
                name: "pk_order_items".to_owned(),
                type_desc: "PRIMARY KEY".to_owned(),
                columns: vec![
                    "tenant_id".to_owned(),
                    "order_id".to_owned(),
                    "line_no".to_owned(),
                ],
                definition: None,
            },
            ConstraintInfo {
                name: "fk_order_items_orders".to_owned(),
                type_desc: "FOREIGN KEY".to_owned(),
                columns: vec!["tenant_id".to_owned(), "order_id".to_owned()],
                definition: None,
            },
        ];
        // Supply the composite FK rows intentionally out of ordinal order.
        let fk_rows = vec![
            NativeForeignKeyRow::new(
                "fk_order_items_orders",
                Some("dbo".to_owned()),
                "order_items",
                "order_id",
                Some("dbo".to_owned()),
                "orders",
                "id",
            )
            .with_ordinal(2)
            .with_actions(
                Some(ReferentialAction::Cascade),
                Some(ReferentialAction::NoAction),
            ),
            NativeForeignKeyRow::new(
                "fk_order_items_orders",
                Some("dbo".to_owned()),
                "order_items",
                "tenant_id",
                Some("dbo".to_owned()),
                "orders",
                "tenant_id",
            )
            .with_ordinal(1)
            .with_actions(
                Some(ReferentialAction::Cascade),
                Some(ReferentialAction::NoAction),
            ),
        ];

        let mapped = map_table_with_foreign_keys(
            &NativeTableInput {
                node: &items,
                columns: &cols,
                indexes: &[],
                constraints: &constraints,
                comment: None,
                coverage: MetadataCoverage::Complete,
            },
            Dialect::SqlServer,
            &fk_rows,
        );

        assert!(
            mapped.gaps.is_empty(),
            "supplemental FK should eliminate adapter-gap diagnostics, got {:?}",
            mapped.gaps
        );
        let fk = mapped
            .table
            .constraints
            .iter()
            .find(|c| c.kind == ImportedConstraintKind::ForeignKey)
            .expect("FK constraint present");
        assert_eq!(fk.name.as_deref(), Some("fk_order_items_orders"));
        assert_eq!(fk.columns, vec!["tenant_id", "order_id"]);
        let reference = fk.references.as_ref().expect("FK target populated");
        assert_eq!(reference.table, "dbo.orders");
        assert_eq!(reference.columns, vec!["tenant_id", "id"]);
        assert_eq!(fk.on_delete, Some(ReferentialAction::Cascade));
        assert_eq!(fk.on_update, Some(ReferentialAction::NoAction));
    }

    #[test]
    fn catalog_snapshot_maps_tables_fks_views_and_custom_types_deterministically() {
        let source = map_database(&database(), Dialect::Postgres, Some("conn-pg".to_owned()));
        let mut customers = ObjectNode::new(ObjectKind::Table, "customers".to_owned());
        customers.schema = Some("public".to_owned());
        let mut orders = ObjectNode::new(ObjectKind::Table, "orders".to_owned());
        orders.schema = Some("public".to_owned());

        let cust_cols = vec![column("id", 1, "integer")];
        let order_cols = vec![
            column("id", 1, "integer"),
            column("customer_id", 2, "integer"),
            column("status", 3, "order_status"),
        ];

        let tables = [
            NativeTableInput {
                node: &customers,
                columns: &cust_cols,
                indexes: &[],
                constraints: &[],
                comment: None,
                coverage: MetadataCoverage::Complete,
            },
            NativeTableInput {
                node: &orders,
                columns: &order_cols,
                indexes: &[],
                constraints: &[],
                comment: None,
                coverage: MetadataCoverage::Complete,
            },
        ];

        let fk_rows = [NativeForeignKeyRow::new(
            "fk_orders_customers",
            Some("public".to_owned()),
            "orders",
            "customer_id",
            Some("public".to_owned()),
            "customers",
            "id",
        )
        .with_actions(Some(ReferentialAction::Restrict), None)];

        let views = [NativeViewRow {
            schema: Some("public".to_owned()),
            name: "active_orders".to_owned(),
            materialized: true,
            definition: Some("SELECT id, customer_id FROM public.orders".to_owned()),
            columns: vec![
                column("id", 1, "integer"),
                column("customer_id", 2, "integer"),
            ],
            dependencies: vec!["public.orders".to_owned(), "public.orders".to_owned()],
            comment: Some("Materialized active orders".to_owned()),
            provider_id: Some("16401".to_owned()),
            coverage: MetadataCoverage::Complete,
        }];

        let custom_types = [NativeCustomTypeRow {
            schema: Some("public".to_owned()),
            name: "order_status".to_owned(),
            kind: CustomTypeKind::Enum,
            definition: Some("'pending', 'paid', 'shipped'".to_owned()),
            dependencies: Vec::new(),
            provider_id: Some("16399".to_owned()),
        }];

        let result = map_catalog_snapshot(&NativeCatalogSnapshot {
            source,
            tables: &tables,
            foreign_keys: &fk_rows,
            views: &views,
            custom_types: &custom_types,
            placeholders: &[],
            extra_diagnostics: &[],
        });

        assert!(result.diagnostics.is_empty());
        assert_eq!(result.tables.len(), 2);
        assert_eq!(result.views.len(), 1);
        assert!(result.views[0].materialized);
        assert_eq!(result.views[0].dependencies, vec!["public.orders"]);
        assert_eq!(result.custom_types.len(), 1);
        assert_eq!(result.custom_types[0].name, "order_status");

        let orders_tbl = result
            .tables
            .iter()
            .find(|t| t.name == "orders")
            .expect("orders table");
        assert_eq!(orders_tbl.constraints.len(), 1);
        let fk = &orders_tbl.constraints[0];
        assert_eq!(
            fk.references.as_ref().map(|r| r.table.as_str()),
            Some("public.customers")
        );
    }
}
