//! Style by label (feature 13): a color and icon per label, the caption
//! property, and node size from a numeric property (or degree).
//!
//! Colors are palette slots (`0..PALETTE_LEN`), not RGB: the app maps them
//! to theme colors for light and dark. A label's slot comes from a hash of
//! its name, so "Person" is the same color in every graph; when two labels
//! in one graph hash to the same slot the later one moves to the next free
//! slot. User choices in [`StyleRules`] win over both.

use super::super::result::{GraphNode, GraphResult};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};

pub const PALETTE_LEN: u8 = 10;
pub const MIN_RADIUS: f32 = 7.0;
pub const MAX_RADIUS: f32 = 26.0;
pub const DEFAULT_RADIUS: f32 = 11.0;
/// Pseudo-property for "size by number of connections".
pub const SIZE_BY_DEGREE: &str = "#degree";
const MAX_CAPTION_CHARS: usize = 28;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeIcon {
    Circle,
    Person,
    Company,
    Place,
    Product,
    Document,
    Tag,
    Event,
    Account,
    Database,
}

impl NodeIcon {
    pub const ALL: [NodeIcon; 10] = [
        NodeIcon::Circle,
        NodeIcon::Person,
        NodeIcon::Company,
        NodeIcon::Place,
        NodeIcon::Product,
        NodeIcon::Document,
        NodeIcon::Tag,
        NodeIcon::Event,
        NodeIcon::Account,
        NodeIcon::Database,
    ];

    pub fn id(self) -> &'static str {
        match self {
            NodeIcon::Circle => "circle",
            NodeIcon::Person => "person",
            NodeIcon::Company => "company",
            NodeIcon::Place => "place",
            NodeIcon::Product => "product",
            NodeIcon::Document => "document",
            NodeIcon::Tag => "tag",
            NodeIcon::Event => "event",
            NodeIcon::Account => "account",
            NodeIcon::Database => "database",
        }
    }

    /// A sensible icon from the label's name (`Person`, `Customer`,
    /// `Company`, `City`, `Post`, `Tag`, `Order`, …).
    pub fn for_label(label: &str) -> NodeIcon {
        const RULES: &[(&[&str], NodeIcon)] = &[
            (
                &[
                    "person", "people", "user", "customer", "employee", "author", "actor",
                    "member", "friend", "student", "patient", "contact", "director",
                ],
                NodeIcon::Person,
            ),
            (
                &[
                    "company",
                    "organization",
                    "organisation",
                    "org",
                    "business",
                    "employer",
                    "team",
                    "vendor",
                    "supplier",
                    "department",
                ],
                NodeIcon::Company,
            ),
            (
                &[
                    "city", "country", "place", "location", "address", "airport", "region",
                    "state", "station", "venue", "store",
                ],
                NodeIcon::Place,
            ),
            (
                &[
                    "product", "item", "sku", "movie", "film", "book", "album", "track", "song",
                    "game",
                ],
                NodeIcon::Product,
            ),
            (
                &[
                    "post", "document", "article", "page", "comment", "message", "file", "review",
                    "note", "paper",
                ],
                NodeIcon::Document,
            ),
            (
                &["tag", "category", "topic", "genre", "keyword", "label"],
                NodeIcon::Tag,
            ),
            (
                &[
                    "event",
                    "order",
                    "transaction",
                    "purchase",
                    "visit",
                    "meeting",
                    "payment",
                    "flight",
                    "session",
                ],
                NodeIcon::Event,
            ),
            (
                &["account", "login", "device", "card", "wallet", "ip"],
                NodeIcon::Account,
            ),
            (
                &["table", "database", "schema", "server"],
                NodeIcon::Database,
            ),
        ];
        let words = label_words(label);
        for (names, icon) in RULES {
            if words.iter().any(|w| {
                names
                    .iter()
                    .any(|n| w == n || w.strip_suffix('s') == Some(n))
            }) {
                return *icon;
            }
        }
        NodeIcon::Circle
    }
}

