//! The semantic "shape" of a diagram as a codec sees it: names and declared
//! facts without regenerated IDs or geometry. `parse(emit(model))` must
//! equal the model's shape for models inside the supported subset — the
//! property tests compare shapes, not byte strings (byte stability is a
//! separate idempotence check).

use sqlly_diagram_model::{Constraint, ConstraintKind, Diagram, Entity, Index, IndexKey};

/// The codec-visible shape of a whole diagram.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct Shape {
    /// Schema names in sorted order.
    pub schemas: Vec<String>,
    /// Entities sorted by (schema, name).
    pub entities: Vec<EntityShape>,
    /// Foreign-key edges sorted by (child schema, child table, pairs).
    pub relationships: Vec<RelationshipShape>,
    /// User-defined types sorted by (schema, name).
    pub types: Vec<TypeShape>,
}

/// One entity's shape: name, kind and its ordered contents.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct EntityShape {
    /// Owning schema name (empty for flat namespaces).
    pub schema: String,
    /// Entity name.
    pub name: String,
    /// `"table"`, `"view"` or `"materialized_view"`.
    pub kind: &'static str,
    /// Columns in declared order.
    pub columns: Vec<ColumnShape>,
    /// Constraints sorted by (kind rank, columns) — names excluded: the
    /// codecs generate names for anonymous constraints on re-import.
    pub constraints: Vec<ConstraintShape>,
    /// Indexes sorted by (unique, keys) — names excluded for the same reason.
    pub indexes: Vec<IndexShape>,
}

/// One column's shape.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ColumnShape {
    pub name: String,
    /// Normalized type name.
    pub normalized: String,
    /// Dimensions: length / precision / scale.
    pub length: Option<u32>,
    pub precision: Option<u32>,
    pub scale: Option<i32>,
    pub nullable: bool,
    /// Default text with its literal/expression class.
    pub default: Option<(bool, String)>,
    /// `"identity"`, `"computed_stored"`, `"computed_virtual"`.
    pub generation: Option<&'static str>,
    pub collation: Option<String>,
}

/// One constraint's shape (name excluded).
#[derive(Clone, PartialEq, Eq, Debug, PartialOrd, Ord)]
pub struct ConstraintShape {
    /// `"pk"`, `"unique"`, `"check"`, `"fk"`.
    pub kind: &'static str,
    /// Column names in declared order.
    pub columns: Vec<String>,
    /// For FKs: (target schema, target table, target columns).
    pub references: Option<(String, String, Vec<String>)>,
    /// ON DELETE / ON UPDATE actions for FKs (`None` when absent).
    pub actions: (Option<&'static str>, Option<&'static str>),
    /// Check/unique expression text.
    pub expression: Option<String>,
}

/// One index's shape (name excluded).
#[derive(Clone, PartialEq, Eq, Debug, PartialOrd, Ord)]
pub struct IndexShape {
    pub unique: bool,
    pub method: Option<String>,
    /// Key members: column names or `=expr` markers.
    pub keys: Vec<String>,
    pub includes: Vec<String>,
    pub predicate: Option<String>,
}

/// One relationship edge's shape.
#[derive(Clone, PartialEq, Eq, Debug, PartialOrd, Ord)]
pub struct RelationshipShape {
    /// Child (FK-owning) table: (schema, name).
    pub child: (String, String),
    /// Parent table: (schema, name).
    pub parent: (String, String),
    /// Ordered (child column, parent column) pairs.
    pub pairs: Vec<(String, String)>,
    /// `"fk"`, `"logical"`, `"dependency"`.
    pub kind: &'static str,
    /// `"one_to_one"`, `"one_to_many"`, `"many_to_one"`, `"many_to_many"`.
    pub cardinality: &'static str,
}

/// One user-defined type's shape.
#[derive(Clone, PartialEq, Eq, Debug, PartialOrd, Ord)]
pub struct TypeShape {
    pub schema: String,
    pub name: String,
    /// `"enum"`, `"domain"`, `"composite"`, `"opaque"`.
    pub kind: &'static str,
    pub definition: Option<String>,
}

