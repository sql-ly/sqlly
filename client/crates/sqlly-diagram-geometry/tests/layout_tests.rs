//! Layout tests from the Spec §14 geometry row: cycles, disconnected
//! components, self/parallel edges, dense diagrams, hidden/compact nodes,
//! locked nodes, deterministic layout, cancellation.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};

use proptest::prelude::*;
use sqlly_diagram_geometry::{
    Cancelled, Fixed, LayoutMode, LayoutOptions, Point, Rect, Size, UNITS_PER_PIXEL, layout,
};

fn px(v: i64) -> Size {
    Size::new(
        sqlly_diagram_geometry::Fixed::from_raw(v * UNITS_PER_PIXEL),
        sqlly_diagram_geometry::Fixed::from_raw((v / 2) * UNITS_PER_PIXEL),
    )
}

fn sizes(nodes: &[u32], w: i64) -> BTreeMap<u32, Size> {
    nodes.iter().map(|&n| (n, px(w))).collect()
}

fn opts() -> LayoutOptions<u32> {
    LayoutOptions::default()
}

/// Simple chain 0 -> 1 -> 2 -> 3.
fn chain_nodes() -> Vec<u32> {
    vec![0, 1, 2, 3]
}

#[test]
fn simple_chain_layers_top_to_bottom() {
    let nodes = chain_nodes();
    let edges = vec![(0, 1), (1, 2), (2, 3)];
    let out = layout(&nodes, &edges, &sizes(&nodes, 100), &opts(), &|_| true).unwrap();
    assert_eq!(out.len(), 4);
    assert!(out[&0].y < out[&1].y);
    assert!(out[&1].y < out[&2].y);
    assert!(out[&2].y < out[&3].y);
}

#[test]
fn cycle_members_all_get_positions() {
    // Pure cycle: every node is in one SCC.
    let nodes = vec![0u32, 1, 2];
    let edges = vec![(0, 1), (1, 2), (2, 0)];
    let out = layout(&nodes, &edges, &sizes(&nodes, 100), &opts(), &|_| true).unwrap();
    assert_eq!(out.len(), 3);
    // Spread over BFS distances from the lowest ID: distinct layers, no crash.
    let ys: BTreeSet<i64> = out.values().map(|p| p.y.raw()).collect();
    assert_eq!(ys.len(), 3);
    // Lowest ID is the BFS root, so it lands above the others.
    assert!(out[&0].y < out[&1].y);
}

#[test]
fn cycle_with_tail() {
    // 3 -> 0 -> 1 -> 2 -> 0 forms a cycle with an entry tail.
    let nodes = vec![0u32, 1, 2, 3];
    let edges = vec![(0, 1), (1, 2), (2, 0), (3, 0)];
    let out = layout(&nodes, &edges, &sizes(&nodes, 100), &opts(), &|_| true).unwrap();
    assert_eq!(out.len(), 4);
    assert!(out[&3].y < out[&0].y);
    assert!(out[&0].y < out[&1].y);
}

#[test]
fn cycle_feeding_downstream_node_preserves_layer_clearance() {
    // 3-node cycle 0 -> 1 -> 2 -> 0 feeding downstream node 2 -> 3.
    // Downstream node 3 must sit strictly below every node in the cycle with
    // full card height + layer_gap clearance.
    let nodes = vec![0u32, 1, 2, 3];
    let edges = vec![(0, 1), (1, 2), (2, 0), (2, 3)];
    let o = opts();
    let s = sizes(&nodes, 100);
    let out = layout(&nodes, &edges, &s, &o, &|_| true).unwrap();
    assert_eq!(out.len(), 4);
    no_overlaps(&nodes, &out, 100);

    let step = px(100).h + o.layer_gap;
    assert!(
        out[&1].y >= out[&0].y + step,
        "y(1)={:?} must clear y(0)={:?} + step={:?}",
        out[&1].y,
        out[&0].y,
        step
    );
    assert!(
        out[&2].y >= out[&1].y + step,
        "y(2)={:?} must clear y(1)={:?} + step={:?}",
        out[&2].y,
        out[&1].y,
        step
    );
    assert!(
        out[&3].y >= out[&2].y + step,
        "y(3)={:?} must clear y(2)={:?} + step={:?}",
        out[&3].y,
        out[&2].y,
        step
    );
}

