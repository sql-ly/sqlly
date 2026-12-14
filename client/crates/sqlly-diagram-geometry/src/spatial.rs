//! World-space spatial index over `rstar` for hit testing and routing obstacles.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};

use rstar::{AABB, Envelope, RTree, RTreeObject, SelectionFunction};

use crate::fixed::{Point, Rect};

/// Fast deterministic hasher specialized for `RegionHandle(u64)`.
/// Never exposed to iteration order; eliminates SipHash overhead on insert/remove.
#[derive(Default)]
struct HandleHasher(u64);

impl Hasher for HandleHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0.rotate_left(5) ^ u64::from(b)).wrapping_mul(0x517c_c1b7_2722_0a95);
        }
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.0 = i.wrapping_mul(0x517c_c1b7_2722_0a95);
    }
}

type HandleMap<V> = HashMap<RegionHandle, V, BuildHasherDefault<HandleHasher>>;

/// Stable handle for one region inside a [`SpatialIndex`]. Handles are unique
/// per index, so removal by handle is exact even when regions overlap.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct RegionHandle(u64);

impl RegionHandle {
    /// The underlying counter value.
    pub const fn raw(self) -> u64 {
        self.0
    }
}

/// What a region stands in for. Hit-test priority follows the declaration
/// order: `Port` before `Card` before `EdgeSegment` (Spec §9: field ports >
/// cards > edges > background).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub enum RegionKind {
    /// A field port on a card edge.
    Port,
    /// A card (entity, note, area label) body.
    Card,
    /// A hit region around one polyline segment of an edge.
    EdgeSegment,
}

impl RegionKind {
    /// Priority rank: lower ranks win hit tests.
    pub const fn rank(self) -> u8 {
        match self {
            RegionKind::Port => 0,
            RegionKind::Card => 1,
            RegionKind::EdgeSegment => 2,
        }
    }
}

/// One indexed region: `owner` is the diagram object (node, edge, port) the
/// region belongs to; equality for removal is by [`RegionHandle`] only.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Region<T> {
    /// Unique handle assigned on insert.
    pub handle: RegionHandle,
    /// The diagram object this region belongs to.
    pub owner: T,
    /// The region's role.
    pub kind: RegionKind,
    /// World-space bounds.
    pub bounds: Rect,
    /// Stacking order within the same [`RegionKind`]: higher values win hit
    /// tests (for example `Note > Entity > Area`). Defaults to `0` when inserted
    /// via [`SpatialIndex::insert`].
    pub z_order: i32,
}

impl<T> RTreeObject for Region<T> {
    type Envelope = AABB<[f64; 2]>;

    fn envelope(&self) -> Self::Envelope {
        AABB::from_corners(
            [self.bounds.min_x().to_f64(), self.bounds.min_y().to_f64()],
            [self.bounds.max_x().to_f64(), self.bounds.max_y().to_f64()],
        )
    }
}

/// Incremental R-tree over world-space regions, partitioned internally by
/// [`RegionKind`] (`ports`, `cards`, `edges`) so kind-filtered queries such as
/// [`SpatialIndex::card_obstacles`] and prioritized [`crate::hit::hit_test`]
/// only touch the relevant subtree(s).
///
/// Coordinates are 1/16 px fixed point; envelopes convert to f64 exactly
/// (`i64` fixed values within `MAX_COORD_LOGICAL` fit in `f64`), so queries
/// and inserts agree with `Rect` math.
///
/// Insert and remove are incremental; the tree rebalances on modification, and
/// there is no per-frame rebuild (Spec §9 performance design).
pub struct SpatialIndex<T> {
    ports: RTree<Region<T>>,
    cards: RTree<Region<T>>,
    edges: RTree<Region<T>>,
    /// Exact kind and AABB stored per live handle so `remove` targets the one
    /// matching tree and prunes R-tree subtrees in O(log N). Never iterated, so
    /// all query results remain 100% deterministic.
    envelopes: HandleMap<(RegionKind, AABB<[f64; 2]>)>,
    next_handle: u64,
}

impl<T: Copy + Ord> Default for SpatialIndex<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T: Copy + Ord> SpatialIndex<T> {
    /// An empty index.
    pub fn new() -> Self {
        SpatialIndex {
            ports: RTree::new(),
            cards: RTree::new(),
            edges: RTree::new(),
            envelopes: HandleMap::default(),
            next_handle: 0,
        }
    }

