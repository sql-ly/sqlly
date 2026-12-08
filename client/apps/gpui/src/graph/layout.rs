//! Driving the force-directed layout from frames (features 10, 11).
//!
//! The simulation itself is `sqlly_intel::graph::view::layout` (pure,
//! deterministic, unit-tested). This file decides how much of it to run
//! before the first paint and per animation frame, so small graphs animate
//! smoothly and large ones stay responsive.

use sqlly_intel::graph::view::ForceLayout;

/// The view shows at most this many nodes; the rest of a huge result is
/// left out (with a note) rather than freezing the window.
pub const MAX_NODES: usize = 2_500;

/// Ticks to run before the first paint, so a new graph does not open as a
/// spiral and then explode outward.
pub fn warmup_ticks(nodes: usize) -> usize {
    match nodes {
        0..=200 => 120,
        201..=1000 => 60,
        _ => 25,
    }
}

/// Ticks per animation frame: more for small graphs (they are cheap and
/// settle visibly faster), fewer for large ones.
pub fn ticks_per_frame(nodes: usize) -> usize {
    match nodes {
        0..=150 => 4,
        151..=800 => 2,
        _ => 1,
    }
}

/// Advance one frame; returns whether another frame is needed.
pub fn step_frame(layout: &mut ForceLayout) -> bool {
    let n = ticks_per_frame(layout.len());
    for _ in 0..n {
        if !layout.tick() {
            return false;
        }
    }
    layout.is_running()
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_intel::graph::GraphResult;
    use sqlly_intel::graph::view::LayoutParams;

    #[test]
    fn budgets_shrink_with_size() {
        assert!(warmup_ticks(10) > warmup_ticks(2000));
        assert!(ticks_per_frame(10) > ticks_per_frame(2000));
    }

    #[test]
    fn frames_stop_when_the_layout_is_still() {
        let mut l = ForceLayout::new(LayoutParams::default(), 1);
        assert!(!step_frame(&mut l), "an empty layout needs no frames");
        let mut g = GraphResult::default();
        g.upsert_node(sqlly_intel::graph::GraphNode {
            id: "a".into(),
            labels: vec![],
            properties: Default::default(),
            rows: vec![],
        });
        l.sync(&g, None);
        let mut frames = 0;
        while step_frame(&mut l) {
            frames += 1;
            assert!(frames < 1000);
        }
    }
}
