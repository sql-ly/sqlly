//! Scene export (spec §17): SVG, node/edge CSV, versioned JSON and
//! GraphML, with an explicit scope (selected / visible / loaded) and field
//! exclusion (G24). Owned by slice S3.
//!
//! - Scope is always explicit ([`ExportScope`]); nothing outside it leaks.
//! - Fields go through a [`FieldPolicy`]: per-type include/exclude lists,
//!   wide values opt-in, sensitive-looking columns (passwords, tokens, card
//!   numbers…) opt-in. A caption that comes from an excluded column is
//!   replaced by the node's key.
//! - Output is deterministic (scene order), escaped for its format (CSV
//!   RFC 4180 with a formula-injection guard, XML/SVG entity escaping), and
//!   never carries credentials: the source is the connection profile id and
//!   database name only.

use super::identity::KeyValue;
use super::layout::{LayoutKind, LayoutNode, LayoutParams, layout};
use super::perspective::{Perspective, StyleColor, is_hex_color};
use super::scene::{Scene, SceneEdge, SceneNode, SceneStatus};
use super::schema::{StudioSchema, TypeId};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write as _;

/// JSON export format tag and version.
pub const JSON_FORMAT: &str = "sqlly-graph";
pub const JSON_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExportScope {
    /// Selected nodes and edges (plus edges between selected nodes).
    Selected,
    /// What is drawn: hidden nodes and edges are left out.
    Visible,
    /// Everything loaded in the scene, hidden or not.
    Loaded,
}

impl ExportScope {
    fn as_str(self) -> &'static str {
        match self {
            ExportScope::Selected => "selected",
            ExportScope::Visible => "visible",
            ExportScope::Loaded => "loaded",
        }
    }
}

/// Which properties an export may contain.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct FieldPolicy {
    /// Per type: only these properties (types not listed: all).
    pub include: BTreeMap<TypeId, Vec<String>>,
    /// Per type: never these properties.
    pub exclude: BTreeMap<TypeId, Vec<String>>,
    /// Include wide values (text/blob/json columns marked `wide`).
    pub include_wide: bool,
    /// Include sensitive fields (G24: opt-in).
    pub include_sensitive: bool,
    /// Extra properties to treat as sensitive, per type.
    pub sensitive: BTreeMap<TypeId, Vec<String>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExcludeReason {
    /// Not in the type's include list.
    NotIncluded,
    /// In the type's exclude list.
    Excluded,
    /// A wide value and wide values are off.
    Wide,
    /// Looks sensitive (or is marked so) and sensitive fields are off.
    Sensitive,
}

impl ExcludeReason {
    fn as_str(self) -> &'static str {
        match self {
            ExcludeReason::NotIncluded => "not_included",
            ExcludeReason::Excluded => "excluded",
            ExcludeReason::Wide => "wide",
            ExcludeReason::Sensitive => "sensitive",
        }
    }
}

/// Column names that usually hold secrets or regulated identifiers. The
/// match ignores case, `_`, `-` and spaces.
const SENSITIVE_PATTERNS: &[&str] = &[
    "password",
    "passwd",
    "pwd",
    "secret",
    "token",
    "apikey",
    "accesskey",
    "privatekey",
    "ssn",
    "socialsecurity",
    "creditcard",
    "cardnumber",
    "cvv",
    "cvc",
    "iban",
];

/// Whether a property name looks sensitive (`PasswordHash`, `api_key`,
/// `SSN`, `credit-card-number`).
pub fn is_sensitive_name(name: &str) -> bool {
    let folded: String = name
        .chars()
        .filter(|c| !matches!(c, '_' | '-' | ' ' | '.'))
        .flat_map(char::to_lowercase)
        .collect();
    SENSITIVE_PATTERNS.iter().any(|p| folded.contains(p))
}

impl FieldPolicy {
    /// Why `property` of type `t` is left out, or `None` if it is exported.
    pub fn decide(
        &self,
        schema: Option<&StudioSchema>,
        t: &TypeId,
        property: &str,
    ) -> Option<ExcludeReason> {
        let listed = |m: &BTreeMap<TypeId, Vec<String>>| {
            m.get(t)
                .is_some_and(|ps| ps.iter().any(|p| p.eq_ignore_ascii_case(property)))
        };
        if listed(&self.exclude) {
            return Some(ExcludeReason::Excluded);
        }
        if self.include.contains_key(t) && !listed(&self.include) {
            return Some(ExcludeReason::NotIncluded);
        }
        if !self.include_sensitive && (is_sensitive_name(property) || listed(&self.sensitive)) {
            return Some(ExcludeReason::Sensitive);
        }
        if !self.include_wide && is_wide(schema, t, property) {
            return Some(ExcludeReason::Wide);
        }
        None
    }
}

