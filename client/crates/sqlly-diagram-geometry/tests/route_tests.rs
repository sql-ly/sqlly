//! Routing tests: obstacle avoidance, manual waypoints, parallel edges,
//! self-loops, fallback behavior and determinism.

use sqlly_diagram_geometry::{
    Fixed, Point, Port, Rect, RouteOptions, Side, UNITS_PER_PIXEL, parallel_edge, route, self_loop,
    self_loop_with_lane,
};

fn px(v: i64) -> Fixed {
    Fixed::from_raw(v * UNITS_PER_PIXEL)
}

fn pt(x: i64, y: i64) -> Point {
    Point::new(px(x), px(y))
}

fn rect(x: i64, y: i64, w: i64, h: i64) -> Rect {
    Rect::new(pt(x, y), sqlly_diagram_geometry::Size::new(px(w), px(h)))
}

fn port(x: i64, y: i64, side: Side) -> Port {
    Port {
        position: pt(x, y),
        side,
    }
}

fn is_orthogonal(path: &[Point]) -> bool {
    path.windows(2)
        .all(|w| w[0].x == w[1].x || w[0].y == w[1].y)
}

fn crosses_obstacle(path: &[Point], o: Rect) -> bool {
    path.windows(2).any(|w| {
        let (a, b) = (w[0], w[1]);
        if a.x == b.x {
            let (y1, y2) = (a.y.min(b.y), a.y.max(b.y));
            o.min_x() < a.x && o.max_x() > a.x && y1 < o.max_y() && y2 > o.min_y()
        } else {
            let (x1, x2) = (a.x.min(b.x), a.x.max(b.x));
            o.min_y() < a.y && o.max_y() > a.y && x1 < o.max_x() && x2 > o.min_x()
        }
    })
}

#[test]
fn straight_shot_when_clear() {
    let start = port(0, 0, Side::Right);
    let end = port(100, 0, Side::Left);
    let path = route(start, end, &[], &[], &RouteOptions::default());
    assert_eq!(path, vec![pt(0, 0), pt(100, 0)]);
}

#[test]
fn elbow_when_no_obstacles_but_offset() {
    let start = port(0, 0, Side::Right);
    let end = port(100, 50, Side::Left);
    let path = route(start, end, &[], &[], &RouteOptions::default());
    assert!(is_orthogonal(&path));
    assert_eq!(path.first(), Some(&pt(0, 0)));
    assert_eq!(path.last(), Some(&pt(100, 50)));
}

#[test]
fn routes_around_single_obstacle() {
    // Direct line blocked by a card in the middle.
    let start = port(0, 0, Side::Right);
    let end = port(200, 0, Side::Left);
    let obstacle = rect(50, -20, 100, 40);
    let path = route(start, end, &[], &[obstacle], &RouteOptions::default());
    assert!(is_orthogonal(&path), "path {path:?} must be orthogonal");
    for w in path.windows(2) {
        assert!(
            !crosses_obstacle(w, obstacle),
            "segment {w:?} crosses the obstacle"
        );
    }
    // Clearance: no vertex inside the inflated obstacle either.
    for p in &path {
        assert!(
            !(p.x > obstacle.min_x()
                && p.x < obstacle.max_x()
                && p.y > obstacle.min_y()
                && p.y < obstacle.max_y()),
            "vertex {p:?} inside the obstacle"
        );
    }
}

#[test]
fn manual_waypoints_are_passed_through_exactly() {
    let start = port(0, 0, Side::Right);
    let end = port(200, 0, Side::Left);
    let waypoints = [pt(50, 100), pt(150, -100)];
    let path = route(start, end, &waypoints, &[], &RouteOptions::default());
    for w in &waypoints {
        assert!(path.contains(w), "waypoint {w:?} missing from {path:?}");
    }
    assert!(is_orthogonal(&path));
    assert_eq!(path.first(), Some(&pt(0, 0)));
    assert_eq!(path.last(), Some(&pt(200, 0)));
}

#[test]
fn parallel_edges_get_distinct_lanes() {
    let base = vec![pt(0, 0), pt(20, 0), pt(20, 100), pt(120, 100), pt(120, 200)];
    let total = 3;
    let paths: Vec<Vec<Point>> = (0..total)
        .map(|i| parallel_edge(&base, i, total, px(8)))
        .collect();
    // Endpoints pinned; interiors distinct.
    for (i, p) in paths.iter().enumerate() {
        assert_eq!(p.first(), base.first());
        assert_eq!(p.last(), base.last());
        if i > 0 {
            assert_ne!(p[1], paths[0][1], "lane {i} must differ from lane 0");
        }
        assert!(is_orthogonal(p));
    }
}

