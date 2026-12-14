//! Deterministic materialization of an [`ImportResult`] into a canonical
//! [`sqlly_diagram_model::Diagram`].
//!
//! Pure and portable across every target (including `wasm32-unknown-unknown`):
//! all IDs are derived deterministically via UUIDv5 from the caller's
//! [`DiagramId`] and the imported object's folded provenance, so repeating the
//! same import always produces the exact same canonical diagram and hash.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;

use sqlly_diagram_model::{
    Cardinality, Column, ColumnId, Constraint, ConstraintId, ConstraintKind, CustomType,
    Diagnostic, Diagram, DiagramId, Dialect, Entity, EntityId, EntityKind, IdentifierPolicy, Index,
    IndexId, IndexKey, NameComparison, Provenance, Relationship, RelationshipId, RelationshipKind,
    Schema, SchemaId, Severity, SourceCapabilities, SourceDescriptor, SourceId, SourceIdentity,
    TypeId, validate,
};
use uuid::Uuid;

use crate::capabilities::{DiagramFeature, capabilities};
use crate::dto::{
    ImportedColumn, ImportedConstraint, ImportedConstraintKind, ImportedIndex, ImportedTable,
};
use crate::refresh::{AddedKind, RefreshPlan, RemovalTarget, UpdateTarget};
use crate::result::ImportResult;
use crate::scope::{fold_qualified_name, qualified_name};

/// The output of [`materialize_diagram`]: the canonical diagram, the
/// [`SourceId`] assigned to the import's catalog, and the validation findings
/// produced by [`sqlly_diagram_model::validate`].
#[derive(Clone, Debug, PartialEq)]
pub struct MaterializedDiagram {
    /// The canonical diagram document, with deterministic UUIDv5 IDs.
    pub diagram: Diagram,
    /// The `SourceId` registered in `diagram.sources` for `ImportResult::source`.
    pub source_id: SourceId,
    /// Validation diagnostics from `sqlly_diagram_model::validate(&diagram)`.
    pub validation: Vec<Diagnostic>,
}

impl MaterializedDiagram {
    /// True when validation reported at least one error-severity diagnostic.
    #[must_use]
    pub fn has_errors(&self) -> bool {
        self.validation
            .iter()
            .any(|diagnostic| diagnostic.severity == Severity::Error)
    }

    /// True when validation reported zero error-severity diagnostics.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        !self.has_errors()
    }
}

/// Deterministically turns an [`ImportResult`] into a validated canonical
/// [`Diagram`].
///
/// Every ID (`SourceId`, `SchemaId`, `EntityId`, `ColumnId`, `ConstraintId`,
/// `IndexId`, `RelationshipId`, `TypeId`) is derived via UUIDv5 under
/// `diagram_id` from the object's folded qualified name/key, so:
/// - No OS RNG or system clock is touched (WASM-clean).
/// - Identical inputs produce identical diagrams and canonical hashes.
/// - Diagrams produced here pair directly with [`crate::plan_refresh`] using
///   the returned [`MaterializedDiagram::source_id`].
#[must_use]
pub fn materialize_diagram(
    result: &ImportResult,
    diagram_id: DiagramId,
    name: impl Into<String>,
) -> MaterializedDiagram {
    let (diagram, source_id) = materialize_diagram_unvalidated(result, diagram_id, name);
    let validation = validate(&diagram);
    MaterializedDiagram {
        diagram,
        source_id,
        validation,
    }
}

