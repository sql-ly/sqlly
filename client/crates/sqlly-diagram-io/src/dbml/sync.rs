//! DBML re-synchronization into an existing [`Diagram`] (Spec §10).
//!
//! Re-parses DBML text and reconciles it against an existing diagram so that
//! stable UUID identities (`DiagramId`, `SchemaId`, `EntityId`, `ColumnId`,
//! `ConstraintId`, `IndexId`, `RelationshipId`, `AreaId`, `NoteId`, `TypeId`)
//! and canvas presentation (`DiagramLayout` positions, sizes, colors,
//! display modes, waypoints, z-order, plus area/note geometry) are preserved
//! for every matched object. Constructs that DBML cannot represent (views,
//! materialized views, non-enum custom types, dependency edges) are preserved
//! with explicit diagnostics rather than silently deleted.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

use sqlly_diagram_model::{
    AreaId, ColumnId, ConstraintId, ConstraintKind, CustomTypeKind, Diagram, DiagramLayout,
    EntityId, EntityKind, IndexId, NoteAnchor, NoteId, Provenance, RelationshipId,
    RelationshipKind, SchemaId, TypeId,
};

use crate::dbml::grammar::import_dbml;
use crate::dbml::{DBML_EXTENSION_NAMESPACE, DbmlDiagnostic};
use crate::sql::{DiagnosticSeverity, IdSource, RandomIds};

/// Summary counts of objects added, updated or removed during [`sync_dbml`].
#[derive(Clone, Default, PartialEq, Eq, Debug)]
pub struct DbmlSyncDiff {
    /// Schemas newly created from the DBML source.
    pub schemas_added: usize,
    /// Schemas removed because they no longer own any surviving object.
    pub schemas_removed: usize,
    /// Tables newly added by the DBML source.
    pub entities_added: usize,
    /// Existing tables matched and updated in place (preserving `EntityId`).
    pub entities_updated: usize,
    /// Existing tables removed because they are absent from the DBML source.
    pub entities_removed: usize,
    /// Columns newly added across all tables.
    pub columns_added: usize,
    /// Columns removed across matched/removed tables.
    pub columns_removed: usize,
    /// Relationships newly added.
    pub relationships_added: usize,
    /// Relationships removed.
    pub relationships_removed: usize,
    /// Custom types (enums) newly added.
    pub types_added: usize,
    /// Custom types (enums) removed.
    pub types_removed: usize,
    /// TableGroups / areas newly added.
    pub areas_added: usize,
    /// TableGroups / areas removed.
    pub areas_removed: usize,
    /// Notes newly added.
    pub notes_added: usize,
    /// Notes removed.
    pub notes_removed: usize,
}

/// Outcome of [`sync_dbml`]: reconciled diagram, diff counts, and diagnostics.
#[derive(Clone, Debug)]
pub struct DbmlSyncResult {
    /// The synchronized diagram with preserved IDs and layout.
    pub diagram: Diagram,
    /// Object-level diff counts against `existing`.
    pub diff: DbmlSyncDiff,
    /// Parser diagnostics plus sync preservation/unsupported-construct notices.
    pub diagnostics: Vec<DbmlDiagnostic>,
}

/// Monotonic temporary ID source used only during `sync_dbml` parsing so
/// matched objects never pay for OS RNG syscalls; unmatched (newly added)
/// objects receive genuine v4 UUIDs from [`RandomIds`] during reconciliation.
struct TempIds(u128);

impl IdSource for TempIds {
    #[inline]
    fn next_id(&mut self) -> uuid::Uuid {
        let id = self.0;
        self.0 += 1;
        uuid::Uuid::from_u128(id)
    }
}

/// Re-parses `source` DBML and synchronizes it into `existing`, preserving
/// every surviving stable ID and layout entry.
#[must_use]
pub fn sync_dbml(existing: &Diagram, source: &str) -> DbmlSyncResult {
    let mut temp_ids = TempIds(1);
    let mut random_ids = RandomIds;
    sync_dbml_inner(existing, source, &mut temp_ids, Some(&mut random_ids))
}

/// Deterministic variant of [`sync_dbml`] using a caller-supplied [`IdSource`].
#[must_use]
pub fn sync_dbml_with_ids(
    existing: &Diagram,
    source: &str,
    ids: &mut dyn IdSource,
) -> DbmlSyncResult {
    sync_dbml_inner(existing, source, ids, None)
}

