//! What is on the canvas, resolved in one place.
//!
//! The model's `ViewFilters` is frozen this wave and only knows schemas, areas,
//! entities and the global relationship toggle. The scene-side additions —
//! entity-kind filtering and connected-neighborhood focus — live in
//! [`VisibilityOptions`] until a later wave moves them into the model. Every
//! caller funnels through [`effective_visibility`], so that move is a one-line
//! change inside this module and nothing outside it notices.
//!
//! Locking is carried alongside visibility because the same cache that answers
//! "is this drawn" also answers "may this move"; a locked entity is drawn and
//! hit like any other, it just never takes part in a move.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::hash::Hash;

use sqlly_diagram_model::{AreaId, Diagram, EntityId, RelationshipId, ViewFilters};

/// Scene-side visibility choices the model does not carry yet.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VisibilityOptions {
    /// Entity kinds shown; empty shows every kind.
    pub kinds: BTreeSet<sqlly_diagram_model::EntityKind>,
    /// When set, only the seeds and the neighborhood around them are shown.
    pub neighborhood: Option<Neighborhood>,
    /// Entities that draw normally but never move (drag, nudge, align,
    /// distribute all skip them).
    pub locked: BTreeSet<EntityId>,
}

/// A connected-neighborhood focus.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Neighborhood {
    /// The entities the focus is centered on.
    pub seeds: BTreeSet<EntityId>,
    /// How many relationship hops from a seed stay visible; `None` follows
    /// transitivity to the whole connected component.
    pub depth: Option<u32>,
}

/// The resolved answer for one document: what is hidden, and what is locked.
///
/// Everything not in a hidden set is visible. A hidden endpoint always hides
/// its relationships, and a hidden or collapsed-in area hides its members.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Visibility {
    /// Entities that are not drawn and not hit.
    pub hidden_entities: BTreeSet<EntityId>,
    /// Relationships that are not drawn and not hit.
    pub hidden_relationships: BTreeSet<RelationshipId>,
    /// Areas that are not drawn and not hit.
    pub hidden_areas: BTreeSet<AreaId>,
    /// Entities that draw but do not move.
    pub locked: BTreeSet<EntityId>,
}

impl Visibility {
    /// True when the entity is drawn and hit.
    pub fn entity_visible(&self, entity: EntityId) -> bool {
        !self.hidden_entities.contains(&entity)
    }

    /// True when the relationship is drawn and hit.
    pub fn relationship_visible(&self, relationship: RelationshipId) -> bool {
        !self.hidden_relationships.contains(&relationship)
    }

    /// True when the area is drawn and hit.
    pub fn area_visible(&self, area: AreaId) -> bool {
        !self.hidden_areas.contains(&area)
    }

    /// True when the entity may be moved by an interaction.
    pub fn is_locked(&self, entity: EntityId) -> bool {
        self.locked.contains(&entity)
    }
}

/// Membership lookup that avoids allocating a `HashSet` for small slices
/// (`len <= 8`) and upgrades to O(1) hashing for larger filter lists.
enum FilterLookup<'a, T> {
    Empty,
    Slice(&'a [T]),
    Set(HashSet<T>),
}

impl<'a, T: Copy + Eq + Hash> FilterLookup<'a, T> {
    fn from_slice(slice: &'a [T]) -> Self {
        if slice.is_empty() {
            FilterLookup::Empty
        } else if slice.len() <= 8 {
            FilterLookup::Slice(slice)
        } else {
            FilterLookup::Set(slice.iter().copied().collect())
        }
    }

    #[inline]
    fn is_empty(&self) -> bool {
        matches!(self, FilterLookup::Empty)
    }

    #[inline]
    fn contains(&self, value: &T) -> bool {
        match self {
            FilterLookup::Empty => false,
            FilterLookup::Slice(slice) => slice.contains(value),
            FilterLookup::Set(set) => set.contains(value),
        }
    }
}

