//! Apache AGE on PostgreSQL: graphs live in `ag_catalog.ag_graph`, each
//! label is a table in the graph's schema (`<graph>."Label"`) with `id` and
//! `properties agtype`, edges add `start_id`/`end_id`. Queries are Cypher
//! inside `ag_catalog.cypher('graph', $$ … $$) AS (col agtype, …)`.
//!
//! Sessions need `LOAD 'age'` (unless the server preloads it) and
//! `ag_catalog` on the search path: AGE's own `cypher()` rewriting resolves
//! graphid/agtype operators by name, so even fully qualified `cypher()`
//! calls fail with "operator does not exist: graphid = graphid" without it
//! (verified on AGE 1.6 / PostgreSQL 16). [`session_setup_sql`] is what the
//! native engine runs on connect; it appends `ag_catalog` so the user's own
//! schemas still win name resolution.
//!
//! Submodules: [`agtype`] (agtype cells → `GraphResult`, features 10/11),
//! [`highlight`] (Cypher tokens inside `$$ … $$`, feature 1) and
//! [`convert`] (AGE `cypher()` ↔ SQL/PGQ `GRAPH_TABLE`, feature 15).

pub mod agtype;
pub mod convert;
pub mod highlight;

use crate::graph::catalog::{
    CatalogQuery, CatalogResult, GraphCatalog, GraphCatalogError, result_by_id,
};
use crate::graph::result::ResultBindings;
use crate::graph::sqlgen::{
    ExistingIndex, ExpandDirection, ExpandRequest, GeneratedQuery, GraphGenError, GraphSqlGen,
    IndexAdvice, IndexReason, StatsKind, StatsQuery,
};
use crate::graph::target::GraphTarget;
use sqlly_lang::graph::{
    EdgeTable, GraphDialect, LabelDef, PropertyGraph, TableRef, VertexTable, name_eq,
};

use super::pg_pgq::postgres_probe_query;
use crate::graph::result::GraphNode;
use sqlly_lang::graph::{
    EdgeConnection, EdgeEndpoint, GraphEngineProfile, GraphProbe, resolve_graph_profile,
};
use sqlly_lang::sqlmodel::DatabaseType;

pub struct AgeGraph;

pub const LIST_QUERY_ID: &str = "age.labels";
/// Query id of the shared PostgreSQL probe (`pg_pgq::postgres_probe_query`).
pub const PROBE_QUERY_ID: &str = "pg.probe";
/// Rows sampled per edge label when discovering which vertex labels it
/// joins. Bounded so a billion-edge label costs one index-free scan of at
/// most this many rows.
pub const ENDPOINT_SAMPLE_ROWS: u32 = 1000;

/// Statements that make a session ready for AGE: load the library (a no-op
/// when `shared_preload_libraries` already has it) and append `ag_catalog`
/// to the search path. Run each separately and ignore a failing `LOAD`
/// (non-superusers may only load from `$libdir/plugins`).
pub fn session_setup_sql() -> [&'static str; 2] {
    [
        "LOAD 'age'",
        "SELECT set_config('search_path', \
         CASE WHEN current_setting('search_path') ~ '(^|,\\s*)ag_catalog(\\s*,|$)' \
         THEN current_setting('search_path') \
         ELSE current_setting('search_path') || ', ag_catalog' END, false)",
    ]
}

/// Cheap existence check run at connect time before [`session_setup_sql`].
pub const AGE_INSTALLED_SQL: &str = "SELECT 1 FROM pg_catalog.pg_extension WHERE extname = 'age'";