fn sync_dbml_inner(
    existing: &Diagram,
    source: &str,
    parse_ids: &mut dyn IdSource,
    mut fresh_ids: Option<&mut dyn IdSource>,
) -> DbmlSyncResult {
    let parsed = import_dbml(
        source,
        existing.dialect,
        existing.id,
        &existing.name,
        parse_ids,
        None,
    );
    let mut diagnostics = parsed.diagnostics;
    let mut diff = DbmlSyncDiff::default();

    let policy = parsed.diagram.dialect.identifier_policy();
    let fold = |name: &str| policy.fold(name);

    let mut synced = Diagram::new(
        existing.id,
        parsed.diagram.name.clone(),
        parsed.diagram.dialect,
    );
    synced.sources = existing.sources.clone();

    // Preserve non-DBML extension namespaces verbatim, plus parsed DBML
    // project settings; entity aliases are rewritten after entity ID matching.
    for (ns, key, val) in existing.extensions.iter() {
        if ns != DBML_EXTENSION_NAMESPACE {
            let _ = synced.extensions.insert(ns, key, val.clone());
        }
    }
    if let Some(entries) = parsed.diagram.extensions.entries(DBML_EXTENSION_NAMESPACE) {
        for (key, val) in entries {
            if !key.starts_with("alias.") {
                let _ = synced
                    .extensions
                    .insert(DBML_EXTENSION_NAMESPACE, key, val.clone());
            }
        }
    }

    // ---- 1. Match schemas by folded name -----------------------------------
    let mut existing_schemas_by_name: HashMap<String, VecDeque<SchemaId>> =
        HashMap::with_capacity(existing.schemas.len());
    for (&sid, s) in &existing.schemas {
        existing_schemas_by_name
            .entry(fold(&s.name))
            .or_default()
            .push_back(sid);
    }

    let mut schema_map: HashMap<SchemaId, SchemaId> =
        HashMap::with_capacity(parsed.diagram.schemas.len());
    let mut claimed_schemas: HashSet<SchemaId> = HashSet::with_capacity(existing.schemas.len());
    let mut parsed_schema_folded: HashMap<SchemaId, String> =
        HashMap::with_capacity(parsed.diagram.schemas.len());
    for (parsed_sid, parsed_schema) in &parsed.diagram.schemas {
        let target_key = fold(&parsed_schema.name);
        let matched = existing_schemas_by_name
            .get_mut(&target_key)
            .and_then(VecDeque::pop_front);
        parsed_schema_folded.insert(*parsed_sid, target_key);
        if let Some(ex_sid) = matched {
            claimed_schemas.insert(ex_sid);
            schema_map.insert(*parsed_sid, ex_sid);
            synced
                .schemas
                .insert(ex_sid, existing.schemas[&ex_sid].clone());
        } else {
            let final_sid = fresh_ids
                .as_deref_mut()
                .map(|src| SchemaId::from(src.next_id()))
                .unwrap_or(*parsed_sid);
            schema_map.insert(*parsed_sid, final_sid);
            let mut new_schema = parsed_schema.clone();
            new_schema.id = final_sid;
            synced.schemas.insert(final_sid, new_schema);
            diff.schemas_added += 1;
        }
    }

    // ---- 2. Match table entities (by qualified name, then alias) -----------
    let existing_aliases: HashMap<EntityId, String> = extract_aliases(existing);
    let parsed_aliases: HashMap<EntityId, String> = extract_aliases(&parsed.diagram);

    let mut existing_schema_folded: HashMap<SchemaId, String> =
        HashMap::with_capacity(existing.schemas.len());
    for (&sid, s) in &existing.schemas {
        existing_schema_folded.insert(sid, fold(&s.name));
    }

    // Populate entity lookup tables in deterministic BTreeMap order so
    // first-unclaimed tie-breaking matches the linear `.find(...)` order.
    let mut existing_entities_by_qname: HashMap<(String, String), VecDeque<EntityId>> =
        HashMap::with_capacity(existing.entities.len());
    let mut existing_entities_by_alias: HashMap<String, VecDeque<EntityId>> =
        HashMap::with_capacity(existing_aliases.len());
    for (&eid, e) in &existing.entities {
        if e.kind != EntityKind::Table {
            continue;
        }
        let sname = existing_schema_folded
            .get(&e.schema)
            .cloned()
            .unwrap_or_default();
        existing_entities_by_qname
            .entry((sname, fold(&e.name)))
            .or_default()
            .push_back(eid);
        if let Some(alias) = existing_aliases.get(&eid) {
            existing_entities_by_alias
                .entry(alias.to_ascii_lowercase())
                .or_default()
                .push_back(eid);
        }
    }

    let mut entity_map: HashMap<EntityId, EntityId> =
        HashMap::with_capacity(parsed.diagram.entities.len());
    let mut column_map: HashMap<ColumnId, ColumnId> = HashMap::new();
    let mut constraint_map: HashMap<ConstraintId, ConstraintId> = HashMap::new();
    let mut claimed_entities: HashSet<EntityId> = HashSet::with_capacity(existing.entities.len());

    // Pass 1: exact (schema, name) match.
    for (&parsed_eid, parsed_entity) in &parsed.diagram.entities {
        let p_schema = parsed_schema_folded
            .get(&parsed_entity.schema)
            .cloned()
            .unwrap_or_default();
        let p_name = fold(&parsed_entity.name);
        if let Some(queue) = existing_entities_by_qname.get_mut(&(p_schema, p_name)) {
            while let Some(ex_eid) = queue.pop_front() {
                if claimed_entities.insert(ex_eid) {
                    entity_map.insert(parsed_eid, ex_eid);
                    break;
                }
            }
        }
    }

    // Pass 2: alias match for tables renamed while keeping their DBML alias.
    for &parsed_eid in parsed.diagram.entities.keys() {
        if entity_map.contains_key(&parsed_eid) {
            continue;
        }
        let Some(p_alias) = parsed_aliases.get(&parsed_eid) else {
            continue;
        };
        let p_alias_folded = p_alias.to_ascii_lowercase();
        if let Some(queue) = existing_entities_by_alias.get_mut(&p_alias_folded) {
            while let Some(ex_eid) = queue.pop_front() {
                if claimed_entities.insert(ex_eid) {
                    entity_map.insert(parsed_eid, ex_eid);
                    break;
                }
            }
        }
    }

    // Assign IDs for newly added entities and build column maps first (needed
    // before remapping cross-table FK constraints).
    for (&parsed_eid, parsed_entity) in &parsed.diagram.entities {
        if let Some(&ex_eid) = entity_map.get(&parsed_eid) {
            diff.entities_updated += 1;
            let ex_entity = &existing.entities[&ex_eid];
            let mut ex_cols_by_name: HashMap<String, VecDeque<ColumnId>> =
                HashMap::with_capacity(ex_entity.column_data.len());
            for (&cid, col) in &ex_entity.column_data {
                ex_cols_by_name
                    .entry(fold(&col.name))
                    .or_default()
                    .push_back(cid);
            }
            let mut claimed_col_count = 0usize;
            for &parsed_cid in &parsed_entity.columns {
                let Some(parsed_col) = parsed_entity.column_data.get(&parsed_cid) else {
                    continue;
                };
                let c_key = fold(&parsed_col.name);
                if let Some(ex_cid) = ex_cols_by_name
                    .get_mut(&c_key)
                    .and_then(VecDeque::pop_front)
                {
                    claimed_col_count += 1;
                    column_map.insert(parsed_cid, ex_cid);
                } else {
                    let final_cid = fresh_ids
                        .as_deref_mut()
                        .map(|src| ColumnId::from(src.next_id()))
                        .unwrap_or(parsed_cid);
                    column_map.insert(parsed_cid, final_cid);
                    diff.columns_added += 1;
                }
            }
            diff.columns_removed += ex_entity
                .column_data
                .len()
                .saturating_sub(claimed_col_count);
        } else {
            let final_eid = fresh_ids
                .as_deref_mut()
                .map(|src| EntityId::from(src.next_id()))
                .unwrap_or(parsed_eid);
            entity_map.insert(parsed_eid, final_eid);
            diff.entities_added += 1;
            for &parsed_cid in &parsed_entity.columns {
                let final_cid = fresh_ids
                    .as_deref_mut()
                    .map(|src| ColumnId::from(src.next_id()))
                    .unwrap_or(parsed_cid);
                column_map.insert(parsed_cid, final_cid);
                diff.columns_added += 1;
            }
        }
    }

    // Count removed tables and preserve non-table entities (views, materialized
    // views, external placeholders) with explicit diagnostics.
    for ex_entity in existing.entities.values() {
        if ex_entity.kind == EntityKind::Table {
            if !claimed_entities.contains(&ex_entity.id) {
                diff.entities_removed += 1;
                diff.columns_removed += ex_entity.columns.len();
            }
        } else {
            if let Some(schema) = existing.schemas.get(&ex_entity.schema) {
                synced
                    .schemas
                    .entry(schema.id)
                    .or_insert_with(|| schema.clone());
                claimed_schemas.insert(schema.id);
            }
            synced.entities.insert(ex_entity.id, ex_entity.clone());
            diagnostics.push(DbmlDiagnostic::new(
                DiagnosticSeverity::Warning,
                "dbml_unsupported_construct",
                format!(
                    "preserved non-table entity `{}` because DBML cannot represent it",
                    ex_entity.name
                ),
                0,
                0,
            ));
        }
    }

    // ---- 3. Assemble reconciled table entities with preserved IDs ----------
    // Consume `parsed.diagram.entities` by value instead of cloning every
    // entity and then overwriting its four collections.
    for (parsed_eid, mut entity) in parsed.diagram.entities {
        let final_eid = entity_map[&parsed_eid];
        let final_schema = schema_map[&entity.schema];
        let ex_entity = existing
            .entities
            .get(&final_eid)
            .filter(|_| claimed_entities.contains(&final_eid));

        entity.id = final_eid;
        entity.schema = final_schema;
        if let Some(ex) = ex_entity {
            entity.source_identity = ex.source_identity.clone();
        }

        // Remap columns in place.
        for cid in &mut entity.columns {
            if let Some(&mapped) = column_map.get(cid) {
                *cid = mapped;
            }
        }
        let old_col_data = std::mem::take(&mut entity.column_data);
        let mut new_col_data = BTreeMap::new();
        for (old_cid, mut col) in old_col_data {
            let new_cid = column_map.get(&old_cid).copied().unwrap_or(old_cid);
            col.id = new_cid;
            new_col_data.insert(new_cid, col);
        }
        entity.column_data = new_col_data;

        // Remap constraints & preserve existing ConstraintIds via O(1) indices.
        let old_constraints = std::mem::take(&mut entity.constraints);
        let mut constraint_matcher = ex_entity.map(|ex| ConstraintMatcher::new(ex, &fold));
        let mut new_constraints = BTreeMap::new();
        for (old_cid, mut remapped) in old_constraints {
            for c in &mut remapped.columns {
                if let Some(&mapped) = column_map.get(c) {
                    *c = mapped;
                }
            }
            if let ConstraintKind::ForeignKey {
                ref_entity,
                ref_columns,
                ..
            } = &mut remapped.kind
            {
                if let Some(&mapped) = entity_map.get(ref_entity) {
                    *ref_entity = mapped;
                }
                for c in ref_columns {
                    if let Some(&mapped) = column_map.get(c) {
                        *c = mapped;
                    }
                }
            }
            let final_cid = constraint_matcher
                .as_mut()
                .and_then(|m| m.match_constraint(&remapped, &fold))
                .unwrap_or_else(|| {
                    fresh_ids
                        .as_deref_mut()
                        .map(|src| ConstraintId::from(src.next_id()))
                        .unwrap_or(old_cid)
                });
            constraint_map.insert(old_cid, final_cid);
            remapped.id = final_cid;
            new_constraints.insert(final_cid, remapped);
        }
        entity.constraints = new_constraints;

        // Remap indexes & preserve existing IndexIds via O(1) indices.
        let old_indexes = std::mem::take(&mut entity.indexes);
        let mut index_matcher = ex_entity.map(|ex| IndexMatcher::new(ex, &fold));
        let mut new_indexes = BTreeMap::new();
        for (old_iid, mut remapped) in old_indexes {
            for key in &mut remapped.keys {
                key.column = key.column.map(|c| column_map.get(&c).copied().unwrap_or(c));
            }
            for c in &mut remapped.includes {
                if let Some(&mapped) = column_map.get(c) {
                    *c = mapped;
                }
            }
            let final_iid = index_matcher
                .as_mut()
                .and_then(|m| m.match_index(&remapped, &fold))
                .unwrap_or_else(|| {
                    fresh_ids
                        .as_deref_mut()
                        .map(|src| IndexId::from(src.next_id()))
                        .unwrap_or(old_iid)
                });
            remapped.id = final_iid;
            new_indexes.insert(final_iid, remapped);
        }
        entity.indexes = new_indexes;

        // Rewrite DBML alias extension under the final EntityId.
        if let Some(alias) = parsed_aliases.get(&parsed_eid) {
            let _ = synced.extensions.insert(
                DBML_EXTENSION_NAMESPACE,
                &format!("alias.{final_eid}"),
                serde_json::json!(alias),
            );
        }

        synced.entities.insert(final_eid, entity);
    }

    // ---- 4. Match custom types (enums) & preserve non-enum types -----------
    let mut existing_types_by_key: HashMap<(CustomTypeKind, String, String), VecDeque<TypeId>> =
        HashMap::with_capacity(existing.custom_types.len());
    for (&tid, t) in &existing.custom_types {
        let sname = t
            .schema
            .and_then(|sid| existing_schema_folded.get(&sid))
            .cloned()
            .unwrap_or_default();
        existing_types_by_key
            .entry((t.kind, sname, fold(&t.name)))
            .or_default()
            .push_back(tid);
    }
    let mut claimed_types: HashSet<TypeId> = HashSet::with_capacity(existing.custom_types.len());
    for (parsed_tid, mut remapped) in parsed.diagram.custom_types {
        let final_schema = remapped
            .schema
            .map(|sid| schema_map.get(&sid).copied().unwrap_or(sid));
        let p_schema = final_schema
            .and_then(|sid| synced.schemas.get(&sid))
            .map(|s| fold(&s.name))
            .unwrap_or_default();
        let p_name = fold(&remapped.name);
        let matched = existing_types_by_key
            .get_mut(&(remapped.kind, p_schema, p_name))
            .and_then(VecDeque::pop_front);
        remapped.schema = final_schema;
        if let Some(ex_tid) = matched {
            claimed_types.insert(ex_tid);
            remapped.id = ex_tid;
            synced.custom_types.insert(ex_tid, remapped);
        } else {
            let final_tid = fresh_ids
                .as_deref_mut()
                .map(|src| TypeId::from(src.next_id()))
                .unwrap_or(parsed_tid);
            remapped.id = final_tid;
            diff.types_added += 1;
            synced.custom_types.insert(final_tid, remapped);
        }
    }
    for ex_ty in existing.custom_types.values() {
        if claimed_types.contains(&ex_ty.id) {
            continue;
        }
        if ex_ty.kind != CustomTypeKind::Enum {
            if let Some(sid) = ex_ty.schema
                && let Some(schema) = existing.schemas.get(&sid)
            {
                synced.schemas.entry(sid).or_insert_with(|| schema.clone());
                claimed_schemas.insert(sid);
            }
            synced.custom_types.insert(ex_ty.id, ex_ty.clone());
            diagnostics.push(DbmlDiagnostic::new(
                DiagnosticSeverity::Warning,
                "dbml_unsupported_construct",
                format!(
                    "preserved non-enum custom type `{}` because DBML cannot represent it",
                    ex_ty.name
                ),
                0,
                0,
            ));
        } else {
            diff.types_removed += 1;
        }
    }

    // ---- 5. Match relationships (preserving RelationshipId) ----------------
    let mut rel_matcher = RelationshipMatcher::new(existing, &fold);
    for (parsed_rid, mut remapped) in parsed.diagram.relationships {
        remapped.source_entity = entity_map
            .get(&remapped.source_entity)
            .copied()
            .unwrap_or(remapped.source_entity);
        remapped.target_entity = entity_map
            .get(&remapped.target_entity)
            .copied()
            .unwrap_or(remapped.target_entity);
        for (s, t) in &mut remapped.column_pairs {
            if let Some(&mapped) = column_map.get(s) {
                *s = mapped;
            }
            if let Some(&mapped) = column_map.get(t) {
                *t = mapped;
            }
        }
        remapped.provenance = match remapped.provenance {
            Provenance::Imported { source, constraint } => Provenance::Imported {
                source,
                constraint: constraint.map(|c| constraint_map.get(&c).copied().unwrap_or(c)),
            },
            other => other,
        };
        if let Some(ex_rid) = rel_matcher.match_relationship(&remapped, &fold) {
            remapped.id = ex_rid;
            synced.relationships.insert(ex_rid, remapped);
        } else {
            let final_rid = fresh_ids
                .as_deref_mut()
                .map(|src| RelationshipId::from(src.next_id()))
                .unwrap_or(parsed_rid);
            remapped.id = final_rid;
            diff.relationships_added += 1;
            synced.relationships.insert(final_rid, remapped);
        }
    }
    for ex_rel in existing.relationships.values() {
        if rel_matcher.is_claimed(&ex_rel.id) {
            continue;
        }
        if ex_rel.kind == RelationshipKind::Dependency
            && synced.entities.contains_key(&ex_rel.source_entity)
            && synced.entities.contains_key(&ex_rel.target_entity)
        {
            synced.relationships.insert(ex_rel.id, ex_rel.clone());
            diagnostics.push(DbmlDiagnostic::new(
                DiagnosticSeverity::Warning,
                "dbml_unsupported_construct",
                "preserved dependency relationship because DBML has no native dependency syntax",
                0,
                0,
            ));
        } else {
            diff.relationships_removed += 1;
        }
    }

    // ---- 6. Match areas (preserving AreaId, rect, collapsed, parent) -------
    let mut existing_areas_by_name: HashMap<String, VecDeque<AreaId>> =
        HashMap::with_capacity(existing.areas.len());
    for (&aid, a) in &existing.areas {
        existing_areas_by_name
            .entry(fold(&a.name))
            .or_default()
            .push_back(aid);
    }
    let mut claimed_areas: HashSet<AreaId> = HashSet::with_capacity(existing.areas.len());
    for (parsed_aid, mut remapped) in parsed.diagram.areas {
        let a_key = fold(&remapped.name);
        let matched = existing_areas_by_name
            .get_mut(&a_key)
            .and_then(VecDeque::pop_front);
        for e in &mut remapped.members {
            if let Some(&mapped) = entity_map.get(e) {
                *e = mapped;
            }
        }
        if let Some(ex_aid) = matched {
            let ex_area = &existing.areas[&ex_aid];
            claimed_areas.insert(ex_aid);
            remapped.id = ex_aid;
            remapped.rect = ex_area.rect;
            remapped.collapsed = ex_area.collapsed;
            remapped.parent = ex_area.parent;
            synced.areas.insert(ex_aid, remapped);
        } else {
            let final_aid = fresh_ids
                .as_deref_mut()
                .map(|src| AreaId::from(src.next_id()))
                .unwrap_or(parsed_aid);
            remapped.id = final_aid;
            diff.areas_added += 1;
            synced.areas.insert(final_aid, remapped);
        }
    }
    // Clear any area parent that was removed.
    let surviving_areas: HashSet<AreaId> = synced.areas.keys().copied().collect();
    for area in synced.areas.values_mut() {
        if let Some(parent) = area.parent
            && !surviving_areas.contains(&parent)
        {
            area.parent = None;
        }
    }
    diff.areas_removed = existing.areas.len().saturating_sub(claimed_areas.len());

    // ---- 7. Match notes (preserving NoteId, rect, style, valid anchor) -----
    let mut existing_notes_by_text: HashMap<&str, VecDeque<NoteId>> =
        HashMap::with_capacity(existing.notes.len());
    for (&nid, n) in &existing.notes {
        existing_notes_by_text
            .entry(n.text.as_str())
            .or_default()
            .push_back(nid);
    }
    let mut claimed_notes: HashSet<NoteId> = HashSet::with_capacity(existing.notes.len());
    for (parsed_nid, mut remapped) in parsed.diagram.notes {
        let matched = existing_notes_by_text
            .get_mut(remapped.text.as_str())
            .and_then(VecDeque::pop_front);
        if let Some(ex_nid) = matched {
            let ex_note = &existing.notes[&ex_nid];
            claimed_notes.insert(ex_nid);
            remapped.id = ex_nid;
            remapped.rect = ex_note.rect;
            remapped.style = ex_note.style;
            remapped.anchor = ex_note.anchor.filter(|anchor| match anchor {
                NoteAnchor::Entity(eid) => synced.entities.contains_key(eid),
                NoteAnchor::Column(eid, cid) => synced
                    .entities
                    .get(eid)
                    .is_some_and(|e| e.column_data.contains_key(cid)),
            });
            synced.notes.insert(ex_nid, remapped);
        } else {
            let final_nid = fresh_ids
                .as_deref_mut()
                .map(|src| NoteId::from(src.next_id()))
                .unwrap_or(parsed_nid);
            remapped.id = final_nid;
            diff.notes_added += 1;
            synced.notes.insert(final_nid, remapped);
        }
    }
    diff.notes_removed = existing.notes.len().saturating_sub(claimed_notes.len());
    diff.schemas_removed = existing.schemas.len().saturating_sub(claimed_schemas.len());

    // ---- 8. Preserve layout for every surviving entity & relationship ------
    let mut layout = DiagramLayout::default();
    for (eid, pos) in &existing.layout.positions {
        if synced.entities.contains_key(eid) {
            layout.positions.insert(*eid, *pos);
        }
    }
    for (eid, size) in &existing.layout.sizes {
        if synced.entities.contains_key(eid) {
            layout.sizes.insert(*eid, *size);
        }
    }
    for (eid, mode) in &existing.layout.display_modes {
        if synced.entities.contains_key(eid) {
            layout.display_modes.insert(*eid, *mode);
        }
    }
    for (eid, color) in &existing.layout.entity_colors {
        if synced.entities.contains_key(eid) {
            layout.entity_colors.insert(*eid, *color);
        }
    }
    for (rid, waypoints) in &existing.layout.edge_waypoints {
        if synced.relationships.contains_key(rid) {
            layout.edge_waypoints.insert(*rid, waypoints.clone());
        }
    }
    let mut seen_z: BTreeSet<EntityId> = BTreeSet::new();
    for eid in &existing.layout.z_order {
        if synced.entities.contains_key(eid) && seen_z.insert(*eid) {
            layout.z_order.push(*eid);
        }
    }
    synced.layout = layout;

    DbmlSyncResult {
        diagram: synced,
        diff,
        diagnostics,
    }
}

