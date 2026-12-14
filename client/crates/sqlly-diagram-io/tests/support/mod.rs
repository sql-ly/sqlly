//! Shared helpers for the io-codec integration tests: deterministic IDs,
//! model builders (via the model's public API only) and golden paths.
//!
//! Each integration-test binary compiles this module separately and uses a
//! subset of the helpers, so unused-per-binary helpers are expected.
#![allow(dead_code)]

use sqlly_diagram_model::{
    Column, Constraint, ConstraintKind, Diagram, Dialect, Entity, GenerationKind, Index, IndexKey,
    Relationship, RelationshipId, RelationshipKind, Schema, SchemaId, SortDirection,
};

/// A fixed namespace for deterministic test IDs.
pub const TEST_NAMESPACE: uuid::Uuid =
    uuid::Uuid::from_u128(0xD1A6_9AAA_0000_0000_0000_0000_0000_0001);

/// Deterministic ID source for tests (golden files stay stable).
#[must_use]
pub fn seeded_ids() -> sqlly_diagram_io::sql::SeededIds {
    sqlly_diagram_io::sql::SeededIds::new(TEST_NAMESPACE)
}

/// Builds an empty diagram with one schema (named, or the flat namespace).
#[must_use]
pub fn diagram(dialect: Dialect, schema_name: &str) -> Diagram {
    let mut d = Diagram::new(
        sqlly_diagram_model::DiagramId::from(TEST_NAMESPACE),
        "Test Diagram",
        dialect,
    );
    let schema_id = SchemaId::from(uuid::Uuid::from_u128(0x5C4E1));
    d.schemas.insert(
        schema_id,
        Schema {
            id: schema_id,
            source: None,
            name: schema_name.to_string(),
            comment: None,
            comparison: sqlly_diagram_model::NameComparison::from_dialect(dialect),
        },
    );
    d
}

/// The single schema the [`diagram`] helper creates.
#[must_use]
pub fn schema_id(d: &Diagram) -> SchemaId {
    *d.schemas.keys().next().expect("one schema")
}

/// Adds a table with columns `(name, type-text, nullable)`; the type text is
/// written to both `normalized_type` and `raw_type`.
pub fn add_table(
    d: &mut Diagram,
    name: &str,
    columns: &[(&str, &str, bool)],
) -> sqlly_diagram_model::EntityId {
    let schema = schema_id(d);
    let entity_id = sqlly_diagram_model::EntityId::from(uuid::Uuid::from_u128(
        0x1E07 + d.entities.len() as u128,
    ));
    let mut entity = Entity {
        id: entity_id,
        schema,
        kind: sqlly_diagram_model::EntityKind::Table,
        name: name.to_string(),
        columns: Vec::new(),
        column_data: Default::default(),
        constraints: Default::default(),
        indexes: Default::default(),
        comment: None,
        definition: None,
        source_identity: None,
    };
    for (ordinal, (col_name, type_text, nullable)) in columns.iter().enumerate() {
        let col_id = sqlly_diagram_model::ColumnId::from(uuid::Uuid::from_u128(
            0xC01 + (d.entities.len() as u128) * 10_000 + ordinal as u128,
        ));
        let column = Column {
            id: col_id,
            name: (*col_name).to_string(),
            ordinal: ordinal as u32,
            normalized_type: (*type_text).to_string(),
            raw_type: (*type_text).to_string(),
            length: None,
            precision: None,
            scale: None,
            nullable: *nullable,
            default: None,
            generation: None,
            collation: None,
            comment: None,
        };
        entity.columns.push(col_id);
        entity.column_data.insert(col_id, column);
    }
    d.entities.insert(entity_id, entity);
    entity_id
}

/// The entity's column IDs in declared order.
#[must_use]
pub fn column_ids(
    d: &Diagram,
    entity: sqlly_diagram_model::EntityId,
) -> Vec<sqlly_diagram_model::ColumnId> {
    d.entity(entity).expect("entity").columns.clone()
}