fn materialize_diagram_unvalidated(
    result: &ImportResult,
    diagram_id: DiagramId,
    name: impl Into<String>,
) -> (Diagram, SourceId) {
    let dialect = result.source.dialect;
    let policy = dialect.identifier_policy();
    let mut ids = IdAllocator::new(diagram_id);

    let mut diagram = Diagram::new(diagram_id, name, dialect);

    let source_id = ids.source(dialect, &result.source.catalog);
    let mut source_uuid_buf = [0u8; 36];
    let source_str = source_id
        .as_uuid()
        .hyphenated()
        .encode_lower(&mut source_uuid_buf);
    diagram.sources.insert(
        source_id,
        SourceDescriptor {
            engine: dialect_engine_slug(dialect).to_owned(),
            catalog: result.source.catalog.clone(),
            connection_ref: result.source.connection_ref.clone(),
            snapshot_fingerprint: result.snapshot_fingerprint,
            capabilities: source_capabilities_for(dialect),
        },
    );

    // Schema interning: flat engines (`schema: None`) share a single catalog
    // schema named after the catalog (or "main" if empty).
    let default_schema_name = if result.source.catalog.trim().is_empty() {
        "main".to_owned()
    } else {
        result.source.catalog.clone()
    };
    let mut schemas_by_folded: HashMap<String, SchemaId> = HashMap::new();
    let mut intern_schema =
        |diagram: &mut Diagram, ids: &mut IdAllocator, raw_schema: Option<&str>| -> SchemaId {
            let display_name = raw_schema
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(default_schema_name.as_str());
            let folded = policy.fold_cow(display_name);
            if let Some(&existing) = schemas_by_folded.get(folded.as_ref()) {
                return existing;
            }
            let schema_id = ids.schema(source_str, &folded);
            diagram.schemas.insert(
                schema_id,
                Schema {
                    id: schema_id,
                    source: Some(source_id),
                    name: display_name.to_owned(),
                    comment: None,
                    comparison: NameComparison::from_dialect(dialect),
                },
            );
            schemas_by_folded.insert(folded.into_owned(), schema_id);
            schema_id
        };

    // Entity lookup maps populated in Pass 1 so Pass 2 can resolve FKs and
    // view dependencies regardless of table/view/placeholder order.
    let total_entities = result.tables.len() + result.views.len() + result.placeholders.len();
    let mut entities_by_qualified: HashMap<String, EntityId> =
        HashMap::with_capacity(total_entities);
    let mut columns_by_entity: HashMap<EntityId, HashMap<String, ColumnId>> =
        HashMap::with_capacity(result.tables.len() + result.views.len());
    let mut table_entity_ids: Vec<EntityId> = Vec::with_capacity(result.tables.len());
    let mut view_entity_ids: Vec<EntityId> = Vec::with_capacity(result.views.len());

    // Pass 1a: Base tables (columns + indexes; constraints come in Pass 2 so
    // FK targets can resolve across tables and placeholders).
    for table in &result.tables {
        let schema_id = intern_schema(&mut diagram, &mut ids, table.schema.as_deref());
        let folded_qname = fold_qualified_name(dialect, table.schema.as_deref(), &table.name);
        let entity_id = ids.entity(source_str, &folded_qname);
        let mut entity_uuid_buf = [0u8; 36];
        let entity_str = entity_id
            .as_uuid()
            .hyphenated()
            .encode_lower(&mut entity_uuid_buf);

        let (columns, column_data, col_lookup) =
            materialize_columns(&mut ids, entity_str, &table.columns, policy);
        let indexes =
            materialize_indexes(&mut ids, entity_str, &table.indexes, &col_lookup, policy);

        let entity = Entity {
            id: entity_id,
            schema: schema_id,
            kind: EntityKind::Table,
            name: table.name.clone(),
            columns,
            column_data,
            constraints: BTreeMap::new(),
            indexes,
            comment: table.comment.clone(),
            definition: None,
            source_identity: Some(SourceIdentity {
                source: source_id,
                qualified_name: table.provenance.qualified_name.clone(),
                object_ref: table.provenance.provider_id.clone(),
                fingerprint: table.provenance.fingerprint,
            }),
        };
        diagram.entities.insert(entity_id, entity);
        entities_by_qualified.insert(folded_qname, entity_id);
        columns_by_entity.insert(entity_id, col_lookup);
        table_entity_ids.push(entity_id);
    }

    // Pass 1b: Views and materialized views.
    for view in &result.views {
        let schema_id = intern_schema(&mut diagram, &mut ids, view.schema.as_deref());
        let folded_qname = fold_qualified_name(dialect, view.schema.as_deref(), &view.name);
        let entity_id = ids.entity(source_str, &folded_qname);
        let mut entity_uuid_buf = [0u8; 36];
        let entity_str = entity_id
            .as_uuid()
            .hyphenated()
            .encode_lower(&mut entity_uuid_buf);

        let (columns, column_data, col_lookup) =
            materialize_columns(&mut ids, entity_str, &view.columns, policy);

        let entity = Entity {
            id: entity_id,
            schema: schema_id,
            kind: if view.materialized {
                EntityKind::MaterializedView
            } else {
                EntityKind::View
            },
            name: view.name.clone(),
            columns,
            column_data,
            constraints: BTreeMap::new(),
            indexes: BTreeMap::new(),
            comment: view.comment.clone(),
            definition: view.definition.clone(),
            source_identity: Some(SourceIdentity {
                source: source_id,
                qualified_name: view.provenance.qualified_name.clone(),
                object_ref: view.provenance.provider_id.clone(),
                fingerprint: view.provenance.fingerprint,
            }),
        };
        diagram.entities.insert(entity_id, entity);
        entities_by_qualified.insert(folded_qname, entity_id);
        columns_by_entity.insert(entity_id, col_lookup);
        view_entity_ids.push(entity_id);
    }

    // Pass 1c: External boundary placeholders (skipped if already imported as
    // a real table or view).
    for placeholder in &result.placeholders {
        let folded_qname =
            fold_qualified_name(dialect, placeholder.schema.as_deref(), &placeholder.name);
        if entities_by_qualified.contains_key(&folded_qname) {
            continue;
        }
        let schema_id = intern_schema(&mut diagram, &mut ids, placeholder.schema.as_deref());
        let entity_id = ids.entity(source_str, &folded_qname);

        let entity = Entity {
            id: entity_id,
            schema: schema_id,
            kind: EntityKind::ExternalPlaceholder,
            name: placeholder.name.clone(),
            columns: Vec::new(),
            column_data: BTreeMap::new(),
            constraints: BTreeMap::new(),
            indexes: BTreeMap::new(),
            comment: None,
            definition: None,
            source_identity: Some(SourceIdentity {
                source: source_id,
                qualified_name: placeholder.provenance.qualified_name.clone(),
                object_ref: placeholder.provenance.provider_id.clone(),
                fingerprint: placeholder.provenance.fingerprint,
            }),
        };
        diagram.entities.insert(entity_id, entity);
        entities_by_qualified.insert(folded_qname, entity_id);
    }

    // Pass 2a: Table constraints and foreign-key relationships.
    for (table, entity_id) in result.tables.iter().zip(table_entity_ids) {
        if table.constraints.is_empty() {
            continue;
        }
        let Some(source_cols) = columns_by_entity.get(&entity_id) else {
            continue;
        };
        let mut entity_uuid_buf = [0u8; 36];
        let entity_str = entity_id
            .as_uuid()
            .hyphenated()
            .encode_lower(&mut entity_uuid_buf);

        // Lazily collect unique/PK column sets only if this table actually
        // emits a foreign key (so tables without FKs pay zero cost).
        let mut unique_column_sets: Option<Vec<Vec<Cow<'_, str>>>> = None;

        let mut built_constraints: BTreeMap<ConstraintId, Constraint> = BTreeMap::new();
        for imported in &table.constraints {
            match imported.kind {
                ImportedConstraintKind::PrimaryKey
                | ImportedConstraintKind::Unique
                | ImportedConstraintKind::Check => {
                    let col_ids: Vec<ColumnId> = imported
                        .columns
                        .iter()
                        .filter_map(|col| source_cols.get(policy.fold_cow(col).as_ref()).copied())
                        .collect();
                    if imported.kind == ImportedConstraintKind::Check
                        && imported
                            .expression
                            .as_deref()
                            .is_none_or(|expr| expr.trim().is_empty())
                    {
                        continue;
                    }
                    let kind = match imported.kind {
                        ImportedConstraintKind::PrimaryKey => ConstraintKind::PrimaryKey,
                        ImportedConstraintKind::Unique => ConstraintKind::Unique,
                        ImportedConstraintKind::Check => ConstraintKind::Check,
                        ImportedConstraintKind::ForeignKey => unreachable!(),
                    };
                    let constraint_id = ids.constraint(entity_str, imported, policy);
                    built_constraints.insert(
                        constraint_id,
                        Constraint {
                            id: constraint_id,
                            kind,
                            columns: col_ids,
                            name: imported.name.clone(),
                            expression: imported.expression.clone(),
                            enforcement: imported.enforcement,
                        },
                    );
                }
                ImportedConstraintKind::ForeignKey => {
                    let Some(reference) = &imported.references else {
                        continue;
                    };
                    let Some(&target_entity_id) = resolve_entity_ref(
                        &reference.table,
                        table.schema.as_deref(),
                        dialect,
                        &entities_by_qualified,
                    ) else {
                        // Target was omitted (e.g. BoundaryPolicy::Omit) or not
                        // present in the import result: do not create a dangling FK.
                        continue;
                    };

                    let source_col_ids: Option<Vec<ColumnId>> = imported
                        .columns
                        .iter()
                        .map(|col| source_cols.get(policy.fold_cow(col).as_ref()).copied())
                        .collect();
                    let Some(source_col_ids) = source_col_ids else {
                        continue;
                    };

                    let target_is_placeholder = diagram
                        .entities
                        .get(&target_entity_id)
                        .is_some_and(|e| e.kind == EntityKind::ExternalPlaceholder);
                    let target_col_ids: Option<Vec<ColumnId>> = if target_is_placeholder {
                        let mut target_uuid_buf = [0u8; 36];
                        let target_str = target_entity_id
                            .as_uuid()
                            .hyphenated()
                            .encode_lower(&mut target_uuid_buf);
                        Some(
                            reference
                                .columns
                                .iter()
                                .map(|col| ids.column(target_str, &policy.fold_cow(col)))
                                .collect(),
                        )
                    } else {
                        columns_by_entity.get(&target_entity_id).and_then(|cols| {
                            reference
                                .columns
                                .iter()
                                .map(|col| cols.get(policy.fold_cow(col).as_ref()).copied())
                                .collect()
                        })
                    };
                    let Some(target_col_ids) = target_col_ids else {
                        continue;
                    };

                    if source_col_ids.is_empty()
                        || source_col_ids.len() != target_col_ids.len()
                        || has_duplicates(&source_col_ids)
                        || has_duplicates(&target_col_ids)
                    {
                        continue;
                    }

                    let constraint_id = ids.constraint(entity_str, imported, policy);
                    let column_pairs: Vec<(ColumnId, ColumnId)> = source_col_ids
                        .iter()
                        .copied()
                        .zip(target_col_ids.iter().copied())
                        .collect();

                    built_constraints.insert(
                        constraint_id,
                        Constraint {
                            id: constraint_id,
                            kind: ConstraintKind::ForeignKey {
                                ref_entity: target_entity_id,
                                ref_columns: target_col_ids,
                                on_delete: imported.on_delete,
                                on_update: imported.on_update,
                            },
                            columns: source_col_ids,
                            name: imported.name.clone(),
                            expression: imported.expression.clone(),
                            enforcement: imported.enforcement,
                        },
                    );

                    let unique_sets = unique_column_sets
                        .get_or_insert_with(|| collect_unique_column_sets(table, policy));
                    let cardinality =
                        if fk_matches_unique_set(&imported.columns, unique_sets, policy) {
                            Cardinality::OneToOne
                        } else {
                            Cardinality::ManyToOne
                        };

                    let rel_id = ids.fk_relationship(entity_str, constraint_id);
                    diagram.relationships.insert(
                        rel_id,
                        Relationship {
                            id: rel_id,
                            source_entity: entity_id,
                            target_entity: target_entity_id,
                            column_pairs,
                            kind: RelationshipKind::ForeignKey,
                            cardinality,
                            on_delete: imported.on_delete,
                            on_update: imported.on_update,
                            provenance: Provenance::Imported {
                                source: source_id,
                                constraint: Some(constraint_id),
                            },
                            constraint_name: imported.name.clone(),
                        },
                    );
                }
            }
        }

        if let Some(entity) = diagram.entities.get_mut(&entity_id) {
            entity.constraints = built_constraints;
        }
    }

    // Pass 2b: View dependency relationships.
    for (view, view_entity_id) in result.views.iter().zip(view_entity_ids) {
        if view.dependencies.is_empty() {
            continue;
        }
        let mut seen_targets: HashSet<EntityId> = HashSet::with_capacity(view.dependencies.len());
        for dep in &view.dependencies {
            let Some(&target_entity_id) =
                resolve_entity_ref(dep, view.schema.as_deref(), dialect, &entities_by_qualified)
            else {
                continue;
            };
            if target_entity_id == view_entity_id || !seen_targets.insert(target_entity_id) {
                continue;
            }
            let rel_id = ids.dependency_relationship(view_entity_id, target_entity_id);
            diagram.relationships.insert(
                rel_id,
                Relationship {
                    id: rel_id,
                    source_entity: view_entity_id,
                    target_entity: target_entity_id,
                    column_pairs: Vec::new(),
                    kind: RelationshipKind::Dependency,
                    cardinality: Cardinality::ManyToOne,
                    on_delete: None,
                    on_update: None,
                    provenance: Provenance::Imported {
                        source: source_id,
                        constraint: None,
                    },
                    constraint_name: None,
                },
            );
        }
    }

    // Pass 3: User-defined custom types (two-pass so type dependencies resolve).
    let mut types_by_qualified: HashMap<String, TypeId> =
        HashMap::with_capacity(result.custom_types.len());
    let mut types_by_bare: HashMap<String, TypeId> =
        HashMap::with_capacity(result.custom_types.len());
    let mut type_ids: Vec<(TypeId, Option<SchemaId>)> =
        Vec::with_capacity(result.custom_types.len());

    for custom_type in &result.custom_types {
        let schema_id = custom_type
            .schema
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| intern_schema(&mut diagram, &mut ids, Some(s)));
        let folded_qname =
            fold_qualified_name(dialect, custom_type.schema.as_deref(), &custom_type.name);
        let type_id = ids.custom_type(source_str, &folded_qname);
        types_by_qualified.insert(folded_qname, type_id);
        types_by_bare
            .entry(policy.fold(&custom_type.name))
            .or_insert(type_id);
        type_ids.push((type_id, schema_id));
    }

    for (custom_type, (type_id, schema_id)) in result.custom_types.iter().zip(type_ids) {
        let mut deps: Vec<TypeId> = Vec::new();
        if !custom_type.dependencies.is_empty() {
            let mut seen_deps: HashSet<TypeId> =
                HashSet::with_capacity(custom_type.dependencies.len());
            for dep_name in &custom_type.dependencies {
                let folded_dep = policy.fold_cow(dep_name);
                let resolved = types_by_qualified
                    .get(folded_dep.as_ref())
                    .or_else(|| {
                        custom_type.schema.as_deref().and_then(|s| {
                            let qualified_dep = qualified_name(Some(s), dep_name);
                            types_by_qualified.get(policy.fold_cow(&qualified_dep).as_ref())
                        })
                    })
                    .or_else(|| types_by_bare.get(folded_dep.as_ref()))
                    .copied();
                if let Some(dep_id) = resolved
                    && dep_id != type_id
                    && seen_deps.insert(dep_id)
                {
                    deps.push(dep_id);
                }
            }
        }
        diagram.custom_types.insert(
            type_id,
            CustomType {
                id: type_id,
                schema: schema_id,
                name: custom_type.name.clone(),
                kind: custom_type.kind,
                definition: custom_type.definition.clone(),
                dependencies: deps,
            },
        );
    }

    (diagram, source_id)
}

