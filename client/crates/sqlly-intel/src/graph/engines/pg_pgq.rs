//! PostgreSQL SQL/PGQ (`CREATE PROPERTY GRAPH`, `GRAPH_TABLE`).
//!
//! Verified against a live `postgres:19beta3` server. Two facts shape this
//! module:
//!
//! - The PostgreSQL 19.0 release image (`postgres:19`) ships without SQL/PGQ:
//!   it has no `pg_propgraph_*` catalogs and rejects `CREATE PROPERTY GRAPH`,
//!   while 19beta3 has both. A major version of 19 therefore does not prove
//!   SQL/PGQ is there, so the probe also asks whether
//!   `pg_catalog.pg_propgraph_element` exists and
//!   [`resolve_postgres_graph_profile`] trusts that answer over the version.
//!   Servers without it get the recursive-CTE fallback.
//! - PostgreSQL implements a subset of ISO SQL/PGQ. [`pgq_unsupported`]
//!   lists the constructs the server rejects (quantifiers, path variables,
//!   search prefixes, `!`/`&`/`%` label expressions, nested paths, several
//!   path patterns, `~[ ]~`, `<-[ ]->`, Cypher `:` labels and property maps)
//!   so the editor can flag them before the server does.
//!
//! Catalog loading reads `pg_propgraph_element`, `pg_propgraph_label`,
//! `pg_propgraph_element_label`, `pg_propgraph_label_property` and
//! `pg_propgraph_property` (column names checked against the live server)
//! into [`PropertyGraph`]s, keeping property expressions
//! (`PROPERTIES (salary * 12 AS pay)`) from `pg_get_expr`.
//!
//! SQL generation uses the trait defaults (ISO DDL, relational stats and
//! index advice), which PostgreSQL accepts as generated. Expand overrides the
//! default so properties defined by an expression are computed in a derived
//! table instead of being read as columns that do not exist.
//! [`explain`] maps an `EXPLAIN (FORMAT JSON)` plan of a `GRAPH_TABLE` query
//! back to the pattern's hops.

pub mod explain;

#[cfg(test)]
mod tests;

use crate::graph::catalog::{
    CatalogQuery, CatalogResult, GraphCatalog, GraphCatalogError, result_by_id,
};
use crate::graph::result::{ElementBinding, ElementKind, IdSource, LabelSource, ResultBindings};
use crate::graph::sqlgen::{
    ExistingIndex, ExpandRequest, GeneratedQuery, GraphGenError, GraphSqlGen, quote_ident,
    relational_expand_queries, sql_literal,
};
use crate::graph::target::GraphTarget;
use serde::{Deserialize, Serialize};
use sqlly_lang::graph::pattern::{
    EdgeDirection, GraphPattern, LabelExpr, LabelSyntax, PathElement, Span, walk,
};
use sqlly_lang::graph::{
    EdgeConnection, EdgeEndpoint, EdgeTable, GraphDialect, GraphEngineProfile, GraphProbe,
    LabelDef, PropertyDef, PropertyGraph, TableRef, VertexTable, name_eq, resolve_graph_profile,
};
use sqlly_lang::sqlmodel::{DatabaseType, Dialect};

pub struct PgPgqGraph;

/// Query ids.
pub const PROBE_ID: &str = "pg.probe";
pub const ELEMENTS_ID: &str = "pgq.elements";
pub const LABELS_ID: &str = "pgq.labels";
pub const INDEXES_ID: &str = "pgq.indexes";

/// Shared PostgreSQL probe: server version, installed extensions (AGE
/// detection rides on the same query) and whether the SQL/PGQ catalogs
/// exist (`has_sql_pgq`).
pub fn postgres_probe_query() -> CatalogQuery {
    CatalogQuery::new(
        PROBE_ID,
        "SELECT current_setting('server_version') AS server_version, \
         current_setting('server_version_num')::int AS server_version_num, \
         (SELECT string_agg(extname, ',') FROM pg_extension) AS extensions, \
         to_regclass('pg_catalog.pg_propgraph_element') IS NOT NULL AS has_sql_pgq",
    )
}