    /// Builds a spatial index from an iterator of `(owner, kind, bounds)` with
    /// default `z_order = 0`, using `rstar`'s STR bulk-loading algorithm for
    /// each partitioned R-tree.
    pub fn bulk_load<I: IntoIterator<Item = (T, RegionKind, Rect)>>(items: I) -> Self {
        Self::bulk_load_with_z(
            items
                .into_iter()
                .map(|(owner, kind, bounds)| (owner, kind, bounds, 0)),
        )
    }

    /// Builds a spatial index from an iterator of `(owner, kind, bounds, z_order)`
    /// using `rstar`'s STR bulk-loading algorithm for each partitioned R-tree.
    pub fn bulk_load_with_z<I: IntoIterator<Item = (T, RegionKind, Rect, i32)>>(items: I) -> Self {
        let mut idx = Self::new();
        idx.replace_bulk_with_z(items);
        idx
    }

    /// Replaces all regions in the index using STR bulk loading (default
    /// `z_order = 0`), preserving monotonic handle assignment.
    pub fn replace_bulk<I: IntoIterator<Item = (T, RegionKind, Rect)>>(&mut self, items: I) {
        self.replace_bulk_with_z(
            items
                .into_iter()
                .map(|(owner, kind, bounds)| (owner, kind, bounds, 0)),
        );
    }

    /// Replaces all regions in the index using STR bulk loading with explicit
    /// `z_order`, preserving monotonic handle assignment.
    pub fn replace_bulk_with_z<I: IntoIterator<Item = (T, RegionKind, Rect, i32)>>(
        &mut self,
        items: I,
    ) {
        let iter = items.into_iter();
        let (lower, _) = iter.size_hint();
        let mut port_vec = Vec::new();
        let mut card_vec = Vec::new();
        let mut edge_vec = Vec::new();
        self.envelopes.clear();
        self.envelopes.reserve(lower);

        for (owner, kind, bounds, z_order) in iter {
            let handle = RegionHandle(self.next_handle);
            self.next_handle += 1;
            let region = Region {
                handle,
                owner,
                kind,
                bounds,
                z_order,
            };
            self.envelopes.insert(handle, (kind, region.envelope()));
            match kind {
                RegionKind::Port => port_vec.push(region),
                RegionKind::Card => card_vec.push(region),
                RegionKind::EdgeSegment => edge_vec.push(region),
            }
        }

        self.ports = RTree::bulk_load(port_vec);
        self.cards = RTree::bulk_load(card_vec);
        self.edges = RTree::bulk_load(edge_vec);
    }

    /// Number of indexed regions.
    pub fn len(&self) -> usize {
        self.ports.size() + self.cards.size() + self.edges.size()
    }

    /// True when nothing is indexed.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline]
    fn tree_for(&self, kind: RegionKind) -> &RTree<Region<T>> {
        match kind {
            RegionKind::Port => &self.ports,
            RegionKind::Card => &self.cards,
            RegionKind::EdgeSegment => &self.edges,
        }
    }

    #[inline]
    fn tree_for_mut(&mut self, kind: RegionKind) -> &mut RTree<Region<T>> {
        match kind {
            RegionKind::Port => &mut self.ports,
            RegionKind::Card => &mut self.cards,
            RegionKind::EdgeSegment => &mut self.edges,
        }
    }

    /// Inserts a region with default `z_order = 0` and returns its handle.
    pub fn insert(&mut self, owner: T, kind: RegionKind, bounds: Rect) -> RegionHandle {
        self.insert_with_z(owner, kind, bounds, 0)
    }

    /// Inserts a region with an explicit stacking order `z_order` (higher
    /// values win hit tests within the same [`RegionKind`]) and returns its
    /// handle.
    pub fn insert_with_z(
        &mut self,
        owner: T,
        kind: RegionKind,
        bounds: Rect,
        z_order: i32,
    ) -> RegionHandle {
        let handle = RegionHandle(self.next_handle);
        self.next_handle += 1;
        let region = Region {
            handle,
            owner,
            kind,
            bounds,
            z_order,
        };
        let env = region.envelope();
        self.envelopes.insert(handle, (kind, env));
        self.tree_for_mut(kind).insert(region);
        handle
    }

    /// Removes the region with `handle`; true when it was present.
    ///
    /// Uses the cached kind and bounding envelope to prune R-tree branches that
    /// cannot contain the target handle.
    pub fn remove(&mut self, handle: RegionHandle) -> bool {
        let Some((kind, envelope)) = self.envelopes.remove(&handle) else {
            return false;
        };
        self.tree_for_mut(kind)
            .remove_with_selection_function(SelectByHandle { handle, envelope })
            .is_some()
    }