fn is_wide(schema: Option<&StudioSchema>, t: &TypeId, property: &str) -> bool {
    let Some(schema) = schema else { return false };
    let props = schema
        .node_type(t)
        .map(|n| &n.properties)
        .or_else(|| schema.edge_type(t).map(|e| &e.properties));
    props.is_some_and(|ps| {
        ps.iter()
            .any(|p| p.wide && p.name.eq_ignore_ascii_case(property))
    })
}

/// One field left out of an export, for the export dialog and the JSON
/// metadata.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ExcludedField {
    pub type_id: TypeId,
    pub property: String,
    pub reason: String,
}

/// Colors and text for the SVG export. The palette is indexed by
/// [`Perspective::palette_slot`]; the app passes its theme colors.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SvgOptions {
    pub palette: Vec<String>,
    /// `None` = transparent.
    pub background: Option<String>,
    pub text_color: String,
    pub edge_color: String,
    pub font_family: String,
    pub title: Option<String>,
    /// Node radius at size 1.0.
    pub node_radius: f32,
}

impl Default for SvgOptions {
    fn default() -> Self {
        Self {
            palette: [
                "#4e79a7", "#f28e2b", "#e15759", "#76b7b2", "#59a14f", "#edc948", "#b07aa1",
                "#ff9da7", "#9c755f", "#bab0ac", "#86bcb6", "#d37295",
            ]
            .into_iter()
            .map(String::from)
            .collect(),
            background: Some("#ffffff".into()),
            text_color: "#1f2328".into(),
            edge_color: "#8c959f".into(),
            font_family: "system-ui, -apple-system, Segoe UI, sans-serif".into(),
            title: None,
            node_radius: 18.0,
        }
    }
}

/// An export of one scene in one scope under one field policy.
pub struct Export<'a> {
    scene: &'a Scene,
    schema: Option<&'a StudioSchema>,
    perspective: Option<&'a Perspective>,
    scope: ExportScope,
    policy: &'a FieldPolicy,
    nodes: Vec<&'a SceneNode>,
    edges: Vec<&'a SceneEdge>,
}

impl<'a> Export<'a> {
    pub fn new(scene: &'a Scene, scope: ExportScope, policy: &'a FieldPolicy) -> Self {
        let (nodes, edges) = select(scene, scope);
        Self {
            scene,
            schema: None,
            perspective: None,
            scope,
            policy,
            nodes,
            edges,
        }
    }

    /// Schema for wide-value detection and caption columns.
    pub fn with_schema(mut self, schema: &'a StudioSchema) -> Self {
        self.schema = Some(schema);
        self
    }

    /// Perspective for colors, shapes, captions and edge labels.
    pub fn with_perspective(mut self, perspective: &'a Perspective) -> Self {
        self.perspective = Some(perspective);
        self
    }

    pub fn node_count(&self) -> usize {
        self.nodes.len()
    }

    pub fn edge_count(&self) -> usize {
        self.edges.len()
    }

    fn properties(&self, t: &TypeId, props: &Map<String, Value>) -> Map<String, Value> {
        props
            .iter()
            .filter(|(k, _)| self.policy.decide(self.schema, t, k).is_none())
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }

    /// Every (type, property) present in the exported records that the
    /// policy leaves out, sorted.
    pub fn excluded_fields(&self) -> Vec<ExcludedField> {
        let mut out: BTreeSet<ExcludedField> = BTreeSet::new();
        let records = self
            .nodes
            .iter()
            .map(|n| (&n.type_id, &n.properties))
            .chain(self.edges.iter().map(|e| (&e.type_id, &e.properties)));
        for (t, props) in records {
            for k in props.keys() {
                if let Some(reason) = self.policy.decide(self.schema, t, k) {
                    out.insert(ExcludedField {
                        type_id: t.clone(),
                        property: k.clone(),
                        reason: reason.as_str().into(),
                    });
                }
            }
        }
        out.into_iter().collect()
    }