pub fn add_pk(
    d: &mut Diagram,
    entity: sqlly_diagram_model::EntityId,
    columns: &[sqlly_diagram_model::ColumnId],
) {
    let id = sqlly_diagram_model::ConstraintId::from(uuid::Uuid::from_u128(
        0xC04 + (d.entities.len() as u128) * 10_000,
    ));
    let e = d.entities.get_mut(&entity).expect("entity");
    e.constraints.insert(
        id,
        Constraint {
            id,
            kind: ConstraintKind::PrimaryKey,
            columns: columns.to_vec(),
            name: Some(format!("pk_{}", e.name)),
            expression: None,
            enforcement: sqlly_diagram_model::EnforcementMeta::default(),
        },
    );
}

/// Adds a foreign-key constraint plus its mirror relationship.
pub fn add_fk(
    d: &mut Diagram,
    child: sqlly_diagram_model::EntityId,
    child_columns: &[sqlly_diagram_model::ColumnId],
    parent: sqlly_diagram_model::EntityId,
    parent_columns: &[sqlly_diagram_model::ColumnId],
    on_delete: Option<sqlly_diagram_model::ReferentialAction>,
    on_update: Option<sqlly_diagram_model::ReferentialAction>,
) {
    let constraint_id = sqlly_diagram_model::ConstraintId::from(uuid::Uuid::from_u128(
        0xC05 + (d.entities.len() as u128) * 10_000,
    ));
    let relationship_id = RelationshipId::from(uuid::Uuid::from_u128(
        0x9E1A + d.relationships.len() as u128,
    ));
    let child_name = d.entity(child).expect("child").name.clone();
    let parent_name = d.entity(parent).expect("parent").name.clone();
    let child_entity = d.entities.get_mut(&child).expect("child");
    child_entity.constraints.insert(
        constraint_id,
        Constraint {
            id: constraint_id,
            kind: ConstraintKind::ForeignKey {
                ref_entity: parent,
                ref_columns: parent_columns.to_vec(),
                on_delete,
                on_update,
            },
            columns: child_columns.to_vec(),
            name: Some(format!("fk_{child_name}_{parent_name}")),
            expression: None,
            enforcement: sqlly_diagram_model::EnforcementMeta::default(),
        },
    );
    let pairs = child_columns
        .iter()
        .cloned()
        .zip(parent_columns.iter().cloned())
        .collect();
    d.relationships.insert(
        relationship_id,
        Relationship {
            id: relationship_id,
            source_entity: child,
            target_entity: parent,
            column_pairs: pairs,
            kind: RelationshipKind::ForeignKey,
            cardinality: sqlly_diagram_model::Cardinality::ManyToOne,
            on_delete,
            on_update,
            provenance: sqlly_diagram_model::Provenance::UserCreated,
            constraint_name: Some(format!("fk_{child_name}_{parent_name}")),
        },
    );
}

pub fn add_unique(
    d: &mut Diagram,
    entity: sqlly_diagram_model::EntityId,
    columns: &[sqlly_diagram_model::ColumnId],
) {
    let id = sqlly_diagram_model::ConstraintId::from(uuid::Uuid::from_u128(
        0xC06 + (d.entities.len() as u128) * 10_000,
    ));
    let e = d.entities.get_mut(&entity).expect("entity");
    e.constraints.insert(
        id,
        Constraint {
            id,
            kind: ConstraintKind::Unique,
            columns: columns.to_vec(),
            name: Some(format!("uq_{}", e.name)),
            expression: None,
            enforcement: sqlly_diagram_model::EnforcementMeta::default(),
        },
    );
}

pub fn add_check(
    d: &mut Diagram,
    entity: sqlly_diagram_model::EntityId,
    columns: &[sqlly_diagram_model::ColumnId],
    expression: &str,
) {
    let id = sqlly_diagram_model::ConstraintId::from(uuid::Uuid::from_u128(
        0xC07 + (d.entities.len() as u128) * 10_000,
    ));
    let e = d.entities.get_mut(&entity).expect("entity");
    e.constraints.insert(
        id,
        Constraint {
            id,
            kind: ConstraintKind::Check,
            columns: columns.to_vec(),
            name: Some(format!("ck_{}", e.name)),
            expression: Some(expression.to_string()),
            enforcement: sqlly_diagram_model::EnforcementMeta::default(),
        },
    );
}

