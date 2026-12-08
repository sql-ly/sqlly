//! Perspectives (spec §11): eligible node/edge types, captions, colors,
//! icons, property visibility, default filters, traversal rules and saved
//! searches. A UI configuration, never an access-control mechanism.
//! Owned by slice S3.
//!
//! Colors are either an explicit `#rrggbb` or a palette index the app maps
//! to theme colors ([`palette_index`] is stable per type id, so a type keeps
//! its color across sessions and machines). Property rules color or size
//! nodes by value ranges (§12).

use super::ir::{Direction, Predicate, SearchSpec};
use super::scene::SceneNode;
use super::schema::{EdgeTypeKind, NodeSource, StudioSchema, TypeId};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum NodeShape {
    #[default]
    Circle,
    RoundedRect,
    Diamond,
    Hexagon,
}

/// How one node type is drawn. `None` means "theme default for this type"
/// (the app picks a stable palette color by type id).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct NodeStyle {
    /// `#rrggbb`.
    pub color: Option<String>,
    pub shape: NodeShape,
    /// Icon name from the app icon catalog.
    pub icon: Option<String>,
    /// Property shown as the caption (else the type's caption column/key).
    pub caption: Option<String>,
    /// Numeric property that scales node size (legend shows the range).
    pub size_by: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct EdgeStyle {
    pub color: Option<String>,
    pub show_label: bool,
    /// Numeric property that scales line width.
    pub width_by: Option<String>,
}

/// A reusable logical view over a schema. A UI configuration only, never a
/// security boundary (§11, §15).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Perspective {
    pub name: String,
    /// Types the perspective shows; empty = all.
    pub node_types: Vec<TypeId>,
    pub edge_types: Vec<TypeId>,
    pub node_styles: BTreeMap<TypeId, NodeStyle>,
    pub edge_styles: BTreeMap<TypeId, EdgeStyle>,
    /// Properties hidden in the inspector, per type.
    pub hidden_properties: BTreeMap<TypeId, Vec<String>>,
    /// Database filter applied to every search/expand that returns this node
    /// type (aliases empty). Compiled into the query like any filter.
    #[serde(default)]
    pub default_filters: BTreeMap<TypeId, Predicate>,
    /// How nodes of a type may be expanded.
    #[serde(default)]
    pub traversal: BTreeMap<TypeId, TraversalRule>,
    #[serde(default)]
    pub saved_searches: Vec<SavedSearch>,
    /// Color/size by property value (first matching rule wins per channel).
    #[serde(default)]
    pub property_rules: Vec<PropertyRule>,
    /// Palette slots assigned to types (see [`Perspective::assign_palette`]);
    /// types not listed use [`palette_index`].
    #[serde(default)]
    pub palette: BTreeMap<TypeId, usize>,
}

/// Expansion rules for one node type (spec §11 "traversal rules").
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TraversalRule {
    /// Edge types an expand from this type may follow (empty = all the
    /// perspective allows).
    pub allowed_edge_types: Vec<TypeId>,
    pub default_direction: Direction,
    /// Per-node neighbour limit (else the global default).
    pub per_node_limit: Option<u32>,
}

impl Default for TraversalRule {
    fn default() -> Self {
        Self {
            allowed_edge_types: Vec::new(),
            default_direction: Direction::Both,
            per_node_limit: None,
        }
    }
}

/// A named search the user can rerun from the search bar.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SavedSearch {
    pub name: String,
    /// The search-bar text as typed (re-parsed on use).
    pub text: String,
    /// The resolved spec, when it was saved from a structured search.
    pub spec: Option<SearchSpec>,
}

/// Which values a rule matches.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum RuleMatch {
    /// `min <= value < max` on a numeric value (either bound open).
    Range { min: Option<f64>, max: Option<f64> },
    /// Exact JSON equality (text, bool, number).
    Equals(Value),
    /// The property is null or absent.
    Missing,
}

impl RuleMatch {
    pub fn matches(&self, value: Option<&Value>) -> bool {
        match self {
            RuleMatch::Missing => value.is_none_or(Value::is_null),
            RuleMatch::Equals(want) => value == Some(want),
            RuleMatch::Range { min, max } => {
                let Some(x) = value.and_then(number) else {
                    return false;
                };
                min.is_none_or(|m| x >= m) && max.is_none_or(|m| x < m)
            }
        }
    }
}

fn number(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

/// Style one type's nodes by a property value (spec §12).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PropertyRule {
    pub type_id: TypeId,
    pub property: String,
    pub when: RuleMatch,
    /// `#rrggbb` for matching nodes.
    pub color: Option<String>,
    /// Size multiplier for matching nodes.
    pub size: Option<f32>,
    /// Legend text ("Overdue", "> 1,000").
    pub label: Option<String>,
}