    fn key_text(node: &SceneNode) -> String {
        node.id
            .key
            .iter()
            .map(KeyValue::display)
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// The caption to export: the perspective's caption property, else the
    /// node caption, unless the column it comes from is excluded, in which
    /// case the key.
    fn caption(&self, node: &SceneNode) -> String {
        let styled = self
            .perspective
            .and_then(|p| p.node_style(&node.type_id).caption);
        if let Some(prop) = styled
            && self
                .policy
                .decide(self.schema, &node.type_id, &prop)
                .is_none()
            && let Some(v) = node.properties.get(&prop).filter(|v| !v.is_null())
        {
            return value_text(v);
        }
        let column = self
            .schema
            .and_then(|s| s.node_type(&node.type_id))
            .and_then(|t| t.caption.clone());
        match column {
            Some(c) if self.policy.decide(self.schema, &node.type_id, &c).is_some() => {
                Self::key_text(node)
            }
            _ => node.caption.clone(),
        }
    }

    // ---- CSV -------------------------------------------------------------

    /// Nodes as RFC 4180 CSV: `id,type,key,caption`, then the union of
    /// exported property columns in first-seen order.
    pub fn nodes_csv(&self) -> String {
        let rows: Vec<(&SceneNode, Map<String, Value>)> = self
            .nodes
            .iter()
            .map(|n| (*n, self.properties(&n.type_id, &n.properties)))
            .collect();
        let columns = union_columns(rows.iter().map(|(_, p)| p));
        let mut out = String::new();
        let header: Vec<String> = ["id", "type", "key", "caption"]
            .into_iter()
            .map(String::from)
            .chain(columns.iter().cloned())
            .collect();
        push_csv_row(&mut out, header.iter().map(|h| csv_cell(h)));
        for (n, props) in &rows {
            let mut cells: Vec<String> = [
                n.id.canonical(),
                n.type_id.to_string(),
                Self::key_text(n),
                self.caption(n),
            ]
            .iter()
            .map(|c| csv_cell(c))
            .collect();
            cells.extend(
                columns
                    .iter()
                    .map(|c| props.get(c).map(csv_value).unwrap_or_default()),
            );
            push_csv_row(&mut out, cells.into_iter());
        }
        out
    }

    /// Edges as RFC 4180 CSV: `id,type,source,target`, then properties.
    pub fn edges_csv(&self) -> String {
        let rows: Vec<(&SceneEdge, Map<String, Value>)> = self
            .edges
            .iter()
            .map(|e| (*e, self.properties(&e.type_id, &e.properties)))
            .collect();
        let columns = union_columns(rows.iter().map(|(_, p)| p));
        let mut out = String::new();
        let header: Vec<String> = ["id", "type", "source", "target"]
            .into_iter()
            .map(String::from)
            .chain(columns.iter().cloned())
            .collect();
        push_csv_row(&mut out, header.iter().map(|h| csv_cell(h)));
        for (e, props) in &rows {
            let mut cells: Vec<String> = [
                e.id.canonical(),
                e.type_id.to_string(),
                e.id.source().canonical(),
                e.id.target().canonical(),
            ]
            .iter()
            .map(|c| csv_cell(c))
            .collect();
            cells.extend(
                columns
                    .iter()
                    .map(|c| props.get(c).map(csv_value).unwrap_or_default()),
            );
            push_csv_row(&mut out, cells.into_iter());
        }
        out
    }

    // ---- JSON ------------------------------------------------------------

    /// Versioned JSON with completeness metadata (truncated expansions,
    /// caps, omitted neighbours, scope) and the excluded fields.
    pub fn json(&self) -> String {
        let truncated: Vec<Value> = self
            .scene
            .expansions()
            .iter()
            .filter(|e| e.truncated || e.status != SceneStatus::Done)
            .map(|e| {
                json!({
                    "id": e.id,
                    "description": e.description,
                    "status": format!("{:?}", e.status).to_lowercase(),
                    "truncated": e.truncated,
                    "dropped_nodes": e.dropped_nodes,
                    "dropped_edges": e.dropped_edges,
                })
            })
            .collect();
        let omitted: Vec<Value> = self
            .nodes
            .iter()
            .flat_map(|n| {
                n.omitted.iter().map(|(edge_type, count)| {
                    json!({"node": n.id.canonical(), "edge_type": edge_type, "count": count})
                })
            })
            .collect();
        let nodes: Vec<Value> = self
            .nodes
            .iter()
            .map(|n| {
                json!({
                    "id": n.id.canonical(),
                    "type": n.type_id,
                    "key": n.id.key,
                    "caption": self.caption(n),
                    "position": n.position.map(|(x, y)| json!([round1(x), round1(y)])),
                    "pinned": n.pinned,
                    "hidden": n.hidden,
                    "missing": n.missing,
                    "properties": self.properties(&n.type_id, &n.properties),
                })
            })
            .collect();
        let edges: Vec<Value> = self
            .edges
            .iter()
            .map(|e| {
                json!({
                    "id": e.id.canonical(),
                    "type": e.type_id,
                    "source": e.id.source().canonical(),
                    "target": e.id.target().canonical(),
                    "properties": self.properties(&e.type_id, &e.properties),
                })
            })
            .collect();
        let doc = json!({
            "format": JSON_FORMAT,
            "version": JSON_VERSION,
            "scope": self.scope.as_str(),
            "source": {
                "connection": self.scene.scope.connection,
                "database": self.scene.scope.database,
            },
            "completeness": {
                "partial": !truncated.is_empty() || !omitted.is_empty(),
                "scene_nodes": self.scene.node_count(),
                "scene_edges": self.scene.edge_count(),
                "exported_nodes": self.nodes.len(),
                "exported_edges": self.edges.len(),
                "node_cap": self.scene.node_cap,
                "edge_cap": self.scene.edge_cap,
                "incomplete_expansions": truncated,
                "omitted_neighbours": omitted,
            },
            "excluded_fields": self.excluded_fields(),
            "nodes": nodes,
            "edges": edges,
        });
        let mut s = serde_json::to_string_pretty(&doc).expect("JSON values serialize");
        s.push('\n');
        s
    }

    // ---- GraphML ---------------------------------------------------------

    /// GraphML with typed keys (`boolean`, `long`, `double`, `string`
    /// inferred per property; mixed types become `string`).
    pub fn graphml(&self) -> String {
        let node_props: Vec<Map<String, Value>> = self
            .nodes
            .iter()
            .map(|n| self.properties(&n.type_id, &n.properties))
            .collect();
        let edge_props: Vec<Map<String, Value>> = self
            .edges
            .iter()
            .map(|e| self.properties(&e.type_id, &e.properties))
            .collect();
        let node_cols = union_columns(node_props.iter());
        let edge_cols = union_columns(edge_props.iter());
        let mut out = String::from(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<graphml xmlns=\"http://graphml.graphdrawing.org/xmlns\">\n",
        );
        for (id, target, name, ty) in [
            ("n_type", "node", "type", "string"),
            ("n_label", "node", "label", "string"),
            ("n_x", "node", "x", "double"),
            ("n_y", "node", "y", "double"),
            ("e_type", "edge", "type", "string"),
        ] {
            let _ = writeln!(
                out,
                "  <key id=\"{id}\" for=\"{target}\" attr.name=\"{name}\" attr.type=\"{ty}\"/>"
            );
        }
        for (prefix, target, cols, rows) in [
            ("np", "node", &node_cols, &node_props),
            ("ep", "edge", &edge_cols, &edge_props),
        ] {
            for (i, c) in cols.iter().enumerate() {
                let ty = graphml_type(rows.iter().filter_map(|r| r.get(c)));
                let _ = writeln!(
                    out,
                    "  <key id=\"{prefix}{i}\" for=\"{target}\" attr.name=\"{}\" attr.type=\"{ty}\"/>",
                    xml_escape(c)
                );
            }
        }
        out.push_str("  <graph id=\"G\" edgedefault=\"directed\">\n");
        for (n, props) in self.nodes.iter().zip(&node_props) {
            let _ = writeln!(out, "    <node id=\"{}\">", xml_escape(&n.id.canonical()));
            push_data(&mut out, "n_type", n.type_id.as_str());
            push_data(&mut out, "n_label", &self.caption(n));
            if let Some((x, y)) = n.position {
                push_data(&mut out, "n_x", &fmt_num(x));
                push_data(&mut out, "n_y", &fmt_num(y));
            }
            for (i, c) in node_cols.iter().enumerate() {
                if let Some(v) = props.get(c).filter(|v| !v.is_null()) {
                    push_data(&mut out, &format!("np{i}"), &value_text(v));
                }
            }
            out.push_str("    </node>\n");
        }
        for (e, props) in self.edges.iter().zip(&edge_props) {
            let _ = writeln!(
                out,
                "    <edge id=\"{}\" source=\"{}\" target=\"{}\">",
                xml_escape(&e.id.canonical()),
                xml_escape(&e.id.source().canonical()),
                xml_escape(&e.id.target().canonical())
            );
            push_data(&mut out, "e_type", e.type_id.as_str());
            for (i, c) in edge_cols.iter().enumerate() {
                if let Some(v) = props.get(c).filter(|v| !v.is_null()) {
                    push_data(&mut out, &format!("ep{i}"), &value_text(v));
                }
            }
            out.push_str("    </edge>\n");
        }
        out.push_str("  </graph>\n</graphml>\n");
        out
    }

    // ---- SVG -------------------------------------------------------------

    /// A standalone SVG of the exported part of the scene: stored positions
    /// (a circle layout for nodes that have none), perspective colors and
    /// shapes, arrowheads, curved parallel edges and self-loops.
    pub fn svg(&self, opts: &SvgOptions) -> String {
        let default_perspective = Perspective::default();
        let persp = self.perspective.unwrap_or(&default_perspective);
        let positions = self.positions(opts.node_radius);
        let index: HashMap<String, usize> = self
            .nodes
            .iter()
            .enumerate()
            .map(|(i, n)| (n.id.canonical(), i))
            .collect();
        let styles: Vec<_> = self.nodes.iter().map(|n| persp.resolve_node(n)).collect();
        let radius: Vec<f32> = styles.iter().map(|s| opts.node_radius * s.size).collect();
        let color = |c: &StyleColor| match c {
            StyleColor::Hex(h) => h.clone(),
            StyleColor::Palette(i) => opts
                .palette
                .get(i % opts.palette.len().max(1))
                .filter(|c| is_hex_color(c))
                .cloned()
                .unwrap_or_else(|| "#888888".into()),
        };
        let safe = |c: &str, fallback: &str| {
            if is_hex_color(c) {
                c.to_string()
            } else {
                fallback.to_string()
            }
        };
        let text_color = safe(&opts.text_color, "#000000");
        let default_edge = safe(&opts.edge_color, "#888888");

        // Bounds, with room for captions below nodes and self-loops above.
        let (mut minx, mut miny, mut maxx, mut maxy) = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
        for (i, p) in positions.iter().enumerate() {
            let r = radius[i];
            if i == 0 {
                (minx, miny, maxx, maxy) = (p.0, p.1, p.0, p.1);
            }
            minx = minx.min(p.0 - r - 60.0);
            maxx = maxx.max(p.0 + r + 60.0);
            miny = miny.min(p.1 - r * 4.0);
            maxy = maxy.max(p.1 + r + 24.0);
        }
        let margin = 20.0;
        let (vx, vy) = (minx - margin, miny - margin);
        let (w, h) = (maxx - minx + 2.0 * margin, maxy - miny + 2.0 * margin);

        let mut out = String::new();
        let _ = writeln!(
            out,
            "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"{} {} {} {}\" width=\"{}\" height=\"{}\" font-family=\"{}\" font-size=\"12\">",
            fmt_num(vx),
            fmt_num(vy),
            fmt_num(w),
            fmt_num(h),
            fmt_num(w),
            fmt_num(h),
            xml_escape(&opts.font_family)
        );
        if let Some(t) = &opts.title {
            let _ = writeln!(out, "  <title>{}</title>", xml_escape(t));
        }
        if let Some(bg) = opts.background.as_deref().filter(|c| is_hex_color(c)) {
            let _ = writeln!(
                out,
                "  <rect x=\"{}\" y=\"{}\" width=\"{}\" height=\"{}\" fill=\"{bg}\"/>",
                fmt_num(vx),
                fmt_num(vy),
                fmt_num(w),
                fmt_num(h)
            );
        }

        // One arrowhead marker per edge color.
        let edge_colors: Vec<String> = self
            .edges
            .iter()
            .map(|e| {
                persp
                    .edge_style(&e.type_id)
                    .color
                    .filter(|c| is_hex_color(c))
                    .map(|c| c.to_ascii_lowercase())
                    .unwrap_or_else(|| default_edge.clone())
            })
            .collect();
        let mut markers: Vec<String> = edge_colors.clone();
        markers.sort();
        markers.dedup();
        if !markers.is_empty() {
            out.push_str("  <defs>\n");
            for (i, c) in markers.iter().enumerate() {
                let _ = writeln!(
                    out,
                    "    <marker id=\"arrow-{i}\" viewBox=\"0 0 10 10\" refX=\"10\" refY=\"5\" markerWidth=\"7\" markerHeight=\"7\" orient=\"auto-start-reverse\"><path d=\"M0,0 L10,5 L0,10 z\" fill=\"{c}\"/></marker>"
                );
            }
            out.push_str("  </defs>\n");
        }

        // Parallel groups by unordered endpoint pair, in export order.
        let mut groups: BTreeMap<(usize, usize), Vec<usize>> = BTreeMap::new();
        for (i, e) in self.edges.iter().enumerate() {
            let s = index[&e.id.source().canonical()];
            let t = index[&e.id.target().canonical()];
            groups.entry((s.min(t), s.max(t))).or_default().push(i);
        }
        let mut slot = vec![(0usize, 1usize); self.edges.len()];
        for members in groups.values() {
            for (k, &i) in members.iter().enumerate() {
                slot[i] = (k, members.len());
            }
        }

        out.push_str("  <g class=\"edges\" fill=\"none\" stroke-width=\"1.5\">\n");
        for (i, e) in self.edges.iter().enumerate() {
            let s = index[&e.id.source().canonical()];
            let t = index[&e.id.target().canonical()];
            let marker = markers
                .iter()
                .position(|c| c == &edge_colors[i])
                .unwrap_or(0);
            let (k, m) = slot[i];
            let (d, label_at) = if s == t {
                self_loop_path(positions[s], radius[s], k)
            } else {
                edge_path(positions[s], positions[t], radius[s], radius[t], s, t, k, m)
            };
            let _ = writeln!(
                out,
                "    <path d=\"{d}\" stroke=\"{}\" marker-end=\"url(#arrow-{marker})\"/>",
                edge_colors[i]
            );
            if persp.edge_style(&e.type_id).show_label {
                let name = self
                    .schema
                    .and_then(|sc| sc.edge_type(&e.type_id))
                    .map(|t| t.name.clone())
                    .unwrap_or_else(|| e.type_id.to_string());
                let _ = writeln!(
                    out,
                    "    <text x=\"{}\" y=\"{}\" fill=\"{text_color}\" stroke=\"none\" font-size=\"10\" text-anchor=\"middle\">{}</text>",
                    fmt_num(label_at.0),
                    fmt_num(label_at.1),
                    xml_escape(&truncate(&name, 40))
                );
            }
        }
        out.push_str("  </g>\n");

        out.push_str("  <g class=\"nodes\">\n");
        for (i, n) in self.nodes.iter().enumerate() {
            let (x, y) = positions[i];
            let r = radius[i];
            let fill = color(&styles[i].color);
            let shape = node_shape(styles[i].shape, x, y, r);
            let _ = writeln!(
                out,
                "    <g><title>{}</title>{shape} fill=\"{fill}\" stroke=\"#ffffff\" stroke-width=\"1.5\"/>",
                xml_escape(&n.id.display())
            );
            let _ = writeln!(
                out,
                "      <text x=\"{}\" y=\"{}\" fill=\"{text_color}\" text-anchor=\"middle\">{}</text></g>",
                fmt_num(x),
                fmt_num(y + r + 14.0),
                xml_escape(&truncate(&self.caption(n), 40))
            );
        }
        out.push_str("  </g>\n</svg>\n");
        out
    }

    /// Stored positions; nodes without one get a circle-layout position.
    fn positions(&self, radius: f32) -> Vec<(f32, f32)> {
        let input: Vec<LayoutNode> = self
            .nodes
            .iter()
            .map(|n| LayoutNode {
                id: n.id.canonical(),
                position: n.position,
                pinned: n.position.is_some(),
                radius,
            })
            .collect();
        if self.nodes.iter().all(|n| n.position.is_some()) {
            return self.nodes.iter().filter_map(|n| n.position).collect();
        }
        let params = LayoutParams {
            kind: LayoutKind::Circular,
            ..LayoutParams::default()
        };
        layout(&input, &[], &params)
    }
}

/// The nodes and edges in scope, in scene order.
fn select(scene: &Scene, scope: ExportScope) -> (Vec<&SceneNode>, Vec<&SceneEdge>) {
    match scope {
        ExportScope::Loaded => (scene.nodes().collect(), scene.edges().collect()),
        ExportScope::Visible => (
            scene.visible_nodes().collect(),
            scene.visible_edges().collect(),
        ),
        ExportScope::Selected => {
            let mut keep: BTreeSet<String> = scene
                .selection
                .iter()
                .filter(|k| scene.node(k).is_some())
                .cloned()
                .collect();
            // A selected edge brings its endpoints.
            for e in scene.edges() {
                if scene.selection.contains(&e.id.canonical()) {
                    keep.insert(e.id.source().canonical());
                    keep.insert(e.id.target().canonical());
                }
            }
            let nodes: Vec<&SceneNode> = scene
                .nodes()
                .filter(|n| keep.contains(&n.id.canonical()))
                .collect();
            let edges = scene
                .edges()
                .filter(|e| {
                    scene.selection.contains(&e.id.canonical())
                        || (keep.contains(&e.id.source().canonical())
                            && keep.contains(&e.id.target().canonical()))
                })
                .collect();
            (nodes, edges)
        }
    }
}

fn union_columns<'m>(rows: impl Iterator<Item = &'m Map<String, Value>>) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut cols = Vec::new();
    for r in rows {
        for k in r.keys() {
            if seen.insert(k.clone()) {
                cols.push(k.clone());
            }
        }
    }
    cols
}