fn extract_aliases(diagram: &Diagram) -> HashMap<EntityId, String> {
    let mut out = HashMap::new();
    let Some(entries) = diagram.extensions.entries(DBML_EXTENSION_NAMESPACE) else {
        return out;
    };
    for (key, value) in entries {
        if let Some(raw_id) = key.strip_prefix("alias.")
            && let Ok(uuid) = uuid::Uuid::parse_str(raw_id)
            && let Some(alias) = value.as_str()
        {
            out.insert(EntityId::from(uuid), alias.to_string());
        }
    }
    out
}

fn constraint_kind_tag(kind: &ConstraintKind) -> u8 {
    match kind {
        ConstraintKind::PrimaryKey => 0,
        ConstraintKind::Unique => 1,
        ConstraintKind::Check => 2,
        ConstraintKind::ForeignKey { .. } => 3,
    }
}

type ConstraintStructKey = (u8, Vec<ColumnId>, Option<(EntityId, Vec<ColumnId>)>);

fn constraint_struct_key(constraint: &sqlly_diagram_model::Constraint) -> ConstraintStructKey {
    let tag = constraint_kind_tag(&constraint.kind);
    let fk_target = match &constraint.kind {
        ConstraintKind::ForeignKey {
            ref_entity,
            ref_columns,
            ..
        } => Some((*ref_entity, ref_columns.clone())),
        _ => None,
    };
    (tag, constraint.columns.clone(), fk_target)
}

