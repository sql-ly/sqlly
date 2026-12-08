//! Query-result graph mode (spec §5.3): map arbitrary result columns to
//! source/target node key+type, relationship type/identity and properties,
//! preview the mapping, and reject rows with missing endpoints. Never infers
//! a relationship from matching column names. Owned by slice S2.
//!
//! Mapped elements live in their own identity space: node types are
//! `map:<mapping>:<type>` and edges are [`EdgeIdentity::Mapped`], so a
//! mapped `Customer 42` never merges with the relational `dbo.Customer 42`
//! (the mapping cannot prove they are the same row). Mapped edges are
//! read-only; the write planner refuses them.

use super::identity::{EdgeIdentity, KeyValue, NodeIdentity, SourceScope};
use super::scene::{DeltaEdge, DeltaNode, GraphDelta};
use super::schema::TypeId;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sqlly_lang::graph::name_eq;
use std::collections::{HashMap, HashSet};

/// Edge type used when a target is mapped but no relationship type is.
pub const DEFAULT_RELATIONSHIP: &str = "RELATED";

/// Where a node or relationship type comes from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TypeSource {
    /// The same type for every row.
    Fixed(String),
    /// A result column holding the type per row.
    Column(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeMapping {
    pub type_source: TypeSource,
    /// Key columns, in key order. A NULL component rejects the row.
    pub key_columns: Vec<String>,
    pub caption_column: Option<String>,
    /// Columns copied as node properties (named after the column).
    pub property_columns: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelationshipMapping {
    pub type_source: TypeSource,
    /// Columns that identify one relationship. Empty: the relationship is
    /// identified by its type and endpoints, so repeated rows collapse.
    pub identity_columns: Vec<String>,
    pub property_columns: Vec<String>,
}

/// The user's mapping of one result set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResultMappingSpec {
    /// Mapping name: the identity scope of everything it produces.
    pub name: String,
    pub source: NodeMapping,
    /// `None` maps nodes only.
    pub target: Option<NodeMapping>,
    /// Ignored without a target.
    pub relationship: Option<RelationshipMapping>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, Serialize, Deserialize)]
pub enum MappingError {
    #[error("the result has no column `{0}`")]
    UnknownColumn(String),
    #[error("the {0} node needs at least one key column")]
    NoKey(&'static str),
    #[error("the mapping needs a name")]
    NoName,
    #[error("a fixed type cannot be empty")]
    EmptyType,
}

/// One row the mapping could not use.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RejectedRow {
    /// Zero-based row index in the result.
    pub row: usize,
    pub reason: String,
}

/// What [`preview`] shows before anything is drawn.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MappingPreview {
    /// Ready for [`super::Scene::apply`]; `delta.rejected_rows` repeats
    /// `rejected_rows`.
    pub delta: GraphDelta,
    pub rejected_rows: Vec<RejectedRow>,
    /// Rows whose mapped identity (edge, or node when no target is mapped)
    /// was already produced by an earlier row.
    pub duplicates_collapsed: usize,
}

/// A suggested mapping. Every proposal comes from explicit column naming
/// patterns and must be confirmed by the user before it is used.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MappingProposal {
    pub spec: ResultMappingSpec,
    /// Why it was proposed, for the confirmation prompt.
    pub reason: String,
    pub needs_confirmation: bool,
}

fn esc(s: &str) -> String {
    s.replace('%', "%25").replace(':', "%3A")
}

/// `map:<mapping>:<type>` with both parts escaped, so different
/// (mapping, type) pairs never share an id.
pub fn mapped_type_id(mapping: &str, type_name: &str) -> TypeId {
    TypeId::new(format!("map:{}:{}", esc(mapping), esc(type_name)))
}

fn col_index(columns: &[String], name: &str) -> Result<usize, MappingError> {
    columns
        .iter()
        .position(|c| c == name)
        .or_else(|| columns.iter().position(|c| name_eq(c, name)))
        .ok_or_else(|| MappingError::UnknownColumn(name.to_string()))
}

fn cell_text(v: &Value) -> Option<String> {
    match v {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        other => Some(other.to_string()),
    }
}

/// Column indexes resolved once.
struct NodeCols {
    which: &'static str,
    type_fixed: Option<String>,
    type_col: Option<(usize, String)>,
    key: Vec<(usize, String)>,
    caption: Option<usize>,
    props: Vec<(usize, String)>,
}