#[test]
fn self_loop_shape_hugs_the_top_edge() {
    let card = rect(100, 50, 80, 40);
    let path = self_loop(card);
    assert_eq!(path.len(), 4);
    assert!(is_orthogonal(&path));
    let top = card.min_y();
    assert_eq!(path[0].y, top);
    assert_eq!(path[3].y, top);
    for p in &path[1..3] {
        assert!(p.y < top, "loop must rise above the card");
    }
    // Both attach points sit on the card's top edge within its x span.
    for p in [&path[0], &path[3]] {
        assert!(p.x >= card.min_x() && p.x <= card.max_x());
    }
}

#[test]
fn routing_is_deterministic() {
    let start = port(0, 0, Side::Right);
    let end = port(200, 0, Side::Left);
    let obstacles = vec![
        rect(50, -20, 100, 40),
        rect(40, 10, 60, 80),
        rect(120, -60, 60, 30),
    ];
    let a = route(start, end, &[], &obstacles, &RouteOptions::default());
    let b = route(start, end, &[], &obstacles, &RouteOptions::default());
    assert_eq!(a, b);
}

#[test]
fn bounded_search_falls_back_to_elbow() {
    // An obstacle field so tight the router must give up and still produce a
    // sane orthogonal polyline between the ports.
    let start = port(0, 0, Side::Right);
    let end = port(10, 0, Side::Left);
    let mut obstacles = Vec::new();
    for i in 0..30i64 {
        for j in 0..30i64 {
            obstacles.push(rect(5 + i * 10, -150 + j * 10, 6, 6));
        }
    }
    let opts = RouteOptions {
        max_expansions: 50,
        ..RouteOptions::default()
    };
    let path = route(start, end, &[], &obstacles, &opts);
    assert_eq!(path.first(), Some(&start.position));
    assert_eq!(path.last(), Some(&end.position));
    assert!(is_orthogonal(&path));
}

#[test]
fn empty_degenerate_route() {
    let p = pt(10, 10);
    let path = route(
        port(10, 10, Side::Top),
        port(10, 10, Side::Bottom),
        &[],
        &[],
        &RouteOptions::default(),
    );
    assert_eq!(path, vec![p]);
}

fn bends(path: &[Point]) -> usize {
    path.len().saturating_sub(2)
}

#[test]
fn astar_turn_penalty_prefers_fewer_bends_on_equal_manhattan_paths() {
    // Route from (0, 50) Right to (200, 50) Left around two obstacles:
    // - Upper corridor: y = 10 -> 4 bends, Manhattan length 248px.
    // - Lower corridor: y = 70 with a bump down to y = 90 -> 8 bends, exact
    //   same Manhattan length 248px.
    let start = port(0, 50, Side::Right);
    let end = port(200, 50, Side::Left);
    let equal_len_obstacles = vec![
        rect(40, 14, 120, 52), // inflated: x in [36, 164], y in [10, 70]
        rect(84, 66, 32, 20),  // inflated: x in [80, 120], y in [62, 90]
    ];
    let path = route(
        start,
        end,
        &[],
        &equal_len_obstacles,
        &RouteOptions::default(),
    );
    assert!(is_orthogonal(&path));
    assert_eq!(path.first(), Some(&start.position));
    assert_eq!(path.last(), Some(&end.position));
    for o in &equal_len_obstacles {
        assert!(!crosses_obstacle(&path, *o), "path {path:?} crosses {o:?}");
    }
    assert_eq!(
        bends(&path),
        4,
        "expected 4-bend upper route over 8-bend equal-Manhattan lower route: {path:?}"
    );
    assert!(
        path.iter().any(|p| p.y == px(10)),
        "expected route to take upper y=10 corridor: {path:?}"
    );

    // Also verify TURN_PENALTY_RAW actually contributes to `ng` (not dead code):
    // shave 0.25px off the lower bump so the 8-bend lower route is 0.5px shorter
    // in raw Manhattan distance, yet 4 extra turns * 0.5px = 2.0px more expensive.
    let lower_slightly_shorter = vec![
        rect(40, 14, 120, 52),
        Rect::new(
            pt(84, 66),
            sqlly_diagram_geometry::Size::new(px(32), Fixed::from_raw(20 * UNITS_PER_PIXEL - 4)),
        ),
    ];
    let path2 = route(
        start,
        end,
        &[],
        &lower_slightly_shorter,
        &RouteOptions::default(),
    );
    assert!(is_orthogonal(&path2));
    assert_eq!(
        bends(&path2),
        4,
        "TURN_PENALTY_RAW in g-cost must still prefer 4-bend route over 8-bend jitter: {path2:?}"
    );
}

