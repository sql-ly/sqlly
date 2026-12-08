//! Dialect-neutral property graph model.
//!
//! One shape covers every platform:
//! - SQL/PGQ (PostgreSQL 19, Oracle 23ai, DuckPGQ): vertex and edge tables are
//!   ordinary tables named in `CREATE PROPERTY GRAPH`, each with keys, labels
//!   and properties, and every edge table has one source and one destination.
//! - SQL Server: each `AS NODE` table is a vertex table labelled with its own
//!   name; each `AS EDGE` table is an edge table whose `CONNECTION (A TO B, …)`
//!   constraint becomes one [`EdgeConnection`] per pair (none = any to any).
//! - Apache AGE: each label table in the graph's schema is a vertex/edge table
//!   with unconstrained connections and sampled properties.
//! - FalkorDB: labels and relationship types with sampled properties; the
//!   [`TableRef`] is the label name.
//!
//! Names compare case-insensitively ([`name_eq`]); callers that need exact
//! folding per dialect quote at render time.

use super::dialect::GraphDialect;
use serde::{Deserialize, Serialize};

/// Case-insensitive identifier comparison used throughout the graph model.
pub fn name_eq(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

/// A (possibly schema-qualified) table or view.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TableRef {
    pub schema: Option<String>,
    pub name: String,
}

impl TableRef {
    pub fn new(schema: Option<&str>, name: &str) -> Self {
        Self {
            schema: schema.map(str::to_string),
            name: name.to_string(),
        }
    }

    /// Unquoted `schema.name` (or `name`), for display and keys.
    pub fn display(&self) -> String {
        match &self.schema {
            Some(s) => format!("{s}.{}", self.name),
            None => self.name.clone(),
        }
    }
}

/// One property exposed by a label.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PropertyDef {
    pub name: String,
    /// The SQL expression the property is computed from, when it is not
    /// simply the column of the same name (`PROPERTIES (salary * 12 AS pay)`).
    pub expression: Option<String>,
    /// Declared or sampled data type, as the engine spells it.
    pub data_type: Option<String>,
}

impl PropertyDef {
    pub fn column(name: &str) -> Self {
        Self {
            name: name.to_string(),
            ..Self::default()
        }
    }
}

/// A label and the properties it exposes on one element table.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LabelDef {
    pub name: String,
    pub properties: Vec<PropertyDef>,
}

impl LabelDef {
    pub fn new(name: &str, properties: &[&str]) -> Self {
        Self {
            name: name.to_string(),
            properties: properties.iter().map(|p| PropertyDef::column(p)).collect(),
        }
    }
}

/// A vertex table: the rows of `table` are vertices.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VertexTable {
    /// Element-table name inside the graph (defaults to the table name).
    pub alias: String,
    pub table: TableRef,
    /// Key columns identifying a vertex (`KEY (id)`, or the primary key).
    pub key: Vec<String>,
    pub labels: Vec<LabelDef>,
}

/// How one end of an edge references a vertex table.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EdgeEndpoint {
    /// Alias of the referenced [`VertexTable`].
    pub vertex: String,
    /// Columns on the edge table (`SOURCE KEY (person_id)`). Empty when the
    /// engine manages the reference itself (SQL Server `$from_id`, AGE
    /// `start_id`).
    pub edge_columns: Vec<String>,
    /// Matching columns on the vertex table (`REFERENCES person (id)`);
    /// empty means the vertex table's key.
    pub vertex_columns: Vec<String>,
}

/// One allowed (source, destination) pair of an edge table.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EdgeConnection {
    pub source: EdgeEndpoint,
    pub destination: EdgeEndpoint,
}

/// An edge table: the rows of `table` are edges.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EdgeTable {
    pub alias: String,
    pub table: TableRef,
    pub key: Vec<String>,
    /// SQL/PGQ always has exactly one. SQL Server has one per `CONNECTION`
    /// pair. Empty means the edge may join any two vertices (SQL Server
    /// without a connection constraint, AGE, FalkorDB).
    pub connections: Vec<EdgeConnection>,
    pub labels: Vec<LabelDef>,
}

impl EdgeTable {
    pub fn is_unconstrained(&self) -> bool {
        self.connections.is_empty()
    }
}

/// A property graph as the editor, designer, diagram and code generators see
/// it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PropertyGraph {
    pub schema: Option<String>,
    pub name: String,
    /// Dialect the graph was loaded from or will be generated for.
    pub dialect: Option<GraphDialect>,
    pub vertex_tables: Vec<VertexTable>,
    pub edge_tables: Vec<EdgeTable>,
}

/// A structural problem in a [`PropertyGraph`] (designer validation, catalog
/// sanity checks).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ModelIssue {
    DuplicateElementAlias(String),
    UnknownEndpointVertex { edge: String, vertex: String },
    EndpointKeyArity { edge: String, vertex: String },
    ElementWithoutLabel(String),
}

impl PropertyGraph {
    pub fn new(name: &str) -> Self {
        Self {
            name: name.to_string(),
            ..Self::default()
        }
    }