/// A node color: explicit, or a palette slot for the app's theme.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum StyleColor {
    Hex(String),
    Palette(usize),
}

/// The style the canvas draws one node with, rules applied.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResolvedNodeStyle {
    pub color: StyleColor,
    pub shape: NodeShape,
    pub icon: Option<String>,
    /// Caption property (None = the node's own caption).
    pub caption: Option<String>,
    /// 1.0 = default size.
    pub size: f32,
    /// Index into `property_rules` of the rule that set the color.
    pub color_rule: Option<usize>,
}

/// Number of palette slots the app provides (the theme maps each to a color
/// with readable contrast in light and dark modes).
pub const PALETTE_SIZE: usize = 12;

/// Stable palette slot for a type id: FNV-1a over the id text, so the same
/// type gets the same color in every session, on every machine.
pub fn palette_index(type_id: &TypeId) -> usize {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in type_id.as_str().bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    (h % PALETTE_SIZE as u64) as usize
}

/// Whether `s` is a plain `#rrggbb` color (anything else is ignored, so a
/// perspective file cannot smuggle markup into SVG or styles).
pub fn is_hex_color(s: &str) -> bool {
    s.len() == 7 && s.starts_with('#') && s[1..].bytes().all(|b| b.is_ascii_hexdigit())
}

impl Perspective {
    pub fn allows_node(&self, t: &TypeId) -> bool {
        self.node_types.is_empty() || self.node_types.contains(t)
    }

    pub fn allows_edge(&self, t: &TypeId) -> bool {
        self.edge_types.is_empty() || self.edge_types.contains(t)
    }

    pub fn node_style(&self, t: &TypeId) -> NodeStyle {
        self.node_styles.get(t).cloned().unwrap_or_default()
    }

    pub fn edge_style(&self, t: &TypeId) -> EdgeStyle {
        self.edge_styles.get(t).cloned().unwrap_or_default()
    }

    /// The palette slot for a type: an assigned slot, else the hash slot.
    pub fn palette_slot(&self, t: &TypeId) -> usize {
        self.palette
            .get(t)
            .copied()
            .unwrap_or_else(|| palette_index(t))
    }

    /// Give `types` distinct palette slots where possible: each starts at its
    /// hash slot and probes forward past slots already taken. Slots already
    /// assigned are kept, so adding a type never recolors existing ones.
    pub fn assign_palette<'a>(&mut self, types: impl IntoIterator<Item = &'a TypeId>) {
        let mut sorted: Vec<&TypeId> = types.into_iter().collect();
        sorted.sort();
        sorted.dedup();
        let mut used: BTreeSet<usize> = self.palette.values().copied().collect();
        for t in sorted {
            if self.palette.contains_key(t) {
                continue;
            }
            let start = palette_index(t);
            let slot = (0..PALETTE_SIZE)
                .map(|o| (start + o) % PALETTE_SIZE)
                .find(|s| !used.contains(s))
                .unwrap_or(start);
            used.insert(slot);
            self.palette.insert(t.clone(), slot);
        }
    }

    /// The node color by type alone (explicit style color, else palette).
    pub fn type_color(&self, t: &TypeId) -> StyleColor {
        match self.node_styles.get(t).and_then(|s| s.color.as_deref()) {
            Some(c) if is_hex_color(c) => StyleColor::Hex(c.to_ascii_lowercase()),
            _ => StyleColor::Palette(self.palette_slot(t)),
        }
    }

    /// The style for one node: type style, then the first matching property
    /// rule for color and the first for size.
    pub fn resolve_node(&self, node: &SceneNode) -> ResolvedNodeStyle {
        let style = self.node_style(&node.type_id);
        let mut out = ResolvedNodeStyle {
            color: self.type_color(&node.type_id),
            shape: style.shape,
            icon: style.icon,
            caption: style.caption,
            size: 1.0,
            color_rule: None,
        };
        let mut sized = false;
        for (i, rule) in self.property_rules.iter().enumerate() {
            if rule.type_id != node.type_id
                || !rule.when.matches(node.properties.get(&rule.property))
            {
                continue;
            }
            if out.color_rule.is_none()
                && let Some(c) = rule.color.as_deref().filter(|c| is_hex_color(c))
            {
                out.color = StyleColor::Hex(c.to_ascii_lowercase());
                out.color_rule = Some(i);
            }
            if !sized && let Some(s) = rule.size.filter(|s| s.is_finite() && *s > 0.0) {
                out.size = s.clamp(0.25, 6.0);
                sized = true;
            }
        }
        out
    }

    /// Whether the inspector shows `property` for a type.
    pub fn shows_property(&self, t: &TypeId, property: &str) -> bool {
        !self
            .hidden_properties
            .get(t)
            .is_some_and(|h| h.iter().any(|p| p == property))
    }

    pub fn default_filter(&self, t: &TypeId) -> Option<&Predicate> {
        self.default_filters.get(t)
    }

    /// The traversal rule for a node type (default: any edge, both ways).
    pub fn traversal_rule(&self, t: &TypeId) -> TraversalRule {
        self.traversal.get(t).cloned().unwrap_or_default()
    }

    /// Edge types an expand from `node_type` may follow, given the schema:
    /// edge types touching the node type, allowed by the perspective, and
    /// by the type's traversal rule.
    pub fn expandable_edge_types(&self, schema: &StudioSchema, node_type: &TypeId) -> Vec<TypeId> {
        let rule = self.traversal_rule(node_type);
        schema
            .edge_types_touching(node_type)
            .into_iter()
            .map(|e| e.id.clone())
            .filter(|id| self.allows_edge(id))
            .filter(|id| rule.allowed_edge_types.is_empty() || rule.allowed_edge_types.contains(id))
            .collect()
    }
}