#[test]
fn parallel_edge_straight_lines_total_2_and_3() {
    let spacing = px(8);

    // Horizontal 2-point straight edge:
    let h_base = vec![pt(0, 0), pt(100, 0)];
    let h2: Vec<Vec<Point>> = (0..2)
        .map(|i| parallel_edge(&h_base, i, 2, spacing))
        .collect();
    assert_eq!(h2[0], vec![pt(0, 0), pt(0, -4), pt(100, -4), pt(100, 0)]);
    assert_eq!(h2[1], vec![pt(0, 0), pt(0, 4), pt(100, 4), pt(100, 0)]);
    for p in &h2 {
        assert!(is_orthogonal(p));
        assert_eq!(p.first(), h_base.first());
        assert_eq!(p.last(), h_base.last());
    }

    let h3: Vec<Vec<Point>> = (0..3)
        .map(|i| parallel_edge(&h_base, i, 3, spacing))
        .collect();
    assert_eq!(h3[0], vec![pt(0, 0), pt(0, -8), pt(100, -8), pt(100, 0)]);
    assert_eq!(h3[1], h_base);
    assert_eq!(h3[2], vec![pt(0, 0), pt(0, 8), pt(100, 8), pt(100, 0)]);

    // Vertical 2-point straight edge:
    let v_base = vec![pt(50, 0), pt(50, 100)];
    let v2: Vec<Vec<Point>> = (0..2)
        .map(|i| parallel_edge(&v_base, i, 2, spacing))
        .collect();
    assert_eq!(v2[0], vec![pt(50, 0), pt(54, 0), pt(54, 100), pt(50, 100)]);
    assert_eq!(v2[1], vec![pt(50, 0), pt(46, 0), pt(46, 100), pt(50, 100)]);
    for p in &v2 {
        assert!(is_orthogonal(p));
    }
}

#[test]
fn parallel_edge_l_paths_preserve_port_directions_for_total_2_and_3() {
    let spacing = px(8);

    // Horizontal exit at a=(0,0) -> right to b=(100,0) -> vertical entry into c=(100,100).
    let l_horiz = vec![pt(0, 0), pt(100, 0), pt(100, 100)];
    for total in [2usize, 3usize] {
        let lanes: Vec<Vec<Point>> = (0..total)
            .map(|i| parallel_edge(&l_horiz, i, total, spacing))
            .collect();
        for (i, p) in lanes.iter().enumerate() {
            assert!(is_orthogonal(p), "lane {i}/{total} not orthogonal: {p:?}");
            assert_eq!(p.first(), Some(&pt(0, 0)));
            assert_eq!(p.last(), Some(&pt(100, 100)));
            // First segment MUST leave horizontally to the right (same y, x > 0).
            assert_eq!(
                p[1].y,
                pt(0, 0).y,
                "lane {i}/{total} broke horizontal exit: {p:?}"
            );
            assert!(p[1].x > pt(0, 0).x, "lane {i}/{total} reversed exit: {p:?}");
            // Final segment MUST enter vertically from above (same x, y < 100).
            let prev = p[p.len() - 2];
            assert_eq!(
                prev.x,
                pt(100, 100).x,
                "lane {i}/{total} broke vertical entry: {p:?}"
            );
            assert!(
                prev.y < pt(100, 100).y,
                "lane {i}/{total} reversed entry: {p:?}"
            );
        }
        // All lanes must be pairwise distinct and symmetric around corner x=100.
        for i in 0..total {
            for j in (i + 1)..total {
                assert_ne!(lanes[i], lanes[j], "lanes {i} and {j} must be distinct");
            }
        }
        if total == 2 {
            assert_eq!(lanes[0][1].x, px(96));
            assert_eq!(lanes[1][1].x, px(104));
        } else {
            assert_eq!(lanes[0][1].x, px(92));
            assert_eq!(lanes[1], l_horiz);
            assert_eq!(lanes[2][1].x, px(108));
        }
    }

    // Vertical exit at a=(0,0) -> down to b=(0,100) -> horizontal entry into c=(100,100).
    let l_vert = vec![pt(0, 0), pt(0, 100), pt(100, 100)];
    for total in [2usize, 3usize] {
        let lanes: Vec<Vec<Point>> = (0..total)
            .map(|i| parallel_edge(&l_vert, i, total, spacing))
            .collect();
        for (i, p) in lanes.iter().enumerate() {
            assert!(is_orthogonal(p), "lane {i}/{total} not orthogonal: {p:?}");
            assert_eq!(p.first(), Some(&pt(0, 0)));
            assert_eq!(p.last(), Some(&pt(100, 100)));
            // First segment MUST leave vertically downward.
            assert_eq!(
                p[1].x,
                pt(0, 0).x,
                "lane {i}/{total} broke vertical exit: {p:?}"
            );
            assert!(p[1].y > pt(0, 0).y, "lane {i}/{total} reversed exit: {p:?}");
            // Final segment MUST enter horizontally from the left.
            let prev = p[p.len() - 2];
            assert_eq!(
                prev.y,
                pt(100, 100).y,
                "lane {i}/{total} broke horizontal entry: {p:?}"
            );
            assert!(
                prev.x < pt(100, 100).x,
                "lane {i}/{total} reversed entry: {p:?}"
            );
        }
        if total == 2 {
            assert_eq!(lanes[0][1].y, px(96));
            assert_eq!(lanes[1][1].y, px(104));
        } else {
            assert_eq!(lanes[0][1].y, px(92));
            assert_eq!(lanes[1], l_vert);
            assert_eq!(lanes[2][1].y, px(108));
        }
    }
}