/// Display text for a property value (null = empty, nested = compact JSON).
fn value_text(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::Array(_) | Value::Object(_) => v.to_string(),
    }
}

/// One CSV cell: a leading `=`, `+`, `-`, `@`, tab or CR gets a `'` prefix
/// so spreadsheets do not evaluate it (formula injection), then RFC 4180
/// quoting when needed.
pub fn csv_cell(s: &str) -> String {
    let guarded = if s.starts_with(['=', '+', '-', '@', '\t', '\r']) {
        format!("'{s}")
    } else {
        s.to_string()
    };
    if guarded.contains([',', '"', '\n', '\r'])
        || guarded.starts_with(' ')
        || guarded.ends_with(' ')
    {
        format!("\"{}\"", guarded.replace('"', "\"\""))
    } else {
        guarded
    }
}

/// A property value as a CSV cell: numbers and booleans are written as is
/// (`-3` stays a number), everything else goes through [`csv_cell`].
fn csv_value(v: &Value) -> String {
    match v {
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        other => csv_cell(&value_text(other)),
    }
}

/// Append one row of already-encoded cells.
fn push_csv_row(out: &mut String, cells: impl Iterator<Item = String>) {
    let row: Vec<String> = cells.collect();
    out.push_str(&row.join(","));
    out.push_str("\r\n");
}