/// Adds a secondary index.
#[allow(clippy::too_many_arguments)]
pub fn add_index(
    d: &mut Diagram,
    entity: sqlly_diagram_model::EntityId,
    name: &str,
    keys: &[sqlly_diagram_model::ColumnId],
    directions: &[Option<SortDirection>],
    method: Option<&str>,
    unique: bool,
) {
    let id = sqlly_diagram_model::IndexId::from(uuid::Uuid::from_u128(
        0x1D0 + (d.entities.len() as u128) * 10_000,
    ));
    let index = Index {
        id,
        name: name.to_string(),
        method: method.map(str::to_string),
        keys: keys
            .iter()
            .enumerate()
            .map(|(i, k)| IndexKey {
                column: Some(*k),
                direction: directions.get(i).copied().flatten(),
                expression: None,
            })
            .collect(),
        includes: Vec::new(),
        predicate: None,
        unique,
        vendor_properties: Default::default(),
    };
    d.entities
        .get_mut(&entity)
        .expect("entity")
        .indexes
        .insert(id, index);
}

/// Edits a column in place (defaults, generation, dimensions…).
pub fn set_column(
    d: &mut Diagram,
    entity: sqlly_diagram_model::EntityId,
    column: sqlly_diagram_model::ColumnId,
    f: impl FnOnce(&mut Column),
) {
    let e = d.entities.get_mut(&entity).expect("entity");
    let column = e.column_data.get_mut(&column).expect("column");
    f(column);
}

/// Golden file path under `tests/golden/` (name prefixes keep the two
/// codecs' fixtures apart in the shared directory).
#[must_use]
pub fn golden(name: &str) -> std::path::PathBuf {
    let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    manifest.join("tests").join("golden").join(name)
}

// ---- property-test model generator ----------------------------------------
//
// Generates models INSIDE the codecs' supported subset (see the module docs
// of `sql.rs`): canonical types, single-column FKs to table 0, simple
// defaults, optional identity PK. Deterministic IDs from fixed namespaces.

use proptest::prelude::*;

/// A generated column.
#[derive(Clone, Debug)]
pub struct ColumnSpec {
    pub name: String,
    pub normalized: String,
    pub length: Option<u32>,
    pub precision: Option<u32>,
    pub scale: Option<i32>,
    pub nullable: bool,
    pub default: Option<sqlly_diagram_model::DefaultExpr>,
    pub generation: Option<GenerationKind>,
}

/// A generated table: columns plus optional single-column FK to table 0.
#[derive(Clone, Debug)]
pub struct TableSpec {
    pub name: String,
    pub columns: Vec<ColumnSpec>,
    pub fk_column: Option<usize>,
}

/// A generated model.
#[derive(Clone, Debug)]
pub struct ModelSpec {
    pub tables: Vec<TableSpec>,
    pub check: Option<(usize, &'static str)>,
    pub index: Option<(usize, usize, bool)>, // table, column, descending
    pub unique: Option<(usize, usize)>,      // table, column
}

fn arb_default() -> impl Strategy<Value = Option<sqlly_diagram_model::DefaultExpr>> {
    prop_oneof![
        Just(None),
        Just(Some(sqlly_diagram_model::DefaultExpr::Literal(
            "5".to_string()
        ))),
        Just(Some(sqlly_diagram_model::DefaultExpr::Literal(
            "'x'".to_string()
        ))),
        Just(Some(sqlly_diagram_model::DefaultExpr::Expression(
            "now()".to_string()
        ))),
    ]
}

/// The type pool for a dialect: (normalized, has-length, has-precision).
fn type_pool(dialect: Dialect) -> Vec<(&'static str, bool, bool)> {
    match dialect {
        Dialect::Postgres | Dialect::CockroachDb => vec![
            ("boolean", false, false),
            ("character varying", true, false),
            ("numeric", false, true),
            ("timestamp", false, false),
            ("uuid", false, false),
            ("text", false, false),
            ("bigint", false, false),
            ("double precision", false, false),
        ],
        Dialect::MySql | Dialect::MariaDb => vec![
            ("integer", false, false),
            ("character varying", true, false),
            ("numeric", false, true),
            ("text", false, false),
            ("bigint", false, false),
        ],
        Dialect::SqlServer => vec![
            ("integer", false, false),
            ("nvarchar", true, false),
            ("numeric", false, true),
            ("bigint", false, false),
        ],
        Dialect::Sqlite => vec![
            ("integer", false, false),
            ("character varying", true, false),
            ("numeric", false, true),
            ("text", false, false),
        ],
        Dialect::ClickHouse => vec![
            ("uint64", false, false),
            ("text", false, false),
            ("timestamp", false, false),
            ("date", false, false),
        ],
    }
}

/// The engine-default schema name (kept in sync with the codecs' rules).
pub fn default_schema_name(dialect: Dialect) -> &'static str {
    match dialect {
        Dialect::SqlServer => "dbo",
        Dialect::Postgres | Dialect::CockroachDb => "public",
        Dialect::MySql | Dialect::MariaDb | Dialect::Sqlite | Dialect::ClickHouse => "",
    }
}

