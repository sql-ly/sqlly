//! FalkorDB / RedisGraph module on Redis. "Queries" are Redis command
//! lines (`GRAPH.QUERY <key> "<cypher>"`); graphs are created implicitly by
//! the first write, so there is no DDL. Each graph is a Redis key listed by
//! `GRAPH.LIST`.
//!
//! The schema is sampled, because FalkorDB has none: `CALL db.labels()` and
//! `CALL db.relationshipTypes()` name every label and type, and bounded
//! `UNWIND keys(…)` samples find the property keys (with their `typeOf`)
//! per label and type and the (source label, type, destination label)
//! triples the relationships actually use. Those become one vertex table
//! per label and one edge table per relationship type, so completion, the
//! schema tree, stats and the result view read FalkorDB like any other
//! graph.
//!
//! Children: [`cypher`] (the lexer behind highlighting), [`complete`]
//! (completion inside `GRAPH.QUERY` lines), [`lint`] (parse checks) and
//! [`plan`] (`GRAPH.EXPLAIN` / `GRAPH.PROFILE` replies). The native command
//! path — `--compact` reply decoding into the JSON element shape
//! [`crate::graph::result::parse_element_json`] reads — lives in
//! `sqlly-engines/src/redis/graph.rs`.

pub mod complete;
pub mod cypher;
pub mod lint;
pub mod plan;

use crate::graph::catalog::{
    CatalogQuery, CatalogResult, GraphCatalog, GraphCatalogError, cell_text, result_by_id,
};
use crate::graph::result::ResultBindings;
use crate::graph::sqlgen::{
    ExistingIndex, ExpandDirection, ExpandRequest, GeneratedQuery, GraphGenError, GraphSqlGen,
    IndexAdvice, StatsKind, StatsQuery,
};
use crate::graph::target::GraphTarget;
use sqlly_core::event::{CellValue, ResultColumn};
use sqlly_lang::graph::{
    EdgeConnection, EdgeEndpoint, EdgeTable, GraphDialect, GraphEngineProfile, GraphProbe,
    LabelDef, PropertyDef, PropertyGraph, TableRef, VertexTable, name_eq, resolve_graph_profile,
};
use sqlly_lang::sqlmodel::DatabaseType;

pub struct FalkorDbGraph;

pub const LIST_QUERY_ID: &str = "falkor.list";
pub const PROBE_QUERY_ID: &str = "falkor.probe";
pub const LABELS_QUERY_ID: &str = "falkor.labels";
pub const TYPES_QUERY_ID: &str = "falkor.types";
pub const NODE_PROPS_QUERY_ID: &str = "falkor.props.v";
pub const EDGE_PROPS_QUERY_ID: &str = "falkor.props.e";
pub const CONNECTIONS_QUERY_ID: &str = "falkor.connections";

/// Elements each schema sample reads at most.
pub const SAMPLE_LIMIT: u32 = 10_000;

/// Rows the "query this graph/label" scripts return.
pub const PREVIEW_LIMIT: u32 = 100;

/// Quote a Redis command argument with double quotes.
pub fn redis_quote(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

/// `GRAPH.QUERY <graph> "<cypher>"`.
pub fn graph_query(graph: &str, cypher: &str) -> String {
    format!("GRAPH.QUERY {} {}", redis_quote(graph), redis_quote(cypher))
}

/// `GRAPH.RO_QUERY <graph> "<cypher>"`: allowed under read-only locks and
/// on replicas.
pub fn graph_ro_query(graph: &str, cypher: &str) -> String {
    format!(
        "GRAPH.RO_QUERY {} {}",
        redis_quote(graph),
        redis_quote(cypher)
    )
}

/// A Cypher label, relationship type or property name, backticked when it
/// is not a plain identifier.
pub fn quote_label(name: &str) -> String {
    if name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        && name.bytes().next().is_some_and(|b| !b.is_ascii_digit())
    {
        name.to_string()
    } else {
        format!("`{}`", name.replace('`', "``"))
    }
}

/// The FalkorDB internal id behind a result node/edge id (`node:3` → 3), as
/// the expand request's key.
pub fn element_key(id: &str) -> Option<u64> {
    id.strip_prefix("node:")
        .or_else(|| id.strip_prefix("edge:"))
        .unwrap_or(id)
        .parse()
        .ok()
}

/// Module names from a `MODULE LIST` result, whichever shape it arrived
/// in: a `name` column, or rows whose cells hold the module's flat
/// `["name", "graph", "ver", …]` reply as JSON.
pub fn module_names(columns: &[ResultColumn], rows: &[Vec<CellValue>]) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(i) = columns
        .iter()
        .position(|c| c.name.eq_ignore_ascii_case("name"))
    {
        out.extend(rows.iter().filter_map(|r| r.get(i).and_then(cell_text)));
        return out;
    }
    for row in rows {
        for cell in row {
            let Some(text) = cell_text(cell) else {
                continue;
            };
            let items = match serde_json::from_str(&text) {
                Ok(serde_json::Value::Array(items)) => items,
                Ok(serde_json::Value::Object(o)) => {
                    if let Some(serde_json::Value::String(name)) = o.get("name") {
                        out.push(name.clone());
                    }
                    continue;
                }
                _ => continue,
            };
            let mut it = items.iter();
            while let Some(k) = it.next() {
                let v = it.next();
                if k.as_str().is_some_and(|k| k.eq_ignore_ascii_case("name"))
                    && let Some(serde_json::Value::String(name)) = v
                {
                    out.push(name.clone());
                }
            }
        }
    }
    out
}