/// What [`postgres_probe_query`] reported.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PgServerProbe {
    pub server_version: Option<String>,
    pub server_version_num: Option<u32>,
    pub extensions: Vec<String>,
    /// `None` when the probe result had no `has_sql_pgq` column.
    pub has_sql_pgq: Option<bool>,
}

/// Read the probe's single row.
pub fn parse_postgres_probe(
    results: &[CatalogResult<'_>],
) -> Result<PgServerProbe, GraphCatalogError> {
    let r = result_by_id(results, PROBE_ID)
        .ok_or_else(|| GraphCatalogError::MissingResult(PROBE_ID.to_string()))?;
    let Some(row) = r.rows.first() else {
        return Err(GraphCatalogError::Malformed("probe returned no row".into()));
    };
    let extensions = r
        .text(row, "extensions")
        .map(|s| {
            s.split(',')
                .map(str::trim)
                .filter(|e| !e.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    Ok(PgServerProbe {
        server_version: r.text(row, "server_version"),
        server_version_num: r
            .text(row, "server_version_num")
            .and_then(|s| s.trim().parse().ok()),
        extensions,
        has_sql_pgq: r.column("has_sql_pgq").map(|_| r.flag(row, "has_sql_pgq")),
    })
}

/// [`resolve_graph_profile`] for a PostgreSQL-family server, corrected by
/// the catalog check: SQL/PGQ is offered exactly when the `pg_propgraph_*`
/// catalogs exist (a 19.0 server without them falls back to recursive
/// CTEs; a development build that has them is offered SQL/PGQ whatever its
/// version says). Without the flag the version rule stands.
pub fn resolve_postgres_graph_profile(
    db: DatabaseType,
    probe: &PgServerProbe,
) -> GraphEngineProfile {
    let ext: Vec<&str> = probe.extensions.iter().map(String::as_str).collect();
    let mut profile = resolve_graph_profile(
        db,
        &GraphProbe {
            server_version: probe.server_version.as_deref(),
            extensions: &ext,
        },
    );
    if !is_postgres_server(db) {
        return profile;
    }
    match probe.has_sql_pgq {
        Some(false) => profile.dialects.retain(|d| *d != GraphDialect::PgPgq),
        Some(true) if !profile.dialects.contains(&GraphDialect::PgPgq) => {
            profile.dialects.insert(0, GraphDialect::PgPgq);
        }
        _ => {}
    }
    profile
}

/// PostgreSQL itself or a managed PostgreSQL service (not the wire-compatible
/// engines such as CockroachDB or YugabyteDB).
pub fn is_postgres_server(db: DatabaseType) -> bool {
    use DatabaseType::*;
    matches!(
        db,
        Postgres
            | AmazonAuroraPostgres
            | AmazonRdsPostgres
            | AzurePostgresFlexible
            | CloudSqlPostgres
            | Neon
            | Supabase
    )
}

// ---- catalog ----------------------------------------------------------

/// Names of key columns of `rel` for the attnums in `arr`, in order, as a
/// JSON array text.
fn attnames_json(arr: &str, rel: &str) -> String {
    format!(
        "to_json(ARRAY(SELECT a.attname::text FROM unnest({arr}) WITH ORDINALITY k(n, o) \
         JOIN pg_attribute a ON a.attrelid = {rel} AND a.attnum = k.n ORDER BY k.o))::text"
    )
}

fn elements_query() -> String {
    format!(
        "SELECT gn.nspname::text AS graph_schema, g.relname::text AS graph_name, \
         e.pgealias::text AS alias, e.pgekind::text AS kind, \
         tn.nspname::text AS table_schema, t.relname::text AS table_name, \
         {key} AS key_columns, \
         sv.pgealias::text AS source_vertex, {skey} AS source_key, {sref} AS source_ref, \
         dv.pgealias::text AS destination_vertex, {dkey} AS destination_key, {dref} AS destination_ref \
         FROM pg_catalog.pg_propgraph_element e \
         JOIN pg_catalog.pg_class g ON g.oid = e.pgepgid \
         JOIN pg_catalog.pg_namespace gn ON gn.oid = g.relnamespace \
         JOIN pg_catalog.pg_class t ON t.oid = e.pgerelid \
         JOIN pg_catalog.pg_namespace tn ON tn.oid = t.relnamespace \
         LEFT JOIN pg_catalog.pg_propgraph_element sv ON sv.oid = e.pgesrcvertexid \
         LEFT JOIN pg_catalog.pg_propgraph_element dv ON dv.oid = e.pgedestvertexid \
         WHERE gn.nspname <> 'information_schema' AND gn.nspname NOT LIKE 'pg\\_%' \
         ORDER BY 1, 2, e.pgekind DESC, e.oid",
        key = attnames_json("e.pgekey", "e.pgerelid"),
        skey = attnames_json("e.pgesrckey", "e.pgerelid"),
        sref = attnames_json("e.pgesrcref", "sv.pgerelid"),
        dkey = attnames_json("e.pgedestkey", "e.pgerelid"),
        dref = attnames_json("e.pgedestref", "dv.pgerelid"),
    )
}

fn labels_query() -> &'static str {
    "SELECT gn.nspname::text AS graph_schema, g.relname::text AS graph_name, \
     e.pgealias::text AS alias, l.pgllabel::text AS label, p.pgpname::text AS property, \
     CASE WHEN pg_catalog.pg_get_expr(lp.plpexpr, e.pgerelid) = quote_ident(p.pgpname) \
          THEN NULL ELSE pg_catalog.pg_get_expr(lp.plpexpr, e.pgerelid) END AS expression, \
     pg_catalog.format_type(p.pgptypid, p.pgptypmod) AS data_type \
     FROM pg_catalog.pg_propgraph_element_label el \
     JOIN pg_catalog.pg_propgraph_element e ON e.oid = el.pgelelid \
     JOIN pg_catalog.pg_propgraph_label l ON l.oid = el.pgellabelid \
     JOIN pg_catalog.pg_class g ON g.oid = e.pgepgid \
     JOIN pg_catalog.pg_namespace gn ON gn.oid = g.relnamespace \
     LEFT JOIN pg_catalog.pg_propgraph_label_property lp ON lp.plpellabelid = el.oid \
     LEFT JOIN pg_catalog.pg_propgraph_property p ON p.oid = lp.plppropid \
     WHERE gn.nspname <> 'information_schema' AND gn.nspname NOT LIKE 'pg\\_%' \
     ORDER BY 1, 2, e.oid, el.oid, lp.oid"
}

fn json_names(text: Option<String>) -> Result<Vec<String>, GraphCatalogError> {
    let Some(text) = text else {
        return Ok(Vec::new());
    };
    serde_json::from_str::<Vec<Option<String>>>(&text)
        .map(|v| v.into_iter().map_while(|c| c).collect())
        .map_err(|e| GraphCatalogError::Malformed(format!("column list {text:?}: {e}")))
}

fn graph_mut<'a>(
    graphs: &'a mut Vec<PropertyGraph>,
    schema: &Option<String>,
    name: &str,
) -> &'a mut PropertyGraph {
    let pos = graphs
        .iter()
        .position(|g| g.name == name && &g.schema == schema);
    match pos {
        Some(i) => &mut graphs[i],
        None => {
            graphs.push(PropertyGraph {
                schema: schema.clone(),
                name: name.to_string(),
                dialect: Some(GraphDialect::PgPgq),
                ..PropertyGraph::default()
            });
            graphs.last_mut().expect("just pushed")
        }
    }
}

/// Parse the two catalog results into graphs (ordered by schema, name).
pub fn parse_pgq_graphs(
    results: &[CatalogResult<'_>],
) -> Result<Vec<PropertyGraph>, GraphCatalogError> {
    let elements = result_by_id(results, ELEMENTS_ID)
        .ok_or_else(|| GraphCatalogError::MissingResult(ELEMENTS_ID.to_string()))?;
    let labels = result_by_id(results, LABELS_ID)
        .ok_or_else(|| GraphCatalogError::MissingResult(LABELS_ID.to_string()))?;
    let need = |r: &CatalogResult<'_>, cols: &[&str]| -> Result<(), GraphCatalogError> {
        for c in cols {
            if r.column(c).is_none() {
                return Err(GraphCatalogError::Malformed(format!(
                    "{} has no column {c}",
                    r.id
                )));
            }
        }
        Ok(())
    };
    need(
        elements,
        &["graph_schema", "graph_name", "alias", "kind", "table_name"],
    )?;
    need(labels, &["graph_schema", "graph_name", "alias", "label"])?;

    let mut graphs: Vec<PropertyGraph> = Vec::new();
    for row in elements.rows {
        let schema = elements.text(row, "graph_schema");
        let Some(name) = elements.text(row, "graph_name") else {
            continue;
        };
        let Some(alias) = elements.text(row, "alias") else {
            continue;
        };
        let table = TableRef {
            schema: elements.text(row, "table_schema"),
            name: elements.text(row, "table_name").unwrap_or_default(),
        };
        let key = json_names(elements.text(row, "key_columns"))?;
        let g = graph_mut(&mut graphs, &schema, &name);
        match elements.text(row, "kind").as_deref() {
            Some("v") => g.vertex_tables.push(VertexTable {
                alias,
                table,
                key,
                labels: Vec::new(),
            }),
            Some("e") => {
                let endpoint = |vertex: &str, key: &str, refs: &str| {
                    Ok::<_, GraphCatalogError>(EdgeEndpoint {
                        vertex: elements.text(row, vertex).unwrap_or_default(),
                        edge_columns: json_names(elements.text(row, key))?,
                        vertex_columns: json_names(elements.text(row, refs))?,
                    })
                };
                g.edge_tables.push(EdgeTable {
                    alias,
                    table,
                    key,
                    connections: vec![EdgeConnection {
                        source: endpoint("source_vertex", "source_key", "source_ref")?,
                        destination: endpoint(
                            "destination_vertex",
                            "destination_key",
                            "destination_ref",
                        )?,
                    }],
                    labels: Vec::new(),
                });
            }
            other => {
                return Err(GraphCatalogError::Malformed(format!(
                    "unknown element kind {other:?}"
                )));
            }
        }
    }
    for row in labels.rows {
        let schema = labels.text(row, "graph_schema");
        let (Some(name), Some(alias), Some(label)) = (
            labels.text(row, "graph_name"),
            labels.text(row, "alias"),
            labels.text(row, "label"),
        ) else {
            continue;
        };
        let Some(g) = graphs
            .iter_mut()
            .find(|g| g.name == name && g.schema == schema)
        else {
            continue;
        };
        let element_labels = if let Some(v) = g.vertex_tables.iter_mut().find(|v| v.alias == alias)
        {
            &mut v.labels
        } else if let Some(e) = g.edge_tables.iter_mut().find(|e| e.alias == alias) {
            &mut e.labels
        } else {
            continue;
        };
        let def = match element_labels.iter_mut().position(|l| l.name == label) {
            Some(i) => &mut element_labels[i],
            None => {
                element_labels.push(LabelDef {
                    name: label,
                    properties: Vec::new(),
                });
                element_labels.last_mut().expect("just pushed")
            }
        };
        if let Some(property) = labels.text(row, "property") {
            def.properties.push(PropertyDef {
                name: property,
                expression: labels.text(row, "expression"),
                data_type: labels.text(row, "data_type"),
            });
        }
    }
    Ok(graphs)
}

/// Every table a graph reads (vertex tables first), deduplicated; the
/// index of a table here is what [`existing_indexes_query`] reports back.
pub fn graph_tables(g: &PropertyGraph) -> Vec<TableRef> {
    let mut out: Vec<TableRef> = Vec::new();
    for t in g
        .vertex_tables
        .iter()
        .map(|v| &v.table)
        .chain(g.edge_tables.iter().map(|e| &e.table))
    {
        if !out.contains(t) {
            out.push(t.clone());
        }
    }
    out
}

/// Valid, non-partial indexes on the graph's tables with their key columns
/// in order (expression columns end the list), for
/// [`GraphSqlGen::index_advice`]. `None` when the graph has no tables.
pub fn existing_indexes_query(g: &PropertyGraph) -> Option<CatalogQuery> {
    let tables = graph_tables(g);
    if tables.is_empty() {
        return None;
    }
    let pg = Some(Dialect::Postgres);
    let values: Vec<String> = tables
        .iter()
        .enumerate()
        .map(|(i, t)| {
            let name = match &t.schema {
                Some(s) => format!("{}.{}", quote_ident(pg, s), quote_ident(pg, &t.name)),
                None => quote_ident(pg, &t.name),
            };
            format!(
                "({i}, to_regclass({}))",
                sql_literal(pg, &serde_json::Value::String(name))
            )
        })
        .collect();
    Some(CatalogQuery::new(
        INDEXES_ID,
        format!(
            "SELECT v.i AS table_index, c.relname::text AS index_name, \
             to_json(ARRAY(SELECT a.attname::text FROM unnest(ix.indkey::int2[]) WITH ORDINALITY k(n, o) \
             LEFT JOIN pg_catalog.pg_attribute a ON a.attrelid = ix.indrelid AND a.attnum = k.n \
             WHERE k.o <= ix.indnkeyatts ORDER BY k.o))::text AS columns \
             FROM (VALUES {}) v(i, rel) \
             JOIN pg_catalog.pg_index ix ON ix.indrelid = v.rel \
             JOIN pg_catalog.pg_class c ON c.oid = ix.indexrelid \
             WHERE ix.indisvalid AND ix.indpred IS NULL \
             ORDER BY 1, 2",
            values.join(", ")
        ),
    ))
}

/// Parse [`existing_indexes_query`]'s result for the same graph.
pub fn parse_existing_indexes(
    g: &PropertyGraph,
    results: &[CatalogResult<'_>],
) -> Result<Vec<ExistingIndex>, GraphCatalogError> {
    let r = result_by_id(results, INDEXES_ID)
        .ok_or_else(|| GraphCatalogError::MissingResult(INDEXES_ID.to_string()))?;
    let tables = graph_tables(g);
    let mut out = Vec::new();
    for row in r.rows {
        let Some(table) = r
            .text(row, "table_index")
            .and_then(|s| s.parse::<usize>().ok())
            .and_then(|i| tables.get(i))
        else {
            continue;
        };
        let columns = json_names(r.text(row, "columns"))?;
        if columns.is_empty() {
            continue;
        }
        out.push(ExistingIndex {
            table: table.clone(),
            columns,
        });
    }
    Ok(out)
}

impl GraphCatalog for PgPgqGraph {
    fn probe_queries(&self) -> Vec<CatalogQuery> {
        vec![postgres_probe_query()]
    }

    fn list_graphs_queries(&self) -> Vec<CatalogQuery> {
        vec![
            CatalogQuery::new(ELEMENTS_ID, elements_query()),
            CatalogQuery::new(LABELS_ID, labels_query()),
        ]
    }

    fn parse_graphs(
        &self,
        results: &[CatalogResult<'_>],
    ) -> Result<Vec<PropertyGraph>, GraphCatalogError> {
        parse_pgq_graphs(results)
    }
}

// ---- SQL generation ---------------------------------------------------

impl GraphSqlGen for PgPgqGraph {
    fn target(&self) -> GraphTarget {
        GraphTarget::Native(GraphDialect::PgPgq)
    }

    fn expand_queries(
        &self,
        g: &PropertyGraph,
        req: &ExpandRequest,
    ) -> Result<Vec<GeneratedQuery>, GraphGenError> {
        relational_expand_queries(&ExpressionTables { graph: g }, g, req)
    }
}

/// The PostgreSQL generator, except that a table with expression-defined
/// properties renders as a derived table computing them, so the relational
/// expand's `n.pay` reads `(salary * 12) AS pay`.
struct ExpressionTables<'a> {
    graph: &'a PropertyGraph,
}

impl ExpressionTables<'_> {
    fn derived(&self, t: &TableRef) -> Option<String> {
        let pg = Some(Dialect::Postgres);
        let q = |s: &str| quote_ident(pg, s);
        let mut plain: Vec<&str> = Vec::new();
        let mut computed: Vec<(&str, &str)> = Vec::new();
        let mut needed: Vec<&str> = Vec::new();
        let mut labels_of_table: Vec<&LabelDef> = Vec::new();
        for v in self.graph.vertex_tables.iter().filter(|v| &v.table == t) {
            needed.extend(v.key.iter().map(String::as_str));
            labels_of_table.extend(&v.labels);
        }
        for e in self.graph.edge_tables.iter().filter(|e| &e.table == t) {
            needed.extend(e.key.iter().map(String::as_str));
            labels_of_table.extend(&e.labels);
            for c in &e.connections {
                for end in [&c.source, &c.destination] {
                    needed.extend(end.edge_columns.iter().map(String::as_str));
                }
            }
        }
        for p in labels_of_table.iter().flat_map(|l| &l.properties) {
            match &p.expression {
                Some(expr) => {
                    if !computed.iter().any(|(n, _)| name_eq(n, &p.name)) {
                        computed.push((&p.name, expr));
                    }
                }
                None => plain.push(&p.name),
            }
        }
        // Endpoints elsewhere that reference this table's columns.
        for e in &self.graph.edge_tables {
            for c in &e.connections {
                for end in [&c.source, &c.destination] {
                    if self
                        .graph
                        .vertex(&end.vertex)
                        .is_some_and(|v| &v.table == t)
                    {
                        needed.extend(end.vertex_columns.iter().map(String::as_str));
                    }
                }
            }
        }
        // A key or join column wins over a computed property of the same
        // name; the property is then left out of the expand.
        computed.retain(|(n, _)| !needed.iter().any(|c| name_eq(c, n)));
        if computed.is_empty() {
            return None;
        }
        let mut cols: Vec<String> = Vec::new();
        for c in needed.into_iter().chain(plain) {
            if !computed.iter().any(|(n, _)| name_eq(n, c)) && !cols.iter().any(|x| x == &q(c)) {
                cols.push(q(c));
            }
        }
        cols.extend(computed.iter().map(|(n, e)| format!("({e}) AS {}", q(n))));
        let base = match &t.schema {
            Some(s) => format!("{}.{}", q(s), q(&t.name)),
            None => q(&t.name),
        };
        Some(format!("(SELECT {} FROM {base})", cols.join(", ")))
    }
}

impl GraphSqlGen for ExpressionTables<'_> {
    fn target(&self) -> GraphTarget {
        GraphTarget::Native(GraphDialect::PgPgq)
    }

    fn table_name(&self, t: &TableRef) -> String {
        self.derived(t).unwrap_or_else(|| {
            let pg = Some(Dialect::Postgres);
            match &t.schema {
                Some(s) => format!("{}.{}", quote_ident(pg, s), quote_ident(pg, &t.name)),
                None => quote_ident(pg, &t.name),
            }
        })
    }
}

