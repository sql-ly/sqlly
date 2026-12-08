//! Saved scenes and perspectives as versioned local JSON (spec §11):
//! connection reference (never credentials), query specs, identities,
//! camera, pins, groups, annotations, expansion history; raw property data
//! only for an explicit offline snapshot. Migration by schema version and
//! drift detection on reopen (G23). Owned by slice S3.
//!
//! - The connection is a reference (profile id, display name, database).
//!   [`ConnectionRef`] has no field that could hold a secret, and unknown
//!   fields in a file are dropped on load.
//! - A scene is bound to its [`SourceScope`]. [`SavedScene::restore`]
//!   refuses a scene saved against another connection or database until
//!   the caller runs the explicit [`SavedScene::rebind`] step.
//! - [`reopen_check`] compares a project with the current schema and lists
//!   what is missing, which of it can be recovered (type renamed, key
//!   rebuilt from a snapshot, a style reference dropped) and what is lost.

use super::export::is_sensitive_name;
use super::identity::{EdgeIdentity, KeyValue, NodeIdentity, SourceScope};
use super::ir::{Predicate, StudioQuery};
use super::perspective::Perspective;
use super::scene::{DeltaEdge, DeltaNode, ExpansionKind, GraphDelta, Scene, SceneError};
use super::schema::{StudioSchema, TypeId};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};

/// Project file format tag and current version.
pub const PROJECT_FORMAT: &str = "sqlly-graph-project";
pub const PROJECT_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum PersistError {
    #[error("not a SQLly graph project file")]
    NotAProject,
    #[error("project version {0} is newer than this SQLly understands ({PROJECT_VERSION})")]
    UnsupportedVersion(u64),
    #[error("project file is not valid JSON: {0}")]
    Invalid(String),
    #[error(
        "this scene was saved for {saved_database} on connection {saved_connection}; rebind it to {current_database} before opening"
    )]
    ScopeMismatch {
        saved_connection: String,
        saved_database: String,
        current_connection: String,
        current_database: String,
    },
    #[error(transparent)]
    Scene(#[from] SceneError),
}

/// Which saved connection a project belongs to. Never a connection string,
/// password or token.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectionRef {
    pub profile_id: String,
    pub display_name: String,
    pub database: String,
}

impl ConnectionRef {
    pub fn scope(&self) -> SourceScope {
        SourceScope::new(self.profile_id.clone(), self.database.clone())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Camera {
    pub x: f32,
    pub y: f32,
    pub zoom: f32,
}

impl Default for Camera {
    fn default() -> Self {
        Self {
            x: 0.0,
            y: 0.0,
            zoom: 1.0,
        }
    }
}

/// A user-made group of nodes (canonical ids).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Group {
    pub id: String,
    pub name: String,
    pub members: Vec<String>,
    pub collapsed: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum AnnotationAnchor {
    /// Canonical node id.
    Node(String),
    /// Canonical edge id.
    Edge(String),
    /// World coordinates.
    Point(f32, f32),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Annotation {
    pub id: String,
    pub text: String,
    pub anchor: AnnotationAnchor,
}

/// One entry of the expansion history. `query` is the IR that produced it
/// when the app has it (so it can be rerun); free text never goes here.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SavedQuery {
    pub kind: ExpansionKind,
    pub description: String,
    pub query: Option<StudioQuery>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SavedNode {
    pub id: NodeIdentity,
    pub type_id: TypeId,
    pub root: bool,
    pub pinned: bool,
    pub hidden: bool,
    pub position: Option<(f32, f32)>,
    /// Offline snapshot only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caption: Option<String>,
    /// Offline snapshot only; sensitive-looking columns are never stored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub properties: Option<Map<String, Value>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SavedEdge {
    pub id: EdgeIdentity,
    pub type_id: TypeId,
    pub hidden: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub properties: Option<Map<String, Value>>,
}

/// A saved investigation: identities and layout, not data (unless an
/// offline snapshot was asked for).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SavedScene {
    pub name: String,
    /// Connection profile id + database the identities belong to.
    pub scope: SourceScope,
    /// Name of the perspective it was viewed through.
    #[serde(default)]
    pub perspective: Option<String>,
    #[serde(default)]
    pub queries: Vec<SavedQuery>,
    pub nodes: Vec<SavedNode>,
    #[serde(default)]
    pub edges: Vec<SavedEdge>,
    #[serde(default)]
    pub camera: Camera,
    #[serde(default)]
    pub groups: Vec<Group>,
    #[serde(default)]
    pub annotations: Vec<Annotation>,
    /// Captions and light properties were stored (explicit user choice).
    #[serde(default)]
    pub offline_snapshot: bool,
}

/// What [`SavedScene::capture`] stores besides the scene itself.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CaptureOptions {
    pub name: String,
    pub perspective: Option<String>,
    pub camera: Camera,
    pub groups: Vec<Group>,
    pub annotations: Vec<Annotation>,
    /// The IR per expansion, when the app kept it. Empty: the scene's
    /// expansion descriptions are stored without queries.
    pub queries: Vec<SavedQuery>,
    /// Store captions and light properties too.
    pub offline_snapshot: bool,
}

/// What [`SavedScene::restore`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RestoreReport {
    pub nodes: usize,
    pub edges: usize,
    pub dropped_nodes: usize,
    pub dropped_edges: usize,
    /// Nodes restored without properties: the app fetches them (and marks
    /// the ones that no longer exist as missing).
    pub needs_fetch: Vec<String>,
}