#[test]
fn barycentric_ordering_reduces_crossings_on_crossed_dag() {
    // Classic crossed-edge DAG in a single component:
    // Layer 0: A=0, B=1. Layer 1: C=2, D=3, E=4.
    // Edges: A->D (0->3), B->C (1->2), A->E (0->4), B->E (1->4).
    // Initial ID order [C, D, E] crosses A->D and B->C; barycentric sweeps
    // must place D on the same side as A and C on the same side as B.
    let nodes = vec![0u32, 1, 2, 3, 4];
    let edges = vec![(0, 3), (1, 2), (0, 4), (1, 4)];
    let out = layout(&nodes, &edges, &sizes(&nodes, 100), &opts(), &|_| true).unwrap();
    assert_eq!(out[&0].y, out[&1].y, "A and B share layer 0");
    assert_eq!(out[&2].y, out[&3].y, "C and D share layer 1");
    assert!(out[&0].y < out[&2].y);
    let ab_order = out[&0].x < out[&1].x;
    let dc_order = out[&3].x < out[&2].x;
    assert_eq!(
        ab_order, dc_order,
        "A->D and B->C must not cross: A={:?}, B={:?}, C={:?}, D={:?}",
        out[&0], out[&1], out[&2], out[&3]
    );

    // 3-layer crossed DAG: root 0 -> A(1), 0 -> B(2), A(1) -> D(4), B(2) -> C(3).
    let nodes3 = vec![0u32, 1, 2, 3, 4];
    let edges3 = vec![(0, 1), (0, 2), (1, 4), (2, 3)];
    let out3 = layout(&nodes3, &edges3, &sizes(&nodes3, 100), &opts(), &|_| true).unwrap();
    assert_eq!(out3[&1].y, out3[&2].y);
    assert_eq!(out3[&3].y, out3[&4].y);
    assert_eq!(
        out3[&1].x < out3[&2].x,
        out3[&4].x < out3[&3].x,
        "A->D and B->C in 3-layer DAG must not cross"
    );
}

#[test]
fn hidden_pins_and_unknown_pins_do_not_leak_into_output() {
    let nodes = vec![0u32, 1, 2];
    let edges = vec![(0, 1), (1, 2)];
    let mut o = opts();
    // Node 1 is both hidden and pinned: must be excluded from output and
    // must not act as a phantom obstacle at the origin.
    o.hidden.insert(1);
    o.pins.insert(1, Point::ORIGIN);
    // Node 99 is pinned but absent from `nodes`: must not leak into output.
    o.pins.insert(99, Point::ORIGIN);
    // Node 2 is visible and pinned: must stay in output at its pinned position.
    let valid_pin = Point::new(
        Fixed::from_raw(500 * UNITS_PER_PIXEL),
        Fixed::from_raw(500 * UNITS_PER_PIXEL),
    );
    o.pins.insert(2, valid_pin);

    let out = layout(&nodes, &edges, &sizes(&nodes, 100), &o, &|_| true).unwrap();
    assert_eq!(out.len(), 2);
    assert!(out.contains_key(&0));
    assert_eq!(out.get(&2), Some(&valid_pin));
    assert!(!out.contains_key(&1), "hidden pinned node must not appear");
    assert!(
        !out.contains_key(&99),
        "unknown pinned node must not appear"
    );
}

#[test]
fn compact_grid_polls_cancellation_mid_layout() {
    let nodes: Vec<u32> = (0..25).collect();
    let mut o = opts();
    o.mode = LayoutMode::CompactGrid;

    let calls = Cell::new(0usize);
    // Allow initial stages (0.0 and 0.05) and a couple of grid placements,
    // then cancel before the grid finishes.
    let res = layout(&nodes, &[], &sizes(&nodes, 100), &o, &|_| {
        let c = calls.get() + 1;
        calls.set(c);
        c < 5
    });
    assert_eq!(res, Err(Cancelled));
    assert_eq!(
        calls.get(),
        5,
        "CompactGrid must stop promptly when progress returns false"
    );
}