    /// Drops all regions.
    pub fn clear(&mut self) {
        self.ports = RTree::new();
        self.cards = RTree::new();
        self.edges = RTree::new();
        self.envelopes.clear();
    }

    /// All regions in deterministic order (kind rank, z_order, area, owner, handle).
    pub fn regions(&self) -> Vec<Region<T>> {
        let mut regions: Vec<Region<T>> = Vec::with_capacity(self.len());
        regions.extend(self.ports.iter().copied());
        let p_end = regions.len();
        regions[..p_end].sort_unstable_by_key(same_kind_priority_key);

        regions.extend(self.cards.iter().copied());
        let c_end = regions.len();
        regions[p_end..c_end].sort_unstable_by_key(same_kind_priority_key);

        regions.extend(self.edges.iter().copied());
        regions[c_end..].sort_unstable_by_key(same_kind_priority_key);
        regions
    }

    /// Unsorted iterator over all regions containing `point` (boundary inclusive).
    pub fn query_point_iter(&self, point: Point) -> impl Iterator<Item = &Region<T>> {
        let env = point_aabb(point);
        self.ports
            .locate_in_envelope_intersecting(env)
            .chain(self.cards.locate_in_envelope_intersecting(env))
            .chain(self.edges.locate_in_envelope_intersecting(env))
    }

    /// Unsorted iterator over all regions intersecting `rect` (boundary inclusive).
    pub fn query_rect_iter(&self, rect: Rect) -> impl Iterator<Item = &Region<T>> {
        let env = rect_aabb(rect);
        self.ports
            .locate_in_envelope_intersecting(env)
            .chain(self.cards.locate_in_envelope_intersecting(env))
            .chain(self.edges.locate_in_envelope_intersecting(env))
    }

    /// Unsorted iterator over regions of `kind` intersecting `rect` (boundary inclusive).
    pub fn query_kind_rect_iter(
        &self,
        kind: RegionKind,
        rect: Rect,
    ) -> impl Iterator<Item = &Region<T>> {
        self.tree_for(kind)
            .locate_in_envelope_intersecting(rect_aabb(rect))
    }

    /// Unsorted iterator over regions of `kind` containing `point` (boundary inclusive).
    pub fn query_kind_point_iter(
        &self,
        kind: RegionKind,
        point: Point,
    ) -> impl Iterator<Item = &Region<T>> {
        self.tree_for(kind)
            .locate_in_envelope_intersecting(point_aabb(point))
    }

    /// Regions whose bounds intersect `rect` (boundary inclusive), sorted by
    /// hit priority.
    pub fn query_rect(&self, rect: Rect) -> Vec<Region<T>> {
        let env = rect_aabb(rect);
        let mut hits: Vec<Region<T>> = Vec::new();
        hits.extend(self.ports.locate_in_envelope_intersecting(env).copied());
        let p_end = hits.len();
        hits[..p_end].sort_unstable_by_key(same_kind_priority_key);

        hits.extend(self.cards.locate_in_envelope_intersecting(env).copied());
        let c_end = hits.len();
        hits[p_end..c_end].sort_unstable_by_key(same_kind_priority_key);

        hits.extend(self.edges.locate_in_envelope_intersecting(env).copied());
        hits[c_end..].sort_unstable_by_key(same_kind_priority_key);
        hits
    }

    /// Regions containing `point` (boundary inclusive), sorted by hit priority.
    pub fn query_point(&self, p: Point) -> Vec<Region<T>> {
        let env = point_aabb(p);
        let mut hits: Vec<Region<T>> = Vec::new();
        hits.extend(self.ports.locate_in_envelope_intersecting(env).copied());
        let p_end = hits.len();
        hits[..p_end].sort_unstable_by_key(same_kind_priority_key);

        hits.extend(self.cards.locate_in_envelope_intersecting(env).copied());
        let c_end = hits.len();
        hits[p_end..c_end].sort_unstable_by_key(same_kind_priority_key);

        hits.extend(self.edges.locate_in_envelope_intersecting(env).copied());
        hits[c_end..].sort_unstable_by_key(same_kind_priority_key);
        hits
    }

    /// Card bounds intersecting `corridor`, deduplicated and sorted, for use as
    /// routing obstacles. Edge-segment and port regions are not obstacles.
    pub fn card_obstacles(&self, corridor: Rect) -> Vec<Rect> {
        let mut rects: Vec<Rect> = self
            .cards
            .locate_in_envelope_intersecting(rect_aabb(corridor))
            .map(|r| r.bounds)
            .collect();
        rects.sort_unstable_by_key(|r| (r.min_x(), r.min_y(), r.max_x(), r.max_y()));
        rects.dedup();
        rects
    }
}

