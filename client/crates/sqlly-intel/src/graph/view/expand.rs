//! Expand on double-click (feature 11), the pure half.
//!
//! - [`context_for_query`]: which graph target and graph a result's query
//!   used (AGE `cypher()`, FalkorDB `GRAPH.QUERY`, SQL/PGQ `GRAPH_TABLE`,
//!   SQL Server `MATCH`, or plain relational SQL), plus its parsed pattern
//!   for [`super::super::result::infer_bindings`].
//! - [`expand_request_for_node`]: the [`ExpandRequest`] for a clicked node,
//!   or why there is none.
//! - [`merge_expansion`]: fold the expand queries' graphs back in, numbering
//!   their rows past the grid so linked selection never points at them.
//!
//! The app runs the catalog and expand queries; nothing here executes.

use super::super::result::{GraphNode, GraphResult};
use super::super::sqlgen::{ExpandDirection, ExpandRequest};
use super::super::target::GraphTarget;
use serde_json::Value;
use sqlly_lang::graph::locate::{
    find_age_cypher_calls, find_graph_table_calls, find_sqlserver_match_calls,
    parse_falkor_command, parse_first_cypher_match, parse_sqlserver_call,
};
use sqlly_lang::graph::pattern::GraphPattern;
use sqlly_lang::graph::{GraphDialect, PropertyGraph, name_eq};
use sqlly_lang::sqlmodel::{DatabaseType, Dialect};

/// What a result's query says about its graph.
#[derive(Debug, Clone, PartialEq)]
pub struct QueryGraphContext {
    pub target: GraphTarget,
    /// Graph name as written, quotes and schema stripped.
    pub graph_name: Option<String>,
    /// The first graph pattern in the query, when it parsed.
    pub pattern: Option<GraphPattern>,
}

fn unquote(name: &str) -> String {
    let last = name.rsplit('.').next().unwrap_or(name).trim();
    last.trim_matches(|c| c == '"' || c == '`' || c == '[' || c == ']' || c == '\'')
        .to_string()
}

fn native_pgq(db: DatabaseType) -> GraphDialect {
    match (db, db.family()) {
        (DatabaseType::DuckDb, _) => GraphDialect::DuckPgq,
        (_, Dialect::Oracle) => GraphDialect::OraclePgq,
        _ => GraphDialect::PgPgq,
    }
}

/// `FROM Person p, friendOf f, Person p2` → [("p","Person"), …], for the
/// SQL Server `MATCH` front-end (it labels pattern variables by table).
pub fn sqlserver_from_aliases(sql: &str) -> Vec<(String, String)> {
    let lower = sql.to_ascii_lowercase();
    let Some(from) = find_word(&lower, "from", 0) else {
        return Vec::new();
    };
    let start = from + 4;
    let end = ["where", "match", "group", "order", "option", ";"]
        .iter()
        .filter_map(|w| find_word(&lower, w, start))
        .min()
        .unwrap_or(sql.len());
    let mut out = Vec::new();
    for item in sql[start..end].split(',') {
        let words: Vec<&str> = item
            .split_whitespace()
            .filter(|w| !w.eq_ignore_ascii_case("as"))
            .collect();
        match words.as_slice() {
            [table] => {
                let t = unquote(table);
                out.push((t.clone(), t));
            }
            [table, alias, ..] => out.push((unquote(alias), unquote(table))),
            _ => {}
        }
    }
    out
}

fn find_word(hay: &str, word: &str, from: usize) -> Option<usize> {
    let b = hay.as_bytes();
    let mut i = from;
    while let Some(off) = hay.get(i..)?.find(word) {
        let at = i + off;
        let before = at == 0 || !(b[at - 1].is_ascii_alphanumeric() || b[at - 1] == b'_');
        let after = b
            .get(at + word.len())
            .is_none_or(|c| !(c.is_ascii_alphanumeric() || *c == b'_'));
        if before && (after || !word.chars().all(|c| c.is_ascii_alphabetic())) {
            return Some(at);
        }
        i = at + word.len();
    }
    None
}