/// Resolves the personal filters and the scene-side options into one
/// [`Visibility`]. This is the only place the rules live.
pub fn effective_visibility(
    diagram: &Diagram,
    filters: &ViewFilters,
    options: &VisibilityOptions,
) -> Visibility {
    let mut visibility = Visibility {
        locked: options.locked.clone(),
        ..Visibility::default()
    };

    let hidden_areas = FilterLookup::from_slice(&filters.hidden_areas);
    let hidden_entities = FilterLookup::from_slice(&filters.hidden_entities);
    let hidden_schemas = FilterLookup::from_slice(&filters.hidden_schemas);

    // Areas: hidden by the personal filter, or nested inside a collapsed one.
    if !diagram.areas.is_empty() {
        let any_collapsed = diagram.areas.values().any(|area| area.collapsed);
        if any_collapsed {
            let collapsed = collapsed_ancestors(diagram);
            for id in diagram.areas.keys() {
                if hidden_areas.contains(id) || collapsed.get(id).copied().unwrap_or(false) {
                    visibility.hidden_areas.insert(*id);
                }
            }
        } else if !hidden_areas.is_empty() {
            for id in diagram.areas.keys() {
                if hidden_areas.contains(id) {
                    visibility.hidden_areas.insert(*id);
                }
            }
        }
    }

    // Members of an explicitly hidden area go with it; collapsing an ancestor
    // folds in nested area frames without hiding member entities.
    let mut hidden_members: HashSet<EntityId> = HashSet::new();
    if !hidden_areas.is_empty() {
        for area in diagram.areas.values() {
            if hidden_areas.contains(&area.id) {
                hidden_members.extend(area.members.iter().copied());
            }
        }
    }

    let focus = options
        .neighborhood
        .as_ref()
        .map(|neighborhood| neighborhood_members(diagram, neighborhood));

    let may_hide_entities = !hidden_entities.is_empty()
        || !hidden_schemas.is_empty()
        || !options.kinds.is_empty()
        || !hidden_members.is_empty()
        || focus.is_some();

    if may_hide_entities {
        for (id, entity) in &diagram.entities {
            let hidden = hidden_entities.contains(id)
                || hidden_schemas.contains(&entity.schema)
                || (!options.kinds.is_empty() && !options.kinds.contains(&entity.kind))
                || (!hidden_members.is_empty() && hidden_members.contains(id))
                || focus.as_ref().is_some_and(|members| !members.contains(id));
            if hidden {
                visibility.hidden_entities.insert(*id);
            }
        }
    }

    if filters.hide_relationships {
        visibility
            .hidden_relationships
            .extend(diagram.relationships.keys().copied());
    } else if !visibility.hidden_entities.is_empty() {
        for (id, relationship) in &diagram.relationships {
            if visibility
                .hidden_entities
                .contains(&relationship.source_entity)
                || visibility
                    .hidden_entities
                    .contains(&relationship.target_entity)
            {
                visibility.hidden_relationships.insert(*id);
            }
        }
    }

    visibility
}

/// Memoizes `has_collapsed_ancestor` across all areas in a single O(A) pass.
/// Handles parent cycles safely and identically to the bounded walk.
fn collapsed_ancestors(diagram: &Diagram) -> HashMap<AreaId, bool> {
    let mut memo: HashMap<AreaId, bool> = HashMap::with_capacity(diagram.areas.len());
    let mut path: Vec<AreaId> = Vec::new();
    for (&id, area) in &diagram.areas {
        if memo.contains_key(&id) {
            continue;
        }
        path.clear();
        path.push(id);
        let mut current = area.parent;
        let result = loop {
            let Some(parent_id) = current else {
                break false;
            };
            let Some(parent) = diagram.areas.get(&parent_id) else {
                break false;
            };
            if parent.collapsed {
                break true;
            }
            if let Some(&known) = memo.get(&parent_id) {
                break known;
            }
            if path.contains(&parent_id) {
                // Every node in `path[1..]` was already verified not collapsed
                // when stepping to it; only `id` (`path[0]`) could be collapsed
                // if the cycle closed back onto `id`.
                break parent_id == id && area.collapsed;
            }
            path.push(parent_id);
            current = parent.parent;
        };
        for &node in &path {
            memo.insert(node, result);
        }
    }
    memo
}

/// Computes the nesting depth of every area in `diagram` in a single memoized
/// pass, clamped to `max_depth`. Handles parent cycles safely.
pub(crate) fn area_depths(diagram: &Diagram, max_depth: i32) -> HashMap<AreaId, i32> {
    let count = diagram.areas.len();
    let mut memo: HashMap<AreaId, i32> = HashMap::with_capacity(count);
    if count == 0 {
        return memo;
    }
    let cycle_depth = (count as i32).min(max_depth);
    let mut path: Vec<AreaId> = Vec::new();
    for (&id, area) in &diagram.areas {
        if memo.contains_key(&id) {
            continue;
        }
        if area.parent.is_none() {
            memo.insert(id, 0);
            continue;
        }
        path.clear();
        path.push(id);
        let mut current = area.parent;
        let (is_cycle, start_depth) = loop {
            let Some(parent_id) = current else {
                break (false, 0);
            };
            if let Some(&known) = memo.get(&parent_id) {
                break (false, known.saturating_add(1));
            }
            if path.contains(&parent_id) {
                break (true, cycle_depth);
            }
            match diagram.areas.get(&parent_id) {
                Some(parent) => {
                    path.push(parent_id);
                    current = parent.parent;
                }
                None => {
                    // Missing parent still contributes 1 step to its child.
                    break (false, 1);
                }
            }
        };
        if is_cycle {
            for &node in &path {
                memo.insert(node, cycle_depth);
            }
        } else {
            let mut d = start_depth;
            for &node in path.iter().rev() {
                memo.insert(node, d.min(max_depth));
                d = d.saturating_add(1);
            }
        }
    }
    memo
}