struct ConstraintMatcher {
    by_name: HashMap<(u8, String), VecDeque<ConstraintId>>,
    by_struct: HashMap<ConstraintStructKey, VecDeque<ConstraintId>>,
    claimed: HashSet<ConstraintId>,
}

impl ConstraintMatcher {
    fn new(existing: &sqlly_diagram_model::Entity, fold: &dyn Fn(&str) -> String) -> Self {
        let len = existing.constraints.len();
        let mut by_name: HashMap<(u8, String), VecDeque<ConstraintId>> =
            HashMap::with_capacity(len);
        let mut by_struct: HashMap<ConstraintStructKey, VecDeque<ConstraintId>> =
            HashMap::with_capacity(len);
        for (&cid, c) in &existing.constraints {
            let tag = constraint_kind_tag(&c.kind);
            if let Some(name) = &c.name {
                by_name.entry((tag, fold(name))).or_default().push_back(cid);
            }
            by_struct
                .entry(constraint_struct_key(c))
                .or_default()
                .push_back(cid);
        }
        Self {
            by_name,
            by_struct,
            claimed: HashSet::with_capacity(len),
        }
    }

    fn match_constraint(
        &mut self,
        target: &sqlly_diagram_model::Constraint,
        fold: &dyn Fn(&str) -> String,
    ) -> Option<ConstraintId> {
        let tag = constraint_kind_tag(&target.kind);
        if let Some(name) = &target.name
            && let Some(queue) = self.by_name.get_mut(&(tag, fold(name)))
        {
            while let Some(cid) = queue.pop_front() {
                if self.claimed.insert(cid) {
                    return Some(cid);
                }
            }
        }
        let key = constraint_struct_key(target);
        if let Some(queue) = self.by_struct.get_mut(&key) {
            while let Some(cid) = queue.pop_front() {
                if self.claimed.insert(cid) {
                    return Some(cid);
                }
            }
        }
        None
    }
}