impl NodeCols {
    fn resolve(
        m: &NodeMapping,
        which: &'static str,
        columns: &[String],
    ) -> Result<Self, MappingError> {
        if m.key_columns.is_empty() {
            return Err(MappingError::NoKey(which));
        }
        let (type_fixed, type_col) = resolve_type(&m.type_source, columns)?;
        Ok(Self {
            which,
            type_fixed,
            type_col,
            key: resolve_all(&m.key_columns, columns)?,
            caption: m
                .caption_column
                .as_deref()
                .map(|c| col_index(columns, c))
                .transpose()?,
            props: resolve_all(&m.property_columns, columns)?,
        })
    }

    fn read(
        &self,
        mapping: &str,
        scope: &SourceScope,
        row: &[Value],
    ) -> Result<(DeltaNode, bool), String> {
        let type_name = row_type(&self.type_fixed, &self.type_col, row)
            .ok_or_else(|| format!("{} type is missing", self.which))?;
        let mut key = Vec::with_capacity(self.key.len());
        for (i, name) in &self.key {
            match KeyValue::from_json(&row[*i]) {
                Some(k) => key.push(k),
                None => {
                    return Err(format!(
                        "missing {} endpoint: key column `{name}` is NULL",
                        self.which
                    ));
                }
            }
        }
        let type_id = mapped_type_id(mapping, &type_name);
        let named = self.caption.and_then(|i| cell_text(&row[i]));
        let has_caption = named.is_some();
        let caption = named.unwrap_or_else(|| {
            let parts: Vec<String> = key.iter().map(KeyValue::display).collect();
            format!("{type_name} {}", parts.join(", "))
        });
        let properties: Map<String, Value> = self
            .props
            .iter()
            .map(|(i, n)| (n.clone(), row[*i].clone()))
            .collect();
        Ok((
            DeltaNode {
                id: NodeIdentity::new(scope.clone(), type_id.as_str(), key),
                type_id,
                caption,
                properties,
            },
            has_caption,
        ))
    }
}

fn resolve_all(names: &[String], columns: &[String]) -> Result<Vec<(usize, String)>, MappingError> {
    names
        .iter()
        .map(|n| Ok((col_index(columns, n)?, n.clone())))
        .collect()
}

type ResolvedType = (Option<String>, Option<(usize, String)>);

fn resolve_type(t: &TypeSource, columns: &[String]) -> Result<ResolvedType, MappingError> {
    match t {
        TypeSource::Fixed(s) if s.trim().is_empty() => Err(MappingError::EmptyType),
        TypeSource::Fixed(s) => Ok((Some(s.clone()), None)),
        TypeSource::Column(c) => Ok((None, Some((col_index(columns, c)?, c.clone())))),
    }
}

fn row_type(
    fixed: &Option<String>,
    col: &Option<(usize, String)>,
    row: &[Value],
) -> Option<String> {
    match (fixed, col) {
        (Some(f), _) => Some(f.clone()),
        (None, Some((i, _))) => cell_text(&row[*i]).filter(|s| !s.trim().is_empty()),
        (None, None) => None,
    }
}