/// Which planned refresh changes the user chose to accept (Spec §8 / F26:
/// selective refresh preserving manual layout, areas, notes, IDs and
/// design-only objects).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RefreshSelection {
    /// When true, apply every addition in [`RefreshPlan::additions`].
    pub accept_all_additions: bool,
    /// Specific folded or raw qualified names to add when `accept_all_additions`
    /// is false.
    pub accepted_additions: BTreeSet<String>,
    /// When true, apply every non-kept-local removal in [`RefreshPlan::removals`].
    pub accept_all_removals: bool,
    /// Specific folded or raw qualified names whose removals are accepted when
    /// `accept_all_removals` is false.
    pub accepted_removals: BTreeSet<String>,
    /// When true, apply every update in [`RefreshPlan::updates`].
    pub accept_all_updates: bool,
    /// Specific entity IDs whose updates are accepted when `accept_all_updates`
    /// is false.
    pub accepted_entity_updates: BTreeSet<EntityId>,
}

impl RefreshSelection {
    /// Accepts every non-conflicting addition, update, and non-kept-local removal.
    #[must_use]
    pub fn accept_all() -> Self {
        Self {
            accept_all_additions: true,
            accepted_additions: BTreeSet::new(),
            accept_all_removals: true,
            accepted_removals: BTreeSet::new(),
            accept_all_updates: true,
            accepted_entity_updates: BTreeSet::new(),
        }
    }

    /// Accepts additions and updates while skipping destructive removals.
    #[must_use]
    pub fn accept_non_destructive() -> Self {
        Self {
            accept_all_additions: true,
            accepted_additions: BTreeSet::new(),
            accept_all_removals: false,
            accepted_removals: BTreeSet::new(),
            accept_all_updates: true,
            accepted_entity_updates: BTreeSet::new(),
        }
    }
}

/// The result of [`apply_refresh_plan`]: updated diagram preserving manual
/// presentation + counts of what changed.
#[derive(Clone, Debug, PartialEq)]
pub struct RefreshApplication {
    /// The merged diagram with layout, areas, notes and user-created objects preserved.
    pub diagram: Diagram,
    /// Entity IDs newly added to the diagram (useful for incremental layout placement).
    pub added_entities: Vec<EntityId>,
    /// Count of updated entities / custom types.
    pub updated_count: usize,
    /// Count of removed entities / columns / custom types.
    pub removed_count: usize,
    /// Validation diagnostics from `sqlly_diagram_model::validate(&diagram)`.
    pub validation: Vec<Diagnostic>,
}