struct IndexMatcher<'a> {
    by_name: HashMap<String, VecDeque<IndexId>>,
    existing: &'a sqlly_diagram_model::Entity,
    claimed: HashSet<IndexId>,
}

impl<'a> IndexMatcher<'a> {
    fn new(existing: &'a sqlly_diagram_model::Entity, fold: &dyn Fn(&str) -> String) -> Self {
        let len = existing.indexes.len();
        let mut by_name: HashMap<String, VecDeque<IndexId>> = HashMap::with_capacity(len);
        for (&iid, idx) in &existing.indexes {
            by_name.entry(fold(&idx.name)).or_default().push_back(iid);
        }
        Self {
            by_name,
            existing,
            claimed: HashSet::with_capacity(len),
        }
    }

    fn match_index(
        &mut self,
        target: &sqlly_diagram_model::Index,
        fold: &dyn Fn(&str) -> String,
    ) -> Option<IndexId> {
        let name_key = fold(&target.name);
        if let Some(queue) = self.by_name.get_mut(&name_key) {
            while let Some(iid) = queue.pop_front() {
                if self.claimed.insert(iid) {
                    return Some(iid);
                }
            }
        }
        // Fallback: structural match on (unique, keys) preserving BTreeMap order.
        if let Some(found) = self.existing.indexes.values().find(|i| {
            !self.claimed.contains(&i.id) && i.unique == target.unique && i.keys == target.keys
        }) {
            self.claimed.insert(found.id);
            return Some(found.id);
        }
        None
    }
}