#[test]
fn area_groups_pack_cohesively_without_overlap() {
    let nodes = vec![0u32, 1, 2, 3, 4, 5, 6];
    // Internal edges within group A {0, 2, 4}, within group B {1, 3, 5}, plus
    // a cross-group edge 0 -> 1 and an ungrouped node 6.
    let edges = vec![(0, 2), (2, 4), (1, 3), (3, 5), (0, 1)];
    let s = sizes(&nodes, 100);

    for mode in [LayoutMode::DependencyLayered, LayoutMode::CompactGrid] {
        let o = LayoutOptions {
            mode,
            ..LayoutOptions::default()
        }
        .with_groups(vec![vec![0, 2, 4], vec![1, 3, 5]]);

        let out = layout(&nodes, &edges, &s, &o, &|_| true).unwrap();
        assert_eq!(out.len(), nodes.len());
        no_overlaps(&nodes, &out, 100);

        let group_bbox = |members: &[u32]| {
            Rect::bounding_rect(members.iter().map(|n| Rect::new(out[n], s[n]))).unwrap()
        };
        let box_a = group_bbox(&[0, 2, 4]);
        let box_b = group_bbox(&[1, 3, 5]);
        let box_u = group_bbox(&[6]);
        assert!(
            !box_a.intersects(box_b),
            "mode {mode:?}: group A {box_a:?} and group B {box_b:?} must be disjoint"
        );
        assert!(
            !box_a.intersects(box_u) && !box_b.intersects(box_u),
            "mode {mode:?}: ungrouped node must not invade group bounding boxes"
        );

        if mode == LayoutMode::DependencyLayered {
            assert!(out[&0].y < out[&2].y && out[&2].y < out[&4].y);
            assert!(out[&1].y < out[&3].y && out[&3].y < out[&5].y);
        }

        // Input ordering of groups and members must not change output.
        let o_reordered = LayoutOptions {
            mode,
            ..LayoutOptions::default()
        }
        .with_groups(vec![vec![5, 1, 3], vec![4, 0, 2]]);
        let out_reordered = layout(&nodes, &edges, &s, &o_reordered, &|_| true).unwrap();
        assert_eq!(out, out_reordered);
    }
}

#[test]
fn disconnected_components_pack_without_overlap() {
    let nodes = vec![0u32, 1, 2, 3, 4, 5, 6, 7];
    let edges = vec![(0, 1), (2, 3), (4, 5), (6, 7)];
    let out = layout(&nodes, &edges, &sizes(&nodes, 100), &opts(), &|_| true).unwrap();
    no_overlaps(&nodes, &out, 100);
    // Every component is a chain of the same shape, packed side by side, so
    // all four chains start at the same y.
    assert_eq!(out[&0].y, out[&2].y);
    assert_eq!(out[&2].y, out[&4].y);
    assert_eq!(out[&4].y, out[&6].y);
    // ... and each chain steps down within itself.
    for k in 0..4 {
        assert!(out[&(2 * k)].y < out[&(2 * k + 1)].y);
    }
}

#[test]
fn self_and_parallel_edges_are_ignored_or_routed_later() {
    // Self-loops and exact duplicates must not break or bias layout. (A
    // reversed edge like (1, 0) is a genuine second edge and forms a cycle —
    // covered by the cycle tests.)
    let nodes = vec![0u32, 1, 2];
    let edges = vec![(0, 0), (0, 1), (0, 1), (1, 2), (2, 2)];
    let plain = vec![(0, 1), (1, 2)];
    let with_noise = layout(&nodes, &edges, &sizes(&nodes, 100), &opts(), &|_| true).unwrap();
    let without = layout(&nodes, &plain, &sizes(&nodes, 100), &opts(), &|_| true).unwrap();
    assert_eq!(with_noise, without);
}

#[test]
fn dense_diamond_layering() {
    // 0 feeds 1..=9 which all feed 10.
    let nodes: Vec<u32> = (0..11).collect();
    let mut edges: Vec<(u32, u32)> = (1..10).map(|n| (0, n)).collect();
    edges.extend((1..10).map(|n| (n, 10)));
    let out = layout(&nodes, &edges, &sizes(&nodes, 80), &opts(), &|_| true).unwrap();
    assert!(out[&0].y < out[&5].y);
    assert!(out[&5].y < out[&10].y);
    // Middle layer keeps x order stable and spaced.
    assert!(out[&1].x < out[&2].x);
    assert!(out[&8].x < out[&9].x);
}