/// Projects a diagram onto its codec-visible shape.
#[must_use]
pub fn shape(diagram: &Diagram) -> Shape {
    let mut schemas: Vec<String> = diagram.schemas.values().map(|s| s.name.clone()).collect();
    schemas.sort();

    let mut entities: Vec<EntityShape> = diagram
        .entities
        .values()
        .map(|entity| {
            let schema = diagram
                .schemas
                .get(&entity.schema)
                .map(|s| s.name.clone())
                .unwrap_or_default();
            entity_shape(diagram, entity, schema)
        })
        .collect();
    entities.sort_by(|a, b| (&a.schema, &a.name).cmp(&(&b.schema, &b.name)));

    let mut relationships: Vec<RelationshipShape> = Vec::new();
    for relationship in diagram.relationships.values() {
        let child = diagram.entity(relationship.source_entity);
        let parent = diagram.entity(relationship.target_entity);
        let (Some(child), Some(parent)) = (child, parent) else {
            continue;
        };
        let child_schema = diagram
            .schemas
            .get(&child.schema)
            .map(|s| s.name.clone())
            .unwrap_or_default();
        let parent_schema = diagram
            .schemas
            .get(&parent.schema)
            .map(|s| s.name.clone())
            .unwrap_or_default();
        let pairs = relationship
            .column_pairs
            .iter()
            .filter_map(|(a, b)| {
                let an = child.column_data.get(a).map(|c| c.name.clone());
                let bn = parent.column_data.get(b).map(|c| c.name.clone());
                Some((an?, bn?))
            })
            .collect();
        relationships.push(RelationshipShape {
            child: (child_schema, child.name.clone()),
            parent: (parent_schema, parent.name.clone()),
            pairs,
            kind: match relationship.kind {
                sqlly_diagram_model::RelationshipKind::ForeignKey => "fk",
                sqlly_diagram_model::RelationshipKind::Dependency => "dependency",
                sqlly_diagram_model::RelationshipKind::Logical => "logical",
            },
            cardinality: match relationship.cardinality {
                sqlly_diagram_model::Cardinality::OneToOne => "one_to_one",
                sqlly_diagram_model::Cardinality::OneToMany => "one_to_many",
                sqlly_diagram_model::Cardinality::ManyToOne => "many_to_one",
                sqlly_diagram_model::Cardinality::ManyToMany => "many_to_many",
            },
        });
    }
    relationships.sort();

    let mut types: Vec<TypeShape> = diagram
        .custom_types
        .values()
        .map(|ty| TypeShape {
            schema: ty
                .schema
                .and_then(|id| diagram.schemas.get(&id))
                .map(|s| s.name.clone())
                .unwrap_or_default(),
            name: ty.name.clone(),
            kind: match ty.kind {
                sqlly_diagram_model::CustomTypeKind::Enum => "enum",
                sqlly_diagram_model::CustomTypeKind::Domain => "domain",
                sqlly_diagram_model::CustomTypeKind::Composite => "composite",
                sqlly_diagram_model::CustomTypeKind::Opaque => "opaque",
            },
            definition: ty.definition.clone(),
        })
        .collect();
    types.sort();

    Shape {
        schemas,
        entities,
        relationships,
        types,
    }
}

