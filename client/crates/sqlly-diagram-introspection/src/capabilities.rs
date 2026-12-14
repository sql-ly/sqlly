//! Engine capability table (Spec §8): which metadata system each of the
//! six engine rows exposes, and which diagram features that metadata can
//! drive.
//!
//! This is **data, not code**: one constant row per
//! [`Dialect::ALL`](sqlly_diagram_model::Dialect::ALL) member, every cell
//! doc-commented with its source in the spec's table. The capability rows
//! describe what a *catalog metadata provider* can read — they are
//! implementation guides (the spec says so), and a runtime capability
//! probe may narrow them further for a specific server version.
//!
//! Nothing in this table touches query planning or drivers; it exists so
//! import UX and refresh behavior can degrade honestly per engine
//! ("Do not claim engine parity until the import and export matrix
//! passes" — Spec §8).

use serde::{Deserialize, Serialize};
use sqlly_diagram_model::Dialect;

/// Where a dialect's metadata lives.
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MetadataSource {
    /// SQL Server: `sys.schemas`, `sys.tables`, `sys.columns`, `sys.types`,
    /// `sys.foreign_keys`/`foreign_key_columns`, `sys.indexes`/
    /// `index_columns`, constraints, extended properties,
    /// `sys.sql_expression_dependencies` (Spec §8, SQL Server row).
    SysCatalogs,
    /// PostgreSQL: `pg_namespace/class/attribute/type/constraint/index`,
    /// `pg_description`, `pg_enum`, `pg_depend`, `pg_get_*` helpers
    /// (Spec §8, PostgreSQL row). CockroachDB reuses this family with
    /// capability probes.
    PgCatalog,
    /// MySQL/MariaDB: `information_schema` tables/columns/statistics/
    /// key_column_usage/referential_constraints/table_constraints
    /// (Spec §8, MySQL/MariaDB row).
    InformationSchema,
    /// SQLite/D1: `sqlite_schema`, `table_xinfo`, `foreign_key_list`,
    /// `index_list`/`index_xinfo`, plus DDL parsing for details the
    /// PRAGMAs do not expose (Spec §8, SQLite/D1 row).
    SqliteSchema,
    /// ClickHouse: `system.tables`/`system.columns` and available DDL
    /// (Spec §8, ClickHouse row).
    ClickHouseSystem,
}

impl MetadataSource {
    /// The catalog family a provider queries, as a short human label.
    #[must_use]
    pub const fn label(&self) -> &'static str {
        match self {
            MetadataSource::SysCatalogs => "sys.* catalog views",
            MetadataSource::PgCatalog => "pg_catalog system catalogs",
            MetadataSource::InformationSchema => "information_schema",
            MetadataSource::SqliteSchema => "sqlite_schema + PRAGMAs + DDL",
            MetadataSource::ClickHouseSystem => "system.* tables + DDL",
        }
    }
}

/// How well a dialect's catalogs can drive one diagram feature.
///
/// - `Full` — the catalogs expose the feature's data directly.
/// - `Partial` — reachable, but with engine/version caveats noted in the
///   cell's spec citation (e.g. DDL parsing required, version-gated
///   catalog tables, or informational-only data).
/// - `None` — the catalogs do not expose it; diagram features built on it
///   must degrade honestly for that engine.
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FeatureSupport {
    /// Exposed directly by the dialect's metadata.
    Full,
    /// Reachable with caveats (DDL parsing, version gates, or
    /// informational-only data).
    Partial,
    /// Not exposed; features must degrade honestly.
    None,
}

impl FeatureSupport {
    /// True when the feature can be driven at all (`Full` or `Partial`).
    #[must_use]
    pub const fn drives(&self) -> bool {
        !matches!(self, FeatureSupport::None)
    }
}

/// A diagram feature the metadata can or cannot drive.
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagramFeature {
    /// Composite (multi-column) foreign keys.
    CompositeForeignKeys,
    /// Check constraints.
    CheckConstraints,
    /// Generated/computed columns (virtual or stored).
    GeneratedColumns,
    /// Whether generated values can be physically stored (`STORED`).
    StoredGeneratedColumns,
    /// Identity/auto-increment columns.
    IdentityColumns,
    /// User-defined types (enums, domains, aliases).
    CustomTypes,
    /// Partial indexes (`WHERE` predicates).
    PartialIndexes,
    /// Expression/functional indexes.
    ExpressionIndexes,
    /// ON DELETE / ON UPDATE referential actions.
    ReferentialActions,
    /// View-to-base dependency edges.
    ViewDependencies,
    /// Comments/extended properties.
    Comments,
    /// Unsigned integer types.
    UnsignedTypes,
    /// Enforced foreign key constraints (ClickHouse reports none).
    EnforcedForeignKeys,
}