/// The graph profile of a Redis-family server from its module names.
pub fn profile_from_modules(db: DatabaseType, modules: &[String]) -> GraphEngineProfile {
    let names: Vec<&str> = modules.iter().map(String::as_str).collect();
    resolve_graph_profile(
        db,
        &GraphProbe {
            server_version: None,
            extensions: &names,
        },
    )
}

/// The "open this graph" script: a sample of nodes with their outgoing
/// relationships, as a graph the result view draws.
pub fn sample_graph_script(graph: &str) -> String {
    graph_ro_query(
        graph,
        &format!("MATCH (n) OPTIONAL MATCH (n)-[e]->(m) RETURN n, e, m LIMIT {PREVIEW_LIMIT}"),
    )
}

/// The "query this label" script.
pub fn label_script(graph: &str, label: &str) -> String {
    graph_ro_query(
        graph,
        &format!(
            "MATCH (n:{}) RETURN n LIMIT {PREVIEW_LIMIT}",
            quote_label(label)
        ),
    )
}

/// The "query this relationship type" script.
pub fn relationship_script(graph: &str, rel_type: &str) -> String {
    graph_ro_query(
        graph,
        &format!(
            "MATCH (a)-[e:{}]->(b) RETURN a, e, b LIMIT {PREVIEW_LIMIT}",
            quote_label(rel_type)
        ),
    )
}

/// `GRAPH.EXPLAIN` / `GRAPH.PROFILE` scripts over the sample query, ready
/// to edit. `PROFILE` runs the query, so it is opened, never run.
pub fn explain_script(graph: &str) -> String {
    format!(
        "# Replace the query to see its plan.\nGRAPH.EXPLAIN {} {}",
        redis_quote(graph),
        redis_quote("MATCH (n) RETURN n LIMIT 10")
    )
}

pub fn profile_script(graph: &str) -> String {
    format!(
        "# PROFILE runs the query and reports rows and time per operation.\nGRAPH.PROFILE {} {}",
        redis_quote(graph),
        redis_quote("MATCH (n) RETURN n LIMIT 10")
    )
}

/// The reviewed delete script; running it asks for confirmation.
pub fn delete_script(graph: &str) -> String {
    format!(
        "# Deletes the graph {name} with every node and relationship in it.\n\
         # Running this asks for confirmation.\n\
         GRAPH.DELETE {name}",
        name = redis_quote(graph)
    )
}

/// Every statistics query for `g` as one script (one result set per line),
/// for the stats panel or a tab.
pub fn stats_script(g: &PropertyGraph) -> String {
    FalkorDbGraph
        .stats_queries(g)
        .into_iter()
        .map(|q| q.sql)
        .collect::<Vec<_>>()
        .join("\n")
}