/// Apply `spec` to a result. Column names are matched exactly, then
/// case-insensitively. Unknown columns fail the whole mapping; bad rows are
/// listed in `rejected_rows` and never produce partial elements.
pub fn preview(
    spec: &ResultMappingSpec,
    scope: &SourceScope,
    columns: &[String],
    rows: &[Vec<Value>],
) -> Result<MappingPreview, MappingError> {
    if spec.name.trim().is_empty() {
        return Err(MappingError::NoName);
    }
    let source = NodeCols::resolve(&spec.source, "source", columns)?;
    let target = spec
        .target
        .as_ref()
        .map(|t| NodeCols::resolve(t, "target", columns))
        .transpose()?;
    let rel = match &spec.relationship {
        Some(r) => {
            let (fixed, col) = resolve_type(&r.type_source, columns)?;
            Some((
                fixed,
                col,
                resolve_all(&r.identity_columns, columns)?,
                resolve_all(&r.property_columns, columns)?,
            ))
        }
        None => None,
    };

    let mut out = MappingPreview::default();
    let mut node_index: HashMap<NodeIdentity, usize> = HashMap::new();
    let mut edge_seen: HashSet<EdgeIdentity> = HashSet::new();
    // Nodes whose caption came from a caption column (not the key).
    let mut captioned: HashSet<NodeIdentity> = HashSet::new();

    for (ri, row) in rows.iter().enumerate() {
        if row.len() != columns.len() {
            out.rejected_rows.push(RejectedRow {
                row: ri,
                reason: format!("row has {} cells, expected {}", row.len(), columns.len()),
            });
            continue;
        }
        type Built = ((DeltaNode, bool), Option<((DeltaNode, bool), DeltaEdge)>);
        let built = (|| -> Result<Built, String> {
            let s = source.read(&spec.name, scope, row)?;
            let Some(target) = &target else {
                return Ok((s, None));
            };
            let t = target.read(&spec.name, scope, row)?;
            let (rel_type, key, props) = match &rel {
                Some((fixed, col, ids, props)) => {
                    let ty = row_type(fixed, col, row)
                        .ok_or_else(|| "relationship type is missing".to_string())?;
                    let mut key = Vec::with_capacity(ids.len());
                    for (i, n) in ids {
                        key.push(KeyValue::from_json(&row[*i]).ok_or_else(|| {
                            format!("relationship identity column `{n}` is NULL")
                        })?);
                    }
                    let props: Map<String, Value> = props
                        .iter()
                        .map(|(i, n)| (n.clone(), row[*i].clone()))
                        .collect();
                    (ty, key, props)
                }
                None => (DEFAULT_RELATIONSHIP.to_string(), Vec::new(), Map::new()),
            };
            let type_id = mapped_type_id(&spec.name, &rel_type);
            let edge = DeltaEdge {
                id: EdgeIdentity::Mapped {
                    mapping: spec.name.clone(),
                    type_id: type_id.as_str().to_string(),
                    key,
                    source: s.0.id.clone(),
                    target: t.0.id.clone(),
                },
                type_id,
                properties: props,
            };
            Ok((s, Some((t, edge))))
        })();
        let (s, rest) = match built {
            Ok(b) => b,
            Err(reason) => {
                out.rejected_rows.push(RejectedRow { row: ri, reason });
                continue;
            }
        };
        let s_new = !node_index.contains_key(&s.0.id);
        merge_node(&mut out.delta.nodes, &mut node_index, &mut captioned, s);
        match rest {
            None if !s_new => out.duplicates_collapsed += 1,
            None => {}
            Some((t, e)) => {
                merge_node(&mut out.delta.nodes, &mut node_index, &mut captioned, t);
                if !edge_seen.insert(e.id.clone()) {
                    out.duplicates_collapsed += 1;
                } else {
                    out.delta.edges.push(e);
                }
            }
        }
    }
    out.delta.rejected_rows = out
        .rejected_rows
        .iter()
        .map(|r| (r.row, r.reason.clone()))
        .collect();
    Ok(out)
}

/// One node per identity; later rows only fill properties the first lacked,
/// and a caption from a caption column replaces a key-only caption.
fn merge_node(
    nodes: &mut Vec<DeltaNode>,
    index: &mut HashMap<NodeIdentity, usize>,
    captioned: &mut HashSet<NodeIdentity>,
    (n, has_caption): (DeltaNode, bool),
) {
    match index.get(&n.id) {
        Some(&i) => {
            if has_caption && captioned.insert(n.id.clone()) {
                nodes[i].caption = n.caption;
            }
            for (k, v) in n.properties {
                let slot = nodes[i].properties.entry(k).or_insert(Value::Null);
                if slot.is_null() {
                    *slot = v;
                }
            }
        }
        None => {
            if has_caption {
                captioned.insert(n.id.clone());
            }
            index.insert(n.id.clone(), nodes.len());
            nodes.push(n);
        }
    }
}

fn norm(c: &str) -> String {
    c.chars()
        .filter(|ch| *ch != '_' && *ch != ' ')
        .flat_map(char::to_lowercase)
        .collect()
}

/// `customer_id` / `CustomerId` → `customer` / `Customer`. Bare `id` is not
/// a pattern.
fn id_prefix(col: &str) -> Option<String> {
    let lower = col.to_ascii_lowercase();
    if let Some(p) = lower.strip_suffix("_id")
        && !p.is_empty()
    {
        return Some(col[..p.len()].to_string());
    }
    let b = col.as_bytes();
    if col.len() > 2 && col.ends_with("Id") && b[b.len() - 3].is_ascii_lowercase() {
        return Some(col[..col.len() - 2].to_string());
    }
    None
}