#[test]
fn hidden_nodes_are_omitted_and_do_not_constrain() {
    let nodes = vec![0u32, 1, 2, 3];
    let edges = vec![(0, 1), (1, 2), (2, 3)];
    let mut o = opts();
    o.hidden.insert(1u32);
    let out = layout(&nodes, &edges, &sizes(&nodes, 100), &o, &|_| true).unwrap();
    assert_eq!(out.len(), 3);
    assert!(!out.contains_key(&1));
    // Edges touching the hidden node are dropped, so 2 -> 3 remains but 0 is
    // unconstrained (packed beside the {2, 3} component).
    assert!(out[&2].y < out[&3].y);
}

#[test]
fn compact_sizes_shrink_cells() {
    // Compact cards (half size) pack tighter than expanded ones.
    let nodes = vec![0u32, 1, 2, 3];
    let edges = vec![(0, 1), (0, 2), (0, 3)];
    let mut compact_sizes = sizes(&nodes, 100);
    for s in compact_sizes.values_mut() {
        *s = Size::new(s.w / 2, s.h / 2);
    }
    let full = layout(&nodes, &edges, &sizes(&nodes, 100), &opts(), &|_| true).unwrap();
    let compact = layout(&nodes, &edges, &compact_sizes, &opts(), &|_| true).unwrap();
    let width = |m: &BTreeMap<u32, Point>| {
        let xs: Vec<i64> = m.values().map(|p| p.x.raw()).collect();
        xs.iter().max().unwrap() - xs.iter().min().unwrap()
    };
    assert!(width(&compact) < width(&full));
}

#[test]
fn pinned_nodes_stay_put_and_others_avoid_them() {
    let nodes = vec![0u32, 1, 2, 3];
    let edges = vec![(0, 1), (1, 2), (2, 3)];
    let mut o = opts();
    let pin_pos = Point::new(
        sqlly_diagram_geometry::Fixed::from_raw(5_000 * UNITS_PER_PIXEL),
        sqlly_diagram_geometry::Fixed::from_raw(5_000 * UNITS_PER_PIXEL),
    );
    o.pins.insert(2u32, pin_pos);
    let out = layout(&nodes, &edges, &sizes(&nodes, 100), &o, &|_| true).unwrap();
    assert_eq!(out[&2], pin_pos, "pinned node must not move");
    // Free nodes are laid out in their own frame; none may overlap the pin.
    no_overlaps(&nodes, &out, 100);
}

#[test]
fn grid_mode_places_all_nodes() {
    let nodes: Vec<u32> = (0..7).collect();
    let mut o = opts();
    o.mode = LayoutMode::CompactGrid;
    let out = layout(&nodes, &[], &sizes(&nodes, 100), &o, &|_| true).unwrap();
    assert_eq!(out.len(), 7);
    // ID order fills rows left to right.
    assert!(out[&0].x < out[&1].x);
    assert!(out[&1].x < out[&2].x);
    assert_eq!(out[&2].y, out[&0].y);
}

#[test]
fn cancellation_yields_error() {
    let nodes = chain_nodes();
    let edges = vec![(0u32, 1), (1, 2), (2, 3)];
    let r = layout(&nodes, &edges, &sizes(&nodes, 100), &opts(), &|_| false);
    assert!(r.is_err());
    // Never cancelling succeeds.
    let r = layout(&nodes, &edges, &sizes(&nodes, 100), &opts(), &|_| true);
    assert!(r.is_ok());
}

#[test]
fn deterministic_across_runs_and_input_orders() {
    let nodes: Vec<u32> = (0..12).collect();
    let canonical: Vec<(u32, u32)> = vec![
        (0, 1),
        (1, 2),
        (2, 3),
        (0, 4),
        (4, 5),
        (5, 3),
        (6, 7),
        (7, 2),
        (8, 9),
        (9, 10),
        (10, 11),
        (11, 8),
    ];
    let s = sizes(&nodes, 100);
    let first = layout(&nodes, &canonical, &s, &opts(), &|_| true).unwrap();
    for _ in 0..5 {
        let again = layout(&nodes, &canonical, &s, &opts(), &|_| true).unwrap();
        assert_eq!(first, again);
    }
    // Reverse the edge list: same graph, same layout.
    let mut reversed = canonical.clone();
    reversed.reverse();
    let from_reversed = layout(&nodes, &reversed, &s, &opts(), &|_| true).unwrap();
    assert_eq!(first, from_reversed);
    // Node list order shuffled: same layout.
    let mut shuffled = nodes.clone();
    shuffled.reverse();
    let from_shuffled = layout(&shuffled, &canonical, &s, &opts(), &|_| true).unwrap();
    assert_eq!(first, from_shuffled);
}