/// Vendor type spelling for a (dialect, normalized) pair — what the codecs'
/// emitters produce for these names, so re-import reproduces the shape.
pub fn raw_spelling(dialect: Dialect, column: &ColumnSpec) -> String {
    let dims_len = column.length.map(|n| format!("({n})")).unwrap_or_default();
    let dims_num = match (column.precision, column.scale) {
        (Some(p), Some(s)) => format!("({p},{s})"),
        _ => String::new(),
    };
    match dialect {
        Dialect::Postgres | Dialect::CockroachDb => match column.normalized.as_str() {
            "boolean" => "boolean".to_string(),
            "character varying" => format!("character varying{dims_len}"),
            "numeric" => format!("numeric{dims_num}"),
            "timestamp" => "timestamp".to_string(),
            "uuid" => "uuid".to_string(),
            "text" => "text".to_string(),
            "bigint" => "bigint".to_string(),
            "double precision" => "double precision".to_string(),
            other => other.to_string(),
        },
        Dialect::MySql | Dialect::MariaDb => match column.normalized.as_str() {
            "integer" => "INT".to_string(),
            "character varying" => format!("VARCHAR{dims_len}"),
            "numeric" => format!("DECIMAL{dims_num}"),
            "text" => "TEXT".to_string(),
            "bigint" => "BIGINT".to_string(),
            other => other.to_string(),
        },
        Dialect::SqlServer => match column.normalized.as_str() {
            "integer" => "INT".to_string(),
            "nvarchar" => format!("NVARCHAR{dims_len}"),
            "numeric" => format!("DECIMAL{dims_num}"),
            "bigint" => "BIGINT".to_string(),
            other => other.to_string(),
        },
        Dialect::Sqlite => match column.normalized.as_str() {
            "integer" => "INTEGER".to_string(),
            "character varying" => format!("VARCHAR{dims_len}"),
            "numeric" => format!("NUMERIC{dims_num}"),
            "text" => "TEXT".to_string(),
            other => other.to_string(),
        },
        Dialect::ClickHouse => match column.normalized.as_str() {
            "uint64" => "UInt64".to_string(),
            "text" => "String".to_string(),
            "timestamp" => "DateTime".to_string(),
            "date" => "Date".to_string(),
            other => other.to_string(),
        },
    }
}

