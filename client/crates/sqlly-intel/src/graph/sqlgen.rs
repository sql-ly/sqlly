//! [`GraphSqlGen`]: the SQL each engine produces for a [`PropertyGraph`] —
//! DDL (features 7, 8), the next-hop expand query (11), stats queries (20)
//! and index advice (19).
//!
//! Every method has a default. The defaults generate ISO SQL/PGQ DDL and
//! plain relational SQL over the graph's underlying vertex/edge tables, which
//! is already right for PostgreSQL 19, Oracle 23ai and DuckPGQ and for the
//! recursive-CTE fallback engines. AGE, FalkorDB and SQL Server override what
//! differs. The defaults are free functions too, so an override can wrap them.

use super::result::{ElementBinding, ElementKind, IdSource, LabelSource, ResultBindings};
use super::target::GraphTarget;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlly_lang::graph::{EdgeTable, PropertyGraph, TableRef, VertexTable, name_eq};
use sqlly_lang::sqllex::dialect_tables::is_keyword;
use sqlly_lang::sqlmodel::{Dialect, IdentifierFold};

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GraphGenError {
    #[error("this engine cannot do that with a property graph")]
    Unsupported,
    #[error("unknown vertex table `{0}`")]
    UnknownVertex(String),
    #[error("the graph model is invalid: {0}")]
    InvalidModel(String),
    #[error("key values do not match the vertex key")]
    KeyArity,
}

/// A query plus how to read its result as a graph.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GeneratedQuery {
    pub sql: String,
    pub bindings: ResultBindings,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExpandDirection {
    Outgoing,
    Incoming,
    Both,
}