/// One engine row of the capability table. Every cell's doc comment cites
/// its source in Spec §8's engine table. Serialize-only: this is queryable
/// data, not a wire DTO — the table lives in the binary, and the static
/// catalog-object slices have no deserialization story by design.
#[derive(Copy, Clone, PartialEq, Eq, Debug, Serialize)]
pub struct EngineCapability {
    /// The dialect this row describes.
    pub dialect: Dialect,
    /// Which catalog family the metadata lives in.
    pub metadata_source: MetadataSource,
    /// The named catalog tables/views a provider reads — the spec row's
    /// implementation guide, spelled out. Data for documentation and
    /// provider tests, not a query script (the spec: "implementation
    /// guides, not verified production catalog query scripts").
    pub catalog_objects: &'static [&'static str],
    /// Composite FKs. SQL Server `foreign_key_columns` is ordered; MySQL
    /// `key_column_usage` has `ordinal_position`; SQLite
    /// `foreign_key_list` is ordered — all Full.
    pub composite_foreign_keys: FeatureSupport,
    /// Check constraints. SQLite knows them only through parsed DDL
    /// (Partial); ClickHouse exposes none enforced (None).
    pub check_constraints: FeatureSupport,
    /// Generated/computed columns.
    pub generated_columns: FeatureSupport,
    /// Stored (materialized) generated columns.
    pub stored_generated_columns: FeatureSupport,
    /// Identity/auto-increment columns.
    pub identity_columns: FeatureSupport,
    /// User-defined types.
    pub custom_types: FeatureSupport,
    /// Partial indexes.
    pub partial_indexes: FeatureSupport,
    /// Expression/functional indexes.
    pub expression_indexes: FeatureSupport,
    /// Referential actions on FKs.
    pub referential_actions: FeatureSupport,
    /// View dependencies.
    pub view_dependencies: FeatureSupport,
    /// Comments/extended properties.
    pub comments: FeatureSupport,
    /// Unsigned integer types.
    pub unsigned_types: FeatureSupport,
    /// Whether FKs are enforced at all (ClickHouse: informational only).
    pub enforced_foreign_keys: FeatureSupport,
}

impl EngineCapability {
    /// Whether this engine's catalogs can drive `feature` (Full or
    /// Partial both "drive"; see [`FeatureSupport::drives`]).
    #[must_use]
    pub const fn drives(&self, feature: DiagramFeature) -> bool {
        let support = match feature {
            DiagramFeature::CompositeForeignKeys => self.composite_foreign_keys,
            DiagramFeature::CheckConstraints => self.check_constraints,
            DiagramFeature::GeneratedColumns => self.generated_columns,
            DiagramFeature::StoredGeneratedColumns => self.stored_generated_columns,
            DiagramFeature::IdentityColumns => self.identity_columns,
            DiagramFeature::CustomTypes => self.custom_types,
            DiagramFeature::PartialIndexes => self.partial_indexes,
            DiagramFeature::ExpressionIndexes => self.expression_indexes,
            DiagramFeature::ReferentialActions => self.referential_actions,
            DiagramFeature::ViewDependencies => self.view_dependencies,
            DiagramFeature::Comments => self.comments,
            DiagramFeature::UnsignedTypes => self.unsigned_types,
            DiagramFeature::EnforcedForeignKeys => self.enforced_foreign_keys,
        };
        support.drives()
    }
}

