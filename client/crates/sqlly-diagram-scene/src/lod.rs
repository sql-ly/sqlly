//! Zoom-based level-of-detail thresholds (Spec §9: "at low zoom hide row text
//! and show silhouette/title; preserve hit behavior").
//!
//! Every threshold compares against `Camera::zoom` with a plain `<`; at or
//! above the threshold the detail shows. Hit regions are indexed regardless of
//! LOD, so picking keeps working when drawing collapses.

/// Below this zoom, entity cards collapse to a header silhouette: column rows
/// are omitted from the draw list entirely (not merely blanked), so the card
/// reads as title + shape. Ports and badges are hidden with it.
///
/// 0.5 = half detail: a 200 px card renders 100 px tall, where 13 px row text
/// is no longer legible anyway.
pub const CARD_ROWS_MIN_ZOOM: f64 = 0.5;

/// Below this zoom, column ports are dropped from the draw list. Ports are
/// 6 px targets; at lower zoom they alias into noise and every card edge
/// looks like a comb.
pub const PORTS_MIN_ZOOM: f64 = 0.6;

/// Below this zoom, PK/FK/unique badge glyphs are dropped from column rows
/// (rows themselves still show until [`CARD_ROWS_MIN_ZOOM`]). The glyphs are
/// 8 px shapes; they smear below roughly three-quarters detail.
pub const BADGES_MIN_ZOOM: f64 = 0.75;

/// Below this zoom, edge cardinality labels ("1", "*") are dropped from edge
/// endpoints. Arrows stay: direction survives at every zoom.
pub const EDGE_LABELS_MIN_ZOOM: f64 = 0.75;

/// Below this zoom, the background grid is dropped (Spec §9 performance
/// design). The grid ladder coarsens with distance, but past this point the
/// dots stop carrying spatial information and only cost fill rate.
pub const GRID_MIN_ZOOM: f64 = 0.25;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thresholds_are_ordered_from_coarse_to_fine() {
        // Grid disappears first, then card rows, then ports, then the fine
        // detail (badges and edge labels). The order is part of the LOD
        // contract: ports must survive while rows still show (dragging edges
        // at mid zoom), and badges vanish no later than rows.
        const {
            assert!(GRID_MIN_ZOOM < CARD_ROWS_MIN_ZOOM);
            assert!(CARD_ROWS_MIN_ZOOM < PORTS_MIN_ZOOM);
            assert!(PORTS_MIN_ZOOM <= BADGES_MIN_ZOOM);
            assert!(BADGES_MIN_ZOOM <= EDGE_LABELS_MIN_ZOOM);
        }
    }

    #[test]
    fn thresholds_stay_inside_the_camera_clamp() {
        let thresholds = [
            GRID_MIN_ZOOM,
            CARD_ROWS_MIN_ZOOM,
            PORTS_MIN_ZOOM,
            BADGES_MIN_ZOOM,
            EDGE_LABELS_MIN_ZOOM,
        ];
        for &zoom in &thresholds {
            assert!(
                (sqlly_diagram_geometry::MIN_ZOOM..=sqlly_diagram_geometry::MAX_ZOOM)
                    .contains(&zoom),
                "LOD threshold {zoom} outside the camera clamp"
            );
        }
    }
}