    pub fn qualified_name(&self) -> TableRef {
        TableRef {
            schema: self.schema.clone(),
            name: self.name.clone(),
        }
    }

    pub fn vertex(&self, alias: &str) -> Option<&VertexTable> {
        self.vertex_tables.iter().find(|v| name_eq(&v.alias, alias))
    }

    pub fn edge(&self, alias: &str) -> Option<&EdgeTable> {
        self.edge_tables.iter().find(|e| name_eq(&e.alias, alias))
    }

    /// Distinct vertex label names in declaration order.
    pub fn vertex_labels(&self) -> Vec<&str> {
        distinct(
            self.vertex_tables
                .iter()
                .flat_map(|v| v.labels.iter().map(|l| l.name.as_str())),
        )
    }

    /// Distinct edge label names in declaration order.
    pub fn edge_labels(&self) -> Vec<&str> {
        distinct(
            self.edge_tables
                .iter()
                .flat_map(|e| e.labels.iter().map(|l| l.name.as_str())),
        )
    }

    pub fn vertex_tables_with_label(&self, label: &str) -> Vec<&VertexTable> {
        self.vertex_tables
            .iter()
            .filter(|v| v.labels.iter().any(|l| name_eq(&l.name, label)))
            .collect()
    }

    pub fn edge_tables_with_label(&self, label: &str) -> Vec<&EdgeTable> {
        self.edge_tables
            .iter()
            .filter(|e| e.labels.iter().any(|l| name_eq(&l.name, label)))
            .collect()
    }

    /// Distinct property names visible through `label` on any element table
    /// (vertex or edge). Drives property completion (feature 3).
    pub fn properties_of_label(&self, label: &str) -> Vec<&PropertyDef> {
        let vertex = self.vertex_tables.iter().flat_map(|v| v.labels.iter());
        let edge = self.edge_tables.iter().flat_map(|e| e.labels.iter());
        let mut out: Vec<&PropertyDef> = Vec::new();
        for l in vertex.chain(edge).filter(|l| name_eq(&l.name, label)) {
            for p in &l.properties {
                if !out.iter().any(|q| name_eq(&q.name, &p.name)) {
                    out.push(p);
                }
            }
        }
        out
    }

    /// Edge labels that can connect a vertex carrying `source_label` to one
    /// carrying `destination_label`. `None` on either side means "any".
    /// Drives `-[IS |]->` completion (feature 2) and the impossible-edge lint
    /// (feature 4). Unconstrained edge tables match every pair.
    pub fn edge_labels_between(
        &self,
        source_label: Option<&str>,
        destination_label: Option<&str>,
    ) -> Vec<&str> {
        let vertex_has = |alias: &str, label: Option<&str>| match label {
            None => true,
            Some(label) => self
                .vertex(alias)
                .is_some_and(|v| v.labels.iter().any(|l| name_eq(&l.name, label))),
        };
        distinct(
            self.edge_tables
                .iter()
                .filter(|e| {
                    e.is_unconstrained()
                        || e.connections.iter().any(|c| {
                            vertex_has(&c.source.vertex, source_label)
                                && vertex_has(&c.destination.vertex, destination_label)
                        })
                })
                .flat_map(|e| e.labels.iter().map(|l| l.name.as_str())),
        )
    }

    /// Structural validation: unique aliases, endpoints that exist, matching
    /// key arity, every element labelled.
    pub fn validate(&self) -> Vec<ModelIssue> {
        let mut issues = Vec::new();
        let mut seen: Vec<&str> = Vec::new();
        let aliases = self
            .vertex_tables
            .iter()
            .map(|v| v.alias.as_str())
            .chain(self.edge_tables.iter().map(|e| e.alias.as_str()));
        for alias in aliases {
            if seen.iter().any(|s| name_eq(s, alias)) {
                issues.push(ModelIssue::DuplicateElementAlias(alias.to_string()));
            } else {
                seen.push(alias);
            }
        }
        for v in &self.vertex_tables {
            if v.labels.is_empty() {
                issues.push(ModelIssue::ElementWithoutLabel(v.alias.clone()));
            }
        }
        for e in &self.edge_tables {
            if e.labels.is_empty() {
                issues.push(ModelIssue::ElementWithoutLabel(e.alias.clone()));
            }
            for c in &e.connections {
                for end in [&c.source, &c.destination] {
                    match self.vertex(&end.vertex) {
                        None => issues.push(ModelIssue::UnknownEndpointVertex {
                            edge: e.alias.clone(),
                            vertex: end.vertex.clone(),
                        }),
                        Some(v) => {
                            let target = if end.vertex_columns.is_empty() {
                                v.key.len()
                            } else {
                                end.vertex_columns.len()
                            };
                            if !end.edge_columns.is_empty() && end.edge_columns.len() != target {
                                issues.push(ModelIssue::EndpointKeyArity {
                                    edge: e.alias.clone(),
                                    vertex: end.vertex.clone(),
                                });
                            }
                        }
                    }
                }
            }
        }
        issues
    }
}