/// The capability table: one row per `Dialect::ALL` member, in
/// declaration order. Cell values cite their Spec §8 row in the row-level
/// comment below.
pub static CAPABILITIES: [EngineCapability; 7] = [
    // Spec §8, SQL Server row: "sys.schemas, sys.tables, sys.columns,
    // sys.types, sys.foreign_keys/foreign_key_columns, sys.indexes/
    // index_columns, constraints, computed/identity columns, extended
    // properties, views and sql_expression_dependencies; respect catalog
    // collation".
    EngineCapability {
        dialect: Dialect::SqlServer,
        metadata_source: MetadataSource::SysCatalogs,
        catalog_objects: &[
            "sys.schemas",
            "sys.tables",
            "sys.columns",
            "sys.types",
            "sys.foreign_keys",
            "sys.foreign_key_columns",
            "sys.indexes",
            "sys.index_columns",
            "sys.check_constraints",
            "sys.default_constraints",
            "sys.key_constraints",
            "sys.views",
            "sys.sql_expression_dependencies",
            "sys.extended_properties",
        ],
        // `sys.foreign_key_columns` carries constraint_column_id ordering.
        composite_foreign_keys: FeatureSupport::Full,
        // sys.check_constraints exposes the predicate text.
        check_constraints: FeatureSupport::Full,
        // "computed/identity columns" — sys.columns is_computed/is_identity.
        generated_columns: FeatureSupport::Full,
        // Computed columns persist per index/ persisted flag; catalogs
        // expose is_persisted, which is the stored form.
        stored_generated_columns: FeatureSupport::Full,
        // "identity columns" — sys.columns is_identity.
        identity_columns: FeatureSupport::Full,
        // sys.types lists alias/table types but no domain/enum modeling
        // comparable to Postgres; Partial with reason.
        custom_types: FeatureSupport::Partial,
        // Filtered indexes exist; the predicate rides on sys.indexes.filter.
        partial_indexes: FeatureSupport::Full,
        // Indexes on computed columns cover expressions; no direct
        // expression-index catalog column — Partial.
        expression_indexes: FeatureSupport::Partial,
        // sys.foreign_keys carries delete/update referential_action.
        referential_actions: FeatureSupport::Full,
        // "views and sql_expression_dependencies".
        view_dependencies: FeatureSupport::Full,
        // "extended properties" — MS_DESCRIPTION needs
        // fn_listextendedproperty per object, not a plain catalog column.
        comments: FeatureSupport::Partial,
        // No unsigned integer types on SQL Server.
        unsigned_types: FeatureSupport::None,
        // FKs are enforced constraints.
        enforced_foreign_keys: FeatureSupport::Full,
    },
    // Spec §8, PostgreSQL row: "pg_namespace/class/attribute/type/
    // constraint/index, pg_description, pg_enum, pg_depend, expressions
    // via pg_get_*; domains, arrays, generated/identity fields, partial/
    // expression indexes, schema search path".
    EngineCapability {
        dialect: Dialect::Postgres,
        metadata_source: MetadataSource::PgCatalog,
        catalog_objects: &[
            "pg_catalog.pg_namespace",
            "pg_catalog.pg_class",
            "pg_catalog.pg_attribute",
            "pg_catalog.pg_type",
            "pg_catalog.pg_constraint",
            "pg_catalog.pg_index",
            "pg_catalog.pg_description",
            "pg_catalog.pg_enum",
            "pg_catalog.pg_depend",
        ],
        // pg_constraint conkey/confkey are ordered arrays.
        composite_foreign_keys: FeatureSupport::Full,
        // pg_constraint contype 'c' with consrc / pg_get_constraintdef.
        check_constraints: FeatureSupport::Full,
        // "generated/identity fields" — attgenerated/attidentity.
        generated_columns: FeatureSupport::Full,
        // GENERATED ALWAYS ... STORED is the only generated form.
        stored_generated_columns: FeatureSupport::Full,
        // attidentity covers identity columns.
        identity_columns: FeatureSupport::Full,
        // "domains, arrays" — pg_type typtype 'd'/'e', pg_enum.
        custom_types: FeatureSupport::Full,
        // indpred carries the partial-index predicate.
        partial_indexes: FeatureSupport::Full,
        // indexprs + pg_get_expr for expression keys.
        expression_indexes: FeatureSupport::Full,
        // pg_constraint confdeltype/confupdtype.
        referential_actions: FeatureSupport::Full,
        // pg_depend decomposition for view → base relations.
        view_dependencies: FeatureSupport::Full,
        // pg_description via objdescription helpers.
        comments: FeatureSupport::Full,
        // Postgres has no unsigned integer types.
        unsigned_types: FeatureSupport::None,
        // FKs are enforced constraints.
        enforced_foreign_keys: FeatureSupport::Full,
    },
    // Spec §8, MySQL/MariaDB row: "information_schema tables/columns/
    // statistics/key_column_usage/referential_constraints/
    // table_constraints; generated columns, unsigned types, enum/set,
    // engine-specific differences and identifier case".
    EngineCapability {
        dialect: Dialect::MySql,
        metadata_source: MetadataSource::InformationSchema,
        catalog_objects: &[
            "information_schema.schemata",
            "information_schema.tables",
            "information_schema.columns",
            "information_schema.statistics",
            "information_schema.key_column_usage",
            "information_schema.referential_constraints",
            "information_schema.table_constraints",
            "information_schema.check_constraints",
            "information_schema.views",
        ],
        // key_column_usage ordinal_position orders composite FKs.
        composite_foreign_keys: FeatureSupport::Full,
        // table_constraints/check_constraints exist on MySQL 8+/MariaDB
        // 10.4+; older servers only see them in parsed DDL — Partial.
        check_constraints: FeatureSupport::Partial,
        // "generated columns" — columns.extra GENERATED ALWAYS.
        generated_columns: FeatureSupport::Full,
        // extra distinguishes STORED from VIRTUAL.
        stored_generated_columns: FeatureSupport::Full,
        // extra carries auto_increment; columns.extra EXTRA.
        identity_columns: FeatureSupport::Full,
        // "enum/set" are column-level type strings, not named catalog
        // types — the raw_type carries them; no named-type catalog.
        custom_types: FeatureSupport::None,
        // No partial (WHERE) indexes on MySQL/MariaDB.
        partial_indexes: FeatureSupport::None,
        // Functional indexes exist from MySQL 8.0.13 / MariaDB 10.8 in
        // statistics.expression — version-gated, Partial.
        expression_indexes: FeatureSupport::Partial,
        // referential_constraints update/delete rules.
        referential_actions: FeatureSupport::Full,
        // information_schema.views has no dependency list on either
        // engine; dependencies need view-body parsing — Partial.
        view_dependencies: FeatureSupport::Partial,
        // comments columns on tables/columns/statistics.
        comments: FeatureSupport::Full,
        // "unsigned types" — columns.column_type carries the modifier.
        unsigned_types: FeatureSupport::Full,
        // FKs are enforced constraints (InnoDB).
        enforced_foreign_keys: FeatureSupport::Full,
    },
    // MariaDB shares the MySQL row's metadata family; the spec's notes on
    // "engine-specific differences" apply (SEQUENCE objects, different
    // functional-index versions), encoded as Partial where MariaDB's
    // catalog surface differs from MySQL 8.
    EngineCapability {
        dialect: Dialect::MariaDb,
        metadata_source: MetadataSource::InformationSchema,
        catalog_objects: &[
            "information_schema.schemata",
            "information_schema.tables",
            "information_schema.columns",
            "information_schema.statistics",
            "information_schema.key_column_usage",
            "information_schema.referential_constraints",
            "information_schema.table_constraints",
            "information_schema.check_constraints",
            "information_schema.views",
        ],
        // key_column_usage ordinal_position, as on MySQL.
        composite_foreign_keys: FeatureSupport::Full,
        // check_constraints from MariaDB 10.4; 10.3 and older need DDL.
        check_constraints: FeatureSupport::Partial,
        // generated columns (VIRTUAL/PERSISTED — MariaDB spells stored
        // "PERSISTED") in columns.extra.
        generated_columns: FeatureSupport::Full,
        // PERSISTED is MariaDB's stored form; extra distinguishes it.
        stored_generated_columns: FeatureSupport::Full,
        // columns.extra auto_increment.
        identity_columns: FeatureSupport::Full,
        // Like MySQL: enum/set live in column type strings only.
        custom_types: FeatureSupport::None,
        // No partial indexes.
        partial_indexes: FeatureSupport::None,
        // Functional indexes from MariaDB 10.8; statistics.expression on
        // newer servers only — Partial.
        expression_indexes: FeatureSupport::Partial,
        // referential_constraints update/delete rules.
        referential_actions: FeatureSupport::Full,
        // information_schema.views lacks a dependency list.
        view_dependencies: FeatureSupport::Partial,
        // comments columns on tables/columns.
        comments: FeatureSupport::Full,
        // unsigned modifiers, as MySQL.
        unsigned_types: FeatureSupport::Full,
        // FKs enforced (InnoDB/Aria).
        enforced_foreign_keys: FeatureSupport::Full,
    },
    // Spec §8, SQLite/D1 row: "sqlite_schema, table_xinfo,
    // foreign_key_list, index_list/index_xinfo; parse DDL for details not
    // exposed by PRAGMAs; affinity, rowid and composite PK semantics; D1
    // through supported metadata adapter or portable import".
    EngineCapability {
        dialect: Dialect::Sqlite,
        metadata_source: MetadataSource::SqliteSchema,
        catalog_objects: &[
            "sqlite_schema",
            "pragma table_xinfo",
            "pragma foreign_key_list",
            "pragma index_list",
            "pragma index_xinfo",
            "sqlite_master.sql (DDL parse)",
        ],
        // foreign_key_list is ordered (seq no); composite PK semantics
        // come from table_xinfo pk order.
        composite_foreign_keys: FeatureSupport::Full,
        // Check constraints only appear in the CREATE TABLE DDL —
        // "parse DDL for details not exposed by PRAGMAs".
        check_constraints: FeatureSupport::Partial,
        // table_xinfo hidden flag covers GENERATED ALWAYS/VIRTUAL/STORED.
        generated_columns: FeatureSupport::Full,
        // DDL distinguishes STORED from VIRTUAL generated columns.
        stored_generated_columns: FeatureSupport::Full,
        // SQLite has no identity columns; INTEGER PRIMARY KEY rowid alias
        // is the closest (rowid semantics in the spec row) — Partial.
        identity_columns: FeatureSupport::Partial,
        // Type affinity only; no user-defined types.
        custom_types: FeatureSupport::None,
        // index_list/index_xinfo + DDL WHERE clause.
        partial_indexes: FeatureSupport::Full,
        // Expression index keys come from parsed DDL.
        expression_indexes: FeatureSupport::Partial,
        // foreign_key_list carries on_update/on_delete.
        referential_actions: FeatureSupport::Full,
        // SQLite catalogs track no view dependencies.
        view_dependencies: FeatureSupport::None,
        // No comment metadata on SQLite objects.
        comments: FeatureSupport::None,
        // No unsigned types (affinity only).
        unsigned_types: FeatureSupport::None,
        // FKs enforced only with PRAGMA foreign_keys=ON; the catalog
        // declares them, enforcement is connection state — Partial.
        enforced_foreign_keys: FeatureSupport::Partial,
    },
    // Spec §8, CockroachDB row: "PostgreSQL-compatible catalog with
    // capability probes and Cockroach-specific types/index behavior".
    EngineCapability {
        dialect: Dialect::CockroachDb,
        metadata_source: MetadataSource::PgCatalog,
        catalog_objects: &[
            "pg_catalog.pg_namespace",
            "pg_catalog.pg_class",
            "pg_catalog.pg_attribute",
            "pg_catalog.pg_type",
            "pg_catalog.pg_constraint",
            "pg_catalog.pg_index",
            "pg_catalog.pg_description",
            "crdb_internal (probes)",
        ],
        // pg_constraint-compatible ordered conkey/confkey.
        composite_foreign_keys: FeatureSupport::Full,
        // pg_constraint-compatible check constraints.
        check_constraints: FeatureSupport::Full,
        // CRDB supports computed columns, exposed through pg_attribute.
        generated_columns: FeatureSupport::Full,
        // computed columns STORED form is CRDB's only flavor.
        stored_generated_columns: FeatureSupport::Full,
        // CRDB has no identity columns; unique_rowid() defaults play the
        // role — Partial with probe.
        identity_columns: FeatureSupport::Partial,
        // "Cockroach-specific types" — ENUM types are pg_type-compatible;
        // domains are not supported — Partial.
        custom_types: FeatureSupport::Partial,
        // CRDB supports partial indexes; pg_index indpred-compatible.
        partial_indexes: FeatureSupport::Full,
        // Expression indexes supported (CRDB 22.2+); probe-gated — Full
        // with runtime probe per the spec row.
        expression_indexes: FeatureSupport::Full,
        // FK referential actions via pg_constraint-compatible columns.
        referential_actions: FeatureSupport::Full,
        // pg_depend is not fully populated on CRDB; dependencies need
        // parsed view DDL — Partial.
        view_dependencies: FeatureSupport::Partial,
        // pg_description-compatible comment storage.
        comments: FeatureSupport::Full,
        // No unsigned types.
        unsigned_types: FeatureSupport::None,
        // FKs are enforced constraints.
        enforced_foreign_keys: FeatureSupport::Full,
    },
    // Spec §8, ClickHouse row: "system.tables/columns and available
    // metadata/DDL; engines, ordering/partition/primary expressions; do
    // not fabricate enforced relational FK constraints".
    EngineCapability {
        dialect: Dialect::ClickHouse,
        metadata_source: MetadataSource::ClickHouseSystem,
        catalog_objects: &["system.tables", "system.columns", "SHOW CREATE TABLE (DDL)"],
        // ClickHouse has no foreign key constraints to compose.
        composite_foreign_keys: FeatureSupport::None,
        // No enforced check constraints in system catalogs (CHECK exists
        // in some engines' DDL but is not enforced/exposed).
        check_constraints: FeatureSupport::None,
        // MATERIALIZED and ALIAS columns in system.columns.
        generated_columns: FeatureSupport::Full,
        // MATERIALIZED columns are the stored form; ALIAS is not.
        stored_generated_columns: FeatureSupport::Full,
        // No identity columns; engine ORDER BY/TUPLE idiom instead.
        identity_columns: FeatureSupport::None,
        // Enum8/Enum16/IPv4/etc. are builtin-but-distinct types; no
        // user-defined type catalog — None.
        custom_types: FeatureSupport::None,
        // No partial indexes.
        partial_indexes: FeatureSupport::None,
        // system.columns carries the primary/ordering key expressions
        // ("ordering/partition/primary expressions") — data-skipping
        // index expressions map onto this; Partial.
        expression_indexes: FeatureSupport::Partial,
        // No referential actions without FK constraints.
        referential_actions: FeatureSupport::None,
        // system.tables carries engine/depends metadata sparsely; view
        // dependencies need the parsed DDL — Partial.
        view_dependencies: FeatureSupport::Partial,
        // system.tables/system.columns comment columns.
        comments: FeatureSupport::Full,
        // No unsigned types (UInt* are signedness-inverted naming).
        unsigned_types: FeatureSupport::None,
        // The spec is explicit: "do not fabricate enforced relational FK
        // constraints".
        enforced_foreign_keys: FeatureSupport::None,
    },
];