/// Applies the user-selected portion of `plan` (produced by [`crate::plan_refresh`])
/// from `fresh` onto `current`, preserving manual layout positions, sizes,
/// colors, display modes, areas, notes, stable IDs and design-only objects.
///
/// Repeated identical refreshes (`plan.is_noop()`) leave `current` byte-identical.
#[must_use]
pub fn apply_refresh_plan(
    current: &Diagram,
    fresh: &ImportResult,
    plan: &RefreshPlan,
    selection: &RefreshSelection,
) -> RefreshApplication {
    if plan.is_noop() {
        let diagram = current.clone();
        let validation = validate(&diagram);
        return RefreshApplication {
            diagram,
            added_entities: Vec::new(),
            updated_count: 0,
            removed_count: 0,
            validation,
        };
    }

    let dialect = fresh.source.dialect;
    let policy = dialect.identifier_policy();
    let fold = |s: &str| policy.fold(s);
    let (fresh_doc, source_id) =
        materialize_diagram_unvalidated(fresh, current.id, current.name.clone());

    let mut merged = current.clone();
    if let Some(fresh_src) = fresh_doc.sources.get(&source_id) {
        merged.sources.insert(source_id, fresh_src.clone());
    }

    // Build lookup from folded qualified name -> EntityId / TypeId in fresh_doc.
    let mut fresh_entities_by_qname: HashMap<String, EntityId> =
        HashMap::with_capacity(fresh_doc.entities.len());
    for (eid, entity) in &fresh_doc.entities {
        let qn = entity
            .source_identity
            .as_ref()
            .map(|si| fold(&si.qualified_name))
            .unwrap_or_else(|| {
                let sname = fresh_doc
                    .schemas
                    .get(&entity.schema)
                    .map(|s| s.name.as_str());
                fold_qualified_name(dialect, sname, &entity.name)
            });
        fresh_entities_by_qname.insert(qn, *eid);
    }
    let mut fresh_types_by_qname: HashMap<String, TypeId> =
        HashMap::with_capacity(fresh_doc.custom_types.len());
    for (tid, ct) in &fresh_doc.custom_types {
        let sname = ct
            .schema
            .and_then(|sid| fresh_doc.schemas.get(&sid))
            .map(|s| s.name.as_str());
        fresh_types_by_qname.insert(fold_qualified_name(dialect, sname, &ct.name), *tid);
    }

    // Index existing schemas in `merged` by folded name for O(1) lookup.
    let mut merged_schemas_by_folded: HashMap<String, SchemaId> =
        HashMap::with_capacity(merged.schemas.len());
    for (&sid, schema) in &merged.schemas {
        merged_schemas_by_folded
            .entry(fold(&schema.name))
            .or_insert(sid);
    }

    // Helper: ensure a schema from fresh_doc exists in merged (by folded name or id).
    let mut ensure_schema = |merged: &mut Diagram, fresh_schema_id: SchemaId| -> SchemaId {
        if merged.schemas.contains_key(&fresh_schema_id) {
            return fresh_schema_id;
        }
        if let Some(fresh_schema) = fresh_doc.schemas.get(&fresh_schema_id) {
            let folded = fold(&fresh_schema.name);
            if let Some(&existing_id) = merged_schemas_by_folded.get(&folded) {
                return existing_id;
            }
            merged.schemas.insert(fresh_schema_id, fresh_schema.clone());
            merged_schemas_by_folded.insert(folded, fresh_schema_id);
            return fresh_schema_id;
        }
        fresh_schema_id
    };

    let mut added_entities = Vec::new();
    let mut updated_count = 0usize;
    let mut removed_count = 0usize;

    let accepted_add_folded: HashSet<String> = selection
        .accepted_additions
        .iter()
        .map(|s| fold(s))
        .collect();
    let accepted_rem_folded: HashSet<String> = selection
        .accepted_removals
        .iter()
        .map(|s| fold(s))
        .collect();

    // 1. Apply accepted additions.
    for addition in &plan.additions {
        let qn_folded = fold(&addition.qualified_name);
        let chosen = selection.accept_all_additions || accepted_add_folded.contains(&qn_folded);
        if !chosen {
            continue;
        }
        match addition.kind {
            AddedKind::CustomType => {
                if let Some(&fresh_tid) = fresh_types_by_qname.get(&qn_folded)
                    && let Some(mut ct) = fresh_doc.custom_types.get(&fresh_tid).cloned()
                {
                    if let Some(sid) = ct.schema {
                        ct.schema = Some(ensure_schema(&mut merged, sid));
                    }
                    merged.custom_types.insert(ct.id, ct);
                    updated_count += 1;
                }
            }
            AddedKind::Table
            | AddedKind::View
            | AddedKind::MaterializedView
            | AddedKind::Placeholder => {
                if let Some(&fresh_eid) = fresh_entities_by_qname.get(&qn_folded)
                    && let Some(mut entity) = fresh_doc.entities.get(&fresh_eid).cloned()
                {
                    entity.schema = ensure_schema(&mut merged, entity.schema);
                    // Fill existing placeholder in place to preserve its ID and layout!
                    if let Some(placeholder_id) = addition.fills_placeholder {
                        entity.id = placeholder_id;
                        merged.entities.insert(placeholder_id, entity);
                        updated_count += 1;
                    } else if !merged.entities.contains_key(&entity.id) {
                        let new_id = entity.id;
                        merged.entities.insert(new_id, entity);
                        added_entities.push(new_id);
                    }
                }
            }
        }
    }

    // 2. Apply accepted updates on surviving entities & custom types.
    let mut touched_entities: BTreeSet<EntityId> = BTreeSet::new();
    let mut touched_types: BTreeSet<String> = BTreeSet::new();
    for update in &plan.updates {
        match &update.target {
            UpdateTarget::Entity(eid) => {
                if selection.accept_all_updates || selection.accepted_entity_updates.contains(eid) {
                    touched_entities.insert(*eid);
                }
            }
            UpdateTarget::CustomType(qname) => {
                if selection.accept_all_updates {
                    touched_types.insert(fold(qname));
                }
            }
        }
    }

    for entity_id in touched_entities {
        let qn_folded = {
            let Some(existing) = merged.entities.get(&entity_id) else {
                continue;
            };
            existing
                .source_identity
                .as_ref()
                .map(|si| fold(&si.qualified_name))
                .unwrap_or_else(|| {
                    let sname = merged
                        .schemas
                        .get(&existing.schema)
                        .map(|s| s.name.as_str());
                    fold_qualified_name(dialect, sname, &existing.name)
                })
        };
        let Some(&fresh_eid) = fresh_entities_by_qname.get(&qn_folded) else {
            continue;
        };
        let Some(fresh_entity) = fresh_doc.entities.get(&fresh_eid) else {
            continue;
        };
        let Some(entity) = merged.entities.get_mut(&entity_id) else {
            continue;
        };

        entity.comment = fresh_entity.comment.clone();
        entity.definition = fresh_entity.definition.clone();
        entity.source_identity = fresh_entity.source_identity.clone();

        let old_columns = std::mem::take(&mut entity.columns);
        let mut old_column_data = std::mem::take(&mut entity.column_data);

        // Map existing columns by folded name so stable ColumnIds survive!
        let existing_cols_by_name: HashMap<String, ColumnId> = old_column_data
            .iter()
            .map(|(cid, col)| (fold(&col.name), *cid))
            .collect();

        let mut new_col_order =
            Vec::with_capacity(fresh_entity.columns.len().max(old_columns.len()));
        let mut new_col_data = BTreeMap::new();
        let mut fresh_col_to_merged: HashMap<ColumnId, ColumnId> =
            HashMap::with_capacity(fresh_entity.columns.len());

        for &fresh_cid in &fresh_entity.columns {
            if let Some(fresh_col) = fresh_entity.column_data.get(&fresh_cid) {
                let folded_col = fold(&fresh_col.name);
                let target_cid = existing_cols_by_name
                    .get(&folded_col)
                    .copied()
                    .unwrap_or(fresh_cid);
                let mut col = fresh_col.clone();
                col.id = target_cid;
                new_col_order.push(target_cid);
                new_col_data.insert(target_cid, col);
                fresh_col_to_merged.insert(fresh_cid, target_cid);
            }
        }
        // Preserve any local user-added columns not removed by an accepted removal.
        for old_cid in old_columns {
            if !new_col_data.contains_key(&old_cid)
                && let Some(old_col) = old_column_data.remove(&old_cid)
            {
                new_col_order.push(old_cid);
                new_col_data.insert(old_cid, old_col);
            }
        }
        entity.columns = new_col_order;
        entity.column_data = new_col_data;

        // Refresh indexes & non-FK constraints using mapped column IDs.
        entity.indexes = fresh_entity
            .indexes
            .iter()
            .map(|(idx_id, idx)| {
                let mut mapped = idx.clone();
                for key in &mut mapped.keys {
                    if let Some(cid) = key.column {
                        key.column = fresh_col_to_merged.get(&cid).copied().or(Some(cid));
                    }
                }
                mapped.includes = mapped
                    .includes
                    .into_iter()
                    .filter_map(|cid| fresh_col_to_merged.get(&cid).copied())
                    .collect();
                (*idx_id, mapped)
            })
            .collect();

        updated_count += 1;
    }

    if !touched_types.is_empty() {
        let mut merged_types_by_folded: HashMap<String, TypeId> =
            HashMap::with_capacity(merged.custom_types.len());
        for (&tid, ct) in &merged.custom_types {
            let sname = ct
                .schema
                .and_then(|sid| merged.schemas.get(&sid))
                .map(|s| s.name.as_str());
            merged_types_by_folded
                .entry(fold_qualified_name(dialect, sname, &ct.name))
                .or_insert(tid);
        }

        for qname_folded in touched_types {
            if let Some(&fresh_tid) = fresh_types_by_qname.get(&qname_folded)
                && let Some(fresh_ct) = fresh_doc.custom_types.get(&fresh_tid)
                && let Some(&existing_tid) = merged_types_by_folded.get(&qname_folded)
            {
                let mut updated = fresh_ct.clone();
                updated.id = existing_tid;
                if let Some(sid) = updated.schema {
                    updated.schema = Some(ensure_schema(&mut merged, sid));
                }
                merged.custom_types.insert(existing_tid, updated);
                updated_count += 1;
            }
        }
    }

    // 3. Apply accepted non-kept-local removals.
    let mut removed_entities: HashSet<EntityId> = HashSet::new();
    let mut removed_columns: HashSet<(EntityId, ColumnId)> = HashSet::new();
    for removal in &plan.removals {
        if removal.kept_local {
            continue;
        }
        let qn_folded = fold(&removal.qualified_name);
        let chosen = selection.accept_all_removals || accepted_rem_folded.contains(&qn_folded);
        if !chosen {
            continue;
        }
        match &removal.target {
            RemovalTarget::Entity { entity } => {
                if merged.entities.remove(entity).is_some() {
                    removed_entities.insert(*entity);
                    removed_count += 1;
                }
            }
            RemovalTarget::Column { entity, column, .. } => {
                if let Some(ent) = merged.entities.get_mut(entity) {
                    ent.columns.retain(|c| c != column);
                    if ent.column_data.remove(column).is_some() {
                        removed_count += 1;
                    }
                    ent.constraints.retain(|_, c| !c.columns.contains(column));
                    ent.indexes
                        .retain(|_, idx| !idx.keys.iter().any(|k| k.column == Some(*column)));
                }
                removed_columns.insert((*entity, *column));
            }
            RemovalTarget::CustomType { type_id } => {
                if merged.custom_types.remove(type_id).is_some() {
                    removed_count += 1;
                }
            }
        }
    }

    // Clean up dangling relationships in a single pass over `merged.relationships`.
    if !removed_entities.is_empty() || !removed_columns.is_empty() {
        merged.relationships.retain(|_, rel| {
            if removed_entities.contains(&rel.source_entity)
                || removed_entities.contains(&rel.target_entity)
            {
                return false;
            }
            if !removed_columns.is_empty()
                && rel.column_pairs.iter().any(|(s, t)| {
                    removed_columns.contains(&(rel.source_entity, *s))
                        || removed_columns.contains(&(rel.target_entity, *t))
                })
            {
                return false;
            }
            true
        });
    }

    // Clean up dangling references to removed entities while keeping areas/notes intact.
    if !removed_entities.is_empty() {
        for area in merged.areas.values_mut() {
            area.members.retain(|eid| !removed_entities.contains(eid));
        }
        for note in merged.notes.values_mut() {
            if matches!(
                note.anchor,
                Some(
                    sqlly_diagram_model::NoteAnchor::Entity(eid)
                        | sqlly_diagram_model::NoteAnchor::Column(eid, _)
                ) if removed_entities.contains(&eid)
            ) {
                note.anchor = None;
            }
        }
        for entity in merged.entities.values_mut() {
            entity.constraints.retain(|_, c| match &c.kind {
                ConstraintKind::ForeignKey { ref_entity, .. } => {
                    !removed_entities.contains(ref_entity)
                }
                _ => true,
            });
        }
        for eid in &removed_entities {
            merged.layout.positions.remove(eid);
            merged.layout.sizes.remove(eid);
            merged.layout.display_modes.remove(eid);
            merged.layout.entity_colors.remove(eid);
        }
        merged
            .layout
            .z_order
            .retain(|eid| !removed_entities.contains(eid));
    }

    // 4. Add any new imported relationships from fresh_doc whose endpoints exist in merged.
    for (rel_id, rel) in &fresh_doc.relationships {
        if merged.relationships.contains_key(rel_id) {
            continue;
        }
        let Some(src) = merged.entities.get(&rel.source_entity) else {
            continue;
        };
        let Some(dst) = merged.entities.get(&rel.target_entity) else {
            continue;
        };
        let cols_valid = rel
            .column_pairs
            .iter()
            .all(|(s, t)| src.column_data.contains_key(s) && dst.column_data.contains_key(t));
        if cols_valid {
            merged.relationships.insert(*rel_id, rel.clone());
        }
    }

    let validation = validate(&merged);
    RefreshApplication {
        diagram: merged,
        added_entities,
        updated_count,
        removed_count,
        validation,
    }
}