/// A label-independent statistics script (feature 20) for a graph the
/// caller has not sampled: nodes per label, relationships per type, the
/// degree distribution, the ten biggest hubs and the orphan count, one
/// result set per line, all read-only.
pub fn overview_stats_script(graph: &str) -> String {
    [
        "MATCH (n) UNWIND labels(n) AS label RETURN label, count(*) AS nodes ORDER BY nodes DESC",
        "MATCH ()-[e]->() RETURN type(e) AS type, count(e) AS relationships ORDER BY relationships DESC",
        "MATCH (n) OPTIONAL MATCH (n)-[e]-() WITH n, count(e) AS degree RETURN degree, count(n) AS nodes ORDER BY degree",
        "MATCH (n)-[e]-() WITH n, count(e) AS degree RETURN id(n) AS id, labels(n) AS labels, degree ORDER BY degree DESC LIMIT 10",
        "MATCH (n) WHERE NOT (n)--() RETURN count(n) AS orphans",
    ]
    .iter()
    .map(|q| graph_ro_query(graph, q))
    .collect::<Vec<_>>()
    .join("\n")
}

impl GraphCatalog for FalkorDbGraph {
    fn probe_queries(&self) -> Vec<CatalogQuery> {
        vec![CatalogQuery::new(PROBE_QUERY_ID, "MODULE LIST")]
    }

    fn list_graphs_queries(&self) -> Vec<CatalogQuery> {
        vec![CatalogQuery::new(LIST_QUERY_ID, "GRAPH.LIST")]
    }