/// Work out the graph target, graph name and pattern from the query text.
pub fn context_for_query(db: DatabaseType, sql: &str) -> QueryGraphContext {
    if let Some(call) = find_age_cypher_calls(sql).into_iter().next() {
        let body = call.query_span.slice(sql);
        return QueryGraphContext {
            target: GraphTarget::Native(GraphDialect::PgAge),
            graph_name: call.graph_name.map(|(n, _)| unquote(&n)),
            pattern: parse_first_cypher_match(body).map(|(_, p)| p.pattern),
        };
    }
    for line in sql.lines() {
        if let Some(cmd) = parse_falkor_command(line)
            && (cmd.command == "GRAPH.QUERY" || cmd.command == "GRAPH.RO_QUERY")
        {
            return QueryGraphContext {
                target: GraphTarget::Native(GraphDialect::FalkorDb),
                graph_name: cmd.graph_name.map(|(n, _)| n),
                pattern: cmd
                    .query_span
                    .and_then(|s| parse_first_cypher_match(s.slice(line)))
                    .map(|(_, p)| p.pattern),
            };
        }
    }
    if let Some(call) = find_graph_table_calls(sql).into_iter().next() {
        return QueryGraphContext {
            target: GraphTarget::Native(native_pgq(db)),
            graph_name: call.graph_name.map(|(n, _)| unquote(&n)),
            pattern: Some(call.pattern.pattern),
        };
    }
    if db.family() == Dialect::SqlServer
        && let Some(call) = find_sqlserver_match_calls(sql).into_iter().next()
    {
        let aliases = sqlserver_from_aliases(sql);
        let refs: Vec<(&str, &str)> = aliases
            .iter()
            .map(|(a, t)| (a.as_str(), t.as_str()))
            .collect();
        return QueryGraphContext {
            target: GraphTarget::Native(GraphDialect::SqlServer),
            graph_name: Some("graph".to_string()),
            pattern: Some(parse_sqlserver_call(sql, &call, &refs).pattern),
        };
    }
    QueryGraphContext {
        target: GraphTarget::Relational(db.family()),
        graph_name: None,
        pattern: None,
    }
}

/// Whether expanding needs the graph's definition from the catalog. AGE
/// and FalkorDB expand by internal element id, so the graph name is enough.
pub fn needs_catalog(target: GraphTarget) -> bool {
    !matches!(
        target,
        GraphTarget::Native(GraphDialect::PgAge | GraphDialect::FalkorDb)
    )
}

/// The graph named `name` among the catalog's graphs (case-insensitive,
/// schema ignored), or the only graph when no name is known.
pub fn pick_graph(graphs: Vec<PropertyGraph>, name: Option<&str>) -> Option<PropertyGraph> {
    match name {
        Some(n) => graphs.into_iter().find(|g| name_eq(&g.name, n)),
        None if graphs.len() == 1 => graphs.into_iter().next(),
        None => None,
    }
}

/// Why a node cannot be expanded. `key()` is its translation key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExpandBlocker {
    /// No graph definition for this connection/query (the catalog has no
    /// graph by that name, or the result is not from a graph query).
    NoGraphModel,
    /// The node's table is not a vertex table of the graph.
    UnknownVertexTable(String),
    /// The node's key values are not in the result.
    NoKey,
}

impl ExpandBlocker {
    pub fn key(&self) -> &'static str {
        match self {
            ExpandBlocker::NoGraphModel => "graph.result_view.expand.no_model",
            ExpandBlocker::UnknownVertexTable(_) => "graph.result_view.expand.unknown_vertex",
            ExpandBlocker::NoKey => "graph.result_view.expand.no_key",
        }
    }
}

/// Text from an id back to a value: integers and decimals become numbers so
/// generated literals compare with numeric keys.
fn key_value(text: &str) -> Value {
    if text == "∅" {
        return Value::Null;
    }
    if let Ok(i) = text.parse::<i64>() {
        return Value::from(i);
    }
    if !text.is_empty()
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || b == b'.' || b == b'-')
        && let Ok(f) = text.parse::<f64>()
        && let Some(n) = serde_json::Number::from_f64(f)
    {
        return Value::Number(n);
    }
    Value::String(text.to_string())
}

