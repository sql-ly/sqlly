//! Hit testing with the Spec §9 priority: field ports > cards > edges > background.

use std::cmp::Reverse;

use crate::fixed::{Point, Rect};
use crate::spatial::{
    Region, RegionHandle, RegionKind, SpatialIndex, area_i128, same_kind_priority_key,
};

/// A hit result: the owner object plus the region that matched.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub struct Hit<T> {
    /// The diagram object hit.
    pub owner: T,
    /// The region's role (port, card or edge segment).
    pub kind: RegionKind,
    /// The region's handle.
    pub handle: RegionHandle,
}

/// Topmost object under a world-space point, honoring priority (ports over
/// cards over edges); within the same kind, higher `z_order` wins, then the
/// finest (smallest) region, then the lower owner id. `None` is the background.
pub fn hit_test<T: Copy + Ord>(index: &SpatialIndex<T>, point: Point) -> Option<Hit<T>> {
    for kind in [RegionKind::Port, RegionKind::Card, RegionKind::EdgeSegment] {
        if let Some(best) = index
            .query_kind_point_iter(kind, point)
            .min_by_key(|r| same_kind_priority_key(r))
        {
            return Some(region_to_hit(*best));
        }
    }
    None
}

/// Topmost object under a world-space point using a caller-provided z-order /
/// layer key `z_of` (higher values win within the same [`RegionKind`]).
///
/// Useful when stacking priority (such as `Note > Entity > Area` plus per-item
/// `z_order`) is resolved dynamically without re-inserting regions into the
/// spatial index.
pub fn hit_test_with_z<T, Z, F>(
    index: &SpatialIndex<T>,
    point: Point,
    mut z_of: F,
) -> Option<Hit<T>>
where
    T: Copy + Ord,
    Z: Ord,
    F: FnMut(&Region<T>) -> Z,
{
    for kind in [RegionKind::Port, RegionKind::Card, RegionKind::EdgeSegment] {
        if let Some(best) = index
            .query_kind_point_iter(kind, point)
            .min_by_key(|r| (Reverse(z_of(r)), area_i128(r.bounds), r.owner, r.handle))
        {
            return Some(region_to_hit(*best));
        }
    }
    None
}

/// All hits inside a world-space rect (marquee selection), sorted by the same
/// priority used by [`hit_test`].
pub fn hits_in_rect<T: Copy + Ord>(index: &SpatialIndex<T>, rect: Rect) -> Vec<Hit<T>> {
    index
        .query_rect(rect)
        .into_iter()
        .map(region_to_hit)
        .collect()
}

/// All hits inside a world-space rect ordered by [`RegionKind`] priority, then
/// highest caller-provided `z_of`, then finest region, then owner id.
pub fn hits_in_rect_with_z<T, Z, F>(index: &SpatialIndex<T>, rect: Rect, mut z_of: F) -> Vec<Hit<T>>
where
    T: Copy + Ord,
    Z: Ord,
    F: FnMut(&Region<T>) -> Z,
{
    let mut hits: Vec<Region<T>> = index.query_rect_iter(rect).copied().collect();
    hits.sort_unstable_by_key(|r| {
        (
            r.kind.rank(),
            Reverse(z_of(r)),
            area_i128(r.bounds),
            r.owner,
            r.handle,
        )
    });
    hits.into_iter().map(region_to_hit).collect()
}

