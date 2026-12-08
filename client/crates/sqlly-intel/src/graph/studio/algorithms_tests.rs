use super::*;
use crate::graph::studio::identity::{EdgeIdentity, KeyValue, NodeIdentity, SourceScope};
use crate::graph::studio::scene::{DeltaEdge, DeltaNode, ExpansionKind, GraphDelta};

fn scope() -> SourceScope {
    SourceScope::new("c1", "Sales")
}

fn nid(k: i64) -> NodeIdentity {
    NodeIdentity::new(scope(), "P", vec![KeyValue::Int(k)])
}

fn key(k: i64) -> String {
    nid(k).canonical()
}

/// A scene with nodes `1..=n` and edges `(type, from, to, weight)`; edge
/// rows are numbered in order so parallel edges stay distinct.
fn scene(n: i64, edges: &[(&str, i64, i64, Option<f64>)]) -> Scene {
    let mut s = Scene::new(scope());
    s.node_cap = usize::MAX;
    s.edge_cap = usize::MAX;
    let t = s.begin(ExpansionKind::Import, "test", vec![]);
    let mut d = GraphDelta::default();
    for k in 1..=n {
        d.nodes.push(DeltaNode {
            id: nid(k),
            type_id: TypeId::new("P"),
            caption: format!("P{k}"),
            properties: Map::new(),
        });
    }
    for (row, (ty, a, b, w)) in edges.iter().enumerate() {
        let mut props = Map::new();
        if let Some(w) = w {
            props.insert("w".into(), serde_json::json!(w));
        }
        d.edges.push(DeltaEdge {
            id: EdgeIdentity::Virtual {
                type_id: (*ty).into(),
                source: nid(*a),
                target: nid(*b),
                row: vec![KeyValue::Int(row as i64)],
            },
            type_id: TypeId::new(*ty),
            properties: props,
        });
    }
    s.apply(&t, d, true).unwrap();
    s
}

fn chain(n: i64) -> Vec<(&'static str, i64, i64, Option<f64>)> {
    (1..n).map(|i| ("k", i, i + 1, None)).collect()
}

fn limits() -> AlgorithmLimits {
    AlgorithmLimits::default()
}

#[test]
fn bfs_finds_min_hop_path_respecting_direction() {
    let s = scene(
        4,
        &[("k", 1, 2, None), ("k", 2, 3, None), ("k", 4, 3, None)],
    );
    let v = GraphView::from_scene(&s, AlgorithmScope::Loaded).unwrap();
    let out = shortest_path_bfs(
        &v,
        &key(1),
        &key(3),
        &TraversalOptions::default(),
        &limits(),
    )
    .unwrap();
    let p = out.value.unwrap();
    assert_eq!(p.nodes, vec![key(1), key(2), key(3)]);
    assert_eq!(p.cost, 2.0);
    // 1 -> 4 needs the 4->3 edge backwards.
    let none = shortest_path_bfs(
        &v,
        &key(1),
        &key(4),
        &TraversalOptions::default(),
        &limits(),
    )
    .unwrap();
    assert!(none.value.is_none());
    let both = shortest_path_bfs(
        &v,
        &key(1),
        &key(4),
        &TraversalOptions::undirected(),
        &limits(),
    )
    .unwrap();
    assert_eq!(both.value.unwrap().nodes.len(), 4);
}

#[test]
fn bfs_edge_type_filter() {
    let s = scene(
        3,
        &[("a", 1, 2, None), ("b", 2, 3, None), ("a", 1, 3, None)],
    );
    let v = GraphView::from_scene(&s, AlgorithmScope::Loaded).unwrap();
    let opts = TraversalOptions {
        direction: Direction::Outgoing,
        edge_types: vec![TypeId::new("b")],
    };
    let r = shortest_path_bfs(&v, &key(1), &key(3), &opts, &limits()).unwrap();
    assert!(r.value.is_none());
}

#[test]
fn no_path_is_limited_to_the_scope() {
    // G21: a missing path in the loaded graph never claims "no path".
    let s = scene(312, &[]);
    let v = GraphView::from_scene(&s, AlgorithmScope::Loaded).unwrap();
    let r = shortest_path_bfs(
        &v,
        &key(1),
        &key(2),
        &TraversalOptions::default(),
        &limits(),
    )
    .unwrap();
    assert!(r.value.is_none());
    let text = r.path_caveat();
    assert!(text.contains("312 loaded nodes"), "{text}");
    assert!(
        text.contains("does not mean the database has no path"),
        "{text}"
    );
    assert_eq!(
        r.caveat(),
        "Computed on the 312 loaded nodes; the database may have more paths."
    );
}