/// Strategy for a valid in-subset model for `dialect`.
pub fn arb_model_spec(dialect: Dialect) -> impl Strategy<Value = ModelSpec> {
    let pool = type_pool(dialect);
    let identity_allowed = !matches!(dialect, Dialect::ClickHouse);
    let fk_allowed = !matches!(dialect, Dialect::ClickHouse); // FKs modeled everywhere; CH sample keeps simple
    (
        1usize..=3,
        proptest::collection::vec(
            (
                0usize..pool.len(),
                any::<bool>(),
                arb_default(),
                1u32..=99,
                1u32..=18,
                0u32..=6,
            ),
            0..=3,
        ),
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
    )
        .prop_map(
            move |(table_count, extra_cols, identity, with_fk, with_check, with_index)| {
                let mut tables = Vec::new();
                for t in 0..table_count {
                    let mut columns = vec![ColumnSpec {
                        name: "id".to_string(),
                        normalized: "integer".to_string(),
                        length: None,
                        precision: None,
                        scale: None,
                        nullable: false,
                        default: None,
                        generation: if identity && t == 0 && identity_allowed {
                            Some(GenerationKind::Identity)
                        } else {
                            None
                        },
                    }];
                    let mut fk_column = None;
                    for (i, &(type_idx, nullable, ref default, length, precision, scale)) in
                        extra_cols.iter().enumerate()
                    {
                        let (normalized, has_len, has_prec) = pool[type_idx];
                        let spec = ColumnSpec {
                            name: format!("c{i}"),
                            normalized: normalized.to_string(),
                            length: has_len.then_some(length),
                            precision: has_prec.then_some(precision),
                            scale: has_prec.then_some(scale as i32),
                            nullable,
                            default: default.clone(),
                            generation: None,
                        };
                        columns.push(spec);
                    }
                    if with_fk && fk_allowed && t > 0 {
                        columns.push(ColumnSpec {
                            name: "ref".to_string(),
                            normalized: "integer".to_string(),
                            length: None,
                            precision: None,
                            scale: None,
                            nullable: false,
                            default: None,
                            generation: None,
                        });
                        fk_column = Some(columns.len() - 1);
                    }
                    tables.push(TableSpec {
                        name: format!("tbl{t}"),
                        columns,
                        fk_column,
                    });
                }
                let check = if with_check {
                    Some((0usize, "id > 0"))
                } else {
                    None
                };
                let index = if with_index {
                    Some((0usize, 0usize, true))
                } else {
                    None
                };
                let unique = if with_index {
                    None
                } else if tables[0].columns.len() > 1 {
                    Some((0usize, 1usize))
                } else {
                    None
                };
                ModelSpec {
                    tables,
                    check,
                    index,
                    unique,
                }
            },
        )
}