fn snapshot_properties(props: &Map<String, Value>) -> Map<String, Value> {
    props
        .iter()
        .filter(|(k, _)| !is_sensitive_name(k))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

impl SavedScene {
    /// Save what is on the canvas.
    pub fn capture(scene: &Scene, opts: CaptureOptions) -> Self {
        let snap = opts.offline_snapshot;
        let queries = if opts.queries.is_empty() {
            scene
                .expansions()
                .iter()
                .map(|e| SavedQuery {
                    kind: e.kind.clone(),
                    description: e.description.clone(),
                    query: None,
                })
                .collect()
        } else {
            opts.queries
        };
        Self {
            name: opts.name,
            scope: scene.scope.clone(),
            perspective: opts.perspective,
            queries,
            nodes: scene
                .nodes()
                .map(|n| SavedNode {
                    id: n.id.clone(),
                    type_id: n.type_id.clone(),
                    root: n.root,
                    pinned: n.pinned,
                    hidden: n.hidden,
                    position: n.position,
                    caption: snap.then(|| n.caption.clone()),
                    properties: snap.then(|| snapshot_properties(&n.properties)),
                })
                .collect(),
            edges: scene
                .edges()
                .map(|e| SavedEdge {
                    id: e.id.clone(),
                    type_id: e.type_id.clone(),
                    hidden: e.hidden,
                    properties: snap.then(|| snapshot_properties(&e.properties)),
                })
                .collect(),
            camera: opts.camera,
            groups: opts.groups,
            annotations: opts.annotations,
            offline_snapshot: snap,
        }
    }

    /// Put the saved scene back onto `scene`. Refused when `scene` is bound
    /// to another connection or database (use [`SavedScene::rebind`]
    /// first, after the user confirms).
    pub fn restore(&self, scene: &mut Scene) -> Result<RestoreReport, PersistError> {
        if self.scope != scene.scope {
            return Err(PersistError::ScopeMismatch {
                saved_connection: self.scope.connection.clone(),
                saved_database: self.scope.database.clone(),
                current_connection: scene.scope.connection.clone(),
                current_database: scene.scope.database.clone(),
            });
        }
        let delta_node = |n: &SavedNode| DeltaNode {
            id: n.id.clone(),
            type_id: n.type_id.clone(),
            caption: n.caption.clone().unwrap_or_else(|| n.id.display()),
            properties: n.properties.clone().unwrap_or_default(),
        };
        let mut report = RestoreReport::default();
        let description = format!("Reopened {}", self.name);
        // Roots and the rest go in separately: `apply` takes one root flag.
        for root in [true, false] {
            let delta = GraphDelta {
                nodes: self
                    .nodes
                    .iter()
                    .filter(|n| n.root == root)
                    .map(delta_node)
                    .collect(),
                edges: if root {
                    Vec::new()
                } else {
                    self.edges
                        .iter()
                        .map(|e| DeltaEdge {
                            id: e.id.clone(),
                            type_id: e.type_id.clone(),
                            properties: e.properties.clone().unwrap_or_default(),
                        })
                        .collect()
                },
                ..GraphDelta::default()
            };
            if delta.nodes.is_empty() && delta.edges.is_empty() {
                continue;
            }
            let ticket = scene.begin(ExpansionKind::Import, description.clone(), Vec::new());
            let applied = scene.apply(&ticket, delta, root)?;
            report.nodes += applied.added_nodes + applied.merged_nodes;
            report.edges += applied.added_edges;
            report.dropped_nodes += applied.dropped_nodes;
            report.dropped_edges += applied.dropped_edges;
        }
        let positions: Vec<(String, (f32, f32))> = self
            .nodes
            .iter()
            .filter_map(|n| n.position.map(|p| (n.id.canonical(), p)))
            .collect();
        scene.set_positions(&positions, false);
        let pinned: Vec<String> = self
            .nodes
            .iter()
            .filter(|n| n.pinned)
            .map(|n| n.id.canonical())
            .collect();
        if !pinned.is_empty() {
            scene.set_pinned(&pinned, true);
        }
        let hidden: Vec<String> = self
            .nodes
            .iter()
            .filter(|n| n.hidden)
            .map(|n| n.id.canonical())
            .chain(
                self.edges
                    .iter()
                    .filter(|e| e.hidden)
                    .map(|e| e.id.canonical()),
            )
            .collect();
        if !hidden.is_empty() {
            scene.set_hidden(&hidden, true);
        }
        if !self.offline_snapshot {
            report.needs_fetch = self
                .nodes
                .iter()
                .map(|n| n.id.canonical())
                .filter(|k| scene.node(k).is_some())
                .collect();
        }
        Ok(report)
    }

    /// The explicit "rebind" step: move every identity to `to` (another
    /// database with the same schema, a renamed connection profile).
    /// Canonical ids in groups and annotations follow.
    pub fn rebind(&self, to: &SourceScope) -> SavedScene {
        let mut out = self.clone();
        out.scope = to.clone();
        out.map_identities(
            &mut |n: &mut NodeIdentity| n.scope = to.clone(),
            &mut |e: &mut EdgeIdentity| {
                if let EdgeIdentity::Native { scope, .. } = e {
                    *scope = to.clone();
                }
            },
        );
        out
    }

    /// Rename a node or edge type everywhere in the scene.
    pub fn remap_type(&mut self, from: &TypeId, to: &TypeId) {
        let (f, t) = (from.as_str().to_string(), to.as_str().to_string());
        for n in &mut self.nodes {
            if &n.type_id == from {
                n.type_id = to.clone();
            }
        }
        for e in &mut self.edges {
            if &e.type_id == from {
                e.type_id = to.clone();
            }
        }
        for q in &mut self.queries {
            if let Some(q) = &mut q.query {
                for ty in query_types_mut(q) {
                    if ty == from {
                        *ty = to.clone();
                    }
                }
            }
        }
        self.map_identities(
            &mut |n: &mut NodeIdentity| {
                if n.type_id == f {
                    n.type_id = t.clone();
                }
            },
            &mut |e: &mut EdgeIdentity| {
                let ty = match e {
                    EdgeIdentity::Native { type_id, .. }
                    | EdgeIdentity::Virtual { type_id, .. }
                    | EdgeIdentity::Mapped { type_id, .. } => type_id,
                };
                if *ty == f {
                    *ty = t.clone();
                }
            },
        );
    }

    /// Apply `node` to every node identity (including edge endpoints and
    /// identities inside saved queries) and `edge` to every edge identity,
    /// then rewrite canonical-id references (groups, annotations).
    fn map_identities(
        &mut self,
        node: &mut dyn FnMut(&mut NodeIdentity),
        edge: &mut dyn FnMut(&mut EdgeIdentity),
    ) {
        let mut renamed: HashMap<String, String> = HashMap::new();
        for n in &mut self.nodes {
            let before = n.id.canonical();
            node(&mut n.id);
            renamed.insert(before, n.id.canonical());
        }
        for e in &mut self.edges {
            let before = e.id.canonical();
            edge(&mut e.id);
            match &mut e.id {
                EdgeIdentity::Native { source, target, .. }
                | EdgeIdentity::Virtual { source, target, .. }
                | EdgeIdentity::Mapped { source, target, .. } => {
                    node(source);
                    node(target);
                }
            }
            renamed.insert(before, e.id.canonical());
        }
        for q in &mut self.queries {
            if let Some(q) = &mut q.query {
                for id in query_identities_mut(q) {
                    node(id);
                }
            }
        }
        let fix = |k: &mut String| {
            if let Some(n) = renamed.get(k) {
                *k = n.clone();
            }
        };
        for g in &mut self.groups {
            g.members.iter_mut().for_each(fix);
        }
        for a in &mut self.annotations {
            match &mut a.anchor {
                AnnotationAnchor::Node(k) | AnnotationAnchor::Edge(k) => fix(k),
                AnnotationAnchor::Point(..) => {}
            }
        }
    }
}

fn query_identities_mut(q: &mut StudioQuery) -> Vec<&mut NodeIdentity> {
    match q {
        StudioQuery::Search(_) => Vec::new(),
        StudioQuery::Expand(s) => s.from.iter_mut().collect(),
        StudioQuery::Path(p) => vec![&mut p.from, &mut p.to],
        StudioQuery::Pattern(p) => p
            .nodes
            .iter_mut()
            .filter_map(|n| n.identity.as_mut())
            .collect(),
        StudioQuery::Fetch(f) => f.nodes.iter_mut().collect(),
        StudioQuery::CountNeighbors { node, .. } => vec![node],
    }
}

fn query_types_mut(q: &mut StudioQuery) -> Vec<&mut TypeId> {
    match q {
        StudioQuery::Search(s) => vec![&mut s.node_type],
        StudioQuery::Expand(s) => s
            .edge_types
            .iter_mut()
            .chain(s.target_types.iter_mut())
            .collect(),
        StudioQuery::Path(p) => p.edge_types.iter_mut().collect(),
        StudioQuery::Pattern(p) => p
            .nodes
            .iter_mut()
            .map(|n| &mut n.node_type)
            .chain(p.edges.iter_mut().map(|e| &mut e.edge_type))
            .collect(),
        StudioQuery::Fetch(_) | StudioQuery::CountNeighbors { .. } => Vec::new(),
    }
}

/// A local project file: one connection, its perspectives and scenes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StudioProject {
    pub format: String,
    pub version: u32,
    pub name: String,
    pub connection: ConnectionRef,
    #[serde(default)]
    pub perspectives: Vec<Perspective>,
    #[serde(default)]
    pub scenes: Vec<SavedScene>,
}