type RelNameKey = (EntityId, EntityId, RelationshipKind, String);
type RelStructKey = (
    EntityId,
    EntityId,
    RelationshipKind,
    Vec<(ColumnId, ColumnId)>,
);

struct RelationshipMatcher {
    by_name: HashMap<RelNameKey, VecDeque<RelationshipId>>,
    by_struct: HashMap<RelStructKey, VecDeque<RelationshipId>>,
    claimed: HashSet<RelationshipId>,
}

impl RelationshipMatcher {
    fn new(existing: &Diagram, fold: &dyn Fn(&str) -> String) -> Self {
        let len = existing.relationships.len();
        let mut by_name: HashMap<RelNameKey, VecDeque<RelationshipId>> =
            HashMap::with_capacity(len);
        let mut by_struct: HashMap<RelStructKey, VecDeque<RelationshipId>> =
            HashMap::with_capacity(len);
        for (&rid, r) in &existing.relationships {
            if let Some(name) = &r.constraint_name {
                by_name
                    .entry((r.source_entity, r.target_entity, r.kind, fold(name)))
                    .or_default()
                    .push_back(rid);
            }
            by_struct
                .entry((
                    r.source_entity,
                    r.target_entity,
                    r.kind,
                    r.column_pairs.clone(),
                ))
                .or_default()
                .push_back(rid);
        }
        Self {
            by_name,
            by_struct,
            claimed: HashSet::with_capacity(len),
        }
    }

    fn is_claimed(&self, id: &RelationshipId) -> bool {
        self.claimed.contains(id)
    }

    fn match_relationship(
        &mut self,
        target: &sqlly_diagram_model::Relationship,
        fold: &dyn Fn(&str) -> String,
    ) -> Option<RelationshipId> {
        if let Some(name) = &target.constraint_name
            && let Some(queue) = self.by_name.get_mut(&(
                target.source_entity,
                target.target_entity,
                target.kind,
                fold(name),
            ))
        {
            while let Some(rid) = queue.pop_front() {
                if self.claimed.insert(rid) {
                    return Some(rid);
                }
            }
        }
        let key = (
            target.source_entity,
            target.target_entity,
            target.kind,
            target.column_pairs.clone(),
        );
        if let Some(queue) = self.by_struct.get_mut(&key) {
            while let Some(rid) = queue.pop_front() {
                if self.claimed.insert(rid) {
                    return Some(rid);
                }
            }
        }
        None
    }
}