/// XML/SVG text and attribute escaping. Characters XML 1.0 forbids
/// (control characters other than tab, LF, CR) become U+FFFD.
pub fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            '\t' | '\n' | '\r' => out.push(c),
            c if (c as u32) < 0x20 || c == '\u{FFFE}' || c == '\u{FFFF}' => out.push('\u{FFFD}'),
            c => out.push(c),
        }
    }
    out
}

fn push_data(out: &mut String, key: &str, value: &str) {
    let _ = writeln!(
        out,
        "      <data key=\"{key}\">{}</data>",
        xml_escape(value)
    );
}

fn graphml_type<'v>(values: impl Iterator<Item = &'v Value>) -> &'static str {
    let mut kind: Option<&'static str> = None;
    for v in values {
        let k = match v {
            Value::Null => continue,
            Value::Bool(_) => "boolean",
            Value::Number(n) if n.is_i64() || n.is_u64() => "long",
            Value::Number(_) => "double",
            _ => "string",
        };
        kind = Some(match (kind, k) {
            (None, k) => k,
            (Some(a), b) if a == b => a,
            (Some("long"), "double") | (Some("double"), "long") => "double",
            _ => "string",
        });
    }
    kind.unwrap_or("string")
}

fn round1(x: f32) -> f64 {
    let r = (f64::from(x) * 10.0).round() / 10.0;
    if r == 0.0 { 0.0 } else { r }
}