/// What loading a file had to change.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MigrationReport {
    /// Version found in the file (0 = the unversioned prototype format).
    pub from_version: u64,
    pub notes: Vec<String>,
}

impl StudioProject {
    pub fn new(name: impl Into<String>, connection: ConnectionRef) -> Self {
        Self {
            format: PROJECT_FORMAT.into(),
            version: PROJECT_VERSION,
            name: name.into(),
            connection,
            perspectives: Vec::new(),
            scenes: Vec::new(),
        }
    }

    pub fn to_json(&self) -> String {
        let mut s = serde_json::to_string_pretty(self).expect("project serializes");
        s.push('\n');
        s
    }

    /// Load a project file of any known version, migrating it to the
    /// current one.
    pub fn from_json(text: &str) -> Result<(Self, MigrationReport), PersistError> {
        let mut doc: Value =
            serde_json::from_str(text).map_err(|e| PersistError::Invalid(e.to_string()))?;
        if !doc.is_object() {
            return Err(PersistError::NotAProject);
        }
        if let Some(f) = doc.get("format")
            && f != PROJECT_FORMAT
        {
            return Err(PersistError::NotAProject);
        }
        let from_version = doc.get("version").and_then(Value::as_u64).unwrap_or(0);
        if from_version > u64::from(PROJECT_VERSION) {
            return Err(PersistError::UnsupportedVersion(from_version));
        }
        let mut report = MigrationReport {
            from_version,
            notes: Vec::new(),
        };
        if from_version == 0 {
            doc = migrate_v0_to_v1(doc, &mut report.notes)?;
        }
        let project: StudioProject =
            serde_json::from_value(doc).map_err(|e| PersistError::Invalid(e.to_string()))?;
        Ok((project, report))
    }
}