#[test]
fn visible_scope_excludes_hidden_nodes() {
    let mut s = scene(3, &chain(3));
    s.set_hidden(&[key(2)], true);
    let v = GraphView::from_scene(&s, AlgorithmScope::Visible).unwrap();
    assert_eq!(v.node_count(), 2);
    assert_eq!(v.edge_count(), 0);
    let r = shortest_path_bfs(
        &v,
        &key(1),
        &key(3),
        &TraversalOptions::default(),
        &limits(),
    )
    .unwrap();
    assert_eq!(r.scope, AlgorithmScope::Visible);
    assert!(r.path_caveat().contains("2 visible nodes"));
    assert!(matches!(
        shortest_path_bfs(
            &v,
            &key(2),
            &key(3),
            &TraversalOptions::default(),
            &limits()
        ),
        Err(AlgorithmError::UnknownNode(_))
    ));
    assert!(matches!(
        GraphView::from_scene(&s, AlgorithmScope::BoundedDatabase),
        Err(AlgorithmError::UnsupportedScope)
    ));
}

#[test]
fn bfs_reports_node_limit() {
    let s = scene(50, &chain(50));
    let v = GraphView::from_scene(&s, AlgorithmScope::Loaded).unwrap();
    let lim = AlgorithmLimits {
        max_nodes: 10,
        ..limits()
    };
    let r = shortest_path_bfs(&v, &key(1), &key(50), &TraversalOptions::default(), &lim).unwrap();
    assert!(r.value.is_none());
    assert_eq!(r.stopped_early, Some(StopReason::NodeLimit));
    assert!(r.path_caveat().contains("node limit"));
}

#[test]
fn dijkstra_prefers_cheaper_longer_route() {
    let s = scene(
        4,
        &[
            ("k", 1, 4, Some(10.0)),
            ("k", 1, 2, Some(1.0)),
            ("k", 2, 3, Some(1.0)),
            ("k", 3, 4, Some(1.0)),
        ],
    );
    let v = GraphView::from_scene(&s, AlgorithmScope::Loaded).unwrap();
    let w = WeightSpec {
        property: "w".into(),
        missing: MissingWeightPolicy::Error,
    };
    let r = shortest_path_dijkstra(
        &v,
        &key(1),
        &key(4),
        &TraversalOptions::default(),
        &w,
        &limits(),
    )
    .unwrap();
    let p = r.value.unwrap();
    assert_eq!(p.nodes.len(), 4);
    assert_eq!(p.cost, 3.0);
}

#[test]
fn dijkstra_rejects_negative_weights() {
    // G22.
    let s = scene(3, &[("k", 1, 2, Some(1.0)), ("k", 2, 3, Some(-2.0))]);
    let v = GraphView::from_scene(&s, AlgorithmScope::Loaded).unwrap();
    let w = WeightSpec {
        property: "w".into(),
        missing: MissingWeightPolicy::SkipEdge,
    };
    let err = shortest_path_dijkstra(
        &v,
        &key(1),
        &key(2),
        &TraversalOptions::default(),
        &w,
        &limits(),
    )
    .unwrap_err();
    assert!(matches!(err, AlgorithmError::NegativeWeight { value, .. } if value == -2.0));
    let bad_default = WeightSpec {
        property: "w".into(),
        missing: MissingWeightPolicy::Default(-1.0),
    };
    assert!(
        shortest_path_dijkstra(
            &v,
            &key(1),
            &key(2),
            &TraversalOptions::default(),
            &bad_default,
            &limits()
        )
        .is_err()
    );
}

#[test]
fn dijkstra_missing_weight_policies() {
    let s = scene(
        3,
        &[
            ("k", 1, 2, None),
            ("k", 2, 3, Some(2.0)),
            ("k", 1, 3, Some(9.0)),
        ],
    );
    let v = GraphView::from_scene(&s, AlgorithmScope::Loaded).unwrap();
    let run = |missing| {
        shortest_path_dijkstra(
            &v,
            &key(1),
            &key(3),
            &TraversalOptions::default(),
            &WeightSpec {
                property: "w".into(),
                missing,
            },
            &limits(),
        )
    };
    assert_eq!(
        run(MissingWeightPolicy::SkipEdge)
            .unwrap()
            .value
            .unwrap()
            .cost,
        9.0
    );
    assert_eq!(
        run(MissingWeightPolicy::Default(1.0))
            .unwrap()
            .value
            .unwrap()
            .cost,
        3.0
    );
    assert!(matches!(
        run(MissingWeightPolicy::Error),
        Err(AlgorithmError::MissingWeight { .. })
    ));
}