#[test]
fn parallel_edge_z_paths_symmetric_for_total_2_and_3() {
    let spacing = px(8);
    let z_base = vec![pt(0, 0), pt(50, 0), pt(50, 100), pt(100, 100)];

    // total = 2: symmetric offsets -4 and +4 around x = 50.
    let z2: Vec<Vec<Point>> = (0..2)
        .map(|i| parallel_edge(&z_base, i, 2, spacing))
        .collect();
    assert_eq!(z2[0], vec![pt(0, 0), pt(54, 0), pt(54, 100), pt(100, 100)]);
    assert_eq!(z2[1], vec![pt(0, 0), pt(46, 0), pt(46, 100), pt(100, 100)]);
    for p in &z2 {
        assert!(is_orthogonal(p));
    }

    // total = 3: symmetric offsets -8, 0, +8 around x = 50.
    let z3: Vec<Vec<Point>> = (0..3)
        .map(|i| parallel_edge(&z_base, i, 3, spacing))
        .collect();
    assert_eq!(z3[0], vec![pt(0, 0), pt(58, 0), pt(58, 100), pt(100, 100)]);
    assert_eq!(z3[1], z_base);
    assert_eq!(z3[2], vec![pt(0, 0), pt(42, 0), pt(42, 100), pt(100, 100)]);
    for p in &z3 {
        assert!(is_orthogonal(p));
    }
}

#[test]
fn self_loop_clamps_to_narrow_cards() {
    for width in [30i64, 16, 4, 0] {
        let card = rect(100, 50, width, 40);
        let path = self_loop(card);
        assert_eq!(path.len(), 4);
        assert!(is_orthogonal(&path));
        assert_eq!(path[0].y, card.min_y());
        assert_eq!(path[3].y, card.min_y());
        assert!(path[1].y < card.min_y() && path[2].y < card.min_y());
        for p in [&path[0], &path[3]] {
            assert!(
                p.x >= card.min_x() && p.x <= card.max_x(),
                "width={width}: attach point {p:?} escaped card x-range [{:?}, {:?}]",
                card.min_x(),
                card.max_x()
            );
            assert!(
                p.y >= card.min_y() && p.y <= card.max_y(),
                "width={width}: attach point {p:?} escaped card y-range"
            );
        }
        assert!(path[0].x <= path[3].x);
    }
}

#[test]
fn self_loop_with_lane_stacks_multiple_loops_without_overlap() {
    let card = rect(100, 50, 200, 120);
    let loops: Vec<Vec<Point>> = (0..3).map(|lane| self_loop_with_lane(card, lane)).collect();
    assert_eq!(loops[0], self_loop(card));

    for (lane, p) in loops.iter().enumerate() {
        assert_eq!(p.len(), 4);
        assert!(is_orthogonal(p));
        assert!(p[0].x >= card.min_x() && p[3].x <= card.max_x());
        assert_eq!(p[0].y, card.min_y());
        assert_eq!(p[3].y, card.min_y());
        if lane > 0 {
            let prev = &loops[lane - 1];
            // Each successive lane nests strictly outside and higher than the previous.
            assert!(
                p[1].y < prev[1].y,
                "lane {lane} top bar must rise above lane {}",
                lane - 1
            );
            assert!(
                p[0].x < prev[0].x,
                "lane {lane} left leg must be left of lane {}",
                lane - 1
            );
            assert!(
                p[3].x > prev[3].x,
                "lane {lane} right leg must be right of lane {}",
                lane - 1
            );
        }
    }
}