fn entity_shape(diagram: &Diagram, entity: &Entity, schema: String) -> EntityShape {
    let columns = diagram
        .columns_in_order(entity)
        .iter()
        .map(|c| ColumnShape {
            name: c.name.clone(),
            normalized: c.normalized_type.clone(),
            length: c.length,
            precision: c.precision,
            scale: c.scale,
            nullable: c.nullable,
            default: c.default.as_ref().map(|d| match d {
                sqlly_diagram_model::DefaultExpr::Literal(text) => (true, text.clone()),
                sqlly_diagram_model::DefaultExpr::Expression(text) => (false, text.clone()),
            }),
            generation: c.generation.map(|g| match g {
                sqlly_diagram_model::GenerationKind::Identity => "identity",
                sqlly_diagram_model::GenerationKind::Computed { stored: true } => "computed_stored",
                sqlly_diagram_model::GenerationKind::Computed { stored: false } => {
                    "computed_virtual"
                }
                sqlly_diagram_model::GenerationKind::GeneratedAlways => "generated_always",
            }),
            collation: c.collation.clone(),
        })
        .collect();

    let mut constraints: Vec<ConstraintShape> = entity
        .constraints
        .values()
        .map(|c| constraint_shape(diagram, entity, c))
        .collect();
    constraints.sort();

    let mut indexes: Vec<IndexShape> = entity
        .indexes
        .values()
        .map(|i| index_shape(entity, i))
        .collect();
    indexes.sort();

    EntityShape {
        schema,
        name: entity.name.clone(),
        kind: match entity.kind {
            sqlly_diagram_model::EntityKind::Table => "table",
            sqlly_diagram_model::EntityKind::View => "view",
            sqlly_diagram_model::EntityKind::MaterializedView => "materialized_view",
            sqlly_diagram_model::EntityKind::ExternalPlaceholder => "external_placeholder",
        },
        columns,
        constraints,
        indexes,
    }
}

fn constraint_shape(
    diagram: &Diagram,
    entity: &Entity,
    constraint: &Constraint,
) -> ConstraintShape {
    let columns = constraint
        .columns
        .iter()
        .filter_map(|id| entity.column_data.get(id).map(|c| c.name.clone()))
        .collect();
    let (references, actions) = match &constraint.kind {
        ConstraintKind::ForeignKey {
            ref_entity,
            ref_columns,
            on_delete,
            on_update,
        } => {
            let target = diagram.entity(*ref_entity);
            let schema = target
                .and_then(|t| diagram.schemas.get(&t.schema))
                .map(|s| s.name.clone())
                .unwrap_or_default();
            let refs = target.map(|t| {
                (
                    schema.clone(),
                    t.name.clone(),
                    ref_columns
                        .iter()
                        .filter_map(|id| t.column_data.get(id).map(|c| c.name.clone()))
                        .collect(),
                )
            });
            let actions = (on_delete.map(action_label), on_update.map(action_label));
            (refs, actions)
        }
        _ => (None, (None, None)),
    };
    ConstraintShape {
        kind: match &constraint.kind {
            ConstraintKind::PrimaryKey => "pk",
            ConstraintKind::Unique => "unique",
            ConstraintKind::Check => "check",
            ConstraintKind::ForeignKey { .. } => "fk",
        },
        columns,
        references,
        actions,
        expression: constraint.expression.clone(),
    }
}

fn index_shape(entity: &Entity, index: &Index) -> IndexShape {
    let keys = index
        .keys
        .iter()
        .map(|key: &IndexKey| match (&key.column, &key.expression) {
            (Some(id), _) => entity
                .column_data
                .get(id)
                .map(|c| c.name.clone())
                .unwrap_or_else(|| "__dangling__".to_string()),
            (None, Some(expr)) => format!("={expr}"),
            (None, None) => "__dangling__".to_string(),
        })
        .collect();
    IndexShape {
        unique: index.unique,
        method: index.method.clone(),
        keys,
        includes: index
            .includes
            .iter()
            .filter_map(|id| entity.column_data.get(id).map(|c| c.name.clone()))
            .collect(),
        predicate: index.predicate.clone(),
    }
}

fn action_label(action: sqlly_diagram_model::ReferentialAction) -> &'static str {
    match action {
        sqlly_diagram_model::ReferentialAction::Cascade => "cascade",
        sqlly_diagram_model::ReferentialAction::Restrict => "restrict",
        sqlly_diagram_model::ReferentialAction::NoAction => "no_action",
        sqlly_diagram_model::ReferentialAction::SetNull => "set_null",
        sqlly_diagram_model::ReferentialAction::SetDefault => "set_default",
    }
}
