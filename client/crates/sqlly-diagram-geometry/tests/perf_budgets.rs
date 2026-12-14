//! Deterministic performance-budget and scaling tests matching Spec §14:
//!
//! - Fixture A: 50 entities / 500 columns
//! - Fixture B: 500 entities / 5,000 columns
//! - Fixture C: 2,000 entities / 20,000 columns
//!
//! Run with `cargo test --release -p sqlly-diagram-geometry --test perf_budgets -- --nocapture`
//! to record reference machine timings for `docs/parity/benchmarks.md`.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use sqlly_diagram_geometry::{
    Cancelled, Fixed, LayoutMode, LayoutOptions, Point, Port, Rect, RegionKind, RouteOptions, Side,
    Size, SpatialIndex, UNITS_PER_PIXEL, hit_test, layout, route,
};

const PX: i64 = UNITS_PER_PIXEL;

/// Deterministic SplitMix64 PRNG (zero external dependencies, platform- and
/// WASM-identical).
struct SplitMix64(u64);

impl SplitMix64 {
    fn new(seed: u64) -> Self {
        SplitMix64(seed)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn range(&mut self, upper: usize) -> usize {
        if upper <= 1 {
            return 0;
        }
        (self.next_u64() as usize) % upper
    }
}

struct SeededFixture {
    name: &'static str,
    nodes: Vec<u32>,
    column_counts: Vec<usize>,
    total_columns: usize,
    sizes: BTreeMap<u32, Size>,
    edges: Vec<(u32, u32)>,
    groups: Vec<Vec<u32>>,
}

impl SeededFixture {
    /// Generates a deterministic multi-schema ER graph with exact entity and
    /// column counts, realistic card sizes, mostly-DAG intra-schema foreign
    /// keys, cross-schema references, and a small fraction of cycle back-edges.
    fn generate(
        name: &'static str,
        seed: u64,
        entity_count: usize,
        avg_columns: usize,
        edge_count: usize,
        group_count: usize,
    ) -> Self {
        let mut rng = SplitMix64::new(seed);
        let nodes: Vec<u32> = (0..entity_count as u32).collect();

        // Vary column counts deterministically around `avg_columns` while
        // preserving exact total `entity_count * avg_columns`.
        let mut column_counts = vec![avg_columns; entity_count];
        for i in (0..entity_count).step_by(2) {
            if i + 1 < entity_count {
                let delta = rng.range((avg_columns / 2).max(1));
                column_counts[i] += delta;
                column_counts[i + 1] -= delta;
            }
        }
        let total_columns: usize = column_counts.iter().sum();

        let mut sizes = BTreeMap::new();
        for (&id, &cols) in nodes.iter().zip(column_counts.iter()) {
            let width_px = 180 + (rng.range(6) as i64) * 20; // 180..=280 px
            let height_px = 40 + (cols as i64) * 20;
            sizes.insert(
                id,
                Size::new(
                    Fixed::from_raw(width_px * PX),
                    Fixed::from_raw(height_px * PX),
                ),
            );
        }

        let groups_n = group_count.max(1).min(entity_count.max(1));
        let mut groups: Vec<Vec<u32>> = vec![Vec::new(); groups_n];
        for &id in &nodes {
            groups[(id as usize) % groups_n].push(id);
        }

        // Build realistic FK edges: 80% intra-group DAG, 18% cross-group DAG,
        // 2% cycle back-edges.
        let mut edges = Vec::with_capacity(edge_count);
        for _ in 0..edge_count {
            if entity_count < 2 {
                break;
            }
            let roll = rng.range(100);
            let (src, dst) = if roll < 80 {
                let g = &groups[rng.range(groups_n)];
                if g.len() >= 2 {
                    let a = rng.range(g.len());
                    let mut b = rng.range(g.len());
                    if a == b {
                        b = (b + 1) % g.len();
                    }
                    let (lo, hi) = if g[a] < g[b] {
                        (g[a], g[b])
                    } else {
                        (g[b], g[a])
                    };
                    (lo, hi)
                } else {
                    (0, 1)
                }
            } else if roll < 98 {
                let a = rng.range(entity_count) as u32;
                let mut b = rng.range(entity_count) as u32;
                if a == b {
                    b = (b + 1) % (entity_count as u32);
                }
                if a < b { (a, b) } else { (b, a) }
            } else {
                // Intentional back-edge to exercise SCC condensation.
                let a = rng.range(entity_count) as u32;
                let mut b = rng.range(entity_count) as u32;
                if a == b {
                    b = (b + 1) % (entity_count as u32);
                }
                if a > b { (a, b) } else { (b, a) }
            };
            edges.push((src, dst));
        }

        SeededFixture {
            name,
            nodes,
            column_counts,
            total_columns,
            sizes,
            edges,
            groups,
        }
    }