fn materialize_columns(
    ids: &mut IdAllocator,
    entity_str: &str,
    imported_columns: &[ImportedColumn],
    policy: IdentifierPolicy,
) -> (
    Vec<ColumnId>,
    BTreeMap<ColumnId, Column>,
    HashMap<String, ColumnId>,
) {
    let mut ordered = Vec::with_capacity(imported_columns.len());
    let mut data = BTreeMap::new();
    let mut lookup = HashMap::with_capacity(imported_columns.len());
    for imported in imported_columns {
        let folded = policy.fold(&imported.name);
        let col_id = ids.column(entity_str, &folded);
        ordered.push(col_id);
        lookup.insert(folded, col_id);
        data.insert(
            col_id,
            Column {
                id: col_id,
                name: imported.name.clone(),
                ordinal: imported.ordinal,
                normalized_type: imported.normalized_type.clone(),
                raw_type: imported.raw_type.clone(),
                length: imported.length,
                precision: imported.precision,
                scale: imported.scale,
                nullable: imported.nullable,
                default: imported.default.clone(),
                generation: imported.generation,
                collation: imported.collation.clone(),
                comment: imported.comment.clone(),
            },
        );
    }
    (ordered, data, lookup)
}

fn materialize_indexes(
    ids: &mut IdAllocator,
    entity_str: &str,
    imported_indexes: &[ImportedIndex],
    col_lookup: &HashMap<String, ColumnId>,
    policy: IdentifierPolicy,
) -> BTreeMap<IndexId, Index> {
    let mut indexes = BTreeMap::new();
    for imported in imported_indexes {
        let index_id = ids.index(entity_str, &policy.fold_cow(&imported.name));
        let keys: Vec<IndexKey> = imported
            .keys
            .iter()
            .filter_map(|key| match (&key.column, &key.expression) {
                (Some(col_name), None) => {
                    let col_id = col_lookup
                        .get(policy.fold_cow(col_name).as_ref())
                        .copied()?;
                    Some(IndexKey {
                        column: Some(col_id),
                        direction: key.direction,
                        expression: None,
                    })
                }
                (None, Some(expr)) => Some(IndexKey {
                    column: None,
                    direction: key.direction,
                    expression: Some(expr.clone()),
                }),
                // Ambiguous or empty keys are skipped rather than producing
                // invalid index records.
                _ => None,
            })
            .collect();
        let includes: Vec<ColumnId> = imported
            .includes
            .iter()
            .filter_map(|col| col_lookup.get(policy.fold_cow(col).as_ref()).copied())
            .collect();
        indexes.insert(
            index_id,
            Index {
                id: index_id,
                name: imported.name.clone(),
                method: imported.method.clone(),
                keys,
                includes,
                predicate: imported.predicate.clone(),
                unique: imported.unique,
                vendor_properties: imported.vendor_properties.clone(),
            },
        );
    }
    indexes
}