/// No two distinct non-pinned nodes may overlap, with the given card width and
/// half-width height (mirrors `px`).
fn no_overlaps(nodes: &[u32], out: &BTreeMap<u32, Point>, w: i64) {
    let rects: Vec<_> = nodes
        .iter()
        .map(|n| {
            let p = out[n];
            let s = px(w);
            (
                n,
                (
                    p.x.raw(),
                    p.y.raw(),
                    p.x.raw() + s.w.raw(),
                    p.y.raw() + s.h.raw(),
                ),
            )
        })
        .collect();
    for (i, (ni, ri)) in rects.iter().enumerate() {
        for (nj, rj) in rects.iter().skip(i + 1) {
            let overlap = ri.0 < rj.2 && rj.0 < ri.2 && ri.1 < rj.3 && rj.1 < ri.3;
            assert!(!overlap, "nodes {ni} and {nj} overlap");
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn prop_layout_is_deterministic_and_disjoint(
        node_bits in prop::collection::vec(any::<u16>(), 0..24),
        edge_pairs in prop::collection::vec((any::<u16>(), any::<u16>()), 0..40),
        reverse_edges in any::<bool>(),
        reverse_nodes in any::<bool>(),
        mode in 0..2usize,
        pin_count in 0..3usize,
    ) {
        let mut nodes: Vec<u32> = node_bits.into_iter().map(u32::from).collect::<BTreeSet<_>>().into_iter().collect();
        if reverse_nodes {
            nodes.reverse();
        }
        let mut edges: Vec<(u32, u32)> = edge_pairs
            .into_iter()
            .filter(|(a, b)| a != b)
            .map(|(a, b)| (u32::from(a), u32::from(b)))
            .collect();
        if reverse_edges {
            edges.reverse();
        }
        let sizes: BTreeMap<u32, Size> =
            nodes.iter().map(|&n| (n, px(40 + (n % 5) as i64 * 10))).collect();
        let mut options = LayoutOptions {
            mode: if mode == 0 { LayoutMode::DependencyLayered } else { LayoutMode::CompactGrid },
            ..LayoutOptions::default()
        };
        // Pin the lowest-ID nodes at well-separated deterministic spots.
        let mut expected_pins: BTreeMap<u32, Point> = BTreeMap::new();
        for k in 0..pin_count {
            if let Some(&n) = nodes.get(k) {
                let spot = Point::new(
                    sqlly_diagram_geometry::Fixed::from_raw((3_000 * (k as i64 + 1) + 17) * UNITS_PER_PIXEL),
                    sqlly_diagram_geometry::Fixed::from_raw((2_000 * (k as i64 + 1) + 31) * UNITS_PER_PIXEL),
                );
                options.pins.insert(n, spot);
                expected_pins.insert(n, spot);
            }
        }

        let run = |edges: &[(u32, u32)], nodes: &[u32]| {
            layout(nodes, edges, &sizes, &options, &|_| true)
        };
        let first = run(&edges, &nodes);
        let second = run(&edges, &nodes);
        prop_assert_eq!(first.clone(), second.clone(), "layout must be deterministic");

        // Input order must not matter.
        let mut flipped = edges.clone();
        flipped.reverse();
        prop_assert_eq!(first.clone(), run(&flipped, &nodes), "edge order must not matter");

        let out = first.unwrap();
        // Every node appears exactly once (layout is total over the input).
        prop_assert_eq!(out.len(), nodes.len());
        let mut seen = BTreeSet::new();
        for p in out.values() {
            prop_assert!(seen.insert((p.x, p.y)), "two nodes cannot share a position");
        }
        // Pins are honored exactly.
        for (n, spot) in &expected_pins {
            prop_assert_eq!(out.get(n).copied(), Some(*spot), "pinned node must not move");
        }

        // Always-false progress cancels.
        prop_assert!(layout(&nodes, &edges, &sizes, &options, &|_| false).is_err());
    }
}