    fn card_rects(&self, positions: &BTreeMap<u32, Point>) -> Vec<(u32, Rect)> {
        positions
            .iter()
            .map(|(&id, &pos)| (id, Rect::new(pos, self.sizes[&id])))
            .collect()
    }
}

fn serialize_positions(positions: &BTreeMap<u32, Point>) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(positions.len() * 20);
    for (&id, &pos) in positions {
        bytes.extend_from_slice(&id.to_le_bytes());
        bytes.extend_from_slice(&pos.x.raw().to_le_bytes());
        bytes.extend_from_slice(&pos.y.raw().to_le_bytes());
    }
    bytes
}

fn is_orthogonal(path: &[Point]) -> bool {
    path.len() >= 2
        && path
            .windows(2)
            .all(|w| w[0].x == w[1].x || w[0].y == w[1].y)
}

fn assert_no_card_overlaps(rects: &[(u32, Rect)]) {
    // Check via SpatialIndex so verification is O(N log N) even for 2,000 cards.
    let mut idx: SpatialIndex<u32> = SpatialIndex::new();
    for &(id, rect) in rects {
        idx.insert(id, RegionKind::Card, rect);
    }
    for &(id, rect) in rects {
        for hit in idx.query_rect(rect) {
            if hit.owner <= id {
                continue;
            }
            let a = rect;
            let b = hit.bounds;
            let strictly_overlaps = a.min_x() < b.max_x()
                && b.min_x() < a.max_x()
                && a.min_y() < b.max_y()
                && b.min_y() < a.max_y();
            assert!(
                !strictly_overlaps,
                "cards {id} ({a:?}) and {} ({b:?}) overlap",
                hit.owner
            );
        }
    }
}

fn build_spatial_index(
    fixture: &SeededFixture,
    rects: &[(u32, Rect)],
    include_ports: bool,
) -> (SpatialIndex<u32>, Duration) {
    let t0 = Instant::now();
    let mut index: SpatialIndex<u32> = SpatialIndex::new();
    let port_size = Size::new(Fixed::from_raw(8 * PX), Fixed::from_raw(16 * PX));
    for &(id, rect) in rects {
        index.insert_with_z(id, RegionKind::Card, rect, 1_000);
        if include_ports {
            let cols = fixture.column_counts[id as usize];
            for col in 0..cols {
                let y = Fixed::from_raw(rect.min_y().raw() + (34 + (col as i64) * 20) * PX);
                let left = Rect::new(
                    Point::new(Fixed::from_raw(rect.min_x().raw() - 4 * PX), y),
                    port_size,
                );
                let right = Rect::new(
                    Point::new(Fixed::from_raw(rect.max_x().raw() - 4 * PX), y),
                    port_size,
                );
                index.insert_with_z(id, RegionKind::Port, left, 1_000);
                index.insert_with_z(id, RegionKind::Port, right, 1_000);
            }
        }
    }
    (index, t0.elapsed())
}

fn benchmark_queries(
    index: &SpatialIndex<u32>,
    rects: &[(u32, Rect)],
    point_queries: usize,
    rect_queries: usize,
    seed: u64,
) -> (Duration, Duration, usize) {
    let mut rng = SplitMix64::new(seed);
    let bounds = rects
        .iter()
        .map(|(_, r)| *r)
        .reduce(|a, b| a.union(b))
        .unwrap_or_default();
    let span_x = bounds.width().raw().max(PX);
    let span_y = bounds.height().raw().max(PX);

    let mut hit_count = 0usize;
    let t_pt = Instant::now();
    for i in 0..point_queries {
        // Half on known card centers, half random across world bounds.
        let p = if i % 2 == 0 {
            rects[rng.range(rects.len())].1.center()
        } else {
            let x = bounds.min_x().raw() + (rng.next_u64() as i64).abs() % span_x;
            let y = bounds.min_y().raw() + (rng.next_u64() as i64).abs() % span_y;
            Point::new(Fixed::from_raw(x), Fixed::from_raw(y))
        };
        if hit_test(index, p).is_some() {
            hit_count += 1;
        }
    }
    let pt_elapsed = t_pt.elapsed();

    let vp_size = Size::new(Fixed::from_raw(1280 * PX), Fixed::from_raw(800 * PX));
    let t_rect = Instant::now();
    for _ in 0..rect_queries {
        let x = bounds.min_x().raw() + (rng.next_u64() as i64).abs() % span_x;
        let y = bounds.min_y().raw() + (rng.next_u64() as i64).abs() % span_y;
        let vp = Rect::new(Point::new(Fixed::from_raw(x), Fixed::from_raw(y)), vp_size);
        hit_count += index.query_rect(vp).len();
    }
    let rect_elapsed = t_rect.elapsed();
    (pt_elapsed, rect_elapsed, hit_count)
}