/// Builds a `Diagram` from a spec via the model's public API (IDs
/// deterministic from fixed namespaces).
#[must_use]
pub fn build_diagram(spec: ModelSpec, dialect: Dialect) -> Diagram {
    use sqlly_diagram_model::{ConstraintId, EntityId, IndexId};

    let mut d = diagram(dialect, default_schema_name(dialect));
    let schema = schema_id(&d);
    let mut entity_ids = Vec::new();
    for (t, table) in spec.tables.iter().enumerate() {
        let entity_id = EntityId::from(uuid::Uuid::from_u128(0xB0 + t as u128));
        entity_ids.push(entity_id);
        let mut entity = Entity {
            id: entity_id,
            schema,
            kind: sqlly_diagram_model::EntityKind::Table,
            name: table.name.clone(),
            columns: Vec::new(),
            column_data: Default::default(),
            constraints: Default::default(),
            indexes: Default::default(),
            comment: None,
            definition: None,
            source_identity: None,
        };
        for (c, column) in table.columns.iter().enumerate() {
            let col_id = sqlly_diagram_model::ColumnId::from(uuid::Uuid::from_u128(
                0xC00 + (t as u128) * 100 + c as u128,
            ));
            entity.columns.push(col_id);
            entity.column_data.insert(
                col_id,
                Column {
                    id: col_id,
                    name: column.name.clone(),
                    ordinal: c as u32,
                    normalized_type: column.normalized.clone(),
                    raw_type: raw_spelling(dialect, column),
                    length: column.length,
                    precision: column.precision,
                    scale: column.scale,
                    nullable: column.nullable,
                    default: column.default.clone(),
                    generation: column.generation,
                    collation: None,
                    comment: None,
                },
            );
        }
        d.entities.insert(entity_id, entity);
    }

    for (t, table) in spec.tables.iter().enumerate() {
        let entity_id = entity_ids[t];
        // PK on id.
        let pk_id = ConstraintId::from(uuid::Uuid::from_u128(0xF00 + t as u128));
        let first_column = d.entity(entity_id).expect("entity").columns[0];
        d.entities
            .get_mut(&entity_id)
            .expect("entity")
            .constraints
            .insert(
                pk_id,
                Constraint {
                    id: pk_id,
                    kind: ConstraintKind::PrimaryKey,
                    columns: vec![first_column],
                    name: Some(format!("pk_{t}")),
                    expression: None,
                    enforcement: sqlly_diagram_model::EnforcementMeta::default(),
                },
            );
        // Single-column FK to table 0's id.
        if let Some(fk_idx) = table.fk_column {
            let fk_id = ConstraintId::from(uuid::Uuid::from_u128(0xF10 + t as u128));
            let rel_id = RelationshipId::from(uuid::Uuid::from_u128(0xF20 + t as u128));
            let child_col = d.entity(entity_id).expect("entity").columns[fk_idx];
            let parent_col = d.entity(entity_ids[0]).expect("entity").columns[0];
            d.entities
                .get_mut(&entity_id)
                .expect("entity")
                .constraints
                .insert(
                    fk_id,
                    Constraint {
                        id: fk_id,
                        kind: ConstraintKind::ForeignKey {
                            ref_entity: entity_ids[0],
                            ref_columns: vec![parent_col],
                            on_delete: Some(sqlly_diagram_model::ReferentialAction::Cascade),
                            on_update: None,
                        },
                        columns: vec![child_col],
                        name: Some(format!("fk_{t}")),
                        expression: None,
                        enforcement: sqlly_diagram_model::EnforcementMeta::default(),
                    },
                );
            let child = entity_id;
            d.relationships.insert(
                rel_id,
                Relationship {
                    id: rel_id,
                    source_entity: child,
                    target_entity: entity_ids[0],
                    column_pairs: vec![(child_col, parent_col)],
                    kind: RelationshipKind::ForeignKey,
                    cardinality: sqlly_diagram_model::Cardinality::ManyToOne,
                    on_delete: Some(sqlly_diagram_model::ReferentialAction::Cascade),
                    on_update: None,
                    provenance: sqlly_diagram_model::Provenance::UserCreated,
                    constraint_name: Some(format!("fk_{t}")),
                },
            );
        }
    }

    if let Some((t, expression)) = spec.check {
        let check_id = ConstraintId::from(uuid::Uuid::from_u128(0xF30 + t as u128));
        let entity_id = entity_ids[t];
        let columns = d.entity(entity_id).expect("entity").columns.clone();
        d.entities
            .get_mut(&entity_id)
            .expect("entity")
            .constraints
            .insert(
                check_id,
                Constraint {
                    id: check_id,
                    kind: ConstraintKind::Check,
                    columns: vec![columns[0]],
                    name: Some(format!("ck_{t}")),
                    expression: Some(expression.to_string()),
                    enforcement: sqlly_diagram_model::EnforcementMeta::default(),
                },
            );
    }
    if let Some((t, c, desc)) = spec.index {
        let index_id = IndexId::from(uuid::Uuid::from_u128(0xF40 + t as u128));
        let entity_id = entity_ids[t];
        let col = d.entity(entity_id).expect("entity").columns[c];
        let index = Index {
            id: index_id,
            name: format!("ix_{t}_{c}"),
            method: None,
            keys: vec![IndexKey {
                column: Some(col),
                direction: desc.then_some(SortDirection::Desc),
                expression: None,
            }],
            includes: Vec::new(),
            predicate: None,
            unique: false,
            vendor_properties: Default::default(),
        };
        d.entities
            .get_mut(&entity_id)
            .expect("entity")
            .indexes
            .insert(index_id, index);
    }
    if let Some((t, c)) = spec.unique {
        let unique_id = ConstraintId::from(uuid::Uuid::from_u128(0xF50 + t as u128));
        let entity_id = entity_ids[t];
        let col = d.entity(entity_id).expect("entity").columns[c];
        d.entities
            .get_mut(&entity_id)
            .expect("entity")
            .constraints
            .insert(
                unique_id,
                Constraint {
                    id: unique_id,
                    kind: ConstraintKind::Unique,
                    columns: vec![col],
                    name: Some(format!("uq_{t}_{c}")),
                    expression: None,
                    enforcement: sqlly_diagram_model::EnforcementMeta::default(),
                },
            );
    }
    d
}