    /// One empty graph per key; [`Self::sample_properties_queries`] fills
    /// in labels, types, properties and connections.
    fn parse_graphs(
        &self,
        results: &[CatalogResult<'_>],
    ) -> Result<Vec<PropertyGraph>, GraphCatalogError> {
        let r = result_by_id(results, LIST_QUERY_ID)
            .ok_or_else(|| GraphCatalogError::MissingResult(LIST_QUERY_ID.to_string()))?;
        Ok(r.rows
            .iter()
            .filter_map(|row| row.first().and_then(cell_text))
            .map(|name| {
                let mut g = PropertyGraph::new(&name);
                g.dialect = Some(GraphDialect::FalkorDb);
                g
            })
            .collect())
    }

    /// Five read-only commands: labels, relationship types, node and
    /// relationship property samples (with `typeOf`), and the label triples
    /// relationships connect. Each sample reads at most [`SAMPLE_LIMIT`]
    /// elements.
    fn sample_properties_queries(&self, graph: &PropertyGraph) -> Vec<CatalogQuery> {
        let q =
            |id: &str, cypher: String| CatalogQuery::new(id, graph_ro_query(&graph.name, &cypher));
        vec![
            q(LABELS_QUERY_ID, "CALL db.labels()".into()),
            q(TYPES_QUERY_ID, "CALL db.relationshipTypes()".into()),
            q(
                NODE_PROPS_QUERY_ID,
                format!(
                    "MATCH (n) WITH n LIMIT {SAMPLE_LIMIT} UNWIND labels(n) AS label \
                     UNWIND keys(n) AS key RETURN label, key, typeOf(n[key]) AS type, count(*) AS seen"
                ),
            ),
            q(
                EDGE_PROPS_QUERY_ID,
                format!(
                    "MATCH ()-[e]->() WITH e LIMIT {SAMPLE_LIMIT} UNWIND keys(e) AS key \
                     RETURN type(e) AS rel, key, typeOf(e[key]) AS type, count(*) AS seen"
                ),
            ),
            q(
                CONNECTIONS_QUERY_ID,
                format!(
                    "MATCH (a)-[e]->(b) WITH a, e, b LIMIT {} UNWIND labels(a) AS src \
                     UNWIND labels(b) AS dst RETURN src, type(e) AS rel, dst, count(*) AS edges",
                    SAMPLE_LIMIT + 1
                ),
            ),
        ]
    }

    fn apply_property_samples(
        &self,
        graph: &mut PropertyGraph,
        results: &[CatalogResult<'_>],
    ) -> Result<(), GraphCatalogError> {
        graph.dialect = Some(GraphDialect::FalkorDb);
        let first = |row: &[CellValue]| row.first().and_then(cell_text);
        if let Some(r) = result_by_id(results, LABELS_QUERY_ID) {
            for row in r.rows {
                if let Some(label) = first(row) {
                    ensure_vertex(graph, &label);
                }
            }
        }
        if let Some(r) = result_by_id(results, TYPES_QUERY_ID) {
            for row in r.rows {
                if let Some(t) = first(row) {
                    ensure_edge(graph, &t);
                }
            }
        }
        if let Some(r) = result_by_id(results, NODE_PROPS_QUERY_ID) {
            for row in r.rows {
                if let (Some(label), Some(key)) = (r.text(row, "label"), r.text(row, "key")) {
                    let i = ensure_vertex(graph, &label);
                    add_property(
                        &mut graph.vertex_tables[i].labels[0],
                        &key,
                        r.text(row, "type"),
                    );
                }
            }
        }
        if let Some(r) = result_by_id(results, EDGE_PROPS_QUERY_ID) {
            for row in r.rows {
                if let (Some(rel), Some(key)) = (r.text(row, "rel"), r.text(row, "key")) {
                    let i = ensure_edge(graph, &rel);
                    add_property(
                        &mut graph.edge_tables[i].labels[0],
                        &key,
                        r.text(row, "type"),
                    );
                }
            }
        }
        if let Some(r) = result_by_id(results, CONNECTIONS_QUERY_ID) {
            let mut triples: Vec<(String, String, String)> = Vec::new();
            let mut sampled: i64 = 0;
            for row in r.rows {
                if let (Some(src), Some(rel), Some(dst)) =
                    (r.text(row, "src"), r.text(row, "rel"), r.text(row, "dst"))
                {
                    sampled += r
                        .text(row, "edges")
                        .and_then(|n| n.parse::<i64>().ok())
                        .unwrap_or(1);
                    triples.push((src, rel, dst));
                }
            }
            // Multi-label endpoints repeat an edge once per label pair, so
            // `sampled` over-counts; it only matters at the boundary, where
            // over-counting errs on the side of "unconstrained".
            let complete = sampled <= i64::from(SAMPLE_LIMIT);
            if complete {
                for (src, rel, dst) in triples {
                    ensure_vertex(graph, &src);
                    ensure_vertex(graph, &dst);
                    let i = ensure_edge(graph, &rel);
                    let conns = &mut graph.edge_tables[i].connections;
                    if !conns.iter().any(|c| {
                        name_eq(&c.source.vertex, &src) && name_eq(&c.destination.vertex, &dst)
                    }) {
                        conns.push(EdgeConnection {
                            source: EdgeEndpoint {
                                vertex: src,
                                ..Default::default()
                            },
                            destination: EdgeEndpoint {
                                vertex: dst,
                                ..Default::default()
                            },
                        });
                    }
                }
            }
        }
        Ok(())
    }
}

/// Index of the vertex table for `label`, created when missing.
fn ensure_vertex(graph: &mut PropertyGraph, label: &str) -> usize {
    if let Some(i) = graph
        .vertex_tables
        .iter()
        .position(|v| name_eq(&v.alias, label))
    {
        return i;
    }
    graph.vertex_tables.push(VertexTable {
        alias: label.to_string(),
        table: TableRef::new(None, label),
        key: vec!["id".to_string()],
        labels: vec![LabelDef::new(label, &[])],
    });
    graph.vertex_tables.len() - 1
}

fn ensure_edge(graph: &mut PropertyGraph, rel: &str) -> usize {
    if let Some(i) = graph
        .edge_tables
        .iter()
        .position(|e| name_eq(&e.alias, rel))
    {
        return i;
    }
    graph.edge_tables.push(EdgeTable {
        alias: rel.to_string(),
        table: TableRef::new(None, rel),
        key: vec!["id".to_string()],
        connections: Vec::new(),
        labels: vec![LabelDef::new(rel, &[])],
    });
    graph.edge_tables.len() - 1
}

/// Add a sampled property; a key seen with several types lists them all
/// (`Integer | String`).
fn add_property(label: &mut LabelDef, key: &str, data_type: Option<String>) {
    match label.properties.iter_mut().find(|p| p.name == key) {
        Some(p) => {
            if let Some(t) = data_type {
                match &mut p.data_type {
                    Some(existing) if !existing.split(" | ").any(|x| x == t) => {
                        existing.push_str(" | ");
                        existing.push_str(&t);
                    }
                    None => p.data_type = Some(t),
                    _ => {}
                }
            }
        }
        None => {
            let mut p = PropertyDef::column(key);
            p.data_type = data_type;
            label.properties.push(p);
        }
    }
}

impl GraphSqlGen for FalkorDbGraph {
    fn target(&self) -> GraphTarget {
        GraphTarget::Native(GraphDialect::FalkorDb)
    }

    fn quote_ident(&self, name: &str) -> String {
        quote_label(name)
    }

    fn create_graph_ddl(&self, _g: &PropertyGraph) -> Result<String, GraphGenError> {
        Err(GraphGenError::Unsupported)
    }

    fn drop_graph_ddl(&self, g: &PropertyGraph) -> Result<String, GraphGenError> {
        Ok(format!("GRAPH.DELETE {}", redis_quote(&g.name)))
    }

    /// `req.key` is the FalkorDB internal node id (one value: a number, or
    /// the result view's `node:<id>` text).
    fn expand_queries(
        &self,
        g: &PropertyGraph,
        req: &ExpandRequest,
    ) -> Result<Vec<GeneratedQuery>, GraphGenError> {
        let [id] = req.key.as_slice() else {
            return Err(GraphGenError::KeyArity);
        };
        let Some(id) = id.as_u64().or_else(|| id.as_str().and_then(element_key)) else {
            return Err(GraphGenError::KeyArity);
        };
        let (l, r) = match req.direction {
            ExpandDirection::Outgoing => ("-", "->"),
            ExpandDirection::Incoming => ("<-", "-"),
            ExpandDirection::Both => ("-", "-"),
        };
        let types = if req.edge_labels.is_empty() {
            String::new()
        } else {
            format!(
                ":{}",
                req.edge_labels
                    .iter()
                    .map(|t| self.quote_ident(t))
                    .collect::<Vec<_>>()
                    .join("|")
            )
        };
        let cypher = format!(
            "MATCH (s){l}[e{types}]{r}(n) WHERE id(s) = {id} RETURN s, e, n LIMIT {}",
            req.limit.max(1)
        );
        Ok(vec![GeneratedQuery {
            sql: graph_ro_query(&g.name, &cypher),
            bindings: ResultBindings {
                elements: Vec::new(),
                json_columns: vec!["s".into(), "e".into(), "n".into()],
                path_columns: Vec::new(),
            },
        }])
    }

    /// Per label: node count and orphans (no relationship either way). Per
    /// relationship type: count, out-degree distribution and the top ten
    /// hubs. All `GRAPH.RO_QUERY`.
    fn stats_queries(&self, g: &PropertyGraph) -> Vec<StatsQuery> {
        let mut out = Vec::new();
        for label in g.vertex_labels() {
            let l = self.quote_ident(label);
            out.push(StatsQuery {
                kind: StatsKind::VertexCount {
                    vertex_table: label.to_string(),
                },
                sql: graph_ro_query(
                    &g.name,
                    &format!("MATCH (n:{l}) RETURN count(n) AS vertices"),
                ),
            });
            out.push(StatsQuery {
                kind: StatsKind::OrphanCount {
                    vertex_table: label.to_string(),
                },
                sql: graph_ro_query(
                    &g.name,
                    &format!("MATCH (n:{l}) WHERE NOT (n)--() RETURN count(n) AS orphans"),
                ),
            });
        }
        for label in g.edge_labels() {
            let t = self.quote_ident(label);
            out.push(StatsQuery {
                kind: StatsKind::EdgeCount {
                    edge_table: label.to_string(),
                },
                sql: graph_ro_query(
                    &g.name,
                    &format!("MATCH ()-[e:{t}]->() RETURN count(e) AS edges"),
                ),
            });
            out.push(StatsQuery {
                kind: StatsKind::OutDegreeDistribution {
                    edge_table: label.to_string(),
                },
                sql: graph_ro_query(
                    &g.name,
                    &format!(
                        "MATCH (s)-[e:{t}]->() WITH s, count(e) AS degree RETURN degree, count(s) AS vertices ORDER BY degree"
                    ),
                ),
            });
            out.push(StatsQuery {
                kind: StatsKind::TopHubs {
                    edge_table: label.to_string(),
                },
                sql: graph_ro_query(
                    &g.name,
                    &format!(
                        "MATCH (s)-[e:{t}]->() WITH s, count(e) AS degree RETURN id(s) AS id, labels(s) AS labels, degree ORDER BY degree DESC LIMIT 10"
                    ),
                ),
            });
        }
        out
    }

    fn index_advice(&self, _g: &PropertyGraph, _existing: &[ExistingIndex]) -> Vec<IndexAdvice> {
        // Relationship endpoints are always indexed in FalkorDB; property
        // index advice needs query history and belongs to feature 19.
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn col(n: &str) -> ResultColumn {
        ResultColumn {
            name: n.into(),
            data_type: "string".into(),
            nullable: true,
        }
    }

    fn s(v: &str) -> CellValue {
        CellValue::String(v.into())
    }

    #[test]
    fn expand_command() {
        let g = PropertyGraph::new("social");
        let req = |key: serde_json::Value| ExpandRequest {
            vertex_table: String::new(),
            key: vec![key],
            direction: ExpandDirection::Both,
            edge_labels: vec!["KNOWS".into()],
            limit: 10,
        };
        let q = FalkorDbGraph
            .expand_queries(&g, &req(serde_json::Value::from(3)))
            .unwrap();
        assert_eq!(
            q[0].sql,
            "GRAPH.RO_QUERY \"social\" \"MATCH (s)-[e:KNOWS]-(n) WHERE id(s) = 3 RETURN s, e, n LIMIT 10\""
        );
        // The result view's node id works as the key too.
        let q2 = FalkorDbGraph
            .expand_queries(&g, &req(serde_json::Value::from("node:3")))
            .unwrap();
        assert_eq!(q[0].sql, q2[0].sql);
        assert!(
            FalkorDbGraph
                .expand_queries(&g, &req(serde_json::Value::from("x")))
                .is_err()
        );
        assert!(FalkorDbGraph.create_graph_ddl(&g).is_err());
        assert_eq!(redis_quote("a\"b"), "\"a\\\"b\"");
        assert_eq!(element_key("edge:12"), Some(12));
    }

    #[test]
    fn samples_build_the_graph_model() {
        let mut g = PropertyGraph::new("social");
        let queries = FalkorDbGraph.sample_properties_queries(&g);
        assert_eq!(queries.len(), 5);
        assert!(
            queries
                .iter()
                .all(|q| q.text.starts_with("GRAPH.RO_QUERY \"social\" "))
        );

        let label_cols = [col("label")];
        let label_rows = vec![vec![s("Person")], vec![s("Company")], vec![s("Lonely")]];
        let type_cols = [col("relationshipType")];
        let type_rows = vec![vec![s("KNOWS")], vec![s("WORKS_AT")]];
        let vp_cols = [col("label"), col("key"), col("type"), col("seen")];
        let vp_rows = vec![
            vec![s("Person"), s("name"), s("String"), CellValue::I64(3)],
            vec![s("Person"), s("age"), s("Integer"), CellValue::I64(2)],
            vec![s("Person"), s("age"), s("String"), CellValue::I64(1)],
            vec![s("Company"), s("name"), s("String"), CellValue::I64(1)],
        ];
        let ep_cols = [col("rel"), col("key"), col("type"), col("seen")];
        let ep_rows = vec![vec![
            s("KNOWS"),
            s("since"),
            s("Integer"),
            CellValue::I64(1),
        ]];
        let c_cols = [col("src"), col("rel"), col("dst"), col("edges")];
        let c_rows = vec![
            vec![s("Person"), s("KNOWS"), s("Person"), CellValue::I64(2)],
            vec![s("Person"), s("WORKS_AT"), s("Company"), CellValue::I64(1)],
        ];
        let results = [
            CatalogResult {
                id: LABELS_QUERY_ID,
                columns: &label_cols,
                rows: &label_rows,
            },
            CatalogResult {
                id: TYPES_QUERY_ID,
                columns: &type_cols,
                rows: &type_rows,
            },
            CatalogResult {
                id: NODE_PROPS_QUERY_ID,
                columns: &vp_cols,
                rows: &vp_rows,
            },
            CatalogResult {
                id: EDGE_PROPS_QUERY_ID,
                columns: &ep_cols,
                rows: &ep_rows,
            },
            CatalogResult {
                id: CONNECTIONS_QUERY_ID,
                columns: &c_cols,
                rows: &c_rows,
            },
        ];
        FalkorDbGraph
            .apply_property_samples(&mut g, &results)
            .unwrap();
        assert_eq!(g.vertex_labels(), ["Person", "Company", "Lonely"]);
        assert_eq!(g.edge_labels(), ["KNOWS", "WORKS_AT"]);
        let age = g
            .properties_of_label("Person")
            .into_iter()
            .find(|p| p.name == "age")
            .unwrap();
        assert_eq!(age.data_type.as_deref(), Some("Integer | String"));
        assert_eq!(g.properties_of_label("KNOWS")[0].name, "since");
        assert_eq!(
            g.edge_labels_between(Some("Person"), Some("Company")),
            ["WORKS_AT"]
        );
        assert!(g.edge_labels_between(Some("Company"), None).is_empty());
        assert!(g.validate().is_empty(), "{:?}", g.validate());

        // A sample that hit the limit leaves the types unconstrained.
        let mut g2 = PropertyGraph::new("big");
        let big = vec![vec![
            s("Person"),
            s("KNOWS"),
            s("Person"),
            CellValue::I64(i64::from(SAMPLE_LIMIT) + 1),
        ]];
        FalkorDbGraph
            .apply_property_samples(
                &mut g2,
                &[CatalogResult {
                    id: CONNECTIONS_QUERY_ID,
                    columns: &c_cols,
                    rows: &big,
                }],
            )
            .unwrap();
        assert!(g2.edge_tables.is_empty());
    }

    #[test]
    fn graph_list_and_modules() {
        let rows = vec![vec![s("social")], vec![s("roads")]];
        let cols = [col("result")];
        let graphs = FalkorDbGraph
            .parse_graphs(&[CatalogResult {
                id: LIST_QUERY_ID,
                columns: &cols,
                rows: &rows,
            }])
            .unwrap();
        assert_eq!(graphs.len(), 2);
        assert_eq!(graphs[1].dialect, Some(GraphDialect::FalkorDb));

        let named = module_names(&[col("name"), col("ver")], &[vec![s("graph"), s("60201")]]);
        assert_eq!(named, ["graph"]);
        let json_rows = vec![vec![
            CellValue::I64(0),
            s(r#"["name","graph","ver",60201,"path","/x.so","args",[]]"#),
        ]];
        let names = module_names(&[col("index"), col("value")], &json_rows);
        assert_eq!(names, ["graph"]);
        let map_rows = vec![vec![s(r#"{"name":"graph","ver":60201}"#)]];
        assert_eq!(module_names(&[col("value")], &map_rows), ["graph"]);
        let p = profile_from_modules(DatabaseType::Redis, &names);
        assert_eq!(p.primary(), Some(GraphDialect::FalkorDb));
        assert!(
            profile_from_modules(DatabaseType::Redis, &["search".into()])
                .primary()
                .is_none()
        );
    }

    #[test]
    fn stats_and_scripts() {
        let mut g = PropertyGraph::new("so cial");
        ensure_vertex(&mut g, "Person");
        ensure_vertex(&mut g, "My Label");
        ensure_edge(&mut g, "KNOWS");
        let stats = FalkorDbGraph.stats_queries(&g);
        assert_eq!(stats.len(), 2 * 2 + 3);
        assert!(
            stats
                .iter()
                .all(|q| q.sql.starts_with("GRAPH.RO_QUERY \"so cial\""))
        );
        assert!(stats.iter().any(|q| q.sql.contains("MATCH (n:`My Label`)")));
        assert!(matches!(
            stats.last().unwrap().kind,
            StatsKind::TopHubs { .. }
        ));
        assert_eq!(stats_script(&g).lines().count(), stats.len());
        assert_eq!(
            label_script("g", "Person"),
            "GRAPH.RO_QUERY \"g\" \"MATCH (n:Person) RETURN n LIMIT 100\""
        );
        assert!(relationship_script("g", "KNOWS").contains("[e:KNOWS]"));
        assert!(sample_graph_script("g").contains("OPTIONAL MATCH"));
        assert!(delete_script("g").ends_with("GRAPH.DELETE \"g\""));
        assert!(explain_script("g").contains("GRAPH.EXPLAIN \"g\""));
        assert!(profile_script("g").contains("GRAPH.PROFILE \"g\""));
        assert_eq!(overview_stats_script("g").lines().count(), 5);
        assert!(
            overview_stats_script("g")
                .lines()
                .all(|l| l.starts_with("GRAPH.RO_QUERY") && lint::check_line(l).is_empty())
        );
        // Every generated line lints clean.
        for line in stats_script(&g)
            .lines()
            .chain([label_script("g", "Person").as_str()])
            .chain([sample_graph_script("g").as_str()])
        {
            assert!(lint::check_line(line).is_empty(), "{line}");
        }
    }
}