fn edge_ports(a: Rect, b: Rect) -> (Port, Port) {
    let dx = b.center().x.raw() - a.center().x.raw();
    let dy = b.center().y.raw() - a.center().y.raw();
    if dx.abs() >= dy.abs() {
        if dx >= 0 {
            (
                Port {
                    position: Point::new(a.max_x(), a.center().y),
                    side: Side::Right,
                },
                Port {
                    position: Point::new(b.min_x(), b.center().y),
                    side: Side::Left,
                },
            )
        } else {
            (
                Port {
                    position: Point::new(a.min_x(), a.center().y),
                    side: Side::Left,
                },
                Port {
                    position: Point::new(b.max_x(), b.center().y),
                    side: Side::Right,
                },
            )
        }
    } else if dy >= 0 {
        (
            Port {
                position: Point::new(a.center().x, a.max_y()),
                side: Side::Bottom,
            },
            Port {
                position: Point::new(b.center().x, b.min_y()),
                side: Side::Top,
            },
        )
    } else {
        (
            Port {
                position: Point::new(a.center().x, a.min_y()),
                side: Side::Top,
            },
            Port {
                position: Point::new(b.center().x, b.max_y()),
                side: Side::Bottom,
            },
        )
    }
}

fn benchmark_routing(
    edges: &[(u32, u32)],
    rects: &BTreeMap<u32, Rect>,
    index: &SpatialIndex<u32>,
    options: &RouteOptions,
    limit: usize,
) -> (usize, Duration) {
    let slack = Fixed::from_raw(528 * PX);
    let count = edges.len().min(limit);
    let t0 = Instant::now();
    let mut routed = 0usize;
    for &(src, dst) in edges.iter().take(count) {
        if src == dst {
            continue;
        }
        let a = rects[&src];
        let b = rects[&dst];
        let (start, end) = edge_ports(a, b);
        let corridor = Rect::from_corners(start.position, end.position).inflate(slack);
        let obstacles: Vec<Rect> = index
            .card_obstacles(corridor)
            .into_iter()
            .filter(|r| *r != a && *r != b)
            .collect();
        let path = route(start, end, &[], &obstacles, options);
        assert_eq!(path.first(), Some(&start.position));
        assert_eq!(path.last(), Some(&end.position));
        assert!(is_orthogonal(&path), "routed edge must be orthogonal");
        routed += 1;
    }
    (routed, t0.elapsed())
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1_000.0
}

fn us_per(d: Duration, n: usize) -> f64 {
    if n == 0 {
        0.0
    } else {
        (d.as_secs_f64() * 1_000_000.0) / n as f64
    }
}