fn region_to_hit<T>(r: Region<T>) -> Hit<T> {
    Hit {
        owner: r.owner,
        kind: r.kind,
        handle: r.handle,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixed::{Fixed, Size, UNITS_PER_PIXEL};

    fn px(v: i64) -> Fixed {
        Fixed::from_raw(v * UNITS_PER_PIXEL)
    }

    fn rect(x: i64, y: i64, w: i64, h: i64) -> Rect {
        Rect::new(Point::new(px(x), px(y)), Size::new(px(w), px(h)))
    }

    fn sample_index() -> SpatialIndex<&'static str> {
        let mut idx = SpatialIndex::new();
        // One card with a port on its top edge, and an edge segment crossing it.
        idx.insert("card-a", RegionKind::Card, rect(0, 0, 100, 60));
        idx.insert("port-a1", RegionKind::Port, rect(48, -2, 4, 4));
        idx.insert("edge-1", RegionKind::EdgeSegment, rect(0, 30, 140, 2));
        idx
    }

    #[test]
    fn ports_outrank_cards_outrank_edges() {
        let idx = sample_index();
        // Over the port: port wins over card and edge.
        assert_eq!(
            hit_test(&idx, Point::new(px(50), px(0))).unwrap().owner,
            "port-a1"
        );
        // On the card, away from the port and off the edge segment: card wins.
        assert_eq!(
            hit_test(&idx, Point::new(px(10), px(10))).unwrap().owner,
            "card-a"
        );
        // On the edge segment where it crosses the card: still the card.
        assert_eq!(
            hit_test(&idx, Point::new(px(20), px(31))).unwrap().owner,
            "card-a"
        );
        // On the edge segment outside the card: edge wins over background.
        assert_eq!(
            hit_test(&idx, Point::new(px(120), px(31))).unwrap().owner,
            "edge-1"
        );
        // Nothing there: background.
        assert!(hit_test(&idx, Point::new(px(200), px(200))).is_none());
    }

    #[test]
    fn finest_region_wins_within_priority() {
        let mut idx: SpatialIndex<u32> = SpatialIndex::new();
        idx.insert(1, RegionKind::Card, rect(0, 0, 100, 100));
        idx.insert(2, RegionKind::Card, rect(10, 10, 20, 20));
        assert_eq!(hit_test(&idx, Point::new(px(15), px(15))).unwrap().owner, 2);
    }

    #[test]
    fn marquee_orders_by_priority() {
        let idx = sample_index();
        let hits = hits_in_rect(&idx, rect(-10, -10, 200, 100));
        let owners: Vec<&str> = hits.iter().map(|h| h.owner).collect();
        assert_eq!(owners, vec!["port-a1", "card-a", "edge-1"]);
    }

    #[test]
    fn hit_test_with_z_prefers_note_over_entity_over_area_regardless_of_size() {
        #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
        enum Obj {
            Area(u32),
            Entity(u32),
            Note(u32),
            Port(u32),
        }

        let mut idx: SpatialIndex<Obj> = SpatialIndex::new();
        // Deliberately make the Note larger than the Entity and the Entity
        // larger than the Area so area-based picking would get the order backwards.
        idx.insert(Obj::Area(1), RegionKind::Card, rect(10, 10, 40, 40));
        idx.insert(Obj::Entity(1), RegionKind::Card, rect(0, 0, 100, 100));
        idx.insert(Obj::Note(1), RegionKind::Card, rect(-10, -10, 200, 200));
        idx.insert(Obj::Note(2), RegionKind::Card, rect(-20, -20, 240, 240));
        idx.insert(Obj::Port(1), RegionKind::Port, rect(28, 28, 4, 4));

        let z_of = |r: &Region<Obj>| match r.owner {
            Obj::Area(_) => (0u8, 0i32),
            Obj::Entity(_) => (1, 0),
            Obj::Note(id) => (2, id as i32), // Note(2) has higher z_order than Note(1)
            Obj::Port(_) => (0, 0),
        };

        // Outside the port: Note(2) wins over Note(1) > Entity(1) > Area(1).
        let top = hit_test_with_z(&idx, Point::new(px(15), px(15)), z_of).unwrap();
        assert_eq!(top.owner, Obj::Note(2));

        // On the port: Spec §9 port priority still beats cards regardless of z_of.
        let on_port = hit_test_with_z(&idx, Point::new(px(30), px(30)), z_of).unwrap();
        assert_eq!(on_port.owner, Obj::Port(1));

        // Marquee returns deterministic z-ordered sequence.
        let marquee = hits_in_rect_with_z(&idx, rect(-30, -30, 300, 300), z_of);
        let owners: Vec<Obj> = marquee.into_iter().map(|h| h.owner).collect();
        assert_eq!(
            owners,
            vec![
                Obj::Port(1),
                Obj::Note(2),
                Obj::Note(1),
                Obj::Entity(1),
                Obj::Area(1),
            ]
        );
    }

    #[test]
    fn hit_test_honors_stored_insert_with_z() {
        let mut idx: SpatialIndex<&'static str> = SpatialIndex::new();
        idx.insert_with_z("area", RegionKind::Card, rect(0, 0, 50, 50), 0);
        idx.insert_with_z("entity", RegionKind::Card, rect(0, 0, 100, 100), 10);
        idx.insert_with_z("note", RegionKind::Card, rect(0, 0, 150, 150), 20);

        assert_eq!(
            hit_test(&idx, Point::new(px(25), px(25))).unwrap().owner,
            "note"
        );
    }
}