/// `CustomerAccount`, `customer_account`, `customer-account` → words.
fn label_words(label: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut cur = String::new();
    let mut prev_lower = false;
    for c in label.chars() {
        if !c.is_alphanumeric() {
            if !cur.is_empty() {
                words.push(std::mem::take(&mut cur));
            }
            prev_lower = false;
            continue;
        }
        if c.is_uppercase() && prev_lower && !cur.is_empty() {
            words.push(std::mem::take(&mut cur));
        }
        prev_lower = c.is_lowercase() || c.is_ascii_digit();
        cur.extend(c.to_lowercase());
    }
    if !cur.is_empty() {
        words.push(cur);
    }
    words
}

/// One label's user choices; `None` means automatic.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LabelStyle {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<NodeIcon>,
    /// Property shown as the node's caption.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caption: Option<String>,
    /// Numeric property (or [`SIZE_BY_DEGREE`]) that sizes this label's nodes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_by: Option<String>,
}

impl LabelStyle {
    pub fn is_default(&self) -> bool {
        *self == LabelStyle::default()
    }
}

/// Every label's choices plus the graph-wide size-by, persisted by the app.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StyleRules {
    /// Keyed by lower-cased label.
    #[serde(default)]
    pub labels: BTreeMap<String, LabelStyle>,
    /// Size-by for labels that do not set their own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_by: Option<String>,
}

impl StyleRules {
    pub fn label(&self, label: &str) -> Option<&LabelStyle> {
        self.labels.get(&label.to_lowercase())
    }

    /// Edit a label's style; empty styles are dropped so the file stays small.
    pub fn update_label(&mut self, label: &str, f: impl FnOnce(&mut LabelStyle)) {
        let key = label.to_lowercase();
        let mut s = self.labels.remove(&key).unwrap_or_default();
        f(&mut s);
        if !s.is_default() {
            self.labels.insert(key, s);
        }
    }

    /// Tolerant load: anything unreadable is the default.
    pub fn from_json(text: &str) -> StyleRules {
        serde_json::from_str(text).unwrap_or_default()
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string_pretty(self).unwrap_or_else(|_| "{}".to_string())
    }
}

/// How one node is drawn.
#[derive(Debug, Clone, PartialEq)]
pub struct NodeVisual {
    /// Palette slot, `None` for unlabeled nodes (neutral color).
    pub color: Option<u8>,
    pub icon: NodeIcon,
    /// World-space radius.
    pub radius: f32,
    pub caption: String,
    pub label: Option<String>,
}

/// One legend row.
#[derive(Debug, Clone, PartialEq)]
pub struct LegendEntry {
    pub label: String,
    pub color: u8,
    pub icon: NodeIcon,
    pub count: usize,
}

fn fnv(text: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in text.to_lowercase().bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// The label's preferred palette slot (stable across graphs).
pub fn palette_index(label: &str) -> u8 {
    (fnv(label) % u64::from(PALETTE_LEN)) as u8
}

/// Distinct labels of the graph's nodes, in first-seen order.
pub fn node_labels(graph: &GraphResult) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for n in &graph.nodes {
        if let Some(l) = n.labels.first()
            && !out.iter().any(|x| x.eq_ignore_ascii_case(l))
        {
            out.push(l.clone());
        }
    }
    out
}

/// Palette slot per label (lower-cased key) for this graph: user colors,
/// then hashed slots, probing past slots another label already took.
pub fn assign_colors(labels: &[String], rules: &StyleRules) -> HashMap<String, u8> {
    let mut out = HashMap::new();
    let mut taken = [false; PALETTE_LEN as usize];
    for l in labels {
        if let Some(c) = rules.label(l).and_then(|s| s.color) {
            let c = c % PALETTE_LEN;
            taken[c as usize] = true;
            out.insert(l.to_lowercase(), c);
        }
    }
    for l in labels {
        let key = l.to_lowercase();
        if out.contains_key(&key) {
            continue;
        }
        let start = palette_index(l);
        let slot = (0..PALETTE_LEN)
            .map(|k| (start + k) % PALETTE_LEN)
            .find(|s| !taken[*s as usize])
            .unwrap_or(start);
        taken[slot as usize] = true;
        out.insert(key, slot);
    }
    out
}

/// A property value as a number (numbers, numeric strings, booleans).
pub fn numeric(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok().filter(|f| f.is_finite()),
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        _ => None,
    }
}