/// "Show the neighbours of this vertex" (feature 11).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExpandRequest {
    /// Alias of the vertex table the clicked node belongs to.
    pub vertex_table: String,
    /// The clicked node's key values, in vertex-key order.
    pub key: Vec<Value>,
    pub direction: ExpandDirection,
    /// Restrict to these edge labels (empty = all).
    pub edge_labels: Vec<String>,
    /// Max neighbours per edge table.
    pub limit: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum StatsKind {
    VertexCount {
        vertex_table: String,
    },
    EdgeCount {
        edge_table: String,
    },
    /// Rows: (degree, vertices) for the edge table's source side.
    OutDegreeDistribution {
        edge_table: String,
    },
    /// Rows: key columns…, degree — the top vertices by out-degree.
    TopHubs {
        edge_table: String,
    },
    /// Rows: count of vertices in the table touching no edge table.
    OrphanCount {
        vertex_table: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatsQuery {
    pub kind: StatsKind,
    pub sql: String,
}

/// An index that already exists, from the catalog.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExistingIndex {
    pub table: TableRef,
    pub columns: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum IndexReason {
    EdgeSource,
    EdgeDestination,
    VertexKey,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexAdvice {
    pub table: TableRef,
    pub columns: Vec<String>,
    pub reason: IndexReason,
    pub ddl: String,
}

/// SQL generation for one graph target. See the module docs.
pub trait GraphSqlGen: Send + Sync {
    fn target(&self) -> GraphTarget;

    /// The relational SQL family used for quoting, literals and limits.
    fn sql_dialect(&self) -> Option<Dialect> {
        self.target().sql_dialect()
    }

    fn quote_ident(&self, name: &str) -> String {
        quote_ident(self.sql_dialect(), name)
    }

    fn table_name(&self, t: &TableRef) -> String {
        match &t.schema {
            Some(s) => format!("{}.{}", self.quote_ident(s), self.quote_ident(&t.name)),
            None => self.quote_ident(&t.name),
        }
    }

    fn literal(&self, v: &Value) -> String {
        sql_literal(self.sql_dialect(), v)
    }

    /// `(prefix after SELECT, suffix after the statement)` for a row limit.
    fn limit_clauses(&self, n: u32) -> (String, String) {
        limit_clauses(self.sql_dialect(), n)
    }

    fn create_graph_ddl(&self, g: &PropertyGraph) -> Result<String, GraphGenError> {
        match self.target() {
            GraphTarget::Native(d) if d.is_sql_pgq() => pgq_create_graph_ddl(self, g),
            _ => Err(GraphGenError::Unsupported),
        }
    }

    fn drop_graph_ddl(&self, g: &PropertyGraph) -> Result<String, GraphGenError> {
        match self.target() {
            GraphTarget::Native(d) if d.is_sql_pgq() => Ok(format!(
                "DROP PROPERTY GRAPH {}",
                self.table_name(&g.qualified_name())
            )),
            _ => Err(GraphGenError::Unsupported),
        }
    }

    /// One query per edge table that touches the vertex table.
    fn expand_queries(
        &self,
        g: &PropertyGraph,
        req: &ExpandRequest,
    ) -> Result<Vec<GeneratedQuery>, GraphGenError> {
        relational_expand_queries(self, g, req)
    }

    fn stats_queries(&self, g: &PropertyGraph) -> Vec<StatsQuery> {
        relational_stats_queries(self, g)
    }

    fn index_advice(&self, g: &PropertyGraph, existing: &[ExistingIndex]) -> Vec<IndexAdvice> {
        relational_index_advice(self, g, existing)
    }
}

// ---- shared helpers ---------------------------------------------------

/// Quote `name` only when the dialect would otherwise fold or misread it.
pub fn quote_ident(dialect: Option<Dialect>, name: &str) -> String {
    let Some(dialect) = dialect else {
        return name.to_string();
    };
    let plain = name
        .bytes()
        .next()
        .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
    let case_ok = match dialect.identifier_fold() {
        IdentifierFold::Lower => !name.bytes().any(|b| b.is_ascii_uppercase()),
        IdentifierFold::Upper => !name.bytes().any(|b| b.is_ascii_lowercase()),
        IdentifierFold::CaseInsensitive | IdentifierFold::Exact => true,
    };
    if plain && case_ok && !is_keyword(name, dialect) {
        return name.to_string();
    }
    match dialect {
        Dialect::SqlServer => format!("[{}]", name.replace(']', "]]")),
        Dialect::MySql => format!("`{}`", name.replace('`', "``")),
        _ => format!("\"{}\"", name.replace('"', "\"\"")),
    }
}

pub fn sql_literal(dialect: Option<Dialect>, v: &Value) -> String {
    match v {
        Value::Null => "NULL".to_string(),
        Value::Bool(b) => match dialect {
            Some(Dialect::SqlServer) | Some(Dialect::Oracle) => {
                if *b { "1" } else { "0" }.to_string()
            }
            _ => if *b { "TRUE" } else { "FALSE" }.to_string(),
        },
        Value::Number(n) => n.to_string(),
        Value::String(s) => {
            let body = s.replace('\'', "''");
            match dialect {
                Some(Dialect::SqlServer) => format!("N'{body}'"),
                Some(Dialect::MySql) => format!("'{}'", body.replace('\\', "\\\\")),
                _ => format!("'{body}'"),
            }
        }
        other => format!("'{}'", other.to_string().replace('\'', "''")),
    }
}

pub fn limit_clauses(dialect: Option<Dialect>, n: u32) -> (String, String) {
    match dialect {
        Some(Dialect::SqlServer) => (format!("TOP ({n}) "), String::new()),
        Some(Dialect::Oracle) => (String::new(), format!(" FETCH FIRST {n} ROWS ONLY")),
        _ => (String::new(), format!(" LIMIT {n}")),
    }
}

fn cols<G: GraphSqlGen + ?Sized>(g: &G, alias: &str, names: &[String]) -> Vec<String> {
    names
        .iter()
        .map(|c| format!("{alias}.{}", g.quote_ident(c)))
        .collect()
}

/// Vertex columns an endpoint references (its explicit columns or the key).
fn endpoint_vertex_columns<'a>(v: &'a VertexTable, explicit: &'a [String]) -> &'a [String] {
    if explicit.is_empty() {
        &v.key
    } else {
        explicit
    }
}

/// ISO SQL/PGQ `CREATE PROPERTY GRAPH`.
pub fn pgq_create_graph_ddl<G: GraphSqlGen + ?Sized>(
    gen_: &G,
    g: &PropertyGraph,
) -> Result<String, GraphGenError> {
    if let Some(issue) = g.validate().first() {
        return Err(GraphGenError::InvalidModel(format!("{issue:?}")));
    }
    let q = |s: &str| gen_.quote_ident(s);
    let list = |names: &[String]| names.iter().map(|n| q(n)).collect::<Vec<_>>().join(", ");
    let labels = |labels: &[sqlly_lang::graph::LabelDef]| {
        labels
            .iter()
            .map(|l| {
                let props = if l.properties.is_empty() {
                    "NO PROPERTIES".to_string()
                } else {
                    let items: Vec<String> = l
                        .properties
                        .iter()
                        .map(|p| match &p.expression {
                            Some(expr) => format!("{expr} AS {}", q(&p.name)),
                            None => q(&p.name),
                        })
                        .collect();
                    format!("PROPERTIES ({})", items.join(", "))
                };
                format!("LABEL {} {props}", q(&l.name))
            })
            .collect::<Vec<_>>()
            .join(" ")
    };
    let element_head = |alias: &str, table: &TableRef| {
        let tn = gen_.table_name(table);
        if name_eq(alias, &table.name) {
            tn
        } else {
            format!("{tn} AS {}", q(alias))
        }
    };
    let mut out = format!(
        "CREATE PROPERTY GRAPH {}\n  VERTEX TABLES (\n",
        gen_.table_name(&g.qualified_name())
    );
    let vertices: Vec<String> = g
        .vertex_tables
        .iter()
        .map(|v| {
            let mut s = format!("    {}", element_head(&v.alias, &v.table));
            if !v.key.is_empty() {
                s.push_str(&format!(" KEY ({})", list(&v.key)));
            }
            s.push(' ');
            s.push_str(&labels(&v.labels));
            s
        })
        .collect();
    out.push_str(&vertices.join(",\n"));
    out.push_str("\n  )");
    if !g.edge_tables.is_empty() {
        out.push_str("\n  EDGE TABLES (\n");
        let mut edges = Vec::new();
        for e in &g.edge_tables {
            let Some(c) = e.connections.first() else {
                return Err(GraphGenError::InvalidModel(format!(
                    "edge table {} has no source/destination",
                    e.alias
                )));
            };
            let src = g
                .vertex(&c.source.vertex)
                .ok_or_else(|| GraphGenError::UnknownVertex(c.source.vertex.clone()))?;
            let dst = g
                .vertex(&c.destination.vertex)
                .ok_or_else(|| GraphGenError::UnknownVertex(c.destination.vertex.clone()))?;
            let mut s = format!("    {}", element_head(&e.alias, &e.table));
            if !e.key.is_empty() {
                s.push_str(&format!(" KEY ({})", list(&e.key)));
            }
            s.push_str(&format!(
                "\n      SOURCE KEY ({}) REFERENCES {} ({})\n      DESTINATION KEY ({}) REFERENCES {} ({})\n      ",
                list(&c.source.edge_columns),
                q(&src.alias),
                list(endpoint_vertex_columns(src, &c.source.vertex_columns)),
                list(&c.destination.edge_columns),
                q(&dst.alias),
                list(endpoint_vertex_columns(dst, &c.destination.vertex_columns)),
            ));
            s.push_str(&labels(&e.labels));
            edges.push(s);
        }
        out.push_str(&edges.join(",\n"));
        out.push_str("\n  )");
    }
    Ok(out)
}

/// One-hop neighbours of a vertex over the underlying tables.
pub fn relational_expand_queries<G: GraphSqlGen + ?Sized>(
    gen_: &G,
    g: &PropertyGraph,
    req: &ExpandRequest,
) -> Result<Vec<GeneratedQuery>, GraphGenError> {
    let start = g
        .vertex(&req.vertex_table)
        .ok_or_else(|| GraphGenError::UnknownVertex(req.vertex_table.clone()))?;
    if req.key.len() != start.key.len() || start.key.is_empty() {
        return Err(GraphGenError::KeyArity);
    }
    let mut out = Vec::new();
    for e in &g.edge_tables {
        if !req.edge_labels.is_empty()
            && !e
                .labels
                .iter()
                .any(|l| req.edge_labels.iter().any(|w| name_eq(w, &l.name)))
        {
            continue;
        }
        for c in &e.connections {
            let mut sides = Vec::new();
            if matches!(
                req.direction,
                ExpandDirection::Outgoing | ExpandDirection::Both
            ) && name_eq(&c.source.vertex, &start.alias)
            {
                sides.push((&c.source, &c.destination, true));
            }
            if matches!(
                req.direction,
                ExpandDirection::Incoming | ExpandDirection::Both
            ) && name_eq(&c.destination.vertex, &start.alias)
            {
                sides.push((&c.destination, &c.source, false));
            }
            for (near, far, outgoing) in sides {
                let Some(other) = g.vertex(&far.vertex) else {
                    continue;
                };
                if near.edge_columns.is_empty() || far.edge_columns.is_empty() {
                    continue; // engine-managed references: the engine overrides.
                }
                out.push(expand_one(gen_, req, start, e, near, far, other, outgoing));
            }
        }
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn expand_one<G: GraphSqlGen + ?Sized>(
    gen_: &G,
    req: &ExpandRequest,
    start: &VertexTable,
    e: &EdgeTable,
    near: &sqlly_lang::graph::EdgeEndpoint,
    far: &sqlly_lang::graph::EdgeEndpoint,
    other: &VertexTable,
    outgoing: bool,
) -> GeneratedQuery {
    let q = |s: &str| gen_.quote_ident(s);
    let alias_col = |prefix: &str, c: &str| q(&format!("{prefix}__{c}"));
    let mut select: Vec<String> = Vec::new();
    let mut edge_props = Vec::new();
    let edge_label_props: Vec<&str> = e
        .labels
        .iter()
        .flat_map(|l| l.properties.iter().map(|p| p.name.as_str()))
        .collect();
    let mut edge_cols: Vec<String> = e.key.clone();
    for c in near.edge_columns.iter().chain(&far.edge_columns) {
        if !edge_cols.iter().any(|x| name_eq(x, c)) {
            edge_cols.push(c.clone());
        }
    }
    for p in &edge_label_props {
        if !edge_cols.iter().any(|x| name_eq(x, p)) {
            edge_cols.push((*p).to_string());
        }
    }
    for c in &edge_cols {
        select.push(format!("e.{} AS {}", q(c), alias_col("e", c)));
        edge_props.push((c.clone(), format!("e__{c}")));
    }
    let mut node_cols: Vec<String> = other.key.clone();
    for p in other
        .labels
        .iter()
        .flat_map(|l| l.properties.iter().map(|p| p.name.as_str()))
    {
        if !node_cols.iter().any(|x| name_eq(x, p)) {
            node_cols.push(p.to_string());
        }
    }
    let mut node_props = Vec::new();
    for c in &node_cols {
        select.push(format!("n.{} AS {}", q(c), alias_col("n", c)));
        node_props.push((c.clone(), format!("n__{c}")));
    }
    let far_vertex_cols = endpoint_vertex_columns(other, &far.vertex_columns);
    let join: Vec<String> = cols(gen_, "n", far_vertex_cols)
        .into_iter()
        .zip(cols(gen_, "e", &far.edge_columns))
        .map(|(a, b)| format!("{a} = {b}"))
        .collect();
    let near_vertex_cols = endpoint_vertex_columns(start, &near.vertex_columns);
    // The clicked key is in vertex-key order; the endpoint may reference
    // other columns, so match by position only when they are the key.
    let filter: Vec<String> = near
        .edge_columns
        .iter()
        .zip(near_vertex_cols)
        .filter_map(|(ec, vc)| {
            let idx = start.key.iter().position(|k| name_eq(k, vc))?;
            Some(format!(
                "e.{} = {}",
                q(ec),
                gen_.literal(req.key.get(idx).unwrap_or(&Value::Null))
            ))
        })
        .collect();
    let (prefix, suffix) = gen_.limit_clauses(req.limit.max(1));
    let sql = format!(
        "SELECT {prefix}{} FROM {} e JOIN {} n ON {} WHERE {}{suffix}",
        select.join(", "),
        gen_.table_name(&e.table),
        gen_.table_name(&other.table),
        join.join(" AND "),
        if filter.is_empty() {
            "1 = 0".to_string()
        } else {
            filter.join(" AND ")
        },
    );
    let other_id: Vec<String> = other.key.iter().map(|k| format!("n__{k}")).collect();
    let edge_id = if e.key.is_empty() {
        IdSource::Synthesized
    } else {
        IdSource::Columns(e.key.iter().map(|k| format!("e__{k}")).collect())
    };
    let start_binding = ElementBinding {
        variable: "start".to_string(),
        kind: ElementKind::Node,
        scope: start.alias.clone(),
        id: IdSource::Constant(req.key.clone()),
        label: first_label(&start.labels),
        properties: Vec::new(),
        endpoints: None,
    };
    let other_binding = ElementBinding {
        variable: "n".to_string(),
        kind: ElementKind::Node,
        scope: other.alias.clone(),
        id: IdSource::Columns(other_id),
        label: first_label(&other.labels),
        properties: node_props,
        endpoints: None,
    };
    let (src, dst) = if outgoing {
        ("start", "n")
    } else {
        ("n", "start")
    };
    let edge_binding = ElementBinding {
        variable: "e".to_string(),
        kind: ElementKind::Edge,
        scope: e.alias.clone(),
        id: edge_id,
        label: first_label(&e.labels),
        properties: edge_props,
        endpoints: Some((src.to_string(), dst.to_string())),
    };
    GeneratedQuery {
        sql,
        bindings: ResultBindings {
            elements: vec![start_binding, other_binding, edge_binding],
            json_columns: Vec::new(),
            path_columns: Vec::new(),
        },
    }
}

fn first_label(labels: &[sqlly_lang::graph::LabelDef]) -> LabelSource {
    match labels.first() {
        Some(l) => LabelSource::Fixed(l.name.clone()),
        None => LabelSource::None,
    }
}

/// Counts, out-degree distribution, top hubs and orphan counts over the
/// underlying tables.
pub fn relational_stats_queries<G: GraphSqlGen + ?Sized>(
    gen_: &G,
    g: &PropertyGraph,
) -> Vec<StatsQuery> {
    let mut out = Vec::new();
    for v in &g.vertex_tables {
        out.push(StatsQuery {
            kind: StatsKind::VertexCount {
                vertex_table: v.alias.clone(),
            },
            sql: format!(
                "SELECT COUNT(*) AS vertices FROM {}",
                gen_.table_name(&v.table)
            ),
        });
    }
    for e in &g.edge_tables {
        out.push(StatsQuery {
            kind: StatsKind::EdgeCount {
                edge_table: e.alias.clone(),
            },
            sql: format!(
                "SELECT COUNT(*) AS edges FROM {}",
                gen_.table_name(&e.table)
            ),
        });
        let Some(c) = e.connections.first() else {
            continue;
        };
        if c.source.edge_columns.is_empty() {
            continue;
        }
        let src = cols(gen_, "e", &c.source.edge_columns).join(", ");
        out.push(StatsQuery {
            kind: StatsKind::OutDegreeDistribution {
                edge_table: e.alias.clone(),
            },
            sql: format!(
                "SELECT d.degree, COUNT(*) AS vertices FROM (SELECT {src}, COUNT(*) AS degree FROM {} e GROUP BY {src}) d GROUP BY d.degree ORDER BY d.degree",
                gen_.table_name(&e.table)
            ),
        });
        let (prefix, suffix) = gen_.limit_clauses(10);
        out.push(StatsQuery {
            kind: StatsKind::TopHubs {
                edge_table: e.alias.clone(),
            },
            sql: format!(
                "SELECT {prefix}{src}, COUNT(*) AS degree FROM {} e GROUP BY {src} ORDER BY COUNT(*) DESC{suffix}",
                gen_.table_name(&e.table)
            ),
        });
    }
    for v in &g.vertex_tables {
        if v.key.is_empty() {
            continue;
        }
        let mut conds = Vec::new();
        for e in &g.edge_tables {
            for c in &e.connections {
                for end in [&c.source, &c.destination] {
                    if !name_eq(&end.vertex, &v.alias) || end.edge_columns.is_empty() {
                        continue;
                    }
                    let vcols = endpoint_vertex_columns(v, &end.vertex_columns);
                    let on: Vec<String> = cols(gen_, "x", &end.edge_columns)
                        .into_iter()
                        .zip(cols(gen_, "v", vcols))
                        .map(|(a, b)| format!("{a} = {b}"))
                        .collect();
                    conds.push(format!(
                        "NOT EXISTS (SELECT 1 FROM {} x WHERE {})",
                        gen_.table_name(&e.table),
                        on.join(" AND ")
                    ));
                }
            }
        }
        if conds.is_empty() {
            continue;
        }
        out.push(StatsQuery {
            kind: StatsKind::OrphanCount {
                vertex_table: v.alias.clone(),
            },
            sql: format!(
                "SELECT COUNT(*) AS orphans FROM {} v WHERE {}",
                gen_.table_name(&v.table),
                conds.join(" AND ")
            ),
        });
    }
    out
}

/// Advise an index on each edge endpoint's columns that no existing index
/// leads with.
pub fn relational_index_advice<G: GraphSqlGen + ?Sized>(
    gen_: &G,
    g: &PropertyGraph,
    existing: &[ExistingIndex],
) -> Vec<IndexAdvice> {
    let covered = |table: &TableRef, wanted: &[String]| {
        existing.iter().any(|ix| {
            name_eq(&ix.table.name, &table.name)
                && (ix.table.schema.is_none()
                    || table.schema.is_none()
                    || ix
                        .table
                        .schema
                        .as_deref()
                        .zip(table.schema.as_deref())
                        .is_some_and(|(a, b)| name_eq(a, b)))
                && ix.columns.len() >= wanted.len()
                && ix.columns.iter().zip(wanted).all(|(a, b)| name_eq(a, b))
        })
    };
    let mut out: Vec<IndexAdvice> = Vec::new();
    for e in &g.edge_tables {
        for c in &e.connections {
            for (end, reason) in [
                (&c.source, IndexReason::EdgeSource),
                (&c.destination, IndexReason::EdgeDestination),
            ] {
                if end.edge_columns.is_empty() || covered(&e.table, &end.edge_columns) {
                    continue;
                }
                if out.iter().any(|a| {
                    a.table == e.table
                        && a.columns.len() == end.edge_columns.len()
                        && a.columns
                            .iter()
                            .zip(&end.edge_columns)
                            .all(|(x, y)| name_eq(x, y))
                }) {
                    continue;
                }
                let name = format!(
                    "ix_{}_{}",
                    e.table.name.to_ascii_lowercase(),
                    end.edge_columns.join("_").to_ascii_lowercase()
                );
                let ddl = format!(
                    "CREATE INDEX {} ON {} ({})",
                    gen_.quote_ident(&name),
                    gen_.table_name(&e.table),
                    end.edge_columns
                        .iter()
                        .map(|c| gen_.quote_ident(c))
                        .collect::<Vec<_>>()
                        .join(", ")
                );
                out.push(IndexAdvice {
                    table: e.table.clone(),
                    columns: end.edge_columns.clone(),
                    reason,
                    ddl,
                });
            }
        }
    }
    out
}