fn collect_unique_column_sets<'a>(
    table: &'a ImportedTable,
    policy: IdentifierPolicy,
) -> Vec<Vec<Cow<'a, str>>> {
    let mut sets: Vec<Vec<Cow<'a, str>>> = Vec::new();
    for constraint in &table.constraints {
        if matches!(
            constraint.kind,
            ImportedConstraintKind::PrimaryKey | ImportedConstraintKind::Unique
        ) && !constraint.columns.is_empty()
        {
            let mut cols: Vec<Cow<'a, str>> = constraint
                .columns
                .iter()
                .map(|c| policy.fold_cow(c))
                .collect();
            cols.sort_unstable();
            cols.dedup();
            sets.push(cols);
        }
    }
    for index in &table.indexes {
        if index.unique && index.predicate.is_none() && !index.keys.is_empty() {
            let cols: Option<Vec<Cow<'a, str>>> = index
                .keys
                .iter()
                .map(|k| k.column.as_deref().map(|c| policy.fold_cow(c)))
                .collect();
            if let Some(mut cols) = cols {
                cols.sort_unstable();
                cols.dedup();
                sets.push(cols);
            }
        }
    }
    sets
}

fn fk_matches_unique_set(
    fk_columns: &[String],
    unique_sets: &[Vec<Cow<'_, str>>],
    policy: IdentifierPolicy,
) -> bool {
    if fk_columns.len() == 1 {
        let single = policy.fold_cow(&fk_columns[0]);
        return unique_sets
            .iter()
            .any(|set| set.len() == 1 && set[0].as_ref() == single.as_ref());
    }
    let mut fk_sorted: Vec<Cow<'_, str>> = fk_columns.iter().map(|c| policy.fold_cow(c)).collect();
    fk_sorted.sort_unstable();
    fk_sorted.dedup();
    unique_sets.iter().any(|set| {
        set.len() == fk_sorted.len()
            && set
                .iter()
                .zip(fk_sorted.iter())
                .all(|(a, b)| a.as_ref() == b.as_ref())
    })
}

fn resolve_entity_ref<'a>(
    reference: &str,
    fallback_schema: Option<&str>,
    dialect: Dialect,
    entities: &'a HashMap<String, EntityId>,
) -> Option<&'a EntityId> {
    let policy = dialect.identifier_policy();
    let trimmed = reference.trim();
    let folded = policy.fold_cow(trimmed);
    if let Some(id) = entities.get(folded.as_ref()) {
        return Some(id);
    }
    if !trimmed.contains('.')
        && let Some(schema) = fallback_schema
    {
        let qualified = fold_qualified_name(dialect, Some(schema), trimmed);
        return entities.get(&qualified);
    }
    None
}

fn has_duplicates(ids: &[ColumnId]) -> bool {
    match ids.len() {
        0 | 1 => false,
        2 => ids[0] == ids[1],
        3..=8 => {
            for i in 0..ids.len() {
                for j in (i + 1)..ids.len() {
                    if ids[i] == ids[j] {
                        return true;
                    }
                }
            }
            false
        }
        _ => {
            let mut seen = HashSet::with_capacity(ids.len());
            ids.iter().any(|id| !seen.insert(*id))
        }
    }
}

fn dialect_engine_slug(dialect: Dialect) -> &'static str {
    match dialect {
        Dialect::SqlServer => "sql_server",
        Dialect::Postgres => "postgres",
        Dialect::MySql => "my_sql",
        Dialect::MariaDb => "maria_db",
        Dialect::Sqlite => "sqlite",
        Dialect::CockroachDb => "cockroach_db",
        Dialect::ClickHouse => "click_house",
    }
}

fn source_capabilities_for(dialect: Dialect) -> SourceCapabilities {
    let cap = capabilities(dialect);
    SourceCapabilities {
        supports_schemas: !matches!(dialect, Dialect::Sqlite),
        supports_indexes: !matches!(dialect, Dialect::ClickHouse),
        supports_custom_types: cap.drives(DiagramFeature::CustomTypes),
        supports_materialized_views: matches!(
            dialect,
            Dialect::SqlServer | Dialect::Postgres | Dialect::CockroachDb | Dialect::ClickHouse
        ),
        supports_check_constraints: cap.drives(DiagramFeature::CheckConstraints),
        supports_referential_actions: cap.drives(DiagramFeature::ReferentialActions),
    }
}

struct IdAllocator {
    namespace: Uuid,
    buf: String,
}

impl IdAllocator {
    fn new(diagram_id: DiagramId) -> Self {
        Self {
            namespace: diagram_id.as_uuid(),
            buf: String::with_capacity(128),
        }
    }

    fn v5_buf(&self) -> Uuid {
        Uuid::new_v5(&self.namespace, self.buf.as_bytes())
    }

    fn source(&mut self, dialect: Dialect, catalog: &str) -> SourceId {
        self.buf.clear();
        let _ = write!(
            self.buf,
            "source:{}:{catalog}",
            dialect_engine_slug(dialect)
        );
        SourceId::new(self.v5_buf())
    }

    fn schema(&mut self, source_str: &str, folded_name: &str) -> SchemaId {
        self.buf.clear();
        let _ = write!(self.buf, "schema:{source_str}:{folded_name}");
        SchemaId::new(self.v5_buf())
    }

    fn entity(&mut self, source_str: &str, folded_qname: &str) -> EntityId {
        self.buf.clear();
        let _ = write!(self.buf, "entity:{source_str}:{folded_qname}");
        EntityId::new(self.v5_buf())
    }

    fn column(&mut self, entity_str: &str, folded_name: &str) -> ColumnId {
        self.buf.clear();
        let _ = write!(self.buf, "column:{entity_str}:{folded_name}");
        ColumnId::new(self.v5_buf())
    }