#[test]
fn weak_and_strong_components() {
    let s = scene(
        6,
        &[
            ("k", 1, 2, None),
            ("k", 2, 3, None),
            ("k", 3, 1, None),
            ("k", 3, 4, None),
            ("k", 5, 6, None),
        ],
    );
    let v = GraphView::from_scene(&s, AlgorithmScope::Loaded).unwrap();
    let weak = connected_components(&v, &TraversalOptions::undirected(), &limits()).unwrap();
    assert_eq!(weak.value.groups.len(), 2);
    assert_eq!(weak.value.groups[0].len(), 4);
    let strong =
        strongly_connected_components(&v, &TraversalOptions::default(), &limits()).unwrap();
    let sizes: Vec<usize> = strong.value.groups.iter().map(Vec::len).collect();
    assert_eq!(sizes, vec![3, 1, 1, 1]);
    assert_eq!(
        strong.value.component_of(&key(1)),
        strong.value.component_of(&key(3))
    );
}

#[test]
fn tarjan_is_iterative_on_long_chains() {
    let n = 20_000;
    let mut edges = chain(n);
    edges.push(("k", n, 1, None));
    let s = scene(n, &edges);
    let v = GraphView::from_scene(&s, AlgorithmScope::Loaded).unwrap();
    let lim = AlgorithmLimits {
        max_nodes: 50_000,
        ..limits()
    };
    let strong = strongly_connected_components(&v, &TraversalOptions::default(), &lim).unwrap();
    assert_eq!(strong.value.groups.len(), 1);
}

#[test]
fn global_algorithms_refuse_oversized_graphs() {
    let s = scene(20, &[]);
    let v = GraphView::from_scene(&s, AlgorithmScope::Loaded).unwrap();
    let lim = AlgorithmLimits {
        max_nodes: 10,
        ..limits()
    };
    assert!(matches!(
        pagerank(
            &v,
            &TraversalOptions::default(),
            &PageRankParams::default(),
            &lim
        ),
        Err(AlgorithmError::TooLarge { nodes: 20, max: 10 })
    ));
}

#[test]
fn degree_counts_in_out_and_self_loops() {
    let s = scene(
        3,
        &[("k", 1, 2, None), ("k", 1, 3, None), ("k", 2, 2, None)],
    );
    let v = GraphView::from_scene(&s, AlgorithmScope::Loaded).unwrap();
    let d = degree_centrality(&v, &TraversalOptions::default(), &limits()).unwrap();
    let e1 = &d.value[0];
    assert_eq!((e1.in_degree, e1.out_degree, e1.total), (0, 2, 2));
    let e2 = &d.value[1];
    assert_eq!((e2.in_degree, e2.out_degree), (2, 1));
    let top = top_degree(&d.value, DegreeKind::Total, 1);
    assert_eq!(top[0].node, key(2));
}

#[test]
fn pagerank_sums_to_one_and_ranks_the_sink() {
    let s = scene(
        4,
        &[("k", 1, 4, None), ("k", 2, 4, None), ("k", 3, 4, None)],
    );
    let v = GraphView::from_scene(&s, AlgorithmScope::Loaded).unwrap();
    let r = pagerank(
        &v,
        &TraversalOptions::default(),
        &PageRankParams::default(),
        &limits(),
    )
    .unwrap();
    let sum: f64 = r.value.scores.iter().map(|(_, s)| s).sum();
    assert!((sum - 1.0).abs() < 1e-9);
    assert!(r.value.converged);
    let best = r
        .value
        .scores
        .iter()
        .max_by(|a, b| a.1.total_cmp(&b.1))
        .unwrap();
    assert_eq!(best.0, key(4));
}

#[test]
fn pagerank_reports_iteration_limit() {
    let s = scene(3, &chain(3));
    let v = GraphView::from_scene(&s, AlgorithmScope::Loaded).unwrap();
    let lim = AlgorithmLimits {
        max_iterations: 1,
        ..limits()
    };
    let r = pagerank(
        &v,
        &TraversalOptions::default(),
        &PageRankParams::default(),
        &lim,
    )
    .unwrap();
    assert!(!r.value.converged);
    assert_eq!(r.stopped_early, Some(StopReason::IterationLimit));
    assert!(r.caveat().contains("iteration limit"));
}