/// v0 was the unversioned prototype: one perspective, one scene with
/// `{type, key, pinned, pos}` nodes, `pan`/`zoom`, and a connection object
/// that could carry a connection string. v1 splits that into the current
/// shape and drops every connection field other than the reference.
fn migrate_v0_to_v1(doc: Value, notes: &mut Vec<String>) -> Result<Value, PersistError> {
    let obj = doc.as_object().ok_or(PersistError::NotAProject)?;
    let conn = obj.get("connection").and_then(Value::as_object);
    let text = |o: Option<&Map<String, Value>>, k: &str| {
        o.and_then(|o| o.get(k))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    let profile_id = text(conn, "id");
    let database = text(conn, "database");
    if profile_id.is_empty() {
        return Err(PersistError::NotAProject);
    }
    if let Some(c) = conn {
        let dropped: Vec<&str> = c
            .keys()
            .map(String::as_str)
            .filter(|k| !matches!(*k, "id" | "name" | "database"))
            .collect();
        if !dropped.is_empty() {
            notes.push(format!(
                "Removed connection fields that are no longer stored: {}",
                dropped.join(", ")
            ));
        }
    }
    let name = obj
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("Graph project")
        .to_string();
    let scope = json!({"connection": profile_id, "database": database});
    let perspective = obj.get("perspective").cloned();
    let perspective_name = perspective
        .as_ref()
        .and_then(|p| p.get("name"))
        .cloned()
        .unwrap_or(Value::Null);
    let mut scenes = Vec::new();
    if let Some(scene) = obj.get("scene").and_then(Value::as_object) {
        let nodes: Vec<Value> = scene
            .get("nodes")
            .and_then(Value::as_array)
            .map(|ns| {
                ns.iter()
                    .filter_map(|n| {
                        let ty = n.get("type")?.as_str()?;
                        let key = n.get("key")?.clone();
                        Some(json!({
                            "id": {"scope": scope, "type_id": ty, "key": key},
                            "type_id": ty,
                            "root": true,
                            "pinned": n.get("pinned").and_then(Value::as_bool).unwrap_or(false),
                            "hidden": false,
                            "position": n.get("pos").cloned().unwrap_or(Value::Null),
                        }))
                    })
                    .collect()
            })
            .unwrap_or_default();
        notes.push(format!(
            "Upgraded scene from the v0 format ({} nodes; relationships are re-expanded on open)",
            nodes.len()
        ));
        let pan = scene.get("pan").and_then(Value::as_array);
        let coord = |i: usize| {
            pan.and_then(|p| p.get(i))
                .and_then(Value::as_f64)
                .unwrap_or(0.0)
        };
        scenes.push(json!({
            "name": name,
            "scope": scope,
            "perspective": perspective_name,
            "nodes": nodes,
            "camera": {
                "x": coord(0),
                "y": coord(1),
                "zoom": scene.get("zoom").and_then(Value::as_f64).unwrap_or(1.0),
            },
        }));
    }
    Ok(json!({
        "format": PROJECT_FORMAT,
        "version": 1,
        "name": name,
        "connection": {
            "profile_id": profile_id,
            "display_name": text(conn, "name"),
            "database": database,
        },
        "perspectives": perspective.into_iter().collect::<Vec<_>>(),
        "scenes": scenes,
    }))
}

// ---- drift -------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum DriftProblem {
    /// The scene was saved for another connection/database.
    DifferentDatabase {
        saved: SourceScope,
    },
    MissingNodeType(TypeId),
    MissingEdgeType(TypeId),
    MissingProperty {
        type_id: TypeId,
        property: String,
    },
    /// The type's key columns changed: saved identities no longer address
    /// rows.
    KeyChanged {
        type_id: TypeId,
        saved_columns: usize,
        current: Vec<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Recovery {
    /// The type exists under another id (renamed, re-cased): remap.
    Remap { to: TypeId },
    /// A configuration reference (style, filter, hidden property, query
    /// history entry) can be dropped; no records are lost.
    Drop,
    /// The offline snapshot holds the new key columns: identities can be
    /// rebuilt.
    FromSnapshot,
    /// Needs the explicit rebind step.
    Rebind,
    /// Cannot be recovered automatically; the records show as missing.
    Lost,
}

/// One drift finding.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DriftItem {
    /// Scene name, or `None` for a perspective-level finding.
    pub scene: Option<String>,
    /// Perspective name for perspective-level findings.
    pub perspective: Option<String>,
    pub problem: DriftProblem,
    /// Scene records affected (0 for configuration references).
    pub records: usize,
    pub recovery: Recovery,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DriftReport {
    pub items: Vec<DriftItem>,
}

impl DriftReport {
    pub fn is_clean(&self) -> bool {
        self.items.is_empty()
    }

    pub fn recoverable(&self) -> impl Iterator<Item = &DriftItem> {
        self.items.iter().filter(|i| i.recovery != Recovery::Lost)
    }

    pub fn lost(&self) -> impl Iterator<Item = &DriftItem> {
        self.items.iter().filter(|i| i.recovery == Recovery::Lost)
    }
}

/// The last dotted segment of a type id (`fk:dbo.Order.FK_X` → `FK_X`,
/// `dbo.Customer` → `Customer`).
fn short_name(id: &str) -> &str {
    id.rsplit(['.', ':']).next().unwrap_or(id)
}

fn rename_candidate<'a>(
    missing: &TypeId,
    ids: impl Iterator<Item = (&'a TypeId, &'a str)>,
) -> Option<TypeId> {
    let want = short_name(missing.as_str());
    let found: Vec<&TypeId> = ids
        .filter(|(id, name)| {
            id.as_str().eq_ignore_ascii_case(missing.as_str())
                || name.eq_ignore_ascii_case(want)
                || short_name(id.as_str()).eq_ignore_ascii_case(want)
        })
        .map(|(id, _)| id)
        .collect();
    // Only an unambiguous match is offered.
    (found.len() == 1).then(|| found[0].clone())
}

fn node_rename(schema: &StudioSchema, t: &TypeId) -> Option<TypeId> {
    rename_candidate(
        t,
        schema.node_types.iter().map(|n| (&n.id, n.name.as_str())),
    )
}

fn edge_rename(schema: &StudioSchema, t: &TypeId) -> Option<TypeId> {
    rename_candidate(
        t,
        schema.edge_types.iter().map(|e| (&e.id, e.name.as_str())),
    )
}

fn has_property(schema: &StudioSchema, t: &TypeId, property: &str) -> bool {
    let props = schema
        .node_type(t)
        .map(|n| &n.properties)
        .or_else(|| schema.edge_type(t).map(|e| &e.properties));
    match props {
        Some(ps) => ps.iter().any(|p| p.name.eq_ignore_ascii_case(property)),
        // Unknown type: reported separately, not per property.
        None => true,
    }
}

fn predicate_properties(p: &Predicate) -> Vec<String> {
    p.properties()
        .into_iter()
        .map(|(_, prop)| prop.to_string())
        .collect()
}

/// Compare a saved project with the database as it is now (G23).
pub fn reopen_check(
    project: &StudioProject,
    schema: &StudioSchema,
    current: &SourceScope,
) -> DriftReport {
    let mut items = Vec::new();
    for scene in &project.scenes {
        let at_scene = |problem, records, recovery| DriftItem {
            scene: Some(scene.name.clone()),
            perspective: None,
            problem,
            records,
            recovery,
        };
        if &scene.scope != current {
            items.push(at_scene(
                DriftProblem::DifferentDatabase {
                    saved: scene.scope.clone(),
                },
                scene.nodes.len(),
                Recovery::Rebind,
            ));
        }
        let mut by_type: BTreeMap<&TypeId, Vec<&SavedNode>> = BTreeMap::new();
        for n in &scene.nodes {
            by_type.entry(&n.type_id).or_default().push(n);
        }
        for (t, nodes) in by_type {
            let Some(def) = schema.node_type(t) else {
                let recovery = node_rename(schema, t)
                    .map(|to| Recovery::Remap { to })
                    .unwrap_or(Recovery::Lost);
                items.push(at_scene(
                    DriftProblem::MissingNodeType(t.clone()),
                    nodes.len(),
                    recovery,
                ));
                continue;
            };
            let saved_columns = nodes[0].id.key.len();
            let opaque = nodes[0]
                .id
                .key
                .iter()
                .all(|k| matches!(k, KeyValue::Opaque(_)));
            if !opaque && saved_columns != def.key.len() {
                let rebuildable = nodes.iter().all(|n| {
                    n.properties.as_ref().is_some_and(|p| {
                        def.key
                            .iter()
                            .all(|k| p.get(k).and_then(KeyValue::from_json).is_some())
                    })
                });
                items.push(at_scene(
                    DriftProblem::KeyChanged {
                        type_id: t.clone(),
                        saved_columns,
                        current: def.key.clone(),
                    },
                    nodes.len(),
                    if rebuildable {
                        Recovery::FromSnapshot
                    } else {
                        Recovery::Lost
                    },
                ));
            }
            if scene.offline_snapshot {
                let stored: BTreeSet<&String> = nodes
                    .iter()
                    .filter_map(|n| n.properties.as_ref())
                    .flat_map(|p| p.keys())
                    .collect();
                for p in stored {
                    if !has_property(schema, t, p) {
                        items.push(at_scene(
                            DriftProblem::MissingProperty {
                                type_id: t.clone(),
                                property: p.clone(),
                            },
                            0,
                            Recovery::Drop,
                        ));
                    }
                }
            }
        }
        let mut edge_types: BTreeMap<&TypeId, usize> = BTreeMap::new();
        for e in &scene.edges {
            *edge_types.entry(&e.type_id).or_default() += 1;
        }
        for (t, count) in edge_types {
            if schema.edge_type(t).is_none() {
                let recovery = edge_rename(schema, t)
                    .map(|to| Recovery::Remap { to })
                    .unwrap_or(Recovery::Lost);
                items.push(at_scene(
                    DriftProblem::MissingEdgeType(t.clone()),
                    count,
                    recovery,
                ));
            }
        }
        let mut query_types: BTreeSet<TypeId> = BTreeSet::new();
        for q in &scene.queries {
            if let Some(q) = &q.query {
                let mut q = q.clone();
                query_types.extend(query_types_mut(&mut q).into_iter().map(|t| t.clone()));
            }
        }
        for t in query_types {
            if schema.node_type(&t).is_none()
                && schema.edge_type(&t).is_none()
                && !items.iter().any(|i| {
                    i.scene.as_deref() == Some(scene.name.as_str())
                        && matches!(&i.problem, DriftProblem::MissingNodeType(x) | DriftProblem::MissingEdgeType(x) if x == &t)
                })
            {
                let problem = DriftProblem::MissingNodeType(t.clone());
                let recovery = node_rename(schema, &t)
                    .or_else(|| edge_rename(schema, &t))
                    .map(|to| Recovery::Remap { to })
                    .unwrap_or(Recovery::Drop);
                items.push(at_scene(problem, 0, recovery));
            }
        }
    }
    for p in &project.perspectives {
        check_perspective(p, schema, &mut items);
    }
    DriftReport { items }
}

fn check_perspective(p: &Perspective, schema: &StudioSchema, items: &mut Vec<DriftItem>) {
    let mut push = |problem, recovery| {
        items.push(DriftItem {
            scene: None,
            perspective: Some(p.name.clone()),
            problem,
            records: 0,
            recovery,
        })
    };
    let node_refs: BTreeSet<&TypeId> = p
        .node_types
        .iter()
        .chain(p.node_styles.keys())
        .chain(p.hidden_properties.keys())
        .chain(p.default_filters.keys())
        .chain(p.traversal.keys())
        .chain(p.property_rules.iter().map(|r| &r.type_id))
        .collect();
    let edge_refs: BTreeSet<&TypeId> = p
        .edge_types
        .iter()
        .chain(p.edge_styles.keys())
        .chain(p.traversal.values().flat_map(|r| &r.allowed_edge_types))
        .collect();
    for t in node_refs {
        if schema.node_type(t).is_none() {
            let recovery = node_rename(schema, t)
                .map(|to| Recovery::Remap { to })
                .unwrap_or(Recovery::Drop);
            push(DriftProblem::MissingNodeType(t.clone()), recovery);
        }
    }
    for t in edge_refs {
        if schema.edge_type(t).is_none() {
            let recovery = edge_rename(schema, t)
                .map(|to| Recovery::Remap { to })
                .unwrap_or(Recovery::Drop);
            push(DriftProblem::MissingEdgeType(t.clone()), recovery);
        }
    }
    let mut props: BTreeSet<(&TypeId, String)> = BTreeSet::new();
    for (t, hidden) in &p.hidden_properties {
        props.extend(hidden.iter().map(|h| (t, h.clone())));
    }
    for (t, style) in &p.node_styles {
        props.extend(
            style
                .caption
                .iter()
                .chain(&style.size_by)
                .map(|c| (t, c.clone())),
        );
    }
    for (t, f) in &p.default_filters {
        props.extend(predicate_properties(f).into_iter().map(|c| (t, c)));
    }
    for r in &p.property_rules {
        props.insert((&r.type_id, r.property.clone()));
    }
    for (t, property) in props {
        if schema.node_type(t).is_some() && !has_property(schema, t, &property) {
            push(
                DriftProblem::MissingProperty {
                    type_id: t.clone(),
                    property,
                },
                Recovery::Drop,
            );
        }
    }
}

/// Apply every recoverable finding except rebinding (which needs the
/// user's explicit confirmation, see [`SavedScene::rebind`]): remap renamed
/// types, rebuild changed keys from the offline snapshot, and drop dangling
/// configuration references. Lost records are left in place so the canvas
/// shows them as missing. Returns how many findings were applied.
pub fn apply_recoveries(
    project: &mut StudioProject,
    report: &DriftReport,
    schema: &StudioSchema,
) -> usize {
    let mut applied = 0;
    for item in &report.items {
        let done = match (&item.recovery, &item.problem, &item.scene) {
            (
                Recovery::Remap { to },
                DriftProblem::MissingNodeType(from) | DriftProblem::MissingEdgeType(from),
                Some(scene),
            ) => {
                for s in project.scenes.iter_mut().filter(|s| &s.name == scene) {
                    s.remap_type(from, to);
                }
                true
            }
            (
                Recovery::Remap { to },
                DriftProblem::MissingNodeType(from) | DriftProblem::MissingEdgeType(from),
                None,
            ) => {
                for p in perspectives_named(project, item) {
                    remap_perspective(p, from, to);
                }
                true
            }
            (Recovery::FromSnapshot, DriftProblem::KeyChanged { type_id, .. }, Some(scene)) => {
                let Some(def) = schema.node_type(type_id) else {
                    continue;
                };
                for s in project.scenes.iter_mut().filter(|s| &s.name == scene) {
                    rebuild_keys(s, type_id, &def.key);
                }
                true
            }
            (Recovery::Drop, DriftProblem::MissingProperty { type_id, property }, Some(scene)) => {
                for s in project.scenes.iter_mut().filter(|s| &s.name == scene) {
                    for n in s.nodes.iter_mut().filter(|n| &n.type_id == type_id) {
                        if let Some(p) = &mut n.properties {
                            p.remove(property);
                        }
                    }
                }
                true
            }
            (Recovery::Drop, DriftProblem::MissingProperty { type_id, property }, None) => {
                for p in perspectives_named(project, item) {
                    drop_perspective_property(p, type_id, property);
                }
                true
            }
            (Recovery::Drop, DriftProblem::MissingNodeType(t), None)
            | (Recovery::Drop, DriftProblem::MissingEdgeType(t), None) => {
                for p in perspectives_named(project, item) {
                    drop_perspective_type(p, t);
                }
                true
            }
            (Recovery::Drop, DriftProblem::MissingNodeType(t), Some(scene)) => {
                // A query-history entry naming a type that is gone.
                for s in project.scenes.iter_mut().filter(|s| &s.name == scene) {
                    for q in &mut s.queries {
                        if let Some(query) = &mut q.query
                            && query_types_mut(query).into_iter().any(|x| x == t)
                        {
                            q.query = None;
                        }
                    }
                }
                true
            }
            _ => false,
        };
        applied += usize::from(done);
    }
    applied
}

fn perspectives_named<'a>(
    project: &'a mut StudioProject,
    item: &DriftItem,
) -> impl Iterator<Item = &'a mut Perspective> {
    let name = item.perspective.clone();
    project
        .perspectives
        .iter_mut()
        .filter(move |p| Some(&p.name) == name.as_ref())
}