/// Node types that are junction tables: the table behind a
/// [`EdgeTypeKind::Junction`] edge, or a table whose key columns are all
/// foreign-key columns pointing at two or more other types.
pub fn junction_node_types(schema: &StudioSchema) -> Vec<TypeId> {
    let junction_tables: Vec<_> = schema
        .edge_types
        .iter()
        .filter_map(|e| match &e.kind {
            EdgeTypeKind::Junction { table, .. } => Some(table.clone()),
            _ => None,
        })
        .collect();
    schema
        .node_types
        .iter()
        .filter(|n| {
            let NodeSource::Table { table } = &n.source else {
                return false;
            };
            if junction_tables.contains(table) {
                return true;
            }
            // FK edges leave the referencing row: source = this type.
            let fks: Vec<&Vec<String>> = schema
                .edge_types
                .iter()
                .filter(|e| e.endpoints.iter().any(|(s, t)| s == &n.id && t != &n.id))
                .filter_map(|e| match &e.kind {
                    EdgeTypeKind::ForeignKey { from_columns, .. } => Some(from_columns),
                    _ => None,
                })
                .collect();
            fks.len() >= 2
                && !n.key.is_empty()
                && n.key.iter().all(|k| {
                    fks.iter()
                        .any(|cols| cols.iter().any(|c| c.eq_ignore_ascii_case(k)))
                })
        })
        .map(|n| n.id.clone())
        .collect()
}

/// Built-in perspectives for a schema: "All types", plus "Hide junction
/// tables" when it has any, and "Native graph" / "Relational tables" when
/// it is hybrid. Palette slots are pre-assigned so the templates agree on
/// colors.
pub fn templates(schema: &StudioSchema) -> Vec<Perspective> {
    let all_nodes: Vec<TypeId> = schema.node_types.iter().map(|n| n.id.clone()).collect();
    let mut base = Perspective {
        name: "All types".into(),
        ..Perspective::default()
    };
    base.assign_palette(&all_nodes);
    let mut out = vec![base.clone()];

    let junctions = junction_node_types(schema);
    if !junctions.is_empty() {
        out.push(Perspective {
            name: "Hide junction tables".into(),
            node_types: all_nodes
                .iter()
                .filter(|t| !junctions.contains(t))
                .cloned()
                .collect(),
            ..base.clone()
        });
    }

    let native_nodes: Vec<TypeId> = schema
        .node_types
        .iter()
        .filter(|n| {
            !matches!(
                n.source,
                NodeSource::Table { .. } | NodeSource::Query { .. }
            )
        })
        .map(|n| n.id.clone())
        .collect();
    let native_edges: Vec<TypeId> = schema
        .edge_types
        .iter()
        .filter(|e| e.kind.is_native())
        .map(|e| e.id.clone())
        .collect();
    let relational_nodes: Vec<TypeId> = all_nodes
        .iter()
        .filter(|t| !native_nodes.contains(t))
        .cloned()
        .collect();
    if !native_nodes.is_empty() && !relational_nodes.is_empty() {
        out.push(Perspective {
            name: "Native graph".into(),
            node_types: native_nodes,
            edge_types: native_edges.clone(),
            ..base.clone()
        });
        out.push(Perspective {
            name: "Relational tables".into(),
            node_types: relational_nodes,
            edge_types: schema
                .edge_types
                .iter()
                .filter(|e| !e.kind.is_native())
                .map(|e| e.id.clone())
                .collect(),
            ..base
        });
    }
    out
}

#[cfg(test)]
#[path = "perspective_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "scene_tools_fixtures.rs"]
pub(crate) mod fixtures;