/// The expand request for a clicked node.
///
/// - AGE / FalkorDB element ids (`node:{id}`) expand by id.
/// - Relational ids (`{vertex alias}:{key|key}`) need the graph model: the
///   alias must be a vertex table (or the node's label must name exactly
///   one), and the key comes from the node's properties when they hold the
///   key columns, else from the id text.
/// - SQL Server `$node_id` elements (`schema.Table:{graph id}`) need the
///   key columns among the node's properties.
pub fn expand_request_for_node(
    node: &GraphNode,
    target: GraphTarget,
    graph: Option<&PropertyGraph>,
    direction: ExpandDirection,
    limit: u32,
) -> Result<ExpandRequest, ExpandBlocker> {
    let (scope, key_text) = node.id.split_once(':').ok_or(ExpandBlocker::NoKey)?;
    if !needs_catalog(target) {
        if scope != "node" || key_text.is_empty() {
            return Err(ExpandBlocker::NoKey);
        }
        return Ok(ExpandRequest {
            vertex_table: node.labels.first().cloned().unwrap_or_default(),
            key: vec![key_value(key_text)],
            direction,
            edge_labels: Vec::new(),
            limit,
        });
    }
    let g = graph.ok_or(ExpandBlocker::NoGraphModel)?;
    let unqualified = scope.rsplit('.').next().unwrap_or(scope);
    let vertex = g
        .vertex(scope)
        .or_else(|| g.vertex(unqualified))
        .or_else(|| {
            node.labels
                .iter()
                .find_map(|l| match g.vertex_tables_with_label(l)[..] {
                    [v] => Some(v),
                    _ => None,
                })
        })
        .ok_or_else(|| ExpandBlocker::UnknownVertexTable(scope.to_string()))?;
    if vertex.key.is_empty() {
        return Err(ExpandBlocker::NoKey);
    }
    let from_props: Option<Vec<Value>> = vertex
        .key
        .iter()
        .map(|k| {
            node.properties
                .iter()
                .find(|(p, v)| name_eq(p, k) && !v.is_null())
                .map(|(_, v)| v.clone())
        })
        .collect();
    let sqlserver_json =
        scope.contains('.') && target == GraphTarget::Native(GraphDialect::SqlServer);
    let key = match from_props {
        Some(k) => k,
        // A relational id is the key itself (`alias:k1|k2`); a SQL Server
        // `$node_id` is not.
        None if !sqlserver_json && name_eq(&vertex.alias, scope) => {
            let parts: Vec<Value> = key_text.split('|').map(key_value).collect();
            if parts.len() != vertex.key.len() {
                return Err(ExpandBlocker::NoKey);
            }
            parts
        }
        None => return Err(ExpandBlocker::NoKey),
    };
    Ok(ExpandRequest {
        vertex_table: vertex.alias.clone(),
        key,
        direction,
        edge_labels: Vec::new(),
        limit,
    })
}

/// What an expansion added.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExpandOutcome {
    pub new_nodes: Vec<String>,
    pub new_edges: Vec<String>,
}

impl ExpandOutcome {
    pub fn is_empty(&self) -> bool {
        self.new_nodes.is_empty() && self.new_edges.is_empty()
    }
}