/// The seeds plus everything within `depth` relationship hops of them, over
/// the undirected relationship graph.
fn neighborhood_members(diagram: &Diagram, neighborhood: &Neighborhood) -> HashSet<EntityId> {
    if neighborhood.seeds.is_empty() {
        return HashSet::new();
    }
    if neighborhood.depth == Some(0) {
        return neighborhood.seeds.iter().copied().collect();
    }

    let mut adjacency: HashMap<EntityId, Vec<EntityId>> =
        HashMap::with_capacity(diagram.entities.len().min(diagram.relationships.len() * 2));
    for relationship in diagram.relationships.values() {
        if relationship.source_entity == relationship.target_entity {
            continue;
        }
        adjacency
            .entry(relationship.source_entity)
            .or_default()
            .push(relationship.target_entity);
        adjacency
            .entry(relationship.target_entity)
            .or_default()
            .push(relationship.source_entity);
    }

    let mut members: HashSet<EntityId> = neighborhood.seeds.iter().copied().collect();
    let mut queue: VecDeque<(EntityId, u32)> =
        neighborhood.seeds.iter().map(|seed| (*seed, 0)).collect();
    while let Some((entity, hops)) = queue.pop_front() {
        if neighborhood.depth.is_some_and(|max| hops >= max) {
            continue;
        }
        for neighbor in adjacency.get(&entity).into_iter().flatten() {
            if members.insert(*neighbor) {
                queue.push_back((*neighbor, hops + 1));
            }
        }
    }
    members
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testfix::{Fixture, uuid};
    use sqlly_diagram_model::{
        Cardinality, EntityKind, Provenance, Relationship, RelationshipKind,
    };
    use std::collections::BTreeMap;

    /// Adds a third entity linked to `users`, plus a dangling relationship.
    fn linked_fixture() -> (
        Fixture,
        sqlly_diagram_model::Diagram,
        EntityId,
        RelationshipId,
    ) {
        let (f, mut diagram) = Fixture::build();
        let extra = EntityId::new(uuid(40));
        diagram.entities.insert(
            extra,
            sqlly_diagram_model::Entity {
                id: extra,
                schema: f.schema,
                kind: EntityKind::View,
                name: "user_summary".into(),
                columns: Vec::new(),
                column_data: BTreeMap::new(),
                constraints: BTreeMap::new(),
                indexes: BTreeMap::new(),
                comment: None,
                definition: None,
                source_identity: None,
            },
        );
        let link = RelationshipId::new(uuid(41));
        diagram.relationships.insert(
            link,
            Relationship {
                id: link,
                source_entity: extra,
                target_entity: f.users,
                column_pairs: Vec::new(),
                kind: RelationshipKind::Dependency,
                cardinality: Cardinality::ManyToOne,
                on_delete: None,
                on_update: None,
                provenance: Provenance::UserCreated,
                constraint_name: None,
            },
        );
        (f, diagram, extra, link)
    }

    #[test]
    fn default_options_show_everything() {
        let (f, diagram, ..) = linked_fixture();
        let visibility = effective_visibility(
            &diagram,
            &ViewFilters::default(),
            &VisibilityOptions::default(),
        );
        assert!(visibility.entity_visible(f.users));
        assert!(visibility.entity_visible(f.orders));
        assert!(visibility.area_visible(f.area));
    }

    #[test]
    fn kind_filter_hides_entities_and_their_relationships() {
        let (f, diagram, extra, link) = linked_fixture();
        let options = VisibilityOptions {
            kinds: BTreeSet::from([EntityKind::Table]),
            ..VisibilityOptions::default()
        };
        let visibility = effective_visibility(&diagram, &ViewFilters::default(), &options);
        assert!(visibility.entity_visible(f.users), "tables stay");
        assert!(
            !visibility.entity_visible(extra),
            "the view is filtered out"
        );
        assert!(
            !visibility.relationship_visible(link),
            "a relationship with a filtered endpoint is not drawn"
        );
        assert!(
            visibility.relationship_visible(f.rel),
            "table-to-table stays"
        );
    }

    #[test]
    fn neighborhood_focus_keeps_only_the_connected_hops() {
        let (f, diagram, extra, link) = linked_fixture();
        let options = VisibilityOptions {
            neighborhood: Some(Neighborhood {
                seeds: BTreeSet::from([f.users]),
                depth: Some(1),
            }),
            ..VisibilityOptions::default()
        };
        let visibility = effective_visibility(&diagram, &ViewFilters::default(), &options);
        assert!(visibility.entity_visible(f.users));
        assert!(
            visibility.entity_visible(f.orders),
            "orders is one hop away"
        );
        assert!(visibility.entity_visible(extra), "the view is one hop away");
        assert!(visibility.relationship_visible(link));

        // Zero hops: the seed alone, and both relationships lose an endpoint.
        let seed_only = VisibilityOptions {
            neighborhood: Some(Neighborhood {
                seeds: BTreeSet::from([f.users]),
                depth: Some(0),
            }),
            ..VisibilityOptions::default()
        };
        let visibility = effective_visibility(&diagram, &ViewFilters::default(), &seed_only);
        assert!(visibility.entity_visible(f.users));
        assert!(!visibility.entity_visible(f.orders));
        assert!(!visibility.relationship_visible(f.rel));
    }

    #[test]
    fn neighborhood_without_depth_follows_transitivity() {
        let (f, diagram, extra, ..) = linked_fixture();
        // `extra` is only reachable through `users`; unlimited depth finds it.
        let options = VisibilityOptions {
            neighborhood: Some(Neighborhood {
                seeds: BTreeSet::from([f.orders]),
                depth: None,
            }),
            ..VisibilityOptions::default()
        };
        let visibility = effective_visibility(&diagram, &ViewFilters::default(), &options);
        assert!(visibility.entity_visible(f.users));
        assert!(visibility.entity_visible(extra));
    }

    #[test]
    fn locked_entities_stay_visible() {
        let (f, diagram, ..) = linked_fixture();
        let options = VisibilityOptions {
            locked: BTreeSet::from([f.users]),
            ..VisibilityOptions::default()
        };
        let visibility = effective_visibility(&diagram, &ViewFilters::default(), &options);
        assert!(visibility.entity_visible(f.users));
        assert!(visibility.is_locked(f.users));
        assert!(!visibility.is_locked(f.orders));
    }

    #[test]
    fn collapsed_area_folds_in_its_children_only() {
        let (f, mut diagram) = Fixture::build();
        let child = AreaId::new(uuid(50));
        diagram.areas.insert(
            child,
            sqlly_diagram_model::Area {
                id: child,
                parent: Some(f.area),
                name: "Nested".into(),
                color: sqlly_diagram_model::Rgba8::NEUTRAL,
                members: vec![f.users],
                rect: diagram.areas[&f.area].rect,
                collapsed: false,
            },
        );
        let open = effective_visibility(
            &diagram,
            &ViewFilters::default(),
            &VisibilityOptions::default(),
        );
        assert!(open.area_visible(child));

        diagram
            .areas
            .get_mut(&f.area)
            .expect("fixture area")
            .collapsed = true;
        let folded = effective_visibility(
            &diagram,
            &ViewFilters::default(),
            &VisibilityOptions::default(),
        );
        assert!(
            folded.area_visible(f.area),
            "the collapsed area itself stays"
        );
        assert!(!folded.area_visible(child), "its nested area is folded in");
        assert!(
            folded.entity_visible(f.users),
            "members are not hidden by a collapse"
        );
    }

    #[test]
    fn memoized_area_depths_handles_nesting_missing_parents_and_cycles() {
        let (f, mut diagram) = Fixture::build();
        let child = AreaId::new(uuid(51));
        let grandchild = AreaId::new(uuid(52));
        let dangling = AreaId::new(uuid(53));
        let missing = AreaId::new(uuid(54));
        let base_rect = diagram.areas[&f.area].rect;
        for (id, parent) in [
            (child, Some(f.area)),
            (grandchild, Some(child)),
            (dangling, Some(missing)),
        ] {
            diagram.areas.insert(
                id,
                sqlly_diagram_model::Area {
                    id,
                    parent,
                    name: "A".into(),
                    color: sqlly_diagram_model::Rgba8::NEUTRAL,
                    members: Vec::new(),
                    rect: base_rect,
                    collapsed: false,
                },
            );
        }
        let depths = area_depths(&diagram, 999);
        assert_eq!(depths[&f.area], 0);
        assert_eq!(depths[&child], 1);
        assert_eq!(depths[&grandchild], 2);
        assert_eq!(depths[&dangling], 1);
    }
}