fn distinct<'a>(names: impl Iterator<Item = &'a str>) -> Vec<&'a str> {
    let mut out: Vec<&str> = Vec::new();
    for n in names {
        if !out.iter().any(|o| name_eq(o, n)) {
            out.push(n);
        }
    }
    out
}

/// A small social graph used by tests across the graph modules:
/// `Person -Knows-> Person`, `Person -WorksAt-> Company`,
/// `Person -Likes-> Post` and `Post -Tagged-> Tag`.
pub fn sample_social_graph() -> PropertyGraph {
    let vertex = |alias: &str, label: &str, props: &[&str]| VertexTable {
        alias: alias.to_string(),
        table: TableRef::new(None, alias),
        key: vec!["id".to_string()],
        labels: vec![LabelDef::new(label, props)],
    };
    let edge = |alias: &str, label: &str, src: &str, dst: &str, props: &[&str]| EdgeTable {
        alias: alias.to_string(),
        table: TableRef::new(None, alias),
        key: vec!["id".to_string()],
        connections: vec![EdgeConnection {
            source: EdgeEndpoint {
                vertex: src.to_string(),
                edge_columns: vec![format!("{src}_id")],
                vertex_columns: vec!["id".to_string()],
            },
            destination: EdgeEndpoint {
                vertex: dst.to_string(),
                edge_columns: vec![if src == dst {
                    format!("other_{dst}_id")
                } else {
                    format!("{dst}_id")
                }],
                vertex_columns: vec!["id".to_string()],
            },
        }],
        labels: vec![LabelDef::new(label, props)],
    };
    PropertyGraph {
        schema: None,
        name: "social".to_string(),
        dialect: None,
        vertex_tables: vec![
            vertex("person", "Person", &["id", "name", "age"]),
            vertex("company", "Company", &["id", "name"]),
            vertex("post", "Post", &["id", "title", "created_at"]),
            vertex("tag", "Tag", &["id", "name"]),
        ],
        edge_tables: vec![
            edge("knows", "Knows", "person", "person", &["since"]),
            edge("works_at", "WorksAt", "person", "company", &["role"]),
            edge("likes", "Likes", "person", "post", &["at"]),
            edge("tagged", "Tagged", "post", "tag", &[]),
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_and_properties() {
        let g = sample_social_graph();
        assert_eq!(g.vertex_labels(), vec!["Person", "Company", "Post", "Tag"]);
        assert_eq!(g.edge_labels(), vec!["Knows", "WorksAt", "Likes", "Tagged"]);
        let props: Vec<_> = g
            .properties_of_label("person")
            .iter()
            .map(|p| p.name.as_str())
            .collect();
        assert_eq!(props, vec!["id", "name", "age"]);
        assert!(g.properties_of_label("Nope").is_empty());
    }

    #[test]
    fn edge_labels_between_respects_endpoints() {
        let g = sample_social_graph();
        assert_eq!(
            g.edge_labels_between(Some("Person"), Some("Company")),
            vec!["WorksAt"]
        );
        assert_eq!(
            g.edge_labels_between(Some("Person"), None),
            vec!["Knows", "WorksAt", "Likes"]
        );
        assert_eq!(g.edge_labels_between(None, Some("Tag")), vec!["Tagged"]);
        assert!(
            g.edge_labels_between(Some("Tag"), Some("Person"))
                .is_empty()
        );
    }

    #[test]
    fn unconstrained_edges_match_any_pair() {
        let mut g = sample_social_graph();
        g.edge_tables.push(EdgeTable {
            alias: "related".into(),
            table: TableRef::new(None, "related"),
            labels: vec![LabelDef::new("Related", &[])],
            ..EdgeTable::default()
        });
        assert_eq!(
            g.edge_labels_between(Some("Tag"), Some("Person")),
            vec!["Related"]
        );
    }

    #[test]
    fn validation_finds_structural_problems() {
        let mut g = sample_social_graph();
        assert!(g.validate().is_empty(), "{:?}", g.validate());
        g.edge_tables[0].connections[0].destination.vertex = "ghost".into();
        g.edge_tables[1].connections[0].source.edge_columns =
            vec!["a".to_string(), "b".to_string()];
        g.vertex_tables.push(VertexTable {
            alias: "PERSON".into(),
            ..VertexTable::default()
        });
        let issues = g.validate();
        assert!(issues.contains(&ModelIssue::DuplicateElementAlias("PERSON".into())));
        assert!(issues.contains(&ModelIssue::ElementWithoutLabel("PERSON".into())));
        assert!(issues.contains(&ModelIssue::UnknownEndpointVertex {
            edge: "knows".into(),
            vertex: "ghost".into()
        }));
        assert!(issues.contains(&ModelIssue::EndpointKeyArity {
            edge: "works_at".into(),
            vertex: "person".into()
        }));
    }

    #[test]
    fn serde_round_trip() {
        let g = sample_social_graph();
        let json = serde_json::to_string(&g).unwrap();
        let back: PropertyGraph = serde_json::from_str(&json).unwrap();
        assert_eq!(g, back);
    }
}