/// Merge expand results into `graph`. `next_row` starts at the grid's row
/// count and advances past every merged result's rows, so expanded rows
/// never collide with grid rows or with each other. Paths from expand
/// queries (one hop each) are dropped: the path view is for the user's
/// query.
pub fn merge_expansion(
    graph: &mut GraphResult,
    parts: Vec<(GraphResult, usize)>,
    next_row: &mut usize,
) -> ExpandOutcome {
    let mut out = ExpandOutcome::default();
    for (mut part, rows) in parts {
        part.paths.clear();
        for n in &part.nodes {
            if graph.node(&n.id).is_none() && !out.new_nodes.contains(&n.id) {
                out.new_nodes.push(n.id.clone());
            }
        }
        for e in &part.edges {
            if graph.edge(&e.id).is_none() && !out.new_edges.contains(&e.id) {
                out.new_edges.push(e.id.clone());
            }
        }
        graph.merge(part, *next_row);
        *next_row += rows.max(1);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::registry::graph_engine;
    use crate::graph::result::{extract_graph, infer_bindings};
    use serde_json::{Map, json};
    use sqlly_core::event::{CellValue, ResultColumn};
    use sqlly_lang::graph::model::sample_social_graph;

    fn node(id: &str, labels: &[&str], props: Value) -> GraphNode {
        GraphNode {
            id: id.into(),
            labels: labels.iter().map(|s| s.to_string()).collect(),
            properties: match props {
                Value::Object(m) => m,
                _ => Map::new(),
            },
            rows: vec![0],
        }
    }

    #[test]
    fn query_contexts() {
        let age = context_for_query(
            DatabaseType::Postgres,
            "SELECT * FROM cypher('social', $$ MATCH (a:Person)-[k:KNOWS]->(b) RETURN a, k, b $$) AS (a agtype, k agtype, b agtype)",
        );
        assert_eq!(age.target, GraphTarget::Native(GraphDialect::PgAge));
        assert_eq!(age.graph_name.as_deref(), Some("social"));
        assert_eq!(age.pattern.as_ref().unwrap().vertices().len(), 2);

        let pgq = context_for_query(
            DatabaseType::Postgres,
            "SELECT * FROM GRAPH_TABLE (public.social MATCH (a IS Person)-[e IS Knows]->(b IS Person) COLUMNS (a.id AS a_id, b.id AS b_id))",
        );
        assert_eq!(pgq.target, GraphTarget::Native(GraphDialect::PgPgq));
        assert_eq!(pgq.graph_name.as_deref(), Some("social"));
        let duck = context_for_query(
            DatabaseType::DuckDb,
            "FROM GRAPH_TABLE (g MATCH (a)-[e]->(b) COLUMNS (a.id))",
        );
        assert_eq!(duck.target, GraphTarget::Native(GraphDialect::DuckPgq));
        let ora = context_for_query(
            DatabaseType::Oracle,
            "SELECT * FROM GRAPH_TABLE (g MATCH (a)-[e]->(b) COLUMNS (a.id))",
        );
        assert_eq!(ora.target, GraphTarget::Native(GraphDialect::OraclePgq));

        let falkor = context_for_query(
            DatabaseType::Redis,
            "GRAPH.QUERY social \"MATCH (a:Person)-[r:KNOWS]->(b) RETURN a, r, b\"",
        );
        assert_eq!(falkor.target, GraphTarget::Native(GraphDialect::FalkorDb));
        assert_eq!(falkor.graph_name.as_deref(), Some("social"));
        assert!(falkor.pattern.is_some());

        let tsql = context_for_query(
            DatabaseType::SqlServer,
            "SELECT p.name, p2.name FROM Person p, friendOf f, Person AS p2 WHERE MATCH(p-(f)->p2)",
        );
        assert_eq!(tsql.target, GraphTarget::Native(GraphDialect::SqlServer));
        let pat = tsql.pattern.unwrap();
        assert_eq!(pat.vertices().len(), 2);

        let plain = context_for_query(DatabaseType::MySql, "SELECT source, target FROM edges");
        assert_eq!(plain.target, GraphTarget::Relational(Dialect::MySql));
        assert!(plain.pattern.is_none() && plain.graph_name.is_none());
        // Graph syntax inside a string or comment does not count.
        let quoted = context_for_query(
            DatabaseType::Postgres,
            "SELECT 'GRAPH_TABLE (g MATCH (a))' -- GRAPH_TABLE (g MATCH (b))",
        );
        assert_eq!(quoted.target, GraphTarget::Relational(Dialect::Postgres));
    }

    #[test]
    fn from_aliases() {
        assert_eq!(
            sqlserver_from_aliases(
                "SELECT x FROM dbo.Person p, [friendOf] AS f, Person WHERE MATCH(p-(f)->Person)"
            ),
            vec![
                ("p".to_string(), "Person".to_string()),
                ("f".to_string(), "friendOf".to_string()),
                ("Person".to_string(), "Person".to_string()),
            ]
        );
        assert!(sqlserver_from_aliases("SELECT 1").is_empty());
    }

    #[test]
    fn requests_for_each_id_scheme() {
        let g = sample_social_graph();
        let rel = GraphTarget::Native(GraphDialect::PgPgq);
        let r = expand_request_for_node(
            &node("person:1", &["Person"], json!({"name": "Ann"})),
            rel,
            Some(&g),
            ExpandDirection::Both,
            25,
        )
        .unwrap();
        assert_eq!(r.vertex_table, "person");
        assert_eq!(r.key, vec![json!(1)], "numeric key text becomes a number");
        assert_eq!(r.limit, 25);

        // Key from properties wins (string keys stay strings).
        let r = expand_request_for_node(
            &node("person:x", &[], json!({"id": "A-7"})),
            rel,
            Some(&g),
            ExpandDirection::Outgoing,
            10,
        )
        .unwrap();
        assert_eq!(r.key, vec![json!("A-7")]);

        // Scope is not a vertex alias, but the label names one table.
        let r = expand_request_for_node(
            &node("Employer:9", &["Company"], json!({})),
            rel,
            Some(&g),
            ExpandDirection::Both,
            10,
        );
        assert_eq!(
            r.unwrap_err(),
            ExpandBlocker::NoKey,
            "label scope is not the key"
        );
        let r = expand_request_for_node(
            &node("Employer:9", &["Company"], json!({"id": 9})),
            rel,
            Some(&g),
            ExpandDirection::Both,
            10,
        )
        .unwrap();
        assert_eq!(r.vertex_table, "company");

        assert_eq!(
            expand_request_for_node(
                &node("person:1", &[], json!({})),
                rel,
                None,
                ExpandDirection::Both,
                10
            )
            .unwrap_err(),
            ExpandBlocker::NoGraphModel
        );
        assert_eq!(
            expand_request_for_node(
                &node("planet:1", &[], json!({})),
                rel,
                Some(&g),
                ExpandDirection::Both,
                10
            )
            .unwrap_err(),
            ExpandBlocker::UnknownVertexTable("planet".into())
        );

        let age = GraphTarget::Native(GraphDialect::PgAge);
        let r = expand_request_for_node(
            &node("node:844424930131969", &["Person"], json!({})),
            age,
            None,
            ExpandDirection::Both,
            10,
        )
        .unwrap();
        assert_eq!(r.key, vec![json!(844424930131969_i64)]);
        assert_eq!(
            expand_request_for_node(
                &node("person:1", &[], json!({})),
                age,
                None,
                ExpandDirection::Both,
                10
            )
            .unwrap_err(),
            ExpandBlocker::NoKey
        );

        // SQL Server $node_id: the graph id is not the key.
        let mut tg = PropertyGraph::new("graph");
        tg.vertex_tables.push(sqlly_lang::graph::VertexTable {
            alias: "Person".into(),
            table: sqlly_lang::graph::TableRef::new(Some("dbo"), "Person"),
            key: vec!["ID".into()],
            labels: vec![],
        });
        let ss = GraphTarget::Native(GraphDialect::SqlServer);
        assert_eq!(
            expand_request_for_node(
                &node("dbo.Person:3", &["Person"], json!({})),
                ss,
                Some(&tg),
                ExpandDirection::Both,
                10
            )
            .unwrap_err(),
            ExpandBlocker::NoKey
        );
        let r = expand_request_for_node(
            &node("dbo.Person:3", &["Person"], json!({"id": 42})),
            ss,
            Some(&tg),
            ExpandDirection::Both,
            10,
        )
        .unwrap();
        assert_eq!(
            (r.vertex_table.as_str(), r.key.clone()),
            ("Person", vec![json!(42)])
        );
    }

    #[test]
    fn pick_graph_by_name() {
        let g = sample_social_graph();
        assert!(pick_graph(vec![g.clone()], Some("SOCIAL")).is_some());
        assert!(pick_graph(vec![g.clone()], Some("other")).is_none());
        assert!(pick_graph(vec![g.clone()], None).is_some());
        assert!(pick_graph(vec![g.clone(), g], None).is_none());
    }

    fn cols(names: &[&str]) -> Vec<ResultColumn> {
        names
            .iter()
            .map(|n| ResultColumn {
                name: n.to_string(),
                data_type: String::new(),
                nullable: true,
            })
            .collect()
    }

    /// The full loop on the relational generator: user result → click →
    /// generated expand → canned rows → merge onto the same nodes.
    #[test]
    fn expansion_merges_onto_existing_nodes() {
        let g = sample_social_graph();
        let ctx = context_for_query(
            DatabaseType::Postgres,
            "SELECT * FROM GRAPH_TABLE (social MATCH (a IS Person)-[k IS Knows]->(b IS Person) COLUMNS (a.id AS a_id, a.name AS a_name, b.id AS b_id, b.name AS b_name))",
        );
        let columns = cols(&["a_id", "a_name", "b_id", "b_name"]);
        let rows = vec![vec![
            CellValue::I64(1),
            CellValue::String("Ann".into()),
            CellValue::I64(2),
            CellValue::String("Bob".into()),
        ]];
        let b = infer_bindings(
            &columns,
            rows.first().map(Vec::as_slice),
            ctx.pattern.as_ref(),
            Some(&g),
        );
        let mut graph = extract_graph(&columns, &rows, &b);
        assert_eq!(graph.nodes.len(), 2);

        let clicked = graph.node("person:2").unwrap().clone();
        let req =
            expand_request_for_node(&clicked, ctx.target, Some(&g), ExpandDirection::Both, 50)
                .unwrap();
        let queries = graph_engine(ctx.target).expand_queries(&g, &req).unwrap();
        assert!(!queries.is_empty());
        // Pretend the Knows (outgoing) query returned Bob → Cy.
        let q = queries
            .iter()
            .find(|q| q.sql.contains("knows") && q.sql.contains("person_id = 2"))
            .unwrap_or(&queries[0]);
        let ecols: Vec<String> = q
            .bindings
            .elements
            .iter()
            .flat_map(|e| e.properties.iter().map(|(_, c)| c.clone()))
            .collect();
        let ecols_ref: Vec<&str> = ecols.iter().map(String::as_str).collect();
        let row: Vec<CellValue> = ecols
            .iter()
            .map(|c| match c.as_str() {
                "n__id" => CellValue::I64(3),
                "n__name" => CellValue::String("Cy".into()),
                "n__age" => CellValue::I64(30),
                _ => CellValue::I64(77),
            })
            .collect();
        let part = extract_graph(&cols(&ecols_ref), &[row], &q.bindings);
        let mut next_row = rows.len();
        let outcome = merge_expansion(&mut graph, vec![(part, 1)], &mut next_row);
        assert_eq!(next_row, 2);
        assert_eq!(
            graph.nodes.len(),
            3,
            "Bob merged, Cy added: {:?}",
            graph.nodes
        );
        assert_eq!(outcome.new_nodes, vec!["person:3"]);
        assert_eq!(outcome.new_edges.len(), 1);
        assert_eq!(graph.node("person:2").unwrap().rows, vec![0, 1]);
        assert_eq!(graph.paths.len(), 1, "expand paths are not user paths");
        let again = merge_expansion(&mut graph, vec![], &mut next_row);
        assert!(again.is_empty());
    }

    /// Rows exactly as Apache AGE 1.6 returned them for the result view's
    /// demo query (tests/fixtures/graph-result-view/age-queries.sql).
    #[test]
    fn real_age_rows_become_a_graph_and_expand_by_id() {
        let sql = "LOAD 'age';\nSET search_path = ag_catalog, \"$user\", public;\nSELECT * FROM cypher('rv_social', $$\n  MATCH (a:Person {name: 'Ann'})-[k:KNOWS]->(b:Person)-[w:WORKS_AT]->(c:Company)\n  RETURN a, k, b, w, c\n$$) AS (a agtype, k agtype, b agtype, w agtype, c agtype);";
        let ctx = context_for_query(DatabaseType::Postgres, sql);
        assert_eq!(ctx.target, GraphTarget::Native(GraphDialect::PgAge));
        assert_eq!(ctx.graph_name.as_deref(), Some("rv_social"));
        let row = |cells: [&str; 5]| -> Vec<CellValue> {
            cells
                .iter()
                .map(|c| CellValue::String(c.to_string()))
                .collect()
        };
        let ann = r#"{"id": 844424930131969, "label": "Person", "properties": {"age": 34, "name": "Ann", "followers": 1200}}::vertex"#;
        let rows = vec![
            row([
                ann,
                r#"{"id": 1688849860263937, "label": "KNOWS", "end_id": 844424930131970, "start_id": 844424930131969, "properties": {"since": 2015}}::edge"#,
                r#"{"id": 844424930131970, "label": "Person", "properties": {"age": 29, "name": "Bob", "followers": 80}}::vertex"#,
                r#"{"id": 1970324836974594, "label": "WORKS_AT", "end_id": 1125899906842625, "start_id": 844424930131970, "properties": {"role": "Engineer"}}::edge"#,
                r#"{"id": 1125899906842625, "label": "Company", "properties": {"name": "Acme"}}::vertex"#,
            ]),
            row([
                ann,
                r#"{"id": 1688849860263938, "label": "KNOWS", "end_id": 844424930131971, "start_id": 844424930131969, "properties": {"since": 2019}}::edge"#,
                r#"{"id": 844424930131971, "label": "Person", "properties": {"age": 41, "name": "Cy", "followers": 15}}::vertex"#,
                r#"{"id": 1970324836974595, "label": "WORKS_AT", "end_id": 1125899906842626, "start_id": 844424930131971, "properties": {"role": "Analyst"}}::edge"#,
                r#"{"id": 1125899906842626, "label": "Company", "properties": {"name": "Globex"}}::vertex"#,
            ]),
        ];
        let columns = cols(&["a", "k", "b", "w", "c"]);
        let b = infer_bindings(
            &columns,
            rows.first().map(Vec::as_slice),
            ctx.pattern.as_ref(),
            None,
        );
        let mut graph = extract_graph(&columns, &rows, &b);
        assert_eq!((graph.nodes.len(), graph.edges.len()), (5, 4));
        let ann_node = graph.node("node:844424930131969").unwrap().clone();
        assert_eq!(ann_node.rows, vec![0, 1]);
        let req = expand_request_for_node(&ann_node, ctx.target, None, ExpandDirection::Both, 25)
            .unwrap();
        let g = PropertyGraph::new("rv_social");
        let q = graph_engine(ctx.target).expand_queries(&g, &req).unwrap();
        assert_eq!(q.len(), 1);
        assert!(q[0].sql.contains("id(s) = 844424930131969"), "{}", q[0].sql);
        // Ann's neighbours as AGE returns them (s, e, n): Bob again, and her company.
        let erow = row3(
            ann,
            r#"{"id": 1970324836974593, "label": "WORKS_AT", "end_id": 1125899906842625, "start_id": 844424930131969, "properties": {"role": "CTO"}}::edge"#,
            r#"{"id": 1125899906842625, "label": "Company", "properties": {"name": "Acme"}}::vertex"#,
        );
        let ecols = cols(&["s", "e", "n"]);
        let part = extract_graph(&ecols, &[erow], &q[0].bindings);
        let mut next = rows.len();
        let out = merge_expansion(&mut graph, vec![(part, 1)], &mut next);
        assert!(out.new_nodes.is_empty(), "Acme was already drawn");
        assert_eq!(out.new_edges, vec!["edge:1970324836974593"]);
        assert_eq!(graph.edges.len(), 5);
    }

    fn row3(a: &str, b: &str, c: &str) -> Vec<CellValue> {
        [a, b, c]
            .iter()
            .map(|x| CellValue::String(x.to_string()))
            .collect()
    }
}