/// The server version and extension list from the `pg.probe` result.
pub fn parse_probe(results: &[CatalogResult<'_>]) -> Option<(Option<String>, Vec<String>)> {
    let r = result_by_id(results, PROBE_QUERY_ID)?;
    let row = r.rows.first()?;
    let version = r.text(row, "server_version");
    let extensions = r
        .text(row, "extensions")
        .map(|e| {
            e.split(',')
                .map(|x| x.trim().to_string())
                .filter(|x| !x.is_empty())
                .collect()
        })
        .unwrap_or_default();
    Some((version, extensions))
}

/// Resolve the graph profile of a PostgreSQL-family server from its probe
/// result (`None` when the probe result is missing).
pub fn profile_from_probe(
    db: DatabaseType,
    results: &[CatalogResult<'_>],
) -> Option<GraphEngineProfile> {
    let (version, extensions) = parse_probe(results)?;
    let ext: Vec<&str> = extensions.iter().map(String::as_str).collect();
    Some(resolve_graph_profile(
        db,
        &GraphProbe {
            server_version: version.as_deref(),
            extensions: &ext,
        },
    ))
}

/// The AGE graphid behind a result-view node id (`node:844424930131969`).
pub fn graphid_of(node_id: &str) -> Option<u64> {
    node_id.strip_prefix("node:")?.parse().ok()
}

/// The expand request for double-clicking `node` in a graph result
/// (feature 11). AGE expands by graphid, so the vertex table is only the
/// node's first label (informational) and the key is the graphid.
pub fn expand_request_for_node(
    node: &GraphNode,
    direction: ExpandDirection,
    edge_labels: &[String],
    limit: u32,
) -> Option<ExpandRequest> {
    let id = graphid_of(&node.id)?;
    Some(ExpandRequest {
        vertex_table: node.labels.first().cloned().unwrap_or_default(),
        key: vec![serde_json::Value::from(id)],
        direction,
        edge_labels: edge_labels.to_vec(),
        limit,
    })
}

fn props_query_id(kind: char, label: &str) -> String {
    format!("age.props.{kind}.{label}")
}

fn ends_query_id(label: &str) -> String {
    format!("age.ends.{label}")
}

/// agtype text of a scalar string (`"Person"`) as the plain string.
fn agtype_string(s: String) -> String {
    let t = s.trim();
    match serde_json::from_str::<serde_json::Value>(t) {
        Ok(serde_json::Value::String(v)) => v,
        _ => t.trim_matches('"').to_string(),
    }
}

/// Wrap a Cypher body in an AGE `cypher()` call returning `columns` as
/// agtype. Picks a dollar-quote tag the body does not contain.
pub fn cypher_call(graph: &str, body: &str, columns: &[&str]) -> String {
    let mut tag = "$$".to_string();
    let mut n = 0;
    while body.contains(&tag) {
        n += 1;
        tag = format!("$q{n}$");
    }
    let cols: Vec<String> = columns
        .iter()
        .map(|c| format!("{c} ag_catalog.agtype"))
        .collect();
    format!(
        "SELECT * FROM ag_catalog.cypher('{}', {tag} {body} {tag}) AS ({})",
        graph.replace('\'', "''"),
        cols.join(", ")
    )
}

/// Cypher string literal.
fn cypher_str(s: &str) -> String {
    format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'"))
}

impl GraphCatalog for AgeGraph {
    fn probe_queries(&self) -> Vec<CatalogQuery> {
        vec![postgres_probe_query()]
    }

    fn list_graphs_queries(&self) -> Vec<CatalogQuery> {
        vec![CatalogQuery::new(
            LIST_QUERY_ID,
            "SELECT g.name::text AS graph_name, n.nspname::text AS graph_schema, \
             l.name::text AS label_name, l.kind::text AS label_kind \
             FROM ag_catalog.ag_graph g \
             JOIN pg_catalog.pg_namespace n ON n.oid = g.namespace \
             JOIN ag_catalog.ag_label l ON l.graph = g.graphid \
             WHERE l.name NOT IN ('_ag_label_vertex', '_ag_label_edge') \
             ORDER BY g.name, l.kind DESC, l.name",
        )]
    }

    fn parse_graphs(
        &self,
        results: &[CatalogResult<'_>],
    ) -> Result<Vec<PropertyGraph>, GraphCatalogError> {
        let r = result_by_id(results, LIST_QUERY_ID)
            .ok_or_else(|| GraphCatalogError::MissingResult(LIST_QUERY_ID.to_string()))?;
        let mut graphs: Vec<PropertyGraph> = Vec::new();
        for row in r.rows {
            let (Some(graph), Some(label), Some(kind)) = (
                r.text(row, "graph_name"),
                r.text(row, "label_name"),
                r.text(row, "label_kind"),
            ) else {
                continue;
            };
            let schema = r.text(row, "graph_schema").unwrap_or_else(|| graph.clone());
            let g = match graphs.iter_mut().position(|g| g.name == graph) {
                Some(i) => &mut graphs[i],
                None => {
                    let mut g = PropertyGraph::new(&graph);
                    g.dialect = Some(GraphDialect::PgAge);
                    graphs.push(g);
                    graphs.last_mut().expect("just pushed")
                }
            };
            let table = TableRef::new(Some(&schema), &label);
            if kind == "v" {
                g.vertex_tables.push(VertexTable {
                    alias: label.clone(),
                    table,
                    key: vec!["id".to_string()],
                    labels: vec![LabelDef::new(&label, &[])],
                });
            } else {
                g.edge_tables.push(EdgeTable {
                    alias: label.clone(),
                    table,
                    key: vec!["id".to_string()],
                    connections: Vec::new(),
                    labels: vec![LabelDef::new(&label, &[])],
                });
            }
        }
        Ok(graphs)
    }

    fn sample_properties_queries(&self, graph: &PropertyGraph) -> Vec<CatalogQuery> {
        let mut out = Vec::new();
        let props = |pattern: String| {
            format!("MATCH {pattern} WITH x LIMIT 200 UNWIND keys(x) AS k RETURN DISTINCT k")
        };
        for v in &graph.vertex_tables {
            for l in &v.labels {
                out.push(CatalogQuery::new(
                    &props_query_id('v', &l.name),
                    cypher_call(
                        &graph.name,
                        &props(format!("(x:{})", quote_cypher_label(&l.name))),
                        &["k"],
                    ),
                ));
            }
        }
        for e in &graph.edge_tables {
            for l in &e.labels {
                let label = quote_cypher_label(&l.name);
                out.push(CatalogQuery::new(
                    &props_query_id('e', &l.name),
                    cypher_call(&graph.name, &props(format!("()-[x:{label}]->()")), &["k"]),
                ));
                out.push(CatalogQuery::new(
                    &ends_query_id(&l.name),
                    cypher_call(
                        &graph.name,
                        &format!(
                            "MATCH (a)-[x:{label}]->(b) WITH a, b LIMIT {ENDPOINT_SAMPLE_ROWS} \
                             RETURN DISTINCT label(a) AS s, label(b) AS d"
                        ),
                        &["s", "d"],
                    ),
                ));
            }
        }
        out
    }

    /// Folds sampled property names into each label and the sampled
    /// (source label, destination label) pairs into each edge table's
    /// connections, so edge-label completion and impossible-edge linting
    /// work on AGE's schemaless graphs. Missing results are skipped (the
    /// caller may run only some samples).
    fn apply_property_samples(
        &self,
        graph: &mut PropertyGraph,
        results: &[CatalogResult<'_>],
    ) -> Result<(), GraphCatalogError> {
        let sampled = |id: String, col: &str| -> Vec<String> {
            let Some(r) = result_by_id(results, &id) else {
                return Vec::new();
            };
            r.rows
                .iter()
                .filter_map(|row| r.text(row, col).map(agtype_string))
                .filter(|k| !k.is_empty())
                .collect()
        };
        for v in &mut graph.vertex_tables {
            for l in &mut v.labels {
                for k in sampled(props_query_id('v', &l.name), "k") {
                    if !l.properties.iter().any(|p| p.name == k) {
                        l.properties
                            .push(sqlly_lang::graph::PropertyDef::column(&k));
                    }
                }
            }
        }
        let vertex_aliases: Vec<String> = graph
            .vertex_tables
            .iter()
            .map(|v| v.alias.clone())
            .collect();
        for e in &mut graph.edge_tables {
            for l in &mut e.labels {
                for k in sampled(props_query_id('e', &l.name), "k") {
                    if !l.properties.iter().any(|p| p.name == k) {
                        l.properties
                            .push(sqlly_lang::graph::PropertyDef::column(&k));
                    }
                }
            }
            let Some(label) = e.labels.first().map(|l| l.name.clone()) else {
                continue;
            };
            let Some(r) = result_by_id(results, &ends_query_id(&label)) else {
                continue;
            };
            for row in r.rows {
                let (Some(src), Some(dst)) = (
                    r.text(row, "s").map(agtype_string),
                    r.text(row, "d").map(agtype_string),
                ) else {
                    continue;
                };
                // Unlabelled vertices (AGE's default label) have no vertex
                // table to point at.
                if !vertex_aliases.contains(&src) || !vertex_aliases.contains(&dst) {
                    continue;
                }
                let endpoint = |vertex: String| EdgeEndpoint {
                    vertex,
                    edge_columns: Vec::new(),
                    vertex_columns: Vec::new(),
                };
                let conn = EdgeConnection {
                    source: endpoint(src),
                    destination: endpoint(dst),
                };
                if !e.connections.contains(&conn) {
                    e.connections.push(conn);
                }
            }
        }
        Ok(())
    }
}

fn quote_cypher_label(name: &str) -> String {
    if name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        && name.bytes().next().is_some_and(|b| !b.is_ascii_digit())
    {
        name.to_string()
    } else {
        format!("`{}`", name.replace('`', "``"))
    }
}

impl GraphSqlGen for AgeGraph {
    fn target(&self) -> GraphTarget {
        GraphTarget::Native(GraphDialect::PgAge)
    }

    fn create_graph_ddl(&self, g: &PropertyGraph) -> Result<String, GraphGenError> {
        let name = cypher_str_sql(&g.name);
        let mut out = vec![format!("SELECT * FROM ag_catalog.create_graph({name});")];
        for v in &g.vertex_tables {
            for l in &v.labels {
                out.push(format!(
                    "SELECT * FROM ag_catalog.create_vlabel({name}, {});",
                    cypher_str_sql(&l.name)
                ));
            }
        }
        for e in &g.edge_tables {
            for l in &e.labels {
                out.push(format!(
                    "SELECT * FROM ag_catalog.create_elabel({name}, {});",
                    cypher_str_sql(&l.name)
                ));
            }
        }
        Ok(out.join("\n"))
    }

    fn drop_graph_ddl(&self, g: &PropertyGraph) -> Result<String, GraphGenError> {
        Ok(format!(
            "SELECT * FROM ag_catalog.drop_graph({}, true);",
            cypher_str_sql(&g.name)
        ))
    }

    /// `req.key` is the AGE graphid of the clicked vertex (one value).
    fn expand_queries(
        &self,
        g: &PropertyGraph,
        req: &ExpandRequest,
    ) -> Result<Vec<GeneratedQuery>, GraphGenError> {
        let [id] = req.key.as_slice() else {
            return Err(GraphGenError::KeyArity);
        };
        let id = match id {
            serde_json::Value::Number(n) => n.to_string(),
            serde_json::Value::String(s)
                if s.bytes().all(|b| b.is_ascii_digit()) && !s.is_empty() =>
            {
                s.clone()
            }
            _ => return Err(GraphGenError::KeyArity),
        };
        let arrow = match req.direction {
            ExpandDirection::Outgoing => ("-", "->"),
            ExpandDirection::Incoming => ("<-", "-"),
            ExpandDirection::Both => ("-", "-"),
        };
        let mut filter = format!("id(s) = {id}");
        if !req.edge_labels.is_empty() {
            let labels: Vec<String> = req.edge_labels.iter().map(|l| cypher_str(l)).collect();
            filter.push_str(&format!(" AND label(e) IN [{}]", labels.join(", ")));
        }
        let body = format!(
            "MATCH (s){}[e]{}(n) WHERE {filter} RETURN s, e, n LIMIT {}",
            arrow.0,
            arrow.1,
            req.limit.max(1)
        );
        Ok(vec![GeneratedQuery {
            sql: cypher_call(&g.name, &body, &["s", "e", "n"]),
            bindings: ResultBindings {
                elements: Vec::new(),
                json_columns: vec!["s".into(), "e".into(), "n".into()],
                path_columns: Vec::new(),
            },
        }])
    }

    fn stats_queries(&self, g: &PropertyGraph) -> Vec<StatsQuery> {
        let mut out = Vec::new();
        for v in &g.vertex_tables {
            out.push(StatsQuery {
                kind: StatsKind::VertexCount {
                    vertex_table: v.alias.clone(),
                },
                sql: format!(
                    "SELECT COUNT(*) AS vertices FROM {}",
                    self.table_name(&v.table)
                ),
            });
        }
        // Orphans: vertices of the label touching no edge of any label.
        // Every edge label table inherits from `<graph>._ag_label_edge`.
        // `OPERATOR(ag_catalog.=)` keeps this runnable without `ag_catalog`
        // on the search path.
        for v in &g.vertex_tables {
            let edges = self.table_name(&TableRef::new(
                v.table.schema.as_deref().or(Some(g.name.as_str())),
                "_ag_label_edge",
            ));
            out.push(StatsQuery {
                kind: StatsKind::OrphanCount {
                    vertex_table: v.alias.clone(),
                },
                sql: format!(
                    "SELECT COUNT(*) AS orphans FROM {} v WHERE NOT EXISTS (SELECT 1 FROM {edges} e WHERE e.start_id OPERATOR(ag_catalog.=) v.id OR e.end_id OPERATOR(ag_catalog.=) v.id)",
                    self.table_name(&v.table)
                ),
            });
        }
        for e in &g.edge_tables {
            let t = self.table_name(&e.table);
            out.push(StatsQuery {
                kind: StatsKind::EdgeCount {
                    edge_table: e.alias.clone(),
                },
                sql: format!("SELECT COUNT(*) AS edges FROM {t}"),
            });
            out.push(StatsQuery {
                kind: StatsKind::OutDegreeDistribution {
                    edge_table: e.alias.clone(),
                },
                sql: format!(
                    "SELECT d.degree, COUNT(*) AS vertices FROM (SELECT start_id, COUNT(*) AS degree FROM {t} GROUP BY start_id) d GROUP BY d.degree ORDER BY d.degree"
                ),
            });
            out.push(StatsQuery {
                kind: StatsKind::TopHubs {
                    edge_table: e.alias.clone(),
                },
                sql: format!(
                    "SELECT start_id, COUNT(*) AS degree FROM {t} GROUP BY start_id ORDER BY COUNT(*) DESC LIMIT 10"
                ),
            });
        }
        out
    }

    fn index_advice(&self, g: &PropertyGraph, existing: &[ExistingIndex]) -> Vec<IndexAdvice> {
        let mut out = Vec::new();
        for e in &g.edge_tables {
            for (col, reason) in [
                ("start_id", IndexReason::EdgeSource),
                ("end_id", IndexReason::EdgeDestination),
            ] {
                let covered = existing.iter().any(|ix| {
                    name_eq(&ix.table.name, &e.table.name)
                        && ix.columns.first().is_some_and(|c| name_eq(c, col))
                });
                if covered {
                    continue;
                }
                out.push(IndexAdvice {
                    table: e.table.clone(),
                    columns: vec![col.to_string()],
                    reason,
                    ddl: format!(
                        "CREATE INDEX {} ON {} ({col})",
                        self.quote_ident(&format!(
                            "ix_{}_{col}",
                            e.table.name.to_ascii_lowercase()
                        )),
                        self.table_name(&e.table)
                    ),
                });
            }
        }
        out
    }
}

/// SQL string literal for AGE function arguments.
fn cypher_str_sql(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_core::event::{CellValue, ResultColumn};

    fn col(n: &str) -> ResultColumn {
        ResultColumn {
            name: n.into(),
            data_type: String::new(),
            nullable: true,
        }
    }

    #[test]
    fn parses_label_catalog() {
        let columns = vec![
            col("graph_name"),
            col("graph_schema"),
            col("label_name"),
            col("label_kind"),
        ];
        let s = |v: &str| CellValue::String(v.into());
        let rows = vec![
            vec![s("social"), s("social"), s("Person"), s("v")],
            vec![s("social"), s("social"), s("KNOWS"), s("e")],
        ];
        let graphs = AgeGraph
            .parse_graphs(&[CatalogResult {
                id: LIST_QUERY_ID,
                columns: &columns,
                rows: &rows,
            }])
            .unwrap();
        assert_eq!(graphs.len(), 1);
        assert_eq!(graphs[0].vertex_labels(), vec!["Person"]);
        assert_eq!(graphs[0].edge_labels(), vec!["KNOWS"]);
        assert!(graphs[0].edge_tables[0].is_unconstrained());
        assert!(AgeGraph.parse_graphs(&[]).is_err());
    }

    #[test]
    fn expand_is_a_cypher_call() {
        let g = PropertyGraph::new("social");
        let q = AgeGraph
            .expand_queries(
                &g,
                &ExpandRequest {
                    vertex_table: "Person".into(),
                    key: vec![serde_json::Value::from(844424930131969u64)],
                    direction: ExpandDirection::Outgoing,
                    edge_labels: vec!["KNOWS".into()],
                    limit: 25,
                },
            )
            .unwrap();
        assert_eq!(
            q[0].sql,
            "SELECT * FROM ag_catalog.cypher('social', $$ MATCH (s)-[e]->(n) WHERE id(s) = 844424930131969 AND label(e) IN ['KNOWS'] RETURN s, e, n LIMIT 25 $$) AS (s ag_catalog.agtype, e ag_catalog.agtype, n ag_catalog.agtype)"
        );
        assert_eq!(q[0].bindings.json_columns, vec!["s", "e", "n"]);
    }

    /// `regnamespace::text` quotes a mixed-case schema (`"Social"`), which
    /// `table_name` then quoted again (`"""Social"""`), so stats queries on
    /// a graph created as `create_graph('Social')` named no relation. The
    /// catalog must return the raw schema name.
    #[test]
    fn list_query_reads_raw_schema_name() {
        let q = &AgeGraph.list_graphs_queries()[0].text;
        assert!(!q.contains("regnamespace"), "{q}");
        assert!(q.contains("n.nspname::text AS graph_schema"), "{q}");
        let columns = vec![
            col("graph_name"),
            col("graph_schema"),
            col("label_name"),
            col("label_kind"),
        ];
        let s = |v: &str| CellValue::String(v.into());
        let rows = vec![vec![s("Social"), s("Social"), s("Person"), s("v")]];
        let graphs = AgeGraph
            .parse_graphs(&[CatalogResult {
                id: LIST_QUERY_ID,
                columns: &columns,
                rows: &rows,
            }])
            .unwrap();
        let stats = AgeGraph.stats_queries(&graphs[0]);
        assert_eq!(
            stats[0].sql,
            "SELECT COUNT(*) AS vertices FROM \"Social\".\"Person\""
        );
    }

    #[test]
    fn dollar_tag_avoids_body() {
        assert!(cypher_call("g", "RETURN '$$'", &["x"]).contains("$q1$ RETURN '$$' $q1$"));
    }

    #[test]
    fn create_graph_ddl() {
        let mut g = PropertyGraph::new("o'g");
        g.vertex_tables.push(VertexTable {
            alias: "P".into(),
            labels: vec![LabelDef::new("Person", &[])],
            ..VertexTable::default()
        });
        let ddl = AgeGraph.create_graph_ddl(&g).unwrap();
        assert!(ddl.contains("create_graph('o''g')"));
        assert!(ddl.contains("create_vlabel('o''g', 'Person')"));
    }

    fn social() -> PropertyGraph {
        let columns = vec![
            col("graph_name"),
            col("graph_schema"),
            col("label_name"),
            col("label_kind"),
        ];
        let s = |v: &str| CellValue::String(v.into());
        let rows = vec![
            vec![s("social"), s("social"), s("Company"), s("v")],
            vec![s("social"), s("social"), s("Person"), s("v")],
            vec![s("social"), s("social"), s("KNOWS"), s("e")],
            vec![s("social"), s("social"), s("WORKS_AT"), s("e")],
        ];
        AgeGraph
            .parse_graphs(&[CatalogResult {
                id: LIST_QUERY_ID,
                columns: &columns,
                rows: &rows,
            }])
            .unwrap()
            .remove(0)
    }

    #[test]
    fn samples_fill_properties_and_edge_connections() {
        let mut g = social();
        let queries = AgeGraph.sample_properties_queries(&g);
        let ids: Vec<&str> = queries.iter().map(|q| q.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "age.props.v.Company",
                "age.props.v.Person",
                "age.props.e.KNOWS",
                "age.ends.KNOWS",
                "age.props.e.WORKS_AT",
                "age.ends.WORKS_AT",
            ]
        );
        assert!(queries[3].text.contains(
            "MATCH (a)-[x:KNOWS]->(b) WITH a, b LIMIT 1000 RETURN DISTINCT label(a) AS s, label(b) AS d"
        ));
        // Cells exactly as AGE prints agtype strings.
        let s = |v: &str| CellValue::String(v.into());
        let k = vec![col("k")];
        let sd = vec![col("s"), col("d")];
        let person_props = vec![vec![s("\"name\"")], vec![s("\"age\"")], vec![s("\"name\"")]];
        let knows_props = vec![vec![s("\"since\"")]];
        let knows_ends = vec![vec![s("\"Person\""), s("\"Person\"")]];
        let works_ends = vec![
            vec![s("\"Person\""), s("\"Company\"")],
            vec![s("\"\""), s("\"Company\"")],
        ];
        AgeGraph
            .apply_property_samples(
                &mut g,
                &[
                    CatalogResult {
                        id: "age.props.v.Person",
                        columns: &k,
                        rows: &person_props,
                    },
                    CatalogResult {
                        id: "age.props.e.KNOWS",
                        columns: &k,
                        rows: &knows_props,
                    },
                    CatalogResult {
                        id: "age.ends.KNOWS",
                        columns: &sd,
                        rows: &knows_ends,
                    },
                    CatalogResult {
                        id: "age.ends.WORKS_AT",
                        columns: &sd,
                        rows: &works_ends,
                    },
                ],
            )
            .unwrap();
        let person = g
            .vertex_tables
            .iter()
            .find(|v| v.alias == "Person")
            .unwrap();
        let names: Vec<&str> = person.labels[0]
            .properties
            .iter()
            .map(|p| p.name.as_str())
            .collect();
        assert_eq!(names, vec!["name", "age"]);
        assert_eq!(
            g.edge_labels_between(Some("Person"), Some("Company")),
            vec!["WORKS_AT"]
        );
        assert_eq!(
            g.edge_labels_between(Some("Person"), Some("Person")),
            vec!["KNOWS"]
        );
        let works = g
            .edge_tables
            .iter()
            .find(|e| e.alias == "WORKS_AT")
            .unwrap();
        assert_eq!(
            works.connections.len(),
            1,
            "the unlabelled endpoint is skipped"
        );
        assert!(g.validate().is_empty(), "{:?}", g.validate());
    }

    #[test]
    fn stats_include_orphans_without_needing_the_search_path() {
        let g = social();
        let stats = AgeGraph.stats_queries(&g);
        let orphan = stats
            .iter()
            .find(|q| {
                q.kind
                    == StatsKind::OrphanCount {
                        vertex_table: "Person".into(),
                    }
            })
            .unwrap();
        assert_eq!(
            orphan.sql,
            "SELECT COUNT(*) AS orphans FROM social.\"Person\" v WHERE NOT EXISTS (SELECT 1 FROM social._ag_label_edge e WHERE e.start_id OPERATOR(ag_catalog.=) v.id OR e.end_id OPERATOR(ag_catalog.=) v.id)"
        );
        assert_eq!(
            stats
                .iter()
                .filter(|q| matches!(q.kind, StatsKind::OrphanCount { .. }))
                .count(),
            2
        );
        assert_eq!(
            stats
                .iter()
                .filter(|q| matches!(q.kind, StatsKind::TopHubs { .. }))
                .count(),
            2
        );
        let advice = AgeGraph.index_advice(&g, &[]);
        assert_eq!(advice.len(), 4);
        assert_eq!(
            advice[0].ddl,
            "CREATE INDEX ix_knows_start_id ON social.\"KNOWS\" (start_id)"
        );
    }

    #[test]
    fn probe_resolves_age_and_session_setup_appends_the_catalog() {
        let columns = vec![
            col("server_version"),
            col("server_version_num"),
            col("extensions"),
        ];
        let s = |v: &str| CellValue::String(v.into());
        let rows = vec![vec![
            s("16.4 (Debian 16.4-1)"),
            CellValue::I64(160004),
            s("plpgsql,age"),
        ]];
        let results = [CatalogResult {
            id: PROBE_QUERY_ID,
            columns: &columns,
            rows: &rows,
        }];
        let (v, ext) = parse_probe(&results).unwrap();
        assert_eq!(v.as_deref(), Some("16.4 (Debian 16.4-1)"));
        assert_eq!(ext, vec!["plpgsql", "age"]);
        let p = profile_from_probe(DatabaseType::Postgres, &results).unwrap();
        assert_eq!(p.dialects, vec![GraphDialect::PgAge]);
        assert_eq!(
            crate::graph::target::GraphTarget::for_profile(DatabaseType::Postgres, &p),
            Some(GraphTarget::Native(GraphDialect::PgAge))
        );
        assert!(parse_probe(&[]).is_none());
        let [load, path] = session_setup_sql();
        assert_eq!(load, "LOAD 'age'");
        assert!(
            path.contains("|| ', ag_catalog'") && path.contains("(^|,\\s*)ag_catalog(\\s*,|$)")
        );
        assert_eq!(graphid_of("node:844424930131969"), Some(844424930131969));
        assert_eq!(graphid_of("edge:1"), None);
    }
}