/// The capability row for `dialect`. One row per `Dialect::ALL` member is
/// a completeness invariant of `CAPABILITIES` (asserted in tests), so the
/// lookup is a linear scan over seven rows.
#[must_use]
pub fn capabilities(dialect: Dialect) -> &'static EngineCapability {
    CAPABILITIES
        .iter()
        .find(|row| row.dialect == dialect)
        .unwrap_or_else(|| unreachable_capability_lookup(dialect))
}

#[allow(clippy::panic) /* cannot happen while CAPABILITIES covers Dialect::ALL (tested) */
]
fn unreachable_capability_lookup(dialect: Dialect) -> ! {
    unreachable!("capability table is missing a row for {dialect:?}")
}

/// Convenience: the metadata family for `dialect`.
#[must_use]
pub fn metadata_source(dialect: Dialect) -> MetadataSource {
    capabilities(dialect).metadata_source
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn every_dialect_has_exactly_one_row() {
        let rows: BTreeSet<Dialect> = CAPABILITIES.iter().map(|row| row.dialect).collect();
        assert_eq!(rows.len(), Dialect::ALL.len(), "duplicate dialect rows");
        for dialect in Dialect::ALL {
            assert!(CAPABILITIES.iter().any(|row| row.dialect == dialect));
            let row = capabilities(dialect);
            assert_eq!(row.dialect, dialect);
        }
    }

    #[test]
    fn lookup_matches_dialect() {
        assert_eq!(
            metadata_source(Dialect::SqlServer),
            MetadataSource::SysCatalogs
        );
        assert_eq!(
            metadata_source(Dialect::Postgres),
            MetadataSource::PgCatalog
        );
        assert_eq!(
            metadata_source(Dialect::CockroachDb),
            MetadataSource::PgCatalog
        );
        assert_eq!(
            metadata_source(Dialect::MySql),
            MetadataSource::InformationSchema
        );
        assert_eq!(
            metadata_source(Dialect::MariaDb),
            MetadataSource::InformationSchema
        );
        assert_eq!(
            metadata_source(Dialect::Sqlite),
            MetadataSource::SqliteSchema
        );
        assert_eq!(
            metadata_source(Dialect::ClickHouse),
            MetadataSource::ClickHouseSystem
        );
    }

    #[test]
    fn spec_claims_hold_per_engine() {
        // ClickHouse: "do not fabricate enforced relational FK constraints".
        let clickhouse = capabilities(Dialect::ClickHouse);
        assert_eq!(clickhouse.enforced_foreign_keys, FeatureSupport::None);
        assert!(!clickhouse.drives(DiagramFeature::EnforcedForeignKeys));
        assert!(!clickhouse.drives(DiagramFeature::CompositeForeignKeys));

        // SQLite: composite PK/FK semantics are readable, check constraints
        // need DDL parsing.
        let sqlite = capabilities(Dialect::Sqlite);
        assert!(sqlite.drives(DiagramFeature::CompositeForeignKeys));
        assert_eq!(sqlite.check_constraints, FeatureSupport::Partial);
        assert!(!sqlite.drives(DiagramFeature::CustomTypes));

        // Postgres: the full "domains, arrays, generated/identity fields,
        // partial/expression indexes" list drives.
        let postgres = capabilities(Dialect::Postgres);
        for feature in [
            DiagramFeature::CustomTypes,
            DiagramFeature::GeneratedColumns,
            DiagramFeature::StoredGeneratedColumns,
            DiagramFeature::IdentityColumns,
            DiagramFeature::PartialIndexes,
            DiagramFeature::ExpressionIndexes,
            DiagramFeature::ViewDependencies,
        ] {
            assert!(
                postgres.drives(feature),
                "postgres should drive {feature:?}"
            );
        }

        // MySQL/MariaDB: unsigned types and generated columns, no partial
        // indexes, enum/set are not named types.
        for dialect in [Dialect::MySql, Dialect::MariaDb] {
            let row = capabilities(dialect);
            assert!(row.drives(DiagramFeature::UnsignedTypes));
            assert!(row.drives(DiagramFeature::GeneratedColumns));
            assert_eq!(row.partial_indexes, FeatureSupport::None);
            assert_eq!(row.custom_types, FeatureSupport::None);
        }

        // SQL Server: computed/identity columns and view dependencies, with
        // extended properties only Partial for comments.
        let sql_server = capabilities(Dialect::SqlServer);
        assert!(sql_server.drives(DiagramFeature::IdentityColumns));
        assert!(sql_server.drives(DiagramFeature::ViewDependencies));
        assert_eq!(sql_server.comments, FeatureSupport::Partial);

        // CockroachDB: PG-compatible family with probes.
        let cockroach = capabilities(Dialect::CockroachDb);
        assert!(cockroach.drives(DiagramFeature::CompositeForeignKeys));
        assert_eq!(cockroach.custom_types, FeatureSupport::Partial);
    }

    #[test]
    fn catalog_objects_cite_the_spec_rows() {
        // Each row names the catalog objects its spec row lists.
        let sql_server = capabilities(Dialect::SqlServer);
        assert!(sql_server.catalog_objects.contains(&"sys.schemas"));
        assert!(
            sql_server
                .catalog_objects
                .contains(&"sys.sql_expression_dependencies")
        );
        let sqlite = capabilities(Dialect::Sqlite);
        assert!(sqlite.catalog_objects.contains(&"pragma foreign_key_list"));
        let clickhouse = capabilities(Dialect::ClickHouse);
        assert!(clickhouse.catalog_objects.contains(&"system.tables"));
        assert!(clickhouse.catalog_objects.contains(&"system.columns"));
    }

    #[test]
    fn capabilities_serialize() {
        let json = serde_json::to_string(&capabilities(Dialect::Postgres)).unwrap();
        assert!(json.contains("pg_catalog"));
        // Feature lookup stays usable from serialized copies of the table.
        assert!(json.contains("\"dialect\":\"postgres\""));
    }
}
