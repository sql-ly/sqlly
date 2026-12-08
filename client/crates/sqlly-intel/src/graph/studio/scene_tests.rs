use super::*;
use crate::graph::studio::identity::KeyValue;

fn scope() -> SourceScope {
    SourceScope::new("c1", "Sales")
}

fn nid(t: &str, k: i64) -> NodeIdentity {
    NodeIdentity::new(scope(), t, vec![KeyValue::Int(k)])
}

fn node(t: &str, k: i64) -> DeltaNode {
    DeltaNode {
        id: nid(t, k),
        type_id: TypeId::new(t),
        caption: format!("{t} {k}"),
        properties: Map::new(),
    }
}

fn edge(t: &str, s: NodeIdentity, d: NodeIdentity, row: i64) -> DeltaEdge {
    DeltaEdge {
        id: EdgeIdentity::Virtual {
            type_id: t.into(),
            source: s,
            target: d,
            row: vec![KeyValue::Int(row)],
        },
        type_id: TypeId::new(t),
        properties: Map::new(),
    }
}

fn star(scene: &mut Scene, center: i64, leaves: &[i64]) -> ExpansionId {
    let t = scene.begin(ExpansionKind::Expand, "x", vec![nid("C", center)]);
    let mut d = GraphDelta::default();
    d.nodes.push(node("C", center));
    for &l in leaves {
        d.nodes.push(node("O", l));
        d.edges
            .push(edge("placed", nid("C", center), nid("O", l), l));
    }
    scene.apply(&t, d, false).unwrap();
    t.expansion
}

#[test]
fn same_node_from_two_roots_is_one_node_with_both_edge_sets() {
    let mut s = Scene::new(scope());
    star(&mut s, 1, &[10, 11]);
    star(&mut s, 2, &[11, 12]);
    assert_eq!(s.node_count(), 5);
    assert_eq!(s.edge_count(), 4);
    let shared = s.node(&nid("O", 11).canonical()).unwrap();
    assert_eq!(shared.provenance.len(), 2);
}

#[test]
fn collapse_keeps_shared_pinned_and_root_nodes() {
    let mut s = Scene::new(scope());
    let a = star(&mut s, 1, &[10, 11]);
    star(&mut s, 2, &[11, 12]);
    s.set_pinned(&[nid("O", 10).canonical()], true);
    s.collapse(a).unwrap();
    assert!(s.node(&nid("O", 11).canonical()).is_some(), "shared stays");
    assert!(s.node(&nid("O", 10).canonical()).is_some(), "pinned stays");
    assert!(
        s.node(&nid("C", 1).canonical()).is_none(),
        "only-a node goes"
    );
    // Edges of the collapsed expansion are gone even if endpoints stayed.
    assert_eq!(s.edge_count(), 2);
}

#[test]
fn parallel_edges_and_self_loops_are_distinct() {
    let mut s = Scene::new(scope());
    let t = s.begin(ExpansionKind::Expand, "x", vec![]);
    let mut d = GraphDelta::default();
    d.nodes.push(node("P", 1));
    d.nodes.push(node("P", 2));
    d.edges.push(edge("k", nid("P", 1), nid("P", 2), 1));
    d.edges.push(edge("k", nid("P", 1), nid("P", 2), 2));
    d.edges.push(edge("k", nid("P", 2), nid("P", 1), 3));
    d.edges.push(edge("k", nid("P", 1), nid("P", 1), 4));
    s.apply(&t, d, false).unwrap();
    assert_eq!(s.edge_count(), 4);
    let ids: Vec<String> = s.edges().map(|e| e.id.canonical()).collect();
    let (i0, n0) = s.parallel_index(&ids[0]);
    let (i1, n1) = s.parallel_index(&ids[1]);
    assert_eq!(n0, 3);
    assert_eq!(n1, 3);
    assert_ne!(i0, i1);
    assert!(s.edges().any(|e| e.id.is_self_loop()));
}

#[test]
fn cancelled_and_rescoped_results_are_discarded() {
    let mut s = Scene::new(scope());
    let t = s.begin(ExpansionKind::Expand, "x", vec![]);
    s.cancel(&t);
    let mut d = GraphDelta::default();
    d.nodes.push(node("P", 1));
    assert_eq!(s.apply(&t, d.clone(), false), Err(SceneError::Stale));

    let t2 = s.begin(ExpansionKind::Expand, "y", vec![]);
    s.rescope(SourceScope::new("c1", "Other"));
    assert_eq!(s.apply(&t2, d, false), Err(SceneError::WrongScope));
    assert!(s.is_empty());
}

#[test]
fn failure_keeps_the_previous_scene() {
    let mut s = Scene::new(scope());
    star(&mut s, 1, &[10]);
    let t = s.begin(ExpansionKind::Expand, "x", vec![]);
    s.fail(&t, "timeout");
    assert_eq!(s.node_count(), 2);
    assert_eq!(
        s.expansion(t.expansion).unwrap().status,
        SceneStatus::Failed
    );
}

#[test]
fn caps_drop_and_mark_partial() {
    let mut s = Scene::new(scope());
    s.node_cap = 3;
    let e = star(&mut s, 1, &[10, 11, 12, 13]);
    assert_eq!(s.node_count(), 3);
    let exp = s.expansion(e).unwrap();
    assert!(exp.truncated);
    assert_eq!(exp.status, SceneStatus::Partial);
    assert_eq!(exp.dropped_nodes, 2);
    // No edge points at a node that was not admitted.
    for e in s.edges() {
        assert!(s.node(&e.id.target().canonical()).is_some());
    }
}

#[test]
fn hide_is_not_remove_and_undo_restores() {
    let mut s = Scene::new(scope());
    star(&mut s, 1, &[10, 11]);
    let k = nid("O", 10).canonical();
    s.set_hidden(std::slice::from_ref(&k), true);
    assert_eq!(s.node_count(), 3);
    assert_eq!(s.visible_nodes().count(), 2);
    assert_eq!(s.visible_edges().count(), 1);
    s.remove(std::slice::from_ref(&k));
    assert_eq!(s.node_count(), 2);
    s.undo();
    assert_eq!(s.node_count(), 3);
    s.redo();
    assert_eq!(s.node_count(), 2);
}

#[test]
fn foreign_scope_nodes_never_enter() {
    let mut s = Scene::new(scope());
    let t = s.begin(ExpansionKind::Search, "x", vec![]);
    let mut d = GraphDelta::default();
    let mut n = node("P", 1);
    n.id.scope = SourceScope::new("c2", "Sales");
    d.nodes.push(n);
    s.apply(&t, d, true).unwrap();
    assert!(s.is_empty());
}

#[test]
fn hydrate_fills_bare_nodes_without_touching_provenance() {
    let mut s = Scene::new(scope());
    let a = star(&mut s, 1, &[10]);
    assert_eq!(s.bare_nodes().len(), 2);
    let mut named = node("O", 10);
    named.caption = "Lisbon".into();
    named
        .properties
        .insert("name".into(), Value::from("Lisbon"));
    let stranger = node("O", 99);
    assert_eq!(s.hydrate(vec![named, stranger]), 1);
    let n = s.node(&nid("O", 10).canonical()).unwrap();
    assert_eq!(n.caption, "Lisbon");
    assert_eq!(n.provenance, BTreeSet::from([a]));
    assert!(s.node(&nid("O", 99).canonical()).is_none());
    assert_eq!(s.bare_nodes().len(), 1);
}