/// Coordinates with at most one decimal, no `-0`.
fn fmt_num(x: f32) -> String {
    let r = round1(x);
    if r.fract() == 0.0 {
        format!("{}", r as i64)
    } else {
        format!("{r:.1}")
    }
}

fn truncate(s: &str, max: usize) -> String {
    let single: String = s.chars().map(|c| if c == '\n' { ' ' } else { c }).collect();
    if single.chars().count() <= max {
        single
    } else {
        let mut t: String = single.chars().take(max - 1).collect();
        t.push('…');
        t
    }
}

fn node_shape(shape: super::perspective::NodeShape, x: f32, y: f32, r: f32) -> String {
    use super::perspective::NodeShape;
    let pts = |pts: &[(f32, f32)]| {
        pts.iter()
            .map(|(px, py)| format!("{},{}", fmt_num(x + px), fmt_num(y + py)))
            .collect::<Vec<_>>()
            .join(" ")
    };
    match shape {
        NodeShape::Circle => format!(
            "<circle cx=\"{}\" cy=\"{}\" r=\"{}\"",
            fmt_num(x),
            fmt_num(y),
            fmt_num(r)
        ),
        NodeShape::RoundedRect => format!(
            "<rect x=\"{}\" y=\"{}\" width=\"{}\" height=\"{}\" rx=\"{}\"",
            fmt_num(x - r),
            fmt_num(y - r * 0.75),
            fmt_num(2.0 * r),
            fmt_num(1.5 * r),
            fmt_num(r * 0.3)
        ),
        NodeShape::Diamond => format!(
            "<polygon points=\"{}\"",
            pts(&[(0.0, -r), (r, 0.0), (0.0, r), (-r, 0.0)])
        ),
        NodeShape::Hexagon => {
            let h = r * 0.866;
            format!(
                "<polygon points=\"{}\"",
                pts(&[
                    (-r * 0.5, -h),
                    (r * 0.5, -h),
                    (r, 0.0),
                    (r * 0.5, h),
                    (-r * 0.5, h),
                    (-r, 0.0)
                ])
            )
        }
    }
}