#[test]
fn fixture_a_50_entities_500_columns_budgets() {
    let fixture = SeededFixture::generate("A", 0xA050_0500, 50, 10, 75, 5);
    assert_eq!(fixture.nodes.len(), 50);
    assert_eq!(fixture.total_columns, 500);

    let opts = LayoutOptions::default();
    let t_lay = Instant::now();
    let pos_a = layout(
        &fixture.nodes,
        &fixture.edges,
        &fixture.sizes,
        &opts,
        &|_| true,
    )
    .expect("layout A succeeds");
    let lay_ms = ms(t_lay.elapsed());

    // Determinism: reversed input order produces byte-identical output.
    let mut rev_nodes = fixture.nodes.clone();
    rev_nodes.reverse();
    let mut rev_edges = fixture.edges.clone();
    rev_edges.reverse();
    let pos_b = layout(&rev_nodes, &rev_edges, &fixture.sizes, &opts, &|_| true)
        .expect("reversed layout A succeeds");
    assert_eq!(
        serialize_positions(&pos_a),
        serialize_positions(&pos_b),
        "Fixture A layout must be byte-identical across input orders"
    );

    let rects = fixture.card_rects(&pos_a);
    assert_no_card_overlaps(&rects);

    let t_grouped = Instant::now();
    let grouped_opts = LayoutOptions::default().with_groups(fixture.groups.clone());
    let grouped_pos = layout(
        &fixture.nodes,
        &fixture.edges,
        &fixture.sizes,
        &grouped_opts,
        &|_| true,
    )
    .expect("grouped layout A succeeds");
    let grouped_ms = ms(t_grouped.elapsed());
    assert_no_card_overlaps(&fixture.card_rects(&grouped_pos));

    let (index, idx_build) = build_spatial_index(&fixture, &rects, true);
    assert_eq!(index.len(), 50 + 500 * 2);
    let (pt_dur, rect_dur, hits) = benchmark_queries(&index, &rects, 1_000, 200, 0x1111);
    assert!(hits > 0);

    let rect_map: BTreeMap<u32, Rect> = rects.into_iter().collect();
    let (routed, route_dur) = benchmark_routing(
        &fixture.edges,
        &rect_map,
        &index,
        &RouteOptions::default(),
        fixture.edges.len(),
    );

    println!(
        "[PERF] fixture={} entities={} columns={} edges={} | layered={:.2}ms grouped={:.2}ms | index_build({} regions)={:.2}ms point_query={:.2}us/q rect_query={:.2}us/q | route({} edges)={:.2}ms ({:.2}us/edge)",
        fixture.name,
        fixture.nodes.len(),
        fixture.total_columns,
        fixture.edges.len(),
        lay_ms,
        grouped_ms,
        index.len(),
        ms(idx_build),
        us_per(pt_dur, 1_000),
        us_per(rect_dur, 200),
        routed,
        ms(route_dur),
        us_per(route_dur, routed),
    );
}

#[test]
fn fixture_b_500_entities_5000_columns_budgets() {
    let fixture = SeededFixture::generate("B", 0xB500_5000, 500, 10, 750, 10);
    assert_eq!(fixture.nodes.len(), 500);
    assert_eq!(fixture.total_columns, 5_000);

    let opts = LayoutOptions::default();
    let t_lay = Instant::now();
    let pos_a = layout(
        &fixture.nodes,
        &fixture.edges,
        &fixture.sizes,
        &opts,
        &|_| true,
    )
    .expect("layered layout B succeeds");
    let lay_ms = ms(t_lay.elapsed());

    let pos_b = layout(
        &fixture.nodes,
        &fixture.edges,
        &fixture.sizes,
        &opts,
        &|_| true,
    )
    .expect("second layered layout B succeeds");
    assert_eq!(
        serialize_positions(&pos_a),
        serialize_positions(&pos_b),
        "Fixture B layered layout must be byte-identical across runs"
    );

    let grid_opts = LayoutOptions {
        mode: LayoutMode::CompactGrid,
        ..LayoutOptions::default()
    };
    let t_grid = Instant::now();
    let grid_pos = layout(
        &fixture.nodes,
        &fixture.edges,
        &fixture.sizes,
        &grid_opts,
        &|_| true,
    )
    .expect("grid layout B succeeds");
    let grid_ms = ms(t_grid.elapsed());
    assert_no_card_overlaps(&fixture.card_rects(&grid_pos));

    let rects = fixture.card_rects(&pos_a);
    assert_no_card_overlaps(&rects);

    let (index, idx_build) = build_spatial_index(&fixture, &rects, true);
    assert_eq!(index.len(), 500 + 5_000 * 2);
    let (pt_dur, rect_dur, hits) = benchmark_queries(&index, &rects, 1_000, 200, 0x2222);
    assert!(hits > 0);

    let rect_map: BTreeMap<u32, Rect> = rects.into_iter().collect();
    let route_limit = if cfg!(debug_assertions) {
        150
    } else {
        fixture.edges.len()
    };
    let (routed, route_dur) = benchmark_routing(
        &fixture.edges,
        &rect_map,
        &index,
        &RouteOptions::default(),
        route_limit,
    );

    println!(
        "[PERF] fixture={} entities={} columns={} edges={} | layered={:.2}ms grid={:.2}ms | index_build({} regions)={:.2}ms point_query={:.2}us/q rect_query={:.2}us/q | route({} edges)={:.2}ms ({:.2}us/edge)",
        fixture.name,
        fixture.nodes.len(),
        fixture.total_columns,
        fixture.edges.len(),
        lay_ms,
        grid_ms,
        index.len(),
        ms(idx_build),
        us_per(pt_dur, 1_000),
        us_per(rect_dur, 200),
        routed,
        ms(route_dur),
        us_per(route_dur, routed),
    );
}