fn remap_key<V>(map: &mut BTreeMap<TypeId, V>, from: &TypeId, to: &TypeId) {
    if let Some(v) = map.remove(from) {
        map.entry(to.clone()).or_insert(v);
    }
}

fn remap_perspective(p: &mut Perspective, from: &TypeId, to: &TypeId) {
    for t in p
        .node_types
        .iter_mut()
        .chain(p.edge_types.iter_mut())
        .chain(p.property_rules.iter_mut().map(|r| &mut r.type_id))
        .chain(
            p.traversal
                .values_mut()
                .flat_map(|r| r.allowed_edge_types.iter_mut()),
        )
    {
        if t == from {
            *t = to.clone();
        }
    }
    remap_key(&mut p.node_styles, from, to);
    remap_key(&mut p.edge_styles, from, to);
    remap_key(&mut p.hidden_properties, from, to);
    remap_key(&mut p.default_filters, from, to);
    remap_key(&mut p.traversal, from, to);
    remap_key(&mut p.palette, from, to);
}

fn drop_perspective_type(p: &mut Perspective, t: &TypeId) {
    p.node_types.retain(|x| x != t);
    p.edge_types.retain(|x| x != t);
    p.node_styles.remove(t);
    p.edge_styles.remove(t);
    p.hidden_properties.remove(t);
    p.default_filters.remove(t);
    p.traversal.remove(t);
    p.palette.remove(t);
    p.property_rules.retain(|r| &r.type_id != t);
    for r in p.traversal.values_mut() {
        r.allowed_edge_types.retain(|x| x != t);
    }
}