#[test]
fn cancel_flag_stops_work() {
    let s = scene(10, &chain(10));
    let v = GraphView::from_scene(&s, AlgorithmScope::Loaded).unwrap();
    let flag = Arc::new(AtomicBool::new(true));
    let lim = AlgorithmLimits {
        cancel: Some(flag),
        ..limits()
    };
    let r = pagerank(
        &v,
        &TraversalOptions::default(),
        &PageRankParams::default(),
        &lim,
    )
    .unwrap();
    assert_eq!(r.stopped_early, Some(StopReason::Cancelled));
}

/// Two 5-cliques joined by one edge.
fn barbell() -> Scene {
    let mut edges = Vec::new();
    for base in [0, 5] {
        for i in 1..=5 {
            for j in (i + 1)..=5 {
                edges.push(("k", base + i, base + j, None));
            }
        }
    }
    edges.push(("k", 5, 6, None));
    scene(10, &edges)
}

#[test]
fn communities_split_a_barbell_deterministically() {
    let s = barbell();
    let v = GraphView::from_scene(&s, AlgorithmScope::Loaded).unwrap();
    for method in [CommunityMethod::Louvain, CommunityMethod::LabelPropagation] {
        let params = CommunityParams { method, seed: 3 };
        let a = communities(&v, &TraversalOptions::default(), &params, &limits()).unwrap();
        let b = communities(&v, &TraversalOptions::default(), &params, &limits()).unwrap();
        assert_eq!(a, b, "{method:?} is deterministic");
        assert_eq!(a.value.groups.len(), 2, "{method:?}: {:?}", a.value.groups);
        assert!(a.value.modularity > 0.3, "{method:?}");
    }
}

#[test]
fn directed_cycles_with_examples() {
    let s = scene(
        5,
        &[
            ("k", 1, 2, None),
            ("k", 2, 3, None),
            ("k", 3, 1, None),
            ("k", 4, 4, None),
            ("k", 3, 5, None),
        ],
    );
    let v = GraphView::from_scene(&s, AlgorithmScope::Loaded).unwrap();
    let r = find_cycles(&v, &TraversalOptions::default(), 10, &limits()).unwrap();
    assert!(r.value.has_cycle);
    assert_eq!(r.value.nodes_on_cycles, 4);
    assert_eq!(r.value.examples.len(), 2);
    let tri = &r.value.examples[0];
    assert_eq!(tri.nodes, vec![key(1), key(2), key(3)]);
    assert_eq!(tri.edges.len(), 3);
    assert_eq!(r.value.examples[1].nodes, vec![key(4)]);

    let bounded = find_cycles(&v, &TraversalOptions::default(), 1, &limits()).unwrap();
    assert_eq!(bounded.value.examples.len(), 1);
    assert_eq!(bounded.stopped_early, Some(StopReason::CycleLimit));
}

#[test]
fn acyclic_graph_has_no_cycles() {
    let s = scene(4, &chain(4));
    let v = GraphView::from_scene(&s, AlgorithmScope::Loaded).unwrap();
    let r = find_cycles(&v, &TraversalOptions::default(), 10, &limits()).unwrap();
    assert!(!r.value.has_cycle);
    let u = find_cycles(&v, &TraversalOptions::undirected(), 10, &limits()).unwrap();
    assert!(!u.value.has_cycle);
}

#[test]
fn undirected_cycles_close_with_tree_paths() {
    // Square 1-2-3-4-1 plus parallel 1->2 edges.
    let s = scene(
        4,
        &[
            ("k", 1, 2, None),
            ("k", 2, 3, None),
            ("k", 3, 4, None),
            ("k", 4, 1, None),
            ("k", 2, 1, None),
        ],
    );
    let v = GraphView::from_scene(&s, AlgorithmScope::Loaded).unwrap();
    let r = find_cycles(&v, &TraversalOptions::undirected(), 10, &limits()).unwrap();
    assert!(r.value.has_cycle);
    assert_eq!(r.value.examples.len(), 2);
    for c in &r.value.examples {
        assert_eq!(c.nodes.len(), c.edges.len());
        // Every consecutive pair is joined by the listed edge.
        for (i, e) in c.edges.iter().enumerate() {
            let a = &c.nodes[i];
            let b = &c.nodes[(i + 1) % c.nodes.len()];
            let edge = s.edge(e).unwrap();
            let (src, dst) = (edge.id.source().canonical(), edge.id.target().canonical());
            assert!(
                (&src == a && &dst == b) || (&src == b && &dst == a),
                "edge {i} of {c:?}"
            );
        }
    }
}