/// A straight or curved edge from `a` to `b`, trimmed to the node rims.
/// Parallel edges (`k` of `m` between the same pair, either direction) bow
/// out symmetrically; the bow is measured in the pair's canonical frame so
/// opposite-direction edges do not overlap. Returns the path and the label
/// point.
#[allow(clippy::too_many_arguments)]
fn edge_path(
    a: (f32, f32),
    b: (f32, f32),
    ra: f32,
    rb: f32,
    ia: usize,
    ib: usize,
    k: usize,
    m: usize,
) -> (String, (f32, f32)) {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let len = (dx * dx + dy * dy).sqrt().max(1e-3);
    // Normal in the canonical (low index → high index) frame.
    let sign = if ia <= ib { 1.0 } else { -1.0 };
    let (nx, ny) = (-dy / len * sign, dx / len * sign);
    let bow = (k as f32 - (m as f32 - 1.0) / 2.0) * 28.0;
    let mid = ((a.0 + b.0) / 2.0, (a.1 + b.1) / 2.0);
    let ctrl = (mid.0 + nx * bow * 2.0, mid.1 + ny * bow * 2.0);
    let toward = |from: (f32, f32), to: (f32, f32), r: f32| {
        let (ux, uy) = (to.0 - from.0, to.1 - from.1);
        let l = (ux * ux + uy * uy).sqrt().max(1e-3);
        (from.0 + ux / l * r, from.1 + uy / l * r)
    };
    if bow == 0.0 {
        let s = toward(a, b, ra);
        let e = toward(b, a, rb + 2.0);
        let d = format!(
            "M{},{} L{},{}",
            fmt_num(s.0),
            fmt_num(s.1),
            fmt_num(e.0),
            fmt_num(e.1)
        );
        return (d, (mid.0, mid.1 - 4.0));
    }
    let s = toward(a, ctrl, ra);
    let e = toward(b, ctrl, rb + 2.0);
    let d = format!(
        "M{},{} Q{},{} {},{}",
        fmt_num(s.0),
        fmt_num(s.1),
        fmt_num(ctrl.0),
        fmt_num(ctrl.1),
        fmt_num(e.0),
        fmt_num(e.1)
    );
    let label = (
        0.25 * a.0 + 0.5 * ctrl.0 + 0.25 * b.0,
        0.25 * a.1 + 0.5 * ctrl.1 + 0.25 * b.1,
    );
    (d, label)
}

/// A loop above the node; the `k`-th loop on the same node is larger.
fn self_loop_path(p: (f32, f32), r: f32, k: usize) -> (String, (f32, f32)) {
    let grow = 1.0 + k as f32 * 0.6;
    let (x, y) = p;
    let top = y - r * 3.2 * grow;
    let d = format!(
        "M{},{} C{},{} {},{} {},{}",
        fmt_num(x - r * 0.5),
        fmt_num(y - r * 0.87),
        fmt_num(x - r * 2.0 * grow),
        fmt_num(top),
        fmt_num(x + r * 2.0 * grow),
        fmt_num(top),
        fmt_num(x + r * 0.5),
        fmt_num(y - r * 0.87 - 2.0)
    );
    (d, (x, top + r * 0.6))
}

#[cfg(test)]
#[path = "export_tests.rs"]
mod tests;