    fn constraint(
        &mut self,
        entity_str: &str,
        imported: &ImportedConstraint,
        policy: IdentifierPolicy,
    ) -> ConstraintId {
        let kind_tag = match imported.kind {
            ImportedConstraintKind::PrimaryKey => "pk",
            ImportedConstraintKind::ForeignKey => "fk",
            ImportedConstraintKind::Unique => "uq",
            ImportedConstraintKind::Check => "ck",
        };
        self.buf.clear();
        match imported.name.as_deref() {
            Some(name) if !name.trim().is_empty() => {
                let _ = write!(
                    self.buf,
                    "constraint:{entity_str}:{kind_tag}:named:{}",
                    policy.fold_cow(name)
                );
            }
            _ => {
                let _ = write!(self.buf, "constraint:{entity_str}:{kind_tag}:anon:");
                for (idx, col) in imported.columns.iter().enumerate() {
                    if idx > 0 {
                        self.buf.push(',');
                    }
                    self.buf.push_str(&policy.fold_cow(col));
                }
                self.buf.push(':');
                if let Some(reference) = &imported.references {
                    self.buf.push_str(&policy.fold_cow(&reference.table));
                }
                self.buf.push(':');
                if let Some(expr) = imported.expression.as_deref() {
                    self.buf.push_str(expr);
                }
            }
        }
        ConstraintId::new(self.v5_buf())
    }

    fn index(&mut self, entity_str: &str, folded_name: &str) -> IndexId {
        self.buf.clear();
        let _ = write!(self.buf, "index:{entity_str}:{folded_name}");
        IndexId::new(self.v5_buf())
    }

    fn fk_relationship(&mut self, entity_str: &str, constraint: ConstraintId) -> RelationshipId {
        self.buf.clear();
        let _ = write!(self.buf, "rel:fk:{entity_str}:{constraint}");
        RelationshipId::new(self.v5_buf())
    }

    fn dependency_relationship(&mut self, view: EntityId, target: EntityId) -> RelationshipId {
        self.buf.clear();
        let _ = write!(self.buf, "rel:dep:{view}:{target}");
        RelationshipId::new(self.v5_buf())
    }