fn find(columns: &[String], names: &[&str]) -> Option<String> {
    names
        .iter()
        .find_map(|n| columns.iter().find(|c| norm(c) == *n))
        .cloned()
}

/// Propose mappings from explicit naming patterns only: `SourceId` /
/// `TargetId` (and `from`/`to`, `src`/`dst` variants) with optional
/// `SourceType` / `TargetType` / `RelType` / `EdgeId` columns, and
/// `<thing>_id` / `<Thing>Id` key columns. Every proposal needs the user's
/// confirmation; nothing is linked because two columns share a name.
pub fn suggest_mapping(columns: &[String]) -> Vec<MappingProposal> {
    let mut out = Vec::new();
    let source = find(
        columns,
        &[
            "sourceid", "srcid", "fromid", "startid", "source", "src", "from",
        ],
    );
    let target = find(
        columns,
        &[
            "targetid",
            "tgtid",
            "dstid",
            "destid",
            "destinationid",
            "toid",
            "endid",
            "target",
            "dst",
            "to",
        ],
    );
    let used = |c: &String, taken: &[&Option<String>]| taken.iter().any(|t| t.as_ref() == Some(c));

    if let (Some(s), Some(t)) = (&source, &target) {
        let s_type = find(
            columns,
            &[
                "sourcetype",
                "srctype",
                "fromtype",
                "sourcelabel",
                "fromlabel",
            ],
        );
        let t_type = find(
            columns,
            &[
                "targettype",
                "tgttype",
                "dsttype",
                "totype",
                "targetlabel",
                "tolabel",
            ],
        );
        let r_type = find(
            columns,
            &[
                "reltype",
                "relationshiptype",
                "relationship",
                "edgetype",
                "edgelabel",
                "type",
                "label",
                "kind",
            ],
        );
        let r_id = find(columns, &["edgeid", "relid", "relationshipid", "linkid"]);
        let taken = [&source, &target, &s_type, &t_type, &r_type, &r_id];
        let props: Vec<String> = columns
            .iter()
            .filter(|c| !used(c, &taken))
            .cloned()
            .collect();
        let node = |key: &String, ty: &Option<String>, default: &str| NodeMapping {
            type_source: ty
                .clone()
                .map(TypeSource::Column)
                .unwrap_or_else(|| TypeSource::Fixed(default.to_string())),
            key_columns: vec![key.clone()],
            caption_column: None,
            property_columns: Vec::new(),
        };
        out.push(MappingProposal {
            spec: ResultMappingSpec {
                name: "result".into(),
                source: node(s, &s_type, "Source"),
                target: Some(node(t, &t_type, "Target")),
                relationship: Some(RelationshipMapping {
                    type_source: r_type
                        .clone()
                        .map(TypeSource::Column)
                        .unwrap_or_else(|| TypeSource::Fixed(DEFAULT_RELATIONSHIP.into())),
                    identity_columns: r_id.iter().cloned().collect(),
                    property_columns: props,
                }),
            },
            reason: format!("`{s}` and `{t}` are named like relationship endpoints"),
            needs_confirmation: true,
        });
        return out;
    }

    let ids: Vec<(String, String)> = columns
        .iter()
        .filter_map(|c| id_prefix(c).map(|p| (c.clone(), p)))
        .collect();
    let caption_for = |prefix: &str| {
        let p = norm(prefix);
        columns
            .iter()
            .find(|c| norm(c) == format!("{p}name") || norm(c) == format!("{p}title"))
            .cloned()
    };
    for (col, prefix) in &ids {
        out.push(MappingProposal {
            spec: ResultMappingSpec {
                name: "result".into(),
                source: NodeMapping {
                    type_source: TypeSource::Fixed(prefix.clone()),
                    key_columns: vec![col.clone()],
                    caption_column: caption_for(prefix),
                    property_columns: Vec::new(),
                },
                target: None,
                relationship: None,
            },
            reason: format!("`{col}` is named like a {prefix} key"),
            needs_confirmation: true,
        });
    }
    if let [(a, pa), (b, pb), ..] = ids.as_slice() {
        let src = &out[0].spec.source;
        let tgt = &out[1].spec.source;
        out.push(MappingProposal {
            spec: ResultMappingSpec {
                name: "result".into(),
                source: src.clone(),
                target: Some(tgt.clone()),
                relationship: Some(RelationshipMapping {
                    type_source: TypeSource::Fixed(DEFAULT_RELATIONSHIP.into()),
                    identity_columns: Vec::new(),
                    property_columns: Vec::new(),
                }),
            },
            reason: format!(
                "`{a}` and `{b}` look like keys; confirm that each row links a {pa} to a {pb}"
            ),
            needs_confirmation: true,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn scope() -> SourceScope {
        SourceScope::new("c1", "db")
    }

    fn cols(names: &[&str]) -> Vec<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    fn fixed_node(ty: &str, key: &str) -> NodeMapping {
        NodeMapping {
            type_source: TypeSource::Fixed(ty.into()),
            key_columns: vec![key.into()],
            caption_column: None,
            property_columns: Vec::new(),
        }
    }

    fn knows_spec() -> ResultMappingSpec {
        ResultMappingSpec {
            name: "friends".into(),
            source: NodeMapping {
                caption_column: Some("a_name".into()),
                ..fixed_node("Person", "a")
            },
            target: Some(fixed_node("Person", "b")),
            relationship: Some(RelationshipMapping {
                type_source: TypeSource::Fixed("KNOWS".into()),
                identity_columns: Vec::new(),
                property_columns: vec!["since".into()],
            }),
        }
    }

    #[test]
    fn maps_rows_to_nodes_and_edges() {
        let c = cols(&["a", "a_name", "b", "since"]);
        let rows = vec![
            vec![json!(1), json!("Ann"), json!(2), json!(2020)],
            vec![json!(2), json!("Bob"), json!(3), json!(2021)],
            vec![json!(1), json!("Ann"), json!(3), json!(2022)],
        ];
        let p = preview(&knows_spec(), &scope(), &c, &rows).unwrap();
        assert!(p.rejected_rows.is_empty());
        assert_eq!(p.delta.nodes.len(), 3, "nodes dedupe by identity");
        assert_eq!(p.delta.edges.len(), 3);
        assert_eq!(p.delta.nodes[0].caption, "Ann");
        assert_eq!(
            p.delta.nodes[1].caption, "Bob",
            "seen as target first, captioned later"
        );
        assert_eq!(
            p.delta.nodes[2].caption, "Person 3",
            "no caption column → key"
        );
        let e = &p.delta.edges[0];
        assert_eq!(e.properties["since"], json!(2020));
        assert_eq!(e.type_id, TypeId::new("map:friends:KNOWS"));
        assert!(matches!(e.id, EdgeIdentity::Mapped { .. }));
        // Mapped identities never merge with relational ones.
        assert_eq!(p.delta.nodes[0].id.type_id, "map:friends:Person");
    }

    #[test]
    fn rows_with_missing_endpoints_are_rejected_whole() {
        let c = cols(&["a", "a_name", "b", "since"]);
        let rows = vec![
            vec![json!(null), json!("x"), json!(2), json!(1)],
            vec![json!(5), json!("Eve"), json!(null), json!(1)],
            vec![json!(1), json!("Ann")],
        ];
        let p = preview(&knows_spec(), &scope(), &c, &rows).unwrap();
        assert!(p.delta.nodes.is_empty(), "no half-mapped rows");
        assert_eq!(p.rejected_rows.len(), 3);
        assert!(p.rejected_rows[0].reason.contains("source endpoint"));
        assert!(p.rejected_rows[1].reason.contains("target endpoint"));
        assert!(p.rejected_rows[2].reason.contains("2 cells"));
        assert_eq!(p.delta.rejected_rows.len(), 3);
    }

    #[test]
    fn duplicates_collapse_only_on_identical_identity() {
        let mut spec = knows_spec();
        let c = cols(&["a", "a_name", "b", "since", "edge"]);
        let rows = vec![
            vec![json!(1), json!("Ann"), json!(2), json!(2020), json!(10)],
            vec![json!(1), json!("Ann"), json!(2), json!(2020), json!(10)],
            vec![json!(1), json!("Ann"), json!(2), json!(2024), json!(11)],
        ];
        // Without identity columns, the edge is (type, endpoints): rows 2
        // and 3 repeat row 1.
        let p = preview(&spec, &scope(), &c, &rows).unwrap();
        assert_eq!(p.delta.edges.len(), 1);
        assert_eq!(p.duplicates_collapsed, 2);
        // With an identity column, row 3 is a parallel edge.
        spec.relationship.as_mut().unwrap().identity_columns = vec!["edge".into()];
        let p = preview(&spec, &scope(), &c, &rows).unwrap();
        assert_eq!(p.delta.edges.len(), 2);
        assert_eq!(p.duplicates_collapsed, 1);
        // A NULL identity component rejects the row.
        let rows = vec![vec![
            json!(1),
            json!("Ann"),
            json!(2),
            json!(1),
            json!(null),
        ]];
        let p = preview(&spec, &scope(), &c, &rows).unwrap();
        assert!(p.rejected_rows[0].reason.contains("`edge` is NULL"));
    }

    #[test]
    fn types_from_columns() {
        let spec = ResultMappingSpec {
            name: "m".into(),
            source: NodeMapping {
                type_source: TypeSource::Column("kind".into()),
                key_columns: vec!["id".into()],
                caption_column: None,
                property_columns: vec!["v".into()],
            },
            target: None,
            relationship: None,
        };
        let c = cols(&["KIND", "ID", "V"]);
        let rows = vec![
            vec![json!("Cat"), json!(1), json!(null)],
            vec![json!("Dog"), json!(1), json!(3)],
            vec![json!("Cat"), json!(1), json!(7)],
            vec![json!(null), json!(2), json!(0)],
        ];
        let p = preview(&spec, &scope(), &c, &rows).unwrap();
        assert_eq!(
            p.delta.nodes.len(),
            2,
            "same key, different type: two nodes"
        );
        assert_eq!(p.duplicates_collapsed, 1);
        assert_eq!(
            p.delta.nodes[0].properties["v"],
            json!(7),
            "NULL filled later"
        );
        assert!(p.rejected_rows[0].reason.contains("source type is missing"));
    }

    #[test]
    fn unknown_columns_and_empty_keys_fail_the_mapping() {
        let c = cols(&["a"]);
        assert_eq!(
            preview(&knows_spec(), &scope(), &c, &[]),
            Err(MappingError::UnknownColumn("a_name".into()))
        );
        let mut spec = knows_spec();
        spec.source.key_columns.clear();
        assert_eq!(
            preview(&spec, &scope(), &c, &[]),
            Err(MappingError::NoKey("source"))
        );
    }

    #[test]
    fn mapped_type_ids_are_injective() {
        assert_ne!(mapped_type_id("a:b", "c"), mapped_type_id("a", "b:c"));
        assert_ne!(mapped_type_id("a%3Ab", "c"), mapped_type_id("a:b", "c"));
    }

    #[test]
    fn suggests_source_target_columns_with_confirmation() {
        let c = cols(&[
            "SourceId",
            "SourceType",
            "TargetId",
            "TargetType",
            "RelType",
            "EdgeId",
            "Weight",
        ]);
        let props = suggest_mapping(&c);
        assert_eq!(props.len(), 1);
        let p = &props[0];
        assert!(p.needs_confirmation);
        assert_eq!(p.spec.source.key_columns, vec!["SourceId"]);
        assert_eq!(
            p.spec.source.type_source,
            TypeSource::Column("SourceType".into())
        );
        let r = p.spec.relationship.as_ref().unwrap();
        assert_eq!(r.type_source, TypeSource::Column("RelType".into()));
        assert_eq!(r.identity_columns, vec!["EdgeId"]);
        assert_eq!(r.property_columns, vec!["Weight"]);
    }

    #[test]
    fn suggests_key_columns_but_never_links_on_matching_names() {
        // No id-shaped columns: nothing to propose, even though two columns
        // share a stem.
        assert!(suggest_mapping(&cols(&["name", "city", "customer", "customer_name"])).is_empty());
        let props = suggest_mapping(&cols(&["customer_id", "customer_name", "OrderId", "id"]));
        assert_eq!(props.len(), 3);
        assert!(props.iter().all(|p| p.needs_confirmation));
        assert_eq!(
            props[0].spec.source.type_source,
            TypeSource::Fixed("customer".into())
        );
        assert_eq!(
            props[0].spec.source.caption_column.as_deref(),
            Some("customer_name")
        );
        assert_eq!(
            props[1].spec.source.type_source,
            TypeSource::Fixed("Order".into())
        );
        assert!(props[2].reason.contains("confirm"));
        assert!(props[2].spec.target.is_some());
    }
}