/// A `GRAPH_TABLE` query that returns up to `limit` edges of one edge table
/// with both endpoints, plus bindings that turn its rows into a graph
/// (feature 10's "show me this graph"). Each element is pinned to its own
/// element table by a label no other element table of that kind carries;
/// `None` when there is no such label or a key column is not exposed as a
/// property (`COLUMNS` can only read properties).
pub fn pgq_sample_query(g: &PropertyGraph, edge_alias: &str, limit: u32) -> Option<GeneratedQuery> {
    let pg = Some(Dialect::Postgres);
    let q = |s: &str| quote_ident(pg, s);
    let e = g.edge(edge_alias)?;
    let c = e.connections.first()?;
    let src = g.vertex(&c.source.vertex)?;
    let dst = g.vertex(&c.destination.vertex)?;
    fn unique_vertex_label<'v>(g: &PropertyGraph, v: &'v VertexTable) -> Option<&'v LabelDef> {
        v.labels
            .iter()
            .find(|l| g.vertex_tables_with_label(&l.name).len() == 1)
    }
    let unique_edge_label = e
        .labels
        .iter()
        .find(|l| g.edge_tables_with_label(&l.name).len() == 1)?;
    let src_label = unique_vertex_label(g, src)?;
    let dst_label = unique_vertex_label(g, dst)?;
    let exposes = |label: &LabelDef, cols: &[String]| {
        cols.iter()
            .all(|k| label.properties.iter().any(|p| name_eq(&p.name, k)))
    };
    if !exposes(src_label, &src.key) || !exposes(dst_label, &dst.key) {
        return None;
    }
    // A self-loop table (person knows person) uses two variables.
    let (sv, ev, dv) = ("s", "e", "d");
    let mut columns: Vec<String> = Vec::new();
    let mut bind = |var: &str, label: &LabelDef| -> Vec<(String, String)> {
        let mut props = Vec::new();
        for p in &label.properties {
            let col = format!("{var}__{}", p.name);
            columns.push(format!("{var}.{} AS {}", q(&p.name), q(&col)));
            props.push((p.name.clone(), col));
        }
        props
    };
    let src_props = bind(sv, src_label);
    let edge_props = bind(ev, unique_edge_label);
    let dst_props = bind(dv, dst_label);
    let key_cols = |var: &str, key: &[String]| -> Vec<String> {
        key.iter().map(|k| format!("{var}__{k}")).collect()
    };
    let edge_id = if !e.key.is_empty() && exposes(unique_edge_label, &e.key) {
        IdSource::Columns(key_cols(ev, &e.key))
    } else {
        IdSource::Synthesized
    };
    let graph_name = match &g.schema {
        Some(s) => format!("{}.{}", q(s), q(&g.name)),
        None => q(&g.name),
    };
    let sql = format!(
        "SELECT * FROM GRAPH_TABLE ({graph_name} MATCH ({sv} IS {})-[{ev} IS {}]->({dv} IS {}) COLUMNS ({})) LIMIT {}",
        q(&src_label.name),
        q(&unique_edge_label.name),
        q(&dst_label.name),
        columns.join(", "),
        limit.max(1)
    );
    let node = |var: &str, v: &VertexTable, label: &LabelDef, props| ElementBinding {
        variable: var.to_string(),
        kind: ElementKind::Node,
        scope: v.alias.clone(),
        id: IdSource::Columns(key_cols(var, &v.key)),
        label: LabelSource::Fixed(label.name.clone()),
        properties: props,
        endpoints: None,
    };
    Some(GeneratedQuery {
        sql,
        bindings: ResultBindings {
            elements: vec![
                node(sv, src, src_label, src_props),
                node(dv, dst, dst_label, dst_props),
                ElementBinding {
                    variable: ev.to_string(),
                    kind: ElementKind::Edge,
                    scope: e.alias.clone(),
                    id: edge_id,
                    label: LabelSource::Fixed(unique_edge_label.name.clone()),
                    properties: edge_props,
                    endpoints: Some((sv.to_string(), dv.to_string())),
                },
            ],
            json_columns: Vec::new(),
            path_columns: Vec::new(),
        },
    })
}