fn drop_perspective_property(p: &mut Perspective, t: &TypeId, property: &str) {
    if let Some(h) = p.hidden_properties.get_mut(t) {
        h.retain(|x| x != property);
    }
    if let Some(s) = p.node_styles.get_mut(t) {
        if s.caption.as_deref() == Some(property) {
            s.caption = None;
        }
        if s.size_by.as_deref() == Some(property) {
            s.size_by = None;
        }
    }
    if p.default_filters
        .get(t)
        .is_some_and(|f| predicate_properties(f).iter().any(|x| x == property))
    {
        p.default_filters.remove(t);
    }
    p.property_rules
        .retain(|r| !(&r.type_id == t && r.property == property));
}

/// Rebuild identities of `type_id` from the snapshot's new key columns.
fn rebuild_keys(scene: &mut SavedScene, type_id: &TypeId, key: &[String]) {
    let mut new_keys: HashMap<String, Vec<KeyValue>> = HashMap::new();
    for n in scene.nodes.iter().filter(|n| &n.type_id == type_id) {
        if let Some(p) = &n.properties {
            let k: Option<Vec<KeyValue>> = key
                .iter()
                .map(|c| p.get(c).and_then(KeyValue::from_json))
                .collect();
            if let Some(k) = k {
                new_keys.insert(n.id.canonical(), k);
            }
        }
    }
    scene.map_identities(
        &mut |n: &mut NodeIdentity| {
            if let Some(k) = new_keys.get(&n.canonical()) {
                n.key = k.clone();
            }
        },
        &mut |_| {},
    );
}

#[cfg(test)]
#[path = "persist_tests.rs"]
mod tests;
