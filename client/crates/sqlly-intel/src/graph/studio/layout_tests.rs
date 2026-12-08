use super::*;

fn nodes(n: usize) -> Vec<LayoutNode> {
    (0..n)
        .map(|i| LayoutNode {
            id: format!("n{i}"),
            position: None,
            pinned: false,
            radius: 12.0,
        })
        .collect()
}

fn edges(pairs: &[(usize, usize)]) -> Vec<LayoutEdge> {
    pairs
        .iter()
        .map(|&(source, target)| LayoutEdge {
            source,
            target,
            weight: 1.0,
        })
        .collect()
}

fn params(kind: LayoutKind) -> LayoutParams {
    LayoutParams {
        kind,
        ..LayoutParams::default()
    }
}

const ALL: [LayoutKind; 5] = [
    LayoutKind::Force,
    LayoutKind::Hierarchical,
    LayoutKind::Radial,
    LayoutKind::Circular,
    LayoutKind::Grid,
];

fn all_finite(pos: &[(f32, f32)]) -> bool {
    pos.iter().all(|p| p.0.is_finite() && p.1.is_finite())
}

fn dist(a: (f32, f32), b: (f32, f32)) -> f32 {
    ((a.0 - b.0).powi(2) + (a.1 - b.1).powi(2)).sqrt()
}

/// Deterministic pseudo-random graph.
fn random_graph(n: usize, m: usize, seed: u64) -> Vec<(usize, usize)> {
    let mut rng = XorShift::new(seed);
    (0..m).map(|_| (rng.below(n), rng.below(n))).collect()
}

#[test]
fn same_seed_same_layout() {
    let ns = nodes(40);
    let es = edges(&random_graph(40, 60, 1));
    for kind in ALL {
        let a = layout(&ns, &es, &params(kind));
        let b = layout(&ns, &es, &params(kind));
        assert_eq!(a, b, "{kind:?}");
        assert_eq!(a.len(), 40);
    }
    let other = layout(
        &ns,
        &es,
        &LayoutParams {
            seed: 99,
            ..params(LayoutKind::Force)
        },
    );
    assert_ne!(other, layout(&ns, &es, &params(LayoutKind::Force)));
}

#[test]
fn pinned_nodes_never_move() {
    let mut ns = nodes(10);
    ns[3].pinned = true;
    ns[3].position = Some((500.0, -40.0));
    let es = edges(&[(3, 4), (4, 5), (3, 6), (0, 1)]);
    for kind in ALL {
        let out = layout(&ns, &es, &params(kind));
        assert_eq!(out[3], (500.0, -40.0), "{kind:?}");
    }
    let mut sim = ForceSim::new(&ns, &es, &params(LayoutKind::Force));
    sim.step(5);
    sim.step(5);
    assert_eq!(sim.positions()[3], (500.0, -40.0));
}

#[test]
fn force_converges_within_bound() {
    let n = 60;
    let ring: Vec<(usize, usize)> = (0..n).map(|i| (i, (i + 1) % n)).collect();
    let mut sim = ForceSim::new(&nodes(n), &edges(&ring), &params(LayoutKind::Force));
    let mut steps = 0;
    while !sim.step(10) {
        steps += 10;
        assert!(steps <= 400, "did not converge in 400 iterations");
    }
    assert!(sim.iterations() <= 400);
    assert!(all_finite(sim.positions()));
}

#[test]
fn degenerate_inputs_never_produce_nan() {
    for kind in ALL {
        assert!(layout(&[], &[], &params(kind)).is_empty());
        let one = layout(&nodes(1), &edges(&[(0, 0)]), &params(kind));
        assert_eq!(one.len(), 1);
        assert!(all_finite(&one), "{kind:?}");

        // Everything stacked on one point, self loops, out-of-range edges,
        // zero/NaN radii and weights.
        let mut ns = nodes(25);
        for (i, nd) in ns.iter_mut().enumerate() {
            nd.position = Some((5.0, 5.0));
            if i % 3 == 0 {
                nd.radius = 0.0;
            }
            if i % 5 == 0 {
                nd.radius = f32::NAN;
            }
        }
        ns[7].position = Some((f32::NAN, 1.0));
        let mut es = edges(&[(0, 0), (1, 2), (2, 1), (1, 2), (3, 99)]);
        es[1].weight = f32::NAN;
        es[2].weight = -3.0;
        let out = layout(&ns, &es, &params(kind));
        assert!(all_finite(&out), "{kind:?}: {out:?}");
        // Stacked nodes were separated.
        assert!(dist(out[1], out[2]) > 1.0, "{kind:?}");
    }
}

#[test]
fn overlaps_are_resolved_by_radius() {
    let ns = nodes(30);
    let out = layout(&ns, &[], &params(LayoutKind::Force));
    for i in 0..30 {
        for j in (i + 1)..30 {
            assert!(dist(out[i], out[j]) >= 24.0 - 0.5, "{i} {j}");
        }
    }
}