// ---- what PostgreSQL's SQL/PGQ does not accept ------------------------

/// A pattern construct PostgreSQL rejects (checked on 19beta3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PgPgqLimitKind {
    /// `->{1,3}`, `*`, `+`: "element pattern quantifier is not supported".
    Quantifier,
    /// `p = (a)-…`.
    PathVariable,
    /// `ANY SHORTEST`, `ALL`, `SHORTEST k`.
    SearchPrefix,
    /// `WALK`, `TRAIL`, `ACYCLIC`, `SIMPLE`.
    PathMode,
    /// `MATCH (a)-…, (b)-…`.
    MultiplePaths,
    /// `((a)-[e]->(b))` and `… | …` path alternation.
    NestedPath,
    /// `IS !Label`.
    LabelNegation,
    /// `IS A & B`.
    LabelConjunction,
    /// `IS %`.
    LabelWildcard,
    /// Cypher `(a:Label)`.
    ColonLabel,
    /// Cypher `(a {id: 1})`.
    PropertyMap,
    /// `~[e]~`.
    UndirectedEdge,
    /// `<-[e]->`.
    BidirectionalEdge,
}

impl PgPgqLimitKind {
    /// Stable key for messages and tests.
    pub fn key(self) -> &'static str {
        match self {
            PgPgqLimitKind::Quantifier => "quantifier",
            PgPgqLimitKind::PathVariable => "path_variable",
            PgPgqLimitKind::SearchPrefix => "search_prefix",
            PgPgqLimitKind::PathMode => "path_mode",
            PgPgqLimitKind::MultiplePaths => "multiple_paths",
            PgPgqLimitKind::NestedPath => "nested_path",
            PgPgqLimitKind::LabelNegation => "label_negation",
            PgPgqLimitKind::LabelConjunction => "label_conjunction",
            PgPgqLimitKind::LabelWildcard => "label_wildcard",
            PgPgqLimitKind::ColonLabel => "colon_label",
            PgPgqLimitKind::PropertyMap => "property_map",
            PgPgqLimitKind::UndirectedEdge => "undirected_edge",
            PgPgqLimitKind::BidirectionalEdge => "bidirectional_edge",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PgPgqLimit {
    pub kind: PgPgqLimitKind,
    /// Relative to the text the pattern was parsed from.
    pub span: Span,
}

/// Constructs in `pattern` (parsed from `text` with `parse_pgq_pattern`)
/// that PostgreSQL rejects, in source order.
pub fn pgq_unsupported(pattern: &GraphPattern, text: &str) -> Vec<PgPgqLimit> {
    let mut out = Vec::new();
    let mut push = |kind, span| out.push(PgPgqLimit { kind, span });
    for (i, p) in pattern.paths.iter().enumerate() {
        if i == 1 {
            push(PgPgqLimitKind::MultiplePaths, p.span);
        }
        if let Some(v) = &p.variable {
            push(PgPgqLimitKind::PathVariable, v.span);
        }
        let head = Span::new(p.span.start, first_element_start(&p.elements, p.span.end));
        if p.search.is_some() {
            push(PgPgqLimitKind::SearchPrefix, head);
        }
        if p.mode.is_some() {
            push(PgPgqLimitKind::PathMode, head);
        }
        walk(&p.elements, &mut |e| {
            let filler = match e {
                PathElement::Vertex(v) => &v.filler,
                PathElement::Edge(ed) => {
                    if let Some(qn) = ed.quantifier {
                        push(PgPgqLimitKind::Quantifier, qn.span);
                    }
                    match ed.direction {
                        EdgeDirection::Undirected => push(PgPgqLimitKind::UndirectedEdge, ed.span),
                        EdgeDirection::Any => {
                            let t = ed.span.slice(text).trim();
                            if t.starts_with("<-") && t.ends_with("->") {
                                push(PgPgqLimitKind::BidirectionalEdge, ed.span);
                            }
                        }
                        _ => {}
                    }
                    &ed.filler
                }
                PathElement::Group(g) => {
                    push(PgPgqLimitKind::NestedPath, g.span);
                    if let Some(qn) = g.quantifier {
                        push(PgPgqLimitKind::Quantifier, qn.span);
                    }
                    return;
                }
            };
            if let Some(slot) = &filler.label {
                if slot.syntax == LabelSyntax::Colon {
                    push(PgPgqLimitKind::ColonLabel, slot.span);
                }
                if let Some(expr) = &slot.expr {
                    label_limits(expr, slot.span, &mut push);
                }
            }
            if let Some(first) = filler.properties.first() {
                let last = filler.properties.last().unwrap_or(first);
                push(
                    PgPgqLimitKind::PropertyMap,
                    first.key.span.cover(last.value.span),
                );
            }
        });
    }
    out.sort_by_key(|l| (l.span.start, l.span.end));
    out.dedup();
    out
}

fn first_element_start(elements: &[PathElement], fallback: usize) -> usize {
    elements.first().map_or(fallback, |e| e.span().start)
}

fn label_limits(expr: &LabelExpr, slot: Span, push: &mut impl FnMut(PgPgqLimitKind, Span)) {
    match expr {
        LabelExpr::Label(_) => {}
        LabelExpr::Wildcard(span) => push(PgPgqLimitKind::LabelWildcard, *span),
        LabelExpr::Not(inner) => {
            push(PgPgqLimitKind::LabelNegation, slot);
            label_limits(inner, slot, push);
        }
        LabelExpr::And(items) => {
            push(PgPgqLimitKind::LabelConjunction, slot);
            for i in items {
                label_limits(i, slot, push);
            }
        }
        LabelExpr::Or(items) => {
            for i in items {
                label_limits(i, slot, push);
            }
        }
    }
}