/// Display text for a property value.
pub fn value_text(v: &Value) -> String {
    match v {
        Value::Null => "NULL".to_string(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut s: String = text.chars().take(max.saturating_sub(1)).collect();
    s.push('…');
    s
}

const CAPTION_KEYS: &[&str] = &[
    "name",
    "title",
    "display_name",
    "displayname",
    "full_name",
    "fullname",
    "username",
    "user_name",
    "label",
    "caption",
    "email",
    "code",
    "key",
    "id",
];

/// The node's caption: the chosen property, else the first of
/// name/title/…/id that has a value, else the first text property, else the
/// key part of its id.
pub fn caption_for(node: &GraphNode, preferred: Option<&str>) -> String {
    let get = |k: &str| {
        node.properties
            .iter()
            .find(|(p, v)| p.eq_ignore_ascii_case(k) && !v.is_null())
            .map(|(_, v)| value_text(v))
    };
    let text = preferred
        .and_then(get)
        .or_else(|| CAPTION_KEYS.iter().find_map(|k| get(k)))
        .or_else(|| {
            node.properties.values().find_map(|v| match v {
                Value::String(s) if !s.is_empty() => Some(s.clone()),
                _ => None,
            })
        })
        .unwrap_or_else(|| {
            node.id
                .split_once(':')
                .map_or(node.id.as_str(), |(_, k)| k)
                .to_string()
        });
    truncate(&text, MAX_CAPTION_CHARS)
}

/// Property names on nodes (optionally only those with `label`), first-seen
/// order.
pub fn property_names(graph: &GraphResult, label: Option<&str>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for n in &graph.nodes {
        if let Some(l) = label
            && !n.labels.iter().any(|x| x.eq_ignore_ascii_case(l))
        {
            continue;
        }
        for k in n.properties.keys() {
            if !out.contains(k) {
                out.push(k.clone());
            }
        }
    }
    out
}

/// Properties with a numeric value on at least one node (size-by choices).
pub fn numeric_properties(graph: &GraphResult, label: Option<&str>) -> Vec<String> {
    property_names(graph, label)
        .into_iter()
        .filter(|k| {
            graph.nodes.iter().any(|n| {
                label.is_none_or(|l| n.labels.iter().any(|x| x.eq_ignore_ascii_case(l)))
                    && n.properties.get(k).and_then(numeric).is_some()
            })
        })
        .collect()
}

fn size_value(degrees: &HashMap<&str, usize>, n: &GraphNode, by: &str) -> Option<f64> {
    if by == SIZE_BY_DEGREE {
        return degrees.get(n.id.as_str()).map(|d| *d as f64);
    }
    n.properties
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(by))
        .and_then(|(_, v)| numeric(v))
}

/// Visuals for every node, aligned with `graph.nodes`.
pub fn resolve_visuals(graph: &GraphResult, rules: &StyleRules) -> Vec<NodeVisual> {
    let labels = node_labels(graph);
    let colors = assign_colors(&labels, rules);
    let mut degrees: HashMap<&str, usize> = HashMap::new();
    for e in &graph.edges {
        *degrees.entry(e.source.as_str()).or_default() += 1;
        *degrees.entry(e.target.as_str()).or_default() += 1;
    }
    let size_by_for = |label: Option<&String>| -> Option<String> {
        label
            .and_then(|l| rules.label(l))
            .and_then(|s| s.size_by.clone())
            .or_else(|| rules.size_by.clone())
    };
    // Range per size-by key across the nodes that use it.
    let mut ranges: HashMap<String, (f64, f64)> = HashMap::new();
    for n in &graph.nodes {
        let Some(by) = size_by_for(n.labels.first()) else {
            continue;
        };
        if let Some(v) = size_value(&degrees, n, &by) {
            let r = ranges.entry(by).or_insert((v, v));
            r.0 = r.0.min(v);
            r.1 = r.1.max(v);
        }
    }
    graph
        .nodes
        .iter()
        .map(|n| {
            let label = n.labels.first().cloned();
            let style = label.as_deref().and_then(|l| rules.label(l));
            let radius = size_by_for(label.as_ref())
                .and_then(|by| {
                    let v = size_value(&degrees, n, &by)?;
                    let (lo, hi) = *ranges.get(&by)?;
                    Some(if hi > lo {
                        let t = ((v - lo) / (hi - lo)).clamp(0.0, 1.0).sqrt() as f32;
                        MIN_RADIUS + (MAX_RADIUS - MIN_RADIUS) * t
                    } else {
                        (MIN_RADIUS + MAX_RADIUS) / 2.0
                    })
                })
                .unwrap_or(DEFAULT_RADIUS);
            NodeVisual {
                color: label
                    .as_ref()
                    .and_then(|l| colors.get(&l.to_lowercase()).copied()),
                icon: style.and_then(|s| s.icon).unwrap_or_else(|| {
                    label
                        .as_deref()
                        .map_or(NodeIcon::Circle, NodeIcon::for_label)
                }),
                radius,
                caption: caption_for(n, style.and_then(|s| s.caption.as_deref())),
                label,
            }
        })
        .collect()
}

/// Legend rows: one per node label, with node counts.
pub fn legend(graph: &GraphResult, rules: &StyleRules) -> Vec<LegendEntry> {
    let labels = node_labels(graph);
    let colors = assign_colors(&labels, rules);
    labels
        .into_iter()
        .map(|l| {
            let count = graph
                .nodes
                .iter()
                .filter(|n| n.labels.first().is_some_and(|x| x.eq_ignore_ascii_case(&l)))
                .count();
            let style = rules.label(&l);
            LegendEntry {
                color: colors.get(&l.to_lowercase()).copied().unwrap_or(0),
                icon: style
                    .and_then(|s| s.icon)
                    .unwrap_or_else(|| NodeIcon::for_label(&l)),
                count,
                label: l,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::result::GraphEdge;
    use serde_json::{Map, json};

    fn node(id: &str, label: &str, props: Value) -> GraphNode {
        GraphNode {
            id: id.into(),
            labels: vec![label.into()],
            properties: match props {
                Value::Object(m) => m,
                _ => Map::new(),
            },
            rows: vec![],
        }
    }

    fn sample() -> GraphResult {
        let mut g = GraphResult::default();
        g.upsert_node(node(
            "person:1",
            "Person",
            json!({"id": 1, "name": "Ann", "followers": 10}),
        ));
        g.upsert_node(node(
            "person:2",
            "Person",
            json!({"id": 2, "name": "Bob", "followers": 1000}),
        ));
        g.upsert_node(node(
            "company:9",
            "Company",
            json!({"id": 9, "title": "Acme"}),
        ));
        g.upsert_node(node(
            "person:3",
            "Person",
            json!({"id": 3, "followers": "55"}),
        ));
        g.upsert_edge(GraphEdge {
            id: "k:1".into(),
            label: Some("Knows".into()),
            source: "person:1".into(),
            target: "person:2".into(),
            properties: Map::new(),
            rows: vec![],
        });
        g.upsert_edge(GraphEdge {
            id: "w:1".into(),
            label: Some("WorksAt".into()),
            source: "person:1".into(),
            target: "company:9".into(),
            properties: Map::new(),
            rows: vec![],
        });
        g
    }

    #[test]
    fn icons_from_label_names() {
        assert_eq!(NodeIcon::for_label("Person"), NodeIcon::Person);
        assert_eq!(NodeIcon::for_label("customers"), NodeIcon::Person);
        assert_eq!(NodeIcon::for_label("CustomerAccount"), NodeIcon::Person);
        assert_eq!(NodeIcon::for_label("works_at_company"), NodeIcon::Company);
        assert_eq!(NodeIcon::for_label("City"), NodeIcon::Place);
        assert_eq!(NodeIcon::for_label("Post"), NodeIcon::Document);
        assert_eq!(NodeIcon::for_label("Tag"), NodeIcon::Tag);
        assert_eq!(NodeIcon::for_label("PurchaseOrder"), NodeIcon::Event);
        assert_eq!(NodeIcon::for_label("Zorb"), NodeIcon::Circle);
        assert_eq!(NodeIcon::for_label(""), NodeIcon::Circle);
        for icon in NodeIcon::ALL {
            let json = serde_json::to_string(&icon).unwrap();
            assert_eq!(json, format!("\"{}\"", icon.id()));
        }
    }

    #[test]
    fn colors_are_stable_distinct_and_overridable() {
        let labels: Vec<String> = (0..10).map(|i| format!("L{i}")).collect();
        let a = assign_colors(&labels, &StyleRules::default());
        let mut slots: Vec<u8> = a.values().copied().collect();
        slots.sort();
        slots.dedup();
        assert_eq!(slots.len(), 10, "ten labels get ten slots");
        // Same label, different graph: same slot.
        let b = assign_colors(&["L3".to_string()], &StyleRules::default());
        assert_eq!(b["l3"], palette_index("L3"));
        let mut rules = StyleRules::default();
        rules.update_label("Person", |s| s.color = Some(4));
        let c = assign_colors(&["person".into(), "Company".into()], &rules);
        assert_eq!(c["person"], 4);
        assert_ne!(c["company"], 4, "an overridden slot is taken");
    }

    #[test]
    fn captions_prefer_names_then_choice() {
        let g = sample();
        let v = resolve_visuals(&g, &StyleRules::default());
        assert_eq!(v[0].caption, "Ann");
        assert_eq!(v[2].caption, "Acme");
        assert_eq!(v[3].caption, "3", "falls back to id");
        let mut rules = StyleRules::default();
        rules.update_label("person", |s| s.caption = Some("followers".into()));
        let v = resolve_visuals(&g, &rules);
        assert_eq!(v[0].caption, "10");
        assert_eq!(v[2].caption, "Acme");
        let bare = GraphNode {
            id: "node:844424930131969".into(),
            labels: vec![],
            properties: Map::new(),
            rows: vec![],
        };
        assert_eq!(caption_for(&bare, None), "844424930131969");
        let long = node("x:1", "X", json!({"name": "a".repeat(100)}));
        assert_eq!(caption_for(&long, None).chars().count(), MAX_CAPTION_CHARS);
    }

    #[test]
    fn size_by_property_and_degree() {
        let g = sample();
        assert_eq!(numeric_properties(&g, None), vec!["id", "followers"]);
        assert_eq!(numeric_properties(&g, Some("Company")), vec!["id"]);
        let v = resolve_visuals(&g, &StyleRules::default());
        assert!(v.iter().all(|n| n.radius == DEFAULT_RADIUS));
        let rules = StyleRules {
            size_by: Some("followers".into()),
            ..StyleRules::default()
        };
        let v = resolve_visuals(&g, &rules);
        assert_eq!(v[0].radius, MIN_RADIUS);
        assert_eq!(v[1].radius, MAX_RADIUS);
        assert!(
            v[3].radius > MIN_RADIUS && v[3].radius < MAX_RADIUS,
            "numeric text counts"
        );
        assert_eq!(v[2].radius, DEFAULT_RADIUS, "no value → default size");
        let rules = StyleRules {
            size_by: Some(SIZE_BY_DEGREE.into()),
            ..StyleRules::default()
        };
        let v = resolve_visuals(&g, &rules);
        assert_eq!(v[0].radius, MAX_RADIUS, "Ann has the most edges");
        assert_eq!(v[3].radius, DEFAULT_RADIUS, "no edges → no degree entry");
    }

    #[test]
    fn rules_round_trip_and_tolerate_garbage() {
        let mut rules = StyleRules::default();
        rules.update_label("Person", |s| {
            s.icon = Some(NodeIcon::Account);
            s.size_by = Some("age".into());
        });
        rules.update_label("Tag", |s| s.color = Some(2));
        rules.update_label("Tag", |s| s.color = None);
        assert!(rules.label("tag").is_none(), "empty styles are dropped");
        let back = StyleRules::from_json(&rules.to_json());
        assert_eq!(back, rules);
        assert_eq!(StyleRules::from_json("not json"), StyleRules::default());
        assert_eq!(
            StyleRules::from_json(r#"{"labels":{"x":{"icon":"spaceship"}}}"#),
            StyleRules::default()
        );
    }

    #[test]
    fn legend_counts_labels() {
        let g = sample();
        let l = legend(&g, &StyleRules::default());
        assert_eq!(l.len(), 2);
        assert_eq!((l[0].label.as_str(), l[0].count), ("Person", 3));
        assert_eq!(l[0].icon, NodeIcon::Person);
        assert_eq!(l[1].icon, NodeIcon::Company);
    }
}