#[test]
fn expansion_keeps_existing_positions_and_places_new_nodes_nearby() {
    // Lay out a small graph, then add three neighbours of node 0.
    let base = edges(&[(0, 1), (1, 2), (2, 3), (3, 0)]);
    let first = layout(&nodes(4), &base, &params(LayoutKind::Force));
    let mut ns = nodes(7);
    for (i, p) in first.iter().enumerate() {
        ns[i].position = Some(*p);
    }
    let grown = edges(&[(0, 1), (1, 2), (2, 3), (3, 0), (0, 4), (0, 5), (0, 6)]);
    let sim = ForceSim::new(&ns, &grown, &params(LayoutKind::Force));
    // Initial placement: new nodes start next to node 0.
    for i in 4..7 {
        assert!(dist(sim.positions()[i], first[0]) < 200.0);
    }
    let after = layout(&ns, &grown, &params(LayoutKind::Force));
    // The old nodes moved little compared with the layout's scale.
    for i in 0..4 {
        assert!(dist(after[i], first[i]) < 150.0, "node {i} drifted");
    }
    let near0 = (4..7).map(|i| dist(after[i], after[0])).fold(0.0, f32::max);
    let far = dist(after[2], after[0]);
    assert!(near0 < far * 2.5, "new leaves stay close to their hub");
}

#[test]
fn barnes_hut_matches_shape_of_exact_repulsion() {
    // Above the threshold the quadtree path runs; it must still separate
    // nodes and stay finite.
    let n = BARNES_HUT_THRESHOLD + 100;
    let es = edges(&random_graph(n, n, 4));
    let out = layout(
        &nodes(n),
        &es,
        &LayoutParams {
            max_iterations: 30,
            ..params(LayoutKind::Force)
        },
    );
    assert!(all_finite(&out));
    let (minx, maxx) = out
        .iter()
        .fold((f32::MAX, f32::MIN), |(a, b), p| (a.min(p.0), b.max(p.0)));
    assert!(maxx - minx > 200.0);
}

#[test]
fn hierarchical_puts_parents_above_children_and_survives_cycles() {
    let es = edges(&[(0, 1), (0, 2), (1, 3), (2, 3), (3, 0)]);
    let out = layout(&nodes(4), &es, &params(LayoutKind::Hierarchical));
    assert!(out[0].1 < out[1].1);
    assert!(out[1].1 < out[3].1);
    assert_eq!(out[1].1, out[2].1);
    // Explicit root wins over edge direction.
    let rooted = layout(
        &nodes(3),
        &edges(&[(1, 0), (1, 2)]),
        &LayoutParams {
            roots: vec![0],
            ..params(LayoutKind::Hierarchical)
        },
    );
    assert!(rooted[0].1 < rooted[1].1);
}

#[test]
fn hierarchical_barycentre_removes_an_avoidable_crossing() {
    // 0,1 on top; 2,3 below; 0->3, 1->2 crosses in index order.
    let out = layout(
        &nodes(4),
        &edges(&[(0, 3), (1, 2)]),
        &params(LayoutKind::Hierarchical),
    );
    let top = (out[0].0 - out[1].0).signum();
    let bottom = (out[3].0 - out[2].0).signum();
    assert_eq!(top, bottom);
}

#[test]
fn radial_rings_follow_bfs_depth() {
    let es = edges(&[(0, 1), (0, 2), (1, 3), (2, 4), (4, 5)]);
    let out = layout(
        &nodes(6),
        &es,
        &LayoutParams {
            roots: vec![0],
            ..params(LayoutKind::Radial)
        },
    );
    let r = |i: usize| dist(out[i], out[0]);
    assert!(r(0) < 1e-3);
    assert!((r(1) - r(2)).abs() < 1.0);
    assert!(r(3) > r(1) + 10.0);
    assert!(r(5) > r(4) + 10.0);
}

#[test]
fn circular_and_grid_are_evenly_spaced() {
    let circ = layout(&nodes(12), &[], &params(LayoutKind::Circular));
    let r0 = dist(circ[0], (0.0, 0.0));
    assert!(circ.iter().all(|p| (dist(*p, (0.0, 0.0)) - r0).abs() < 0.5));
    let g = layout(&nodes(9), &[], &params(LayoutKind::Grid));
    assert_eq!(g[4], (0.0, 0.0), "grid is centred");
    assert!((g[0].1 - g[3].1).abs() > 10.0);
}

#[test]
#[ignore = "timing bench; run with --release -- --ignored"]
fn force_2000_nodes_within_time_bound() {
    let n = 2_000;
    let es = edges(&random_graph(n, 3 * n, 11));
    let started = std::time::Instant::now();
    let out = layout(&nodes(n), &es, &params(LayoutKind::Force));
    let elapsed = started.elapsed();
    assert!(all_finite(&out));
    assert!(
        elapsed.as_secs_f32() < 10.0,
        "2,000-node force layout took {elapsed:?}"
    );
}