    fn custom_type(&mut self, source_str: &str, folded_qname: &str) -> TypeId {
        self.buf.clear();
        let _ = write!(self.buf, "type:{source_str}:{folded_qname}");
        TypeId::new(self.v5_buf())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dto::{
        ImportedCustomType, ImportedPlaceholder, ImportedReference, ImportedView, MetadataCoverage,
        SourceProvenance,
    };
    use crate::refresh::{RefreshInput, RefreshPolicy, plan_refresh};
    use crate::result::ImportDiagnostics;
    use crate::scope::CatalogRef;
    use sqlly_diagram_model::{CustomTypeKind, EnforcementMeta, ReferentialAction, canonical_hash};

    fn col(name: &str, ordinal: u32, normalized: &str, raw: &str) -> ImportedColumn {
        ImportedColumn {
            name: name.to_owned(),
            ordinal,
            normalized_type: normalized.to_owned(),
            raw_type: raw.to_owned(),
            length: None,
            precision: None,
            scale: None,
            nullable: false,
            default: None,
            generation: None,
            collation: None,
            comment: None,
            source_line: None,
        }
    }

    #[test]
    fn materialize_is_deterministic_and_validates_cleanly() {
        let diagram_id = DiagramId::new(Uuid::from_u128(0xABCD_1234));
        let source =
            CatalogRef::new(Dialect::Postgres, "shop").with_connection_ref(Some("c1".into()));

        let customers = ImportedTable {
            schema: Some("public".into()),
            name: "customers".into(),
            provenance: SourceProvenance {
                provider_id: Some("1001".into()),
                qualified_name: "public.customers".into(),
                fingerprint: [1; 32],
                source_line: None,
            },
            columns: vec![col("id", 1, "integer", "int4")],
            constraints: vec![ImportedConstraint {
                name: Some("customers_pkey".into()),
                kind: ImportedConstraintKind::PrimaryKey,
                columns: vec!["id".into()],
                references: None,
                expression: None,
                on_delete: None,
                on_update: None,
                enforcement: EnforcementMeta::default(),
                source_line: None,
            }],
            indexes: Vec::new(),
            comment: None,
            coverage: MetadataCoverage::Complete,
        };

        let orders = ImportedTable {
            schema: Some("public".into()),
            name: "orders".into(),
            provenance: SourceProvenance {
                provider_id: Some("1002".into()),
                qualified_name: "public.orders".into(),
                fingerprint: [2; 32],
                source_line: None,
            },
            columns: vec![
                col("id", 1, "integer", "int4"),
                col("customer_id", 2, "integer", "int4"),
                col("status", 3, "order_status", "order_status"),
                col("account_id", 4, "integer", "int4"),
            ],
            constraints: vec![
                ImportedConstraint {
                    name: Some("orders_pkey".into()),
                    kind: ImportedConstraintKind::PrimaryKey,
                    columns: vec!["id".into()],
                    references: None,
                    expression: None,
                    on_delete: None,
                    on_update: None,
                    enforcement: EnforcementMeta::default(),
                    source_line: None,
                },
                ImportedConstraint {
                    name: Some("fk_orders_customers".into()),
                    kind: ImportedConstraintKind::ForeignKey,
                    columns: vec!["customer_id".into()],
                    references: Some(ImportedReference {
                        table: "public.customers".into(),
                        columns: vec!["id".into()],
                    }),
                    expression: None,
                    on_delete: Some(ReferentialAction::Cascade),
                    on_update: Some(ReferentialAction::NoAction),
                    enforcement: EnforcementMeta::default(),
                    source_line: None,
                },
                ImportedConstraint {
                    name: Some("fk_orders_accounts".into()),
                    kind: ImportedConstraintKind::ForeignKey,
                    columns: vec!["account_id".into()],
                    references: Some(ImportedReference {
                        table: "billing.accounts".into(),
                        columns: vec!["id".into()],
                    }),
                    expression: None,
                    on_delete: Some(ReferentialAction::Restrict),
                    on_update: None,
                    enforcement: EnforcementMeta::default(),
                    source_line: None,
                },
            ],
            indexes: Vec::new(),
            comment: None,
            coverage: MetadataCoverage::Complete,
        };

        let view = ImportedView {
            schema: Some("public".into()),
            name: "recent_orders".into(),
            materialized: false,
            definition: Some("SELECT id, customer_id FROM public.orders".into()),
            columns: vec![
                col("id", 1, "integer", "int4"),
                col("customer_id", 2, "integer", "int4"),
            ],
            dependencies: vec!["public.orders".into()],
            comment: None,
            provenance: SourceProvenance {
                provider_id: Some("1003".into()),
                qualified_name: "public.recent_orders".into(),
                fingerprint: [3; 32],
                source_line: None,
            },
            coverage: MetadataCoverage::Complete,
        };

        let custom_type = ImportedCustomType {
            schema: Some("public".into()),
            name: "order_status".into(),
            kind: CustomTypeKind::Enum,
            definition: Some("'open', 'closed'".into()),
            dependencies: Vec::new(),
            provenance: SourceProvenance {
                provider_id: Some("1004".into()),
                qualified_name: "public.order_status".into(),
                fingerprint: [4; 32],
                source_line: None,
            },
        };

        let placeholder = ImportedPlaceholder {
            schema: Some("billing".into()),
            name: "accounts".into(),
            referenced_by: vec!["public.orders".into()],
            hop: 0,
            provenance: SourceProvenance {
                provider_id: None,
                qualified_name: "billing.accounts".into(),
                fingerprint: [5; 32],
                source_line: None,
            },
        };

        let import = ImportResult::new(
            source,
            vec![customers, orders],
            vec![view],
            vec![custom_type],
            vec![placeholder],
            ImportDiagnostics::default(),
        );

        let a = materialize_diagram(&import, diagram_id, "Shop");
        let b = materialize_diagram(&import, diagram_id, "Shop");

        assert!(
            a.validation.is_empty(),
            "expected zero validation diagnostics, got {:?}",
            a.validation
        );
        assert_eq!(a, b);
        assert_eq!(canonical_hash(&a.diagram), canonical_hash(&b.diagram));

        assert_eq!(a.diagram.sources.len(), 1);
        assert_eq!(a.diagram.schemas.len(), 2); // public + billing
        assert_eq!(a.diagram.entities.len(), 4); // 2 tables + 1 view + 1 placeholder
        assert_eq!(a.diagram.custom_types.len(), 1);
        assert_eq!(a.diagram.relationships.len(), 3); // 2 FKs + 1 view dependency

        // Repeated identical refresh against the materialized diagram is a no-op.
        let plan = plan_refresh(RefreshInput {
            source: a.source_id,
            dialect: Dialect::Postgres,
            baseline: &import,
            current: &import,
            diagram: &a.diagram,
            policy: RefreshPolicy::default(),
            renames: Vec::new(),
        });
        assert!(plan.is_noop(), "expected no-op refresh plan, got {plan:#?}");
        let noop_app =
            apply_refresh_plan(&a.diagram, &import, &plan, &RefreshSelection::accept_all());
        assert_eq!(
            canonical_hash(&noop_app.diagram),
            canonical_hash(&a.diagram)
        );
    }

    #[test]
    fn apply_refresh_plan_preserves_layout_notes_areas_and_supports_selective_acceptance() {
        use sqlly_diagram_model::{
            Area, AreaId, LogicalPx, Note, NoteId, Point, Rect, Rgba8, Size,
        };

        let diagram_id = DiagramId::new(Uuid::from_u128(0xFEED_FACE));
        let source = CatalogRef::new(Dialect::Postgres, "shop");
        let customers_v1 = ImportedTable {
            schema: Some("public".into()),
            name: "customers".into(),
            provenance: SourceProvenance {
                provider_id: Some("10".into()),
                qualified_name: "public.customers".into(),
                fingerprint: [1; 32],
                source_line: None,
            },
            columns: vec![col("id", 1, "integer", "int4")],
            constraints: Vec::new(),
            indexes: Vec::new(),
            comment: Some("v1".into()),
            coverage: MetadataCoverage::Complete,
        };
        let legacy_v1 = ImportedTable {
            schema: Some("public".into()),
            name: "legacy".into(),
            provenance: SourceProvenance {
                provider_id: Some("11".into()),
                qualified_name: "public.legacy".into(),
                fingerprint: [2; 32],
                source_line: None,
            },
            columns: vec![col("id", 1, "integer", "int4")],
            constraints: Vec::new(),
            indexes: Vec::new(),
            comment: None,
            coverage: MetadataCoverage::Complete,
        };
        let baseline = ImportResult::new(
            source.clone(),
            vec![customers_v1.clone(), legacy_v1],
            Vec::new(),
            Vec::new(),
            Vec::new(),
            ImportDiagnostics::default(),
        );
        let mat = materialize_diagram(&baseline, diagram_id, "Shop");
        let mut diagram = mat.diagram.clone();
        let customers_id = diagram
            .entities
            .values()
            .find(|e| e.name == "customers")
            .unwrap()
            .id;

        // User arranges customers manually, adds an area, a note, and a design-only table.
        let manual_pos = Point {
            x: LogicalPx(4096),
            y: LogicalPx(2048),
        };
        diagram.layout.positions.insert(customers_id, manual_pos);
        let area_id = AreaId::new(Uuid::from_u128(0xAA01));
        diagram.areas.insert(
            area_id,
            Area {
                id: area_id,
                parent: None,
                name: "Core".into(),
                color: Rgba8 {
                    r: 80,
                    g: 140,
                    b: 220,
                    a: 48,
                },
                members: vec![customers_id],
                rect: Rect {
                    origin: Point::ORIGIN,
                    size: Size {
                        w: LogicalPx(8000),
                        h: LogicalPx(6000),
                    },
                },
                collapsed: false,
            },
        );
        let note_id = NoteId::new(Uuid::from_u128(0xBB01));
        diagram.notes.insert(
            note_id,
            Note {
                id: note_id,
                text: "Keep customer layout".into(),
                anchor: Some(sqlly_diagram_model::NoteAnchor::Entity(customers_id)),
                style: sqlly_diagram_model::NoteStyle {
                    color: Rgba8 {
                        r: 255,
                        g: 240,
                        b: 160,
                        a: 255,
                    },
                    font_size: LogicalPx(208),
                },
                rect: Rect {
                    origin: Point::ORIGIN,
                    size: Size {
                        w: LogicalPx(2000),
                        h: LogicalPx(1000),
                    },
                },
            },
        );

        // Fresh source: customers gains an email column, invoices is added, legacy is dropped.
        let mut customers_v2 = customers_v1;
        customers_v2.columns.push(col("email", 2, "text", "text"));
        customers_v2.provenance.fingerprint = [9; 32];
        let invoices_v2 = ImportedTable {
            schema: Some("public".into()),
            name: "invoices".into(),
            provenance: SourceProvenance {
                provider_id: Some("12".into()),
                qualified_name: "public.invoices".into(),
                fingerprint: [3; 32],
                source_line: None,
            },
            columns: vec![col("id", 1, "integer", "int4")],
            constraints: Vec::new(),
            indexes: Vec::new(),
            comment: None,
            coverage: MetadataCoverage::Complete,
        };
        let fresh = ImportResult::new(
            source,
            vec![customers_v2, invoices_v2],
            Vec::new(),
            Vec::new(),
            Vec::new(),
            ImportDiagnostics::default(),
        );

        let plan = plan_refresh(RefreshInput {
            source: mat.source_id,
            dialect: Dialect::Postgres,
            baseline: &baseline,
            current: &fresh,
            diagram: &diagram,
            policy: RefreshPolicy::default(),
            renames: Vec::new(),
        });

        // Selective acceptance: accept additions & updates, decline destructive removal of legacy.
        let applied = apply_refresh_plan(
            &diagram,
            &fresh,
            &plan,
            &RefreshSelection::accept_non_destructive(),
        );
        assert!(applied.validation.is_empty(), "{:?}", applied.validation);
        assert_eq!(applied.added_entities.len(), 1);
        assert_eq!(applied.removed_count, 0);
        assert_eq!(applied.diagram.entities.len(), 3); // customers + legacy + invoices
        assert_eq!(
            applied.diagram.entities[&customers_id].columns.len(),
            2,
            "customers should gain email column while keeping its EntityId"
        );
        assert_eq!(
            applied.diagram.layout.positions.get(&customers_id),
            Some(&manual_pos),
            "manual layout position must be preserved"
        );
        assert!(applied.diagram.areas.contains_key(&area_id));
        assert!(applied.diagram.notes.contains_key(&note_id));

        // Full acceptance removes legacy cleanly while still preserving layout/notes/areas.
        let full = apply_refresh_plan(&diagram, &fresh, &plan, &RefreshSelection::accept_all());
        assert!(full.validation.is_empty(), "{:?}", full.validation);
        assert_eq!(full.removed_count, 1);
        assert_eq!(full.diagram.entities.len(), 2); // customers + invoices
        assert_eq!(
            full.diagram.layout.positions.get(&customers_id),
            Some(&manual_pos)
        );
        assert!(full.diagram.areas.contains_key(&area_id));
        assert!(full.diagram.notes.contains_key(&note_id));
    }
}