#[test]
fn fixture_c_2000_entities_20000_columns_scaling() {
    let fixture = SeededFixture::generate("C", 0xC2000_20000, 2_000, 10, 3_000, 20);
    assert_eq!(fixture.nodes.len(), 2_000);
    assert_eq!(fixture.total_columns, 20_000);

    let grid_opts = LayoutOptions {
        mode: LayoutMode::CompactGrid,
        ..LayoutOptions::default()
    };
    let t_grid = Instant::now();
    let grid_a = layout(
        &fixture.nodes,
        &fixture.edges,
        &fixture.sizes,
        &grid_opts,
        &|_| true,
    )
    .expect("grid layout C succeeds");
    let grid_ms = ms(t_grid.elapsed());

    let grid_b = layout(
        &fixture.nodes,
        &fixture.edges,
        &fixture.sizes,
        &grid_opts,
        &|_| true,
    )
    .expect("second grid layout C succeeds");
    assert_eq!(
        serialize_positions(&grid_a),
        serialize_positions(&grid_b),
        "Fixture C grid layout must be byte-identical across runs"
    );

    let layered_opts = LayoutOptions::default();
    let t_lay = Instant::now();
    let layered_a = layout(
        &fixture.nodes,
        &fixture.edges,
        &fixture.sizes,
        &layered_opts,
        &|_| true,
    )
    .expect("layered layout C succeeds");
    let lay_ms = ms(t_lay.elapsed());

    let rects = fixture.card_rects(&layered_a);
    assert_no_card_overlaps(&rects);

    // Build spatial index with cards (+ all 40,000 ports in release; cards only in debug to stay fast).
    let include_ports = !cfg!(debug_assertions);
    let (index, idx_build) = build_spatial_index(&fixture, &rects, include_ports);
    let (pt_dur, rect_dur, hits) = benchmark_queries(&index, &rects, 1_000, 200, 0x3333);
    assert!(hits > 0);

    let rect_map: BTreeMap<u32, Rect> = rects.into_iter().collect();
    let route_limit = if cfg!(debug_assertions) { 100 } else { 500 };
    let drag_opts = RouteOptions {
        max_expansions: 2_000,
        ..RouteOptions::default()
    };
    let (routed, route_dur) =
        benchmark_routing(&fixture.edges, &rect_map, &index, &drag_opts, route_limit);

    println!(
        "[PERF] fixture={} entities={} columns={} edges={} | layered={:.2}ms grid={:.2}ms | index_build({} regions)={:.2}ms point_query={:.2}us/q rect_query={:.2}us/q | route_drag({} edges)={:.2}ms ({:.2}us/edge)",
        fixture.name,
        fixture.nodes.len(),
        fixture.total_columns,
        fixture.edges.len(),
        lay_ms,
        grid_ms,
        index.len(),
        ms(idx_build),
        us_per(pt_dur, 1_000),
        us_per(rect_dur, 200),
        routed,
        ms(route_dur),
        us_per(route_dur, routed),
    );
}

#[test]
fn cooperative_cancellation_stops_promptly() {
    let fixture_c = SeededFixture::generate("C-cancel", 0xCA0CE1, 2_000, 10, 3_000, 20);

    for mode in [LayoutMode::DependencyLayered, LayoutMode::CompactGrid] {
        let opts = LayoutOptions {
            mode,
            ..LayoutOptions::default()
        };

        // Immediate cancellation (`progress` returns false on first poll).
        let t0 = Instant::now();
        let immediate = layout(
            &fixture_c.nodes,
            &fixture_c.edges,
            &fixture_c.sizes,
            &opts,
            &|_| false,
        );
        let immediate_dur = t0.elapsed();
        assert_eq!(immediate, Err(Cancelled));
        assert!(
            immediate_dur < Duration::from_millis(250),
            "immediate cancel for {mode:?} took {immediate_dur:?}"
        );

        // Mid-run cancellation after 3 progress callbacks.
        let calls = Cell::new(0usize);
        let t1 = Instant::now();
        let mid = layout(
            &fixture_c.nodes,
            &fixture_c.edges,
            &fixture_c.sizes,
            &opts,
            &|_| {
                let n = calls.get() + 1;
                calls.set(n);
                n < 3
            },
        );
        let mid_dur = t1.elapsed();
        assert_eq!(mid, Err(Cancelled));
        assert_eq!(calls.get(), 3);
        println!(
            "[PERF] cancel mode={mode:?} entities=2000 | immediate={:.3}ms mid(3 polls)={:.3}ms",
            ms(immediate_dur),
            ms(mid_dur),
        );
    }
}