#[inline]
fn rect_aabb(rect: Rect) -> AABB<[f64; 2]> {
    AABB::from_corners(
        [rect.min_x().to_f64(), rect.min_y().to_f64()],
        [rect.max_x().to_f64(), rect.max_y().to_f64()],
    )
}

#[inline]
fn point_aabb(p: Point) -> AABB<[f64; 2]> {
    AABB::from_point([p.x.to_f64(), p.y.to_f64()])
}

impl<T: Copy + Ord> core::fmt::Debug for SpatialIndex<T> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SpatialIndex")
            .field("len", &self.len())
            .finish()
    }
}

/// Selects the one region carrying a handle, pruning any parent subtree whose
/// bounding box does not contain the target region's exact envelope.
struct SelectByHandle {
    handle: RegionHandle,
    envelope: AABB<[f64; 2]>,
}

impl<T> SelectionFunction<Region<T>> for SelectByHandle {
    fn should_unpack_parent(&self, parent_envelope: &AABB<[f64; 2]>) -> bool {
        parent_envelope.contains_envelope(&self.envelope)
    }

    fn should_unpack_leaf(&self, leaf: &Region<T>) -> bool {
        leaf.handle == self.handle
    }
}

/// Sort key within a single [`RegionKind`]: highest `z_order`, then the finest
/// (smallest) region, then owner id, then insertion order.
#[inline]
pub(crate) fn same_kind_priority_key<T: Copy + Ord>(
    r: &Region<T>,
) -> (Reverse<i32>, i128, T, RegionHandle) {
    (Reverse(r.z_order), area_i128(r.bounds), r.owner, r.handle)
}

