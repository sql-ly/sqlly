//! Evidence-based lineage (FST-012 Lite). Edges join stable resource keys and
//! carry their evidence and confidence; a name match alone never makes an edge.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use chrono::{DateTime, Utc};

use crate::definition::DecodedDefinition;
use crate::model::{Item, ResourceKey};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Confidence {
    Declared,
    InferredFromCode,
    Observed,
    Candidate,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum EdgeKind {
    /// Item definition / model relation declares the dependency.
    Declared,
    /// Found by scanning a definition for another item's id.
    StaticReference,
    /// A job/monitoring record exposed source and target.
    ObservedExecution,
    ShortcutTarget,
}

impl EdgeKind {
    pub fn confidence(self) -> Confidence {
        match self {
            EdgeKind::Declared | EdgeKind::ShortcutTarget => Confidence::Declared,
            EdgeKind::StaticReference => Confidence::InferredFromCode,
            EdgeKind::ObservedExecution => Confidence::Observed,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DependencyEdge {
    /// Upstream (data flows from here).
    pub from: ResourceKey,
    /// Downstream consumer.
    pub to: ResourceKey,
    pub kind: EdgeKind,
    /// Short evidence description, e.g. the part path that held the id.
    pub evidence: String,
    pub observed_at: DateTime<Utc>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    Upstream,
    Downstream,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LineageRow {
    pub key: ResourceKey,
    /// 1 = direct neighbor.
    pub depth: usize,
    /// The edge that reached this row (from the BFS parent).
    pub edge: DependencyEdge,
    /// Other kinds of evidence joining the same two items in the same
    /// direction (a declared link a run also showed), strongest first.
    pub also: Vec<EdgeKind>,
    /// The node belongs to a cycle (strongly connected component > 1, or self loop).
    pub in_cycle: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Coverage {
    pub inspected: usize,
    pub total: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LineageGraph {
    pub edges: Vec<DependencyEdge>,
    /// Items whose definition (or other evidence source) was examined.
    pub inspected: BTreeSet<ResourceKey>,
}

impl LineageGraph {
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds an edge unless one with the same (from, to, kind) exists. Self
    /// edges are kept (they mark a cycle). This looks at every edge held:
    /// to add many, use [`Self::add_edges`].
    pub fn add_edge(&mut self, edge: DependencyEdge) {
        let exists = self
            .edges
            .iter()
            .any(|e| e.from == edge.from && e.to == edge.to && e.kind == edge.kind);
        if !exists {
            self.edges.push(edge);
        }
    }

    /// [`Self::add_edge`] for a batch, in order: the edges already held are
    /// indexed once, so the cost does not grow with their number per edge
    /// added.
    pub fn add_edges(&mut self, edges: impl IntoIterator<Item = DependencyEdge>) {
        let identity = |e: &DependencyEdge| (e.from.clone(), e.to.clone(), e.kind);
        let mut seen: HashSet<(ResourceKey, ResourceKey, EdgeKind)> =
            self.edges.iter().map(identity).collect();
        for edge in edges {
            if seen.insert(identity(&edge)) {
                self.edges.push(edge);
            }
        }
    }

    pub fn mark_inspected(&mut self, key: ResourceKey) {
        self.inspected.insert(key);
    }

    /// Edges each definition states in a structured field (see
    /// [`crate::evidence`]): Declared or Shortcut, never inferred. Owners are
    /// marked inspected.
    pub fn declare_from_definitions(
        &mut self,
        items: &[Item],
        definitions: &[(ResourceKey, &DecodedDefinition)],
        observed_at: DateTime<Utc>,
    ) {
        for (owner, _) in definitions {
            self.mark_inspected(owner.clone());
        }
        self.add_edges(crate::evidence::declared_edges(
            items,
            definitions,
            observed_at,
        ));
    }

    /// For each `(owner, definition)`: marks owner inspected; for every other
    /// item in `items` whose id (case-insensitive GUID) appears in any text
    /// part of the owner's definition, adds `StaticReference` edge
    /// `referenced → owner` with evidence = the part path. Ids shorter than
    /// 8 characters are ignored. Display names are never matched.
    ///
    /// Each text part is read once: its GUIDs are pulled out in one pass
    /// and looked up among the item ids, so the cost follows the size of
    /// the definitions, not that size times the number of items. Only an
    /// id that is not a GUID (none in a real tenant) is searched for.
    pub fn infer_from_definitions(
        &mut self,
        items: &[Item],
        definitions: &[(ResourceKey, &DecodedDefinition)],
        observed_at: DateTime<Utc>,
    ) {
        // Lowercase GUID id to the items carrying it, and the other ids.
        let mut by_guid: HashMap<String, Vec<usize>> = HashMap::new();
        let mut searched: Vec<(usize, String)> = Vec::new();
        for (ix, item) in items.iter().enumerate() {
            if item.key.item_id.len() < 8 {
                continue;
            }
            let id = item.key.item_id.to_ascii_lowercase();
            if crate::cross_env::is_guid(&id) {
                by_guid.entry(id).or_default().push(ix);
            } else {
                searched.push((ix, id));
            }
        }

        let mut found = Vec::new();
        for (owner, definition) in definitions {
            self.mark_inspected(owner.clone());
            // Item index to the first part naming it, in item order.
            let mut first_part: BTreeMap<usize, &str> = BTreeMap::new();
            for part in &definition.parts {
                let Some(text) = part.text.as_deref() else {
                    continue;
                };
                for (_, id) in crate::cross_env::guids_in(text) {
                    for &ix in by_guid.get(&id).map_or(&[][..], Vec::as_slice) {
                        first_part.entry(ix).or_insert(&part.path);
                    }
                }
                if !searched.is_empty() {
                    let lower = text.to_ascii_lowercase();
                    for (ix, needle) in &searched {
                        if !first_part.contains_key(ix) && contains_id(&lower, needle) {
                            first_part.insert(*ix, &part.path);
                        }
                    }
                }
            }
            for (ix, path) in first_part {
                let item = &items[ix];
                if &item.key == owner {
                    continue;
                }
                found.push(DependencyEdge {
                    from: item.key.clone(),
                    to: owner.clone(),
                    kind: EdgeKind::StaticReference,
                    evidence: path.to_string(),
                    observed_at,
                });
            }
        }
        self.add_edges(found);
    }

    /// BFS from `start` up to `max_depth`, each node listed once at its
    /// shallowest depth; deterministic order (depth, then item id).
    pub fn walk(
        &self,
        start: &ResourceKey,
        direction: Direction,
        max_depth: usize,
    ) -> Vec<LineageRow> {
        let cyclic: BTreeSet<ResourceKey> = self.cycles().into_iter().flatten().collect();
        let directed = self.directed_pairs();
        let mut adj: BTreeMap<&ResourceKey, Vec<&DependencyEdge>> = BTreeMap::new();
        let mut pair_kinds: BTreeMap<(&ResourceKey, &ResourceKey), Vec<EdgeKind>> = BTreeMap::new();
        for edge in &self.edges {
            if contradicted(edge, &directed) {
                continue;
            }
            let near = match direction {
                Direction::Downstream => &edge.from,
                Direction::Upstream => &edge.to,
            };
            adj.entry(near).or_default().push(edge);
            pair_kinds
                .entry((&edge.from, &edge.to))
                .or_default()
                .push(edge.kind);
        }
        let mut visited: BTreeSet<&ResourceKey> = BTreeSet::from([start]);
        let mut frontier: Vec<&ResourceKey> = vec![start];
        let mut rows = Vec::new();
        for depth in 1..=max_depth {
            // Next level: neighbor -> best (parent, edge) by a stable ordering.
            let mut next: BTreeMap<&ResourceKey, &DependencyEdge> = BTreeMap::new();
            for node in &frontier {
                let Some(edges) = adj.get(node) else {
                    continue;
                };
                for &edge in edges {
                    let far = match direction {
                        Direction::Downstream => &edge.to,
                        Direction::Upstream => &edge.from,
                    };
                    if visited.contains(far) {
                        continue;
                    }
                    next.entry(far)
                        .and_modify(|cur| {
                            if edge_rank(edge, direction) < edge_rank(cur, direction) {
                                *cur = edge;
                            }
                        })
                        .or_insert(edge);
                }
            }
            if next.is_empty() {
                break;
            }
            let mut level: Vec<(&ResourceKey, &DependencyEdge)> = next.into_iter().collect();
            level.sort_by(|a, b| {
                (&a.0.item_id, &a.0.workspace_id).cmp(&(&b.0.item_id, &b.0.workspace_id))
            });
            frontier = level.iter().map(|(k, _)| *k).collect();
            for (key, edge) in level {
                visited.insert(key);
                let mut also: Vec<EdgeKind> = pair_kinds
                    .get(&(&edge.from, &edge.to))
                    .into_iter()
                    .flatten()
                    .copied()
                    .filter(|&k| k != edge.kind)
                    .collect();
                also.sort_by_key(|k| (k.confidence(), *k));
                also.dedup();
                rows.push(LineageRow {
                    key: key.clone(),
                    depth,
                    edge: edge.clone(),
                    also,
                    in_cycle: cyclic.contains(key),
                });
            }
        }
        rows
    }

    /// `(from, to)` pairs whose direction is known from a declared,
    /// shortcut or observed edge.
    fn directed_pairs(&self) -> BTreeSet<(&ResourceKey, &ResourceKey)> {
        self.edges
            .iter()
            .filter(|e| e.kind != EdgeKind::StaticReference)
            .map(|e| (&e.from, &e.to))
            .collect()
    }

    /// Strongly connected components with more than one node, plus self
    /// loops (Tarjan, iterative). Each cycle sorted; list sorted.
    pub fn cycles(&self) -> Vec<Vec<ResourceKey>> {
        let nodes: Vec<&ResourceKey> = self
            .edges
            .iter()
            .flat_map(|e| [&e.from, &e.to])
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let index_of: BTreeMap<&ResourceKey, usize> =
            nodes.iter().enumerate().map(|(i, k)| (*k, i)).collect();
        // An ID found in a definition says the two items are related, not
        // which way data flows: a pipeline names both what it reads and what
        // it writes. When a declared or observed edge already gives the
        // direction for that pair, the inferred reverse edge is not evidence
        // of a loop, so it is left out here.
        let directed = self.directed_pairs();
        let mut adj: Vec<Vec<usize>> = vec![Vec::new(); nodes.len()];
        for e in &self.edges {
            if contradicted(e, &directed) {
                continue;
            }
            adj[index_of[&e.from]].push(index_of[&e.to]);
        }

        let n = nodes.len();
        let mut index: Vec<Option<usize>> = vec![None; n];
        let mut low = vec![0usize; n];
        let mut on_stack = vec![false; n];
        let mut stack: Vec<usize> = Vec::new();
        let mut counter = 0usize;
        let mut out: Vec<Vec<ResourceKey>> = Vec::new();

        for root in 0..n {
            if index[root].is_some() {
                continue;
            }
            // Explicit call stack of (node, next neighbor position).
            let mut calls: Vec<(usize, usize)> = vec![(root, 0)];
            index[root] = Some(counter);
            low[root] = counter;
            counter += 1;
            stack.push(root);
            on_stack[root] = true;
            while let Some(&(v, pos)) = calls.last() {
                if let Some(&w) = adj[v].get(pos) {
                    if let Some(top) = calls.last_mut() {
                        top.1 += 1;
                    }
                    match index[w] {
                        None => {
                            index[w] = Some(counter);
                            low[w] = counter;
                            counter += 1;
                            stack.push(w);
                            on_stack[w] = true;
                            calls.push((w, 0));
                        }
                        Some(wi) if on_stack[w] => low[v] = low[v].min(wi),
                        Some(_) => {}
                    }
                    continue;
                }
                calls.pop();
                if let Some(&(parent, _)) = calls.last() {
                    low[parent] = low[parent].min(low[v]);
                }
                if Some(low[v]) == index[v] {
                    let mut component = Vec::new();
                    while let Some(w) = stack.pop() {
                        on_stack[w] = false;
                        component.push(w);
                        if w == v {
                            break;
                        }
                    }
                    if component.len() > 1 || adj[v].contains(&v) {
                        let mut keys: Vec<ResourceKey> =
                            component.into_iter().map(|i| nodes[i].clone()).collect();
                        keys.sort();
                        out.push(keys);
                    }
                }
            }
        }
        out.sort();
        out
    }

    pub fn coverage(&self, total_items: usize) -> Coverage {
        Coverage {
            inspected: self.inspected.len().min(total_items),
            total: total_items,
        }
    }
}

/// Whole-token match so an id inside a longer hex/alphanumeric run does not count.
pub(crate) fn contains_id(haystack: &str, needle: &str) -> bool {
    let bytes = haystack.as_bytes();
    haystack.match_indices(needle).any(|(at, _)| {
        let before = at.checked_sub(1).map(|i| bytes[i]);
        let after = bytes.get(at + needle.len()).copied();
        !before.is_some_and(|b| b.is_ascii_alphanumeric())
            && !after.is_some_and(|b| b.is_ascii_alphanumeric())
    })
}

/// Preference when several edges reach the same node at one depth: parent by
/// item id, then strongest evidence, then evidence text.
fn edge_rank(
    edge: &DependencyEdge,
    direction: Direction,
) -> (&str, &str, Confidence, EdgeKind, &str) {
    let parent = match direction {
        Direction::Downstream => &edge.from,
        Direction::Upstream => &edge.to,
    };
    (
        parent.item_id.as_str(),
        parent.workspace_id.as_str(),
        edge.kind.confidence(),
        edge.kind,
        edge.evidence.as_str(),
    )
}

/// An inferred (ID-in-definition) edge whose reverse direction is already
/// known from a declared or observed edge. Such an edge says the items are
/// related, not that data flows this way, so walks and cycle checks skip it.
fn contradicted(edge: &DependencyEdge, directed: &BTreeSet<(&ResourceKey, &ResourceKey)>) -> bool {
    edge.kind == EdgeKind::StaticReference && directed.contains(&(&edge.to, &edge.from))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::definition::{DecodedPart, PartKind};
    use crate::model::ItemType;
    use chrono::TimeZone;

    const WS: &str = "11111111-1111-1111-1111-111111111111";

    fn at() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 1, 2, 3, 4, 5).unwrap()
    }

    fn key(id: &str) -> ResourceKey {
        ResourceKey {
            workspace_id: WS.into(),
            item_id: id.into(),
        }
    }

    fn item(id: &str, name: &str) -> Item {
        Item {
            key: key(id),
            item_type: ItemType::Notebook,
            display_name: name.into(),
            description: None,
            folder_id: None,
        }
    }

    fn edge(from: &str, to: &str, kind: EdgeKind) -> DependencyEdge {
        DependencyEdge {
            from: key(from),
            to: key(to),
            kind,
            evidence: format!("{from}->{to}"),
            observed_at: at(),
        }
    }

    fn def(parts: &[(&str, &str)]) -> DecodedDefinition {
        DecodedDefinition {
            format: None,
            parts: parts
                .iter()
                .map(|(path, text)| DecodedPart {
                    path: (*path).into(),
                    kind: PartKind::Text,
                    bytes: text.as_bytes().to_vec(),
                    sha256: String::new(),
                    text: Some((*text).into()),
                })
                .collect(),
            rejected: Vec::new(),
        }
    }

    fn graph(edges: &[(&str, &str)]) -> LineageGraph {
        let mut g = LineageGraph::new();
        for (f, t) in edges {
            g.add_edge(edge(f, t, EdgeKind::Declared));
        }
        g
    }

    const LAKE: &str = "aaaaaaaa-0000-0000-0000-000000000001";
    const NOTE: &str = "bbbbbbbb-0000-0000-0000-000000000002";
    const PIPE: &str = "cccccccc-0000-0000-0000-000000000003";

    #[test]
    fn a_row_lists_every_kind_of_evidence_for_its_link() {
        let ws = |id: &str| ResourceKey {
            workspace_id: WS.into(),
            item_id: id.into(),
        };
        let mut g = LineageGraph::new();
        for kind in [EdgeKind::ObservedExecution, EdgeKind::Declared] {
            g.add_edge(DependencyEdge {
                from: ws("pipe"),
                to: ws("nb"),
                kind,
                evidence: format!("{kind:?}"),
                observed_at: at(),
            });
        }
        let rows = g.walk(&ws("pipe"), Direction::Downstream, 3);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].edge.kind, EdgeKind::Declared);
        assert_eq!(rows[0].also, [EdgeKind::ObservedExecution]);
    }

    #[test]
    fn edge_kinds_carry_their_confidence() {
        assert_eq!(EdgeKind::Declared.confidence(), Confidence::Declared);
        assert_eq!(EdgeKind::ShortcutTarget.confidence(), Confidence::Declared);
        assert_eq!(
            EdgeKind::StaticReference.confidence(),
            Confidence::InferredFromCode
        );
        assert_eq!(
            EdgeKind::ObservedExecution.confidence(),
            Confidence::Observed
        );
        assert!(Confidence::Declared < Confidence::InferredFromCode);
        assert!(Confidence::InferredFromCode < Confidence::Observed);
    }

    #[test]
    fn add_edge_dedupes_on_from_to_kind_and_keeps_self_edges() {
        let mut g = LineageGraph::new();
        g.add_edge(edge("a", "b", EdgeKind::Declared));
        g.add_edge(DependencyEdge {
            evidence: "other".into(),
            ..edge("a", "b", EdgeKind::Declared)
        });
        g.add_edge(edge("a", "b", EdgeKind::StaticReference));
        g.add_edge(edge("b", "a", EdgeKind::Declared));
        g.add_edge(edge("c", "c", EdgeKind::Declared));
        assert_eq!(g.edges.len(), 4);
        assert_eq!(g.edges[0].evidence, "a->b");
    }

    #[test]
    fn inference_matches_guid_case_insensitively_and_never_names() {
        let items = [
            item(LAKE, "SalesLakehouse"),
            item(NOTE, "Transform"),
            item(PIPE, "Nightly"),
        ];
        let note_def = def(&[
            (
                "notebook-content.py",
                &format!("spark.read.load('abfss://{}/Tables')", LAKE.to_uppercase()),
            ),
            ("other.py", &format!("# {LAKE}")),
        ]);
        // The pipeline mentions the notebook only by display name.
        let pipe_def = def(&[(
            "pipeline-content.json",
            r#"{"activity":"Transform","lake":"SalesLakehouse"}"#,
        )]);
        let mut g = LineageGraph::new();
        g.infer_from_definitions(
            &items,
            &[(key(NOTE), &note_def), (key(PIPE), &pipe_def)],
            at(),
        );

        assert_eq!(g.edges.len(), 1, "{:?}", g.edges);
        let e = &g.edges[0];
        assert_eq!((e.from.clone(), e.to.clone()), (key(LAKE), key(NOTE)));
        assert_eq!(e.kind, EdgeKind::StaticReference);
        assert_eq!(e.kind.confidence(), Confidence::InferredFromCode);
        assert_eq!(e.evidence, "notebook-content.py");
        assert_eq!(e.observed_at, at());
        assert!(g.inspected.contains(&key(NOTE)) && g.inspected.contains(&key(PIPE)));
    }

    #[test]
    fn inference_skips_short_ids_self_and_longer_tokens() {
        let items = [
            item("abc1234", "Short"),
            item(LAKE, "Lake"),
            item(NOTE, "Note"),
        ];
        let text = format!("abc1234 {NOTE} x{LAKE}");
        let d = def(&[("a.txt", &text)]);
        let mut g = LineageGraph::new();
        g.infer_from_definitions(&items, &[(key(NOTE), &d)], at());
        assert!(g.edges.is_empty(), "{:?}", g.edges);
        // Running it twice does not duplicate edges.
        let d2 = def(&[("b.txt", &format!("\"{LAKE}\""))]);
        g.infer_from_definitions(&items, &[(key(NOTE), &d2)], at());
        g.infer_from_definitions(&items, &[(key(NOTE), &d2)], at());
        assert_eq!(g.edges.len(), 1);
    }

    #[test]
    fn add_edges_dedupes_against_edges_held_and_within_the_batch() {
        let mut g = LineageGraph::new();
        // Put there directly, as the app's own code may.
        g.edges.push(edge("a", "b", EdgeKind::Declared));
        g.add_edges([
            DependencyEdge {
                evidence: "other".into(),
                ..edge("a", "b", EdgeKind::Declared)
            },
            edge("a", "b", EdgeKind::StaticReference),
            edge("b", "a", EdgeKind::Declared),
            edge("c", "c", EdgeKind::Declared),
            edge("b", "a", EdgeKind::Declared),
        ]);
        assert_eq!(
            g.edges
                .iter()
                .map(|e| (e.evidence.as_str(), e.kind))
                .collect::<Vec<_>>(),
            vec![
                ("a->b", EdgeKind::Declared),
                ("a->b", EdgeKind::StaticReference),
                ("b->a", EdgeKind::Declared),
                ("c->c", EdgeKind::Declared),
            ]
        );
        // One at a time gives the same graph.
        let mut one_by_one = LineageGraph::new();
        for e in g.edges.clone() {
            one_by_one.add_edge(e.clone());
            one_by_one.add_edge(e);
        }
        assert_eq!(one_by_one.edges, g.edges);
    }

    #[test]
    fn inference_over_many_items_names_the_first_part_and_keeps_item_order() {
        let id = |n: usize| format!("dddddddd-0000-0000-0000-{n:012}");
        let items: Vec<Item> = (0..2000)
            .map(|n| item(&id(n), &format!("Item {n}")))
            .collect();
        let owner = key(&id(5));
        let d = def(&[
            // An unknown GUID, the owner's own id, and item 1500 in upper case.
            (
                "a.py",
                &format!(
                    "x = '{}'\nme = '{}'\ny = \"{}\"",
                    "eeeeeeee-0000-0000-0000-000000000000",
                    id(5),
                    id(1500).to_uppercase()
                ),
            ),
            // Item 7, then 1500 again: its evidence stays the first part.
            (
                "b.json",
                &format!(r#"{{"k":["{}","{}"]}}"#, id(7), id(1500)),
            ),
            // Inside a longer token: not a reference.
            ("c.txt", &format!("z{} {}9", id(8), id(9))),
        ]);
        let mut g = LineageGraph::new();
        g.infer_from_definitions(&items, &[(owner.clone(), &d)], at());
        assert_eq!(
            g.edges
                .iter()
                .map(|e| (e.from.item_id.clone(), e.evidence.as_str()))
                .collect::<Vec<_>>(),
            vec![(id(7), "b.json"), (id(1500), "a.py")]
        );
        assert!(g.edges.iter().all(|e| e.to == owner));
        // Again, with the same definition: nothing is added twice.
        g.infer_from_definitions(&items, &[(owner, &d)], at());
        assert_eq!(g.edges.len(), 2);
    }

    #[test]
    fn ids_that_are_not_guids_still_match_as_whole_tokens() {
        let items = [
            item("lake-0001", "Lake"),
            item("note-0002", "Note"),
            item(LAKE, "Real lake"),
        ];
        let d = def(&[
            ("a.py", "load('LAKE-0001') # xlake-0001 lake-00012"),
            ("b.py", &format!("load('lake-0001', '{LAKE}')")),
        ]);
        let mut g = LineageGraph::new();
        g.infer_from_definitions(&items, &[(key("note-0002"), &d)], at());
        assert_eq!(
            g.edges
                .iter()
                .map(|e| (e.from.item_id.as_str(), e.evidence.as_str()))
                .collect::<Vec<_>>(),
            vec![("lake-0001", "a.py"), (LAKE, "b.py")]
        );
    }

    #[test]
    fn binary_parts_are_not_scanned() {
        let items = [item(LAKE, "Lake")];
        let mut d = def(&[("blob.bin", LAKE)]);
        d.parts[0].text = None;
        let mut g = LineageGraph::new();
        g.infer_from_definitions(&items, &[(key(NOTE), &d)], at());
        assert!(g.edges.is_empty());
        assert_eq!(g.inspected.len(), 1);
    }

    #[test]
    fn walk_downstream_multi_depth_shallowest_once_sorted() {
        // a -> c, a -> b, b -> d, c -> d, d -> e, a -> e (e shallow at depth 1)
        let g = graph(&[
            ("a", "c"),
            ("a", "b"),
            ("b", "d"),
            ("c", "d"),
            ("d", "e"),
            ("a", "e"),
        ]);
        let rows = g.walk(&key("a"), Direction::Downstream, 5);
        let got: Vec<(&str, usize)> = rows
            .iter()
            .map(|r| (r.key.item_id.as_str(), r.depth))
            .collect();
        assert_eq!(got, [("b", 1), ("c", 1), ("e", 1), ("d", 2)]);
        // d is reached from b first (parent ordering).
        assert_eq!(rows[3].edge.from, key("b"));
        assert!(rows.iter().all(|r| !r.in_cycle));
    }

    #[test]
    fn walk_upstream_and_depth_limit() {
        let g = graph(&[("a", "b"), ("b", "c"), ("c", "d")]);
        let up = g.walk(&key("d"), Direction::Upstream, 10);
        let got: Vec<(&str, usize)> = up
            .iter()
            .map(|r| (r.key.item_id.as_str(), r.depth))
            .collect();
        assert_eq!(got, [("c", 1), ("b", 2), ("a", 3)]);
        assert_eq!(up[0].edge, edge("c", "d", EdgeKind::Declared));
        assert_eq!(g.walk(&key("d"), Direction::Upstream, 2).len(), 2);
        assert!(g.walk(&key("d"), Direction::Upstream, 0).is_empty());
        assert!(g.walk(&key("d"), Direction::Downstream, 3).is_empty());
    }

    #[test]
    fn walk_prefers_strongest_edge_between_same_pair() {
        let mut g = LineageGraph::new();
        g.add_edge(edge("a", "b", EdgeKind::ObservedExecution));
        g.add_edge(edge("a", "b", EdgeKind::StaticReference));
        g.add_edge(edge("a", "b", EdgeKind::Declared));
        let rows = g.walk(&key("a"), Direction::Downstream, 1);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].edge.kind, EdgeKind::Declared);
    }

    #[test]
    fn cycles_and_self_loops_are_detected() {
        let g = graph(&[
            ("b", "a"),
            ("a", "b"),
            ("b", "c"),
            ("c", "d"),
            ("d", "c"),
            ("e", "e"),
            ("x", "y"),
        ]);
        assert_eq!(
            g.cycles(),
            vec![
                vec![key("a"), key("b")],
                vec![key("c"), key("d")],
                vec![key("e")]
            ]
        );
        let rows = g.walk(&key("a"), Direction::Downstream, 5);
        let flags: Vec<(&str, bool)> = rows
            .iter()
            .map(|r| (r.key.item_id.as_str(), r.in_cycle))
            .collect();
        assert_eq!(flags, [("b", true), ("c", true), ("d", true)]);
        assert!(graph(&[("a", "b"), ("b", "c")]).cycles().is_empty());
    }

    #[test]
    fn inferred_reference_against_a_known_direction_is_not_a_cycle() {
        // A pipeline's definition names the table it writes; the run shows
        // the write. That is one dependency, not a loop.
        let mut g = LineageGraph::new();
        g.add_edge(edge("table", "pipeline", EdgeKind::StaticReference));
        g.add_edge(edge("pipeline", "table", EdgeKind::ObservedExecution));
        assert!(g.cycles().is_empty());
        // Nor does the inferred edge show the table feeding the pipeline.
        assert!(g.walk(&key("table"), Direction::Downstream, 3).is_empty());
        assert_eq!(g.walk(&key("table"), Direction::Upstream, 3).len(), 1);
        // Two inferred references, or two directed edges, still form a loop.
        let mut g = LineageGraph::new();
        g.add_edge(edge("a", "b", EdgeKind::StaticReference));
        g.add_edge(edge("b", "a", EdgeKind::StaticReference));
        assert_eq!(g.cycles(), vec![vec![key("a"), key("b")]]);
        let mut g = LineageGraph::new();
        g.add_edge(edge("a", "b", EdgeKind::Declared));
        g.add_edge(edge("b", "a", EdgeKind::ObservedExecution));
        assert_eq!(g.cycles(), vec![vec![key("a"), key("b")]]);
    }

    #[test]
    fn long_cycle_is_one_component_without_recursion_limits() {
        let ids: Vec<String> = (0..5000).map(|i| format!("n{i:05}")).collect();
        let mut g = LineageGraph::new();
        for i in 0..ids.len() {
            g.add_edge(edge(&ids[i], &ids[(i + 1) % ids.len()], EdgeKind::Declared));
        }
        let cycles = g.cycles();
        assert_eq!(cycles.len(), 1);
        assert_eq!(cycles[0].len(), 5000);
    }

    #[test]
    fn coverage_counts_inspected_capped_at_total() {
        let mut g = LineageGraph::new();
        assert_eq!(
            g.coverage(3),
            Coverage {
                inspected: 0,
                total: 3
            }
        );
        g.mark_inspected(key("a"));
        g.mark_inspected(key("a"));
        g.mark_inspected(key("b"));
        assert_eq!(
            g.coverage(3),
            Coverage {
                inspected: 2,
                total: 3
            }
        );
        assert_eq!(
            g.coverage(1),
            Coverage {
                inspected: 1,
                total: 1
            }
        );
    }
}