#[test]
fn dense_graph_routing_throughput_and_fallback() {
    // Tight 12x12 obstacle field (144 cards separated by small 12px alleys).
    let mut obstacles = Vec::with_capacity(144);
    let mut index: SpatialIndex<u32> = SpatialIndex::new();
    let mut id = 0u32;
    for row in 0..12i64 {
        for col in 0..12i64 {
            let r = Rect::new(
                Point::new(
                    Fixed::from_raw((col * 112) * PX),
                    Fixed::from_raw((row * 72) * PX),
                ),
                Size::new(Fixed::from_raw(100 * PX), Fixed::from_raw(60 * PX)),
            );
            obstacles.push(r);
            index.insert(id, RegionKind::Card, r);
            id += 1;
        }
    }

    let mut rng = SplitMix64::new(0xDE05_E001);
    let pairs: Vec<(Rect, Rect)> = (0..120)
        .map(|_| {
            let a = obstacles[rng.range(obstacles.len())];
            let mut b = obstacles[rng.range(obstacles.len())];
            if a == b {
                b = obstacles[(rng.range(obstacles.len() - 1) + 1) % obstacles.len()];
            }
            (a, b)
        })
        .collect();

    // 1. Standard full-budget routing over dense obstacle field.
    let full_opts = RouteOptions::default();
    let t_full = Instant::now();
    let mut full_paths = Vec::with_capacity(pairs.len());
    for &(a, b) in &pairs {
        let (start, end) = edge_ports(a, b);
        let corridor =
            Rect::from_corners(start.position, end.position).inflate(Fixed::from_raw(528 * PX));
        let obs: Vec<Rect> = index
            .card_obstacles(corridor)
            .into_iter()
            .filter(|r| *r != a && *r != b)
            .collect();
        let path = route(start, end, &[], &obs, &full_opts);
        assert_eq!(path.first(), Some(&start.position));
        assert_eq!(path.last(), Some(&end.position));
        assert!(is_orthogonal(&path));
        full_paths.push(path);
    }
    let full_dur = t_full.elapsed();

    // Verify determinism on second pass.
    for (idx, &(a, b)) in pairs.iter().enumerate() {
        let (start, end) = edge_ports(a, b);
        let corridor =
            Rect::from_corners(start.position, end.position).inflate(Fixed::from_raw(528 * PX));
        let obs: Vec<Rect> = index
            .card_obstacles(corridor)
            .into_iter()
            .filter(|r| *r != a && *r != b)
            .collect();
        let again = route(start, end, &[], &obs, &full_opts);
        assert_eq!(
            again, full_paths[idx],
            "dense routing must be deterministic"
        );
    }

    // 2. Tight expansion cap forces elbow fallback on congested corridors and
    // must still return valid, endpoint-preserving orthogonal polylines rapidly.
    let tight_opts = RouteOptions {
        max_expansions: 64,
        ..RouteOptions::default()
    };
    let t_tight = Instant::now();
    for &(a, b) in &pairs {
        let (start, end) = edge_ports(a, b);
        let corridor =
            Rect::from_corners(start.position, end.position).inflate(Fixed::from_raw(528 * PX));
        let obs: Vec<Rect> = index
            .card_obstacles(corridor)
            .into_iter()
            .filter(|r| *r != a && *r != b)
            .collect();
        let path = route(start, end, &[], &obs, &tight_opts);
        assert_eq!(path.first(), Some(&start.position));
        assert_eq!(path.last(), Some(&end.position));
        assert!(is_orthogonal(&path));
    }
    let tight_dur = t_tight.elapsed();

    println!(
        "[PERF] dense_routing obstacles=144 edges={} | full(20k)={:.2}ms ({:.2}us/edge) | fallback_cap(64)={:.2}ms ({:.2}us/edge)",
        pairs.len(),
        ms(full_dur),
        us_per(full_dur, pairs.len()),
        ms(tight_dur),
        us_per(tight_dur, pairs.len()),
    );
}