/// Area in raw square units as i128 (raw values are bounded, products fit).
#[inline]
pub(crate) fn area_i128(r: Rect) -> i128 {
    (r.width().raw() as i128).abs() * (r.height().raw() as i128).abs()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixed::{Fixed, Point, Size, UNITS_PER_PIXEL};

    fn px(v: i64) -> Fixed {
        Fixed::from_raw(v * UNITS_PER_PIXEL)
    }

    fn rect(x: i64, y: i64, w: i64, h: i64) -> Rect {
        Rect::new(Point::new(px(x), px(y)), Size::new(px(w), px(h)))
    }

    #[test]
    fn insert_remove_roundtrip() {
        let mut idx = SpatialIndex::new();
        let h1 = idx.insert(1u32, RegionKind::Card, rect(0, 0, 10, 10));
        let _h2 = idx.insert(2u32, RegionKind::Card, rect(5, 5, 10, 10));
        assert_eq!(idx.len(), 2);
        assert!(idx.remove(h1));
        assert!(!idx.remove(h1));
        assert_eq!(idx.len(), 1);
        let regions = idx.query_rect(rect(0, 0, 20, 20));
        assert_eq!(regions.len(), 1);
        assert_eq!(regions[0].owner, 2);
    }

    #[test]
    fn queries_respect_boundaries() {
        let mut idx: SpatialIndex<u32> = SpatialIndex::new();
        idx.insert(1, RegionKind::Card, rect(10, 10, 5, 5));
        assert!(idx.query_point(Point::new(px(15), px(15))).len() == 1);
        assert!(idx.query_point(Point::new(px(16), px(15))).is_empty());
        assert!(idx.query_rect(rect(0, 0, 100, 9)).is_empty());
        assert_eq!(idx.query_rect(rect(0, 0, 15, 15)).len(), 1);
    }

    #[test]
    fn card_obstacles_filter_kinds() {
        let mut idx: SpatialIndex<u32> = SpatialIndex::new();
        idx.insert(1, RegionKind::Card, rect(0, 0, 10, 10));
        idx.insert(2, RegionKind::EdgeSegment, rect(0, 0, 50, 2));
        idx.insert(3, RegionKind::Port, rect(0, 0, 2, 2));
        let obstacles = idx.card_obstacles(rect(0, 0, 100, 100));
        assert_eq!(obstacles, vec![rect(0, 0, 10, 10)]);
    }

    #[test]
    fn remove_prunes_by_envelope_and_keeps_map_in_sync() {
        let mut idx: SpatialIndex<u32> = SpatialIndex::new();
        let mut handles = Vec::new();
        for i in 0..200u32 {
            let x = (i as i64) * 50;
            handles.push(idx.insert(i, RegionKind::Card, rect(x, 0, 20, 20)));
        }
        assert_eq!(idx.len(), 200);
        assert_eq!(idx.envelopes.len(), 200);

        // Verify SelectByHandle prunes parent envelopes that do not enclose the target.
        let target_h = handles[100];
        let (target_kind, target_env) = idx.envelopes[&target_h];
        assert_eq!(target_kind, RegionKind::Card);
        let sel = SelectByHandle {
            handle: target_h,
            envelope: target_env,
        };
        let disjoint_parent = AABB::from_corners([0.0, 0.0], [1000.0, 100.0]);
        let enclosing_parent = AABB::from_corners([4000.0, -10.0], [6000.0, 100.0]);
        assert!(
            !<SelectByHandle as SelectionFunction<Region<u32>>>::should_unpack_parent(
                &sel,
                &disjoint_parent,
            )
        );
        assert!(
            <SelectByHandle as SelectionFunction<Region<u32>>>::should_unpack_parent(
                &sel,
                &enclosing_parent,
            )
        );

        // Remove every even handle and confirm exact membership & envelope map sync.
        for (i, &h) in handles.iter().enumerate() {
            if i % 2 == 0 {
                assert!(idx.remove(h));
                assert!(!idx.remove(h));
            }
        }
        assert_eq!(idx.len(), 100);
        assert_eq!(idx.envelopes.len(), 100);
        for (i, _) in handles.iter().enumerate() {
            let x = (i as i64) * 50 + 10;
            let hits = idx.query_point(Point::new(px(x), px(10)));
            if i % 2 == 0 {
                assert!(hits.is_empty(), "removed region {i} should not be found");
            } else {
                assert_eq!(hits.len(), 1);
                assert_eq!(hits[0].owner, i as u32);
            }
        }

        idx.clear();
        assert!(idx.is_empty());
        assert!(idx.envelopes.is_empty());
    }

    #[test]
    fn insert_with_z_orders_overlapping_cards_by_z_order() {
        let mut idx: SpatialIndex<&'static str> = SpatialIndex::new();
        // Area is small, Entity is medium, Note is largest: without z_order,
        // smallest area ("area") would win; with z_order, Note > Entity > Area.
        idx.insert_with_z("area", RegionKind::Card, rect(0, 0, 40, 40), 10);
        idx.insert_with_z("entity", RegionKind::Card, rect(0, 0, 80, 80), 20);
        idx.insert_with_z("note", RegionKind::Card, rect(0, 0, 120, 120), 30);

        let hits = idx.query_point(Point::new(px(20), px(20)));
        let owners: Vec<&str> = hits.iter().map(|r| r.owner).collect();
        assert_eq!(owners, vec!["note", "entity", "area"]);
    }

    #[test]
    fn bulk_load_and_iterators_match_incremental_index() {
        let items = vec![
            (1u32, RegionKind::Card, rect(0, 0, 100, 60)),
            (2u32, RegionKind::Port, rect(48, -2, 4, 4)),
            (3u32, RegionKind::EdgeSegment, rect(0, 30, 140, 2)),
            (4u32, RegionKind::Card, rect(10, 10, 30, 30)),
        ];
        let mut inc = SpatialIndex::new();
        for &(owner, kind, bounds) in &items {
            inc.insert(owner, kind, bounds);
        }
        let mut bulk = SpatialIndex::bulk_load(items.iter().copied());
        assert_eq!(bulk.len(), inc.len());
        assert_eq!(bulk.regions(), inc.regions());

        let pt = Point::new(px(20), px(31));
        assert_eq!(bulk.query_point(pt), inc.query_point(pt));
        assert_eq!(bulk.query_kind_point_iter(RegionKind::Card, pt).count(), 2);
        assert_eq!(
            bulk.query_kind_point_iter(RegionKind::EdgeSegment, pt)
                .count(),
            1
        );
        assert_eq!(bulk.query_kind_point_iter(RegionKind::Port, pt).count(), 0);
        assert_eq!(bulk.query_point_iter(pt).count(), 3);

        let area = rect(-10, -10, 200, 100);
        assert_eq!(bulk.query_rect(area), inc.query_rect(area));
        assert_eq!(bulk.query_rect_iter(area).count(), 4);
        assert_eq!(bulk.query_kind_rect_iter(RegionKind::Card, area).count(), 2);
        assert_eq!(bulk.card_obstacles(area), inc.card_obstacles(area));

        // Remove works on bulk-loaded handles, and replace_bulk keeps handles monotonic.
        let h0 = bulk.regions()[0].handle;
        assert!(bulk.remove(h0));
        assert_eq!(bulk.len(), 3);
        bulk.replace_bulk(items);
        assert_eq!(bulk.len(), 4);
        assert!(bulk.regions().iter().all(|r| r.handle.raw() >= 4));
    }
}
