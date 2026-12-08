//! Graph snippets.
//!
//! Feature 5: one-hop, two-hop, friends-of-friends, cycle detection and
//! path X → Y, for every way SQLly writes graph queries: SQL/PGQ
//! `GRAPH_TABLE`, Apache AGE `cypher()`, plain Cypher, FalkorDB
//! `GRAPH.QUERY`, SQL Server `MATCH`, and joins / recursive CTEs over the
//! edge tables for engines without graph support. Owner: see
//! `docs/graph/ownership.md`.
//!
//! Patterns are built once in the shared AST's text form and rendered per
//! syntax with [`render_pattern`], so every snippet parses with the same
//! front-ends the editor uses. When a [`PropertyGraph`] is known its labels,
//! keys and edge columns fill the snippet; otherwise the snippet carries tab
//! stops (`${1:Person}`) for them. Bodies use the LSP snippet subset the
//! app's snippet engine accepts (`$n`, `${n:default}`, `$0`, `\$` escapes).

use sqlly_lang::graph::pattern::{parse_pgq_pattern, render_pattern};
use sqlly_lang::graph::{PatternSyntax, PropertyGraph, name_eq};
use sqlly_lang::sqlmodel::Dialect;

/// The five snippet shapes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SnippetKind {
    OneHop,
    TwoHop,
    FriendsOfFriends,
    Cycle,
    PathXToY,
}

impl SnippetKind {
    pub const ALL: [SnippetKind; 5] = [
        SnippetKind::OneHop,
        SnippetKind::TwoHop,
        SnippetKind::FriendsOfFriends,
        SnippetKind::Cycle,
        SnippetKind::PathXToY,
    ];

    /// Snippet prefix stem (`graph-one-hop`).
    pub fn id(self) -> &'static str {
        match self {
            SnippetKind::OneHop => "graph-one-hop",
            SnippetKind::TwoHop => "graph-two-hop",
            SnippetKind::FriendsOfFriends => "graph-friends-of-friends",
            SnippetKind::Cycle => "graph-cycle",
            SnippetKind::PathXToY => "graph-path",
        }
    }

    /// i18n key of the snippet's title.
    pub fn title_key(self) -> &'static str {
        match self {
            SnippetKind::OneHop => "graph.snippets.one_hop",
            SnippetKind::TwoHop => "graph.snippets.two_hop",
            SnippetKind::FriendsOfFriends => "graph.snippets.friends_of_friends",
            SnippetKind::Cycle => "graph.snippets.cycle",
            SnippetKind::PathXToY => "graph.snippets.path",
        }
    }
}

/// Which query form a snippet is written in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SnippetTarget {
    /// `SELECT … FROM GRAPH_TABLE (g MATCH … COLUMNS (…))`.
    SqlPgq,
    /// `SELECT * FROM cypher('g', $$ … $$) AS (…)`.
    AgeCypher,
    /// A plain Cypher statement.
    Cypher,
    /// `GRAPH.QUERY g "…"` on one line.
    FalkorDb,
    /// `SELECT … FROM a, e, b WHERE MATCH(a-(e)->b)`.
    SqlServer,
    /// Joins and `WITH RECURSIVE` over the edge tables (no graph support).
    RecursiveCte(Dialect),
}

impl SnippetTarget {
    /// Suffix added to the prefix so several targets can share a buffer.
    pub fn suffix(self) -> &'static str {
        match self {
            SnippetTarget::SqlPgq | SnippetTarget::SqlServer | SnippetTarget::FalkorDb => "",
            SnippetTarget::AgeCypher => "-age",
            SnippetTarget::Cypher => "-cypher",
            SnippetTarget::RecursiveCte(_) => "-cte",
        }
    }

    /// i18n key naming the target (shown next to the title).
    pub fn label_key(self) -> &'static str {
        match self {
            SnippetTarget::SqlPgq => "graph.snippets.target.sql_pgq",
            SnippetTarget::AgeCypher => "graph.snippets.target.age",
            SnippetTarget::Cypher => "graph.snippets.target.cypher",
            SnippetTarget::FalkorDb => "graph.snippets.target.falkordb",
            SnippetTarget::SqlServer => "graph.snippets.target.sql_server",
            SnippetTarget::RecursiveCte(_) => "graph.snippets.target.cte",
        }
    }
}

/// The targets that make sense in an editor of `dialect` (`None` = a
/// command editor, where FalkorDB lives).
pub fn targets_for(dialect: Option<Dialect>) -> Vec<SnippetTarget> {
    match dialect {
        None => vec![SnippetTarget::FalkorDb],
        Some(Dialect::Postgres) => vec![
            SnippetTarget::SqlPgq,
            SnippetTarget::AgeCypher,
            SnippetTarget::RecursiveCte(Dialect::Postgres),
        ],
        Some(Dialect::Oracle) => vec![
            SnippetTarget::SqlPgq,
            SnippetTarget::RecursiveCte(Dialect::Oracle),
        ],
        Some(Dialect::SqlServer) => vec![
            SnippetTarget::SqlServer,
            SnippetTarget::RecursiveCte(Dialect::SqlServer),
        ],
        Some(d @ (Dialect::MySql | Dialect::Sqlite)) => vec![SnippetTarget::RecursiveCte(d)],
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GraphSnippet {
    pub kind: SnippetKind,
    pub target: SnippetTarget,
    /// What the user types (`graph-one-hop`, `graph-path-age`, …).
    pub prefix: String,
    /// LSP-subset snippet body.
    pub body: String,
}

/// All five snippets for `target`, filled from `graph` when given.
pub fn graph_snippets(target: SnippetTarget, graph: Option<&PropertyGraph>) -> Vec<GraphSnippet> {
    let picks = Picks::from(graph);
    SnippetKind::ALL
        .iter()
        .filter_map(|&kind| {
            let body = match target {
                SnippetTarget::RecursiveCte(d) => cte_body(kind, d, &picks)?,
                _ => native_body(kind, target, &picks),
            };
            Some(GraphSnippet {
                kind,
                target,
                prefix: format!("{}{}", kind.id(), target.suffix()),
                body,
            })
        })
        .collect()
}

/// One vertex label with its table, key and a display property.
#[derive(Debug, Clone)]
struct V {
    label: String,
    table: String,
    key: String,
    prop: String,
}

/// One edge label between two vertices, with its endpoint columns.
#[derive(Debug, Clone)]
struct E {
    label: String,
    table: String,
    src: V,
    dst: V,
    src_col: String,
    dst_col: String,
}

/// The labels a snippet uses, picked from the graph, or tab-stop
/// placeholders when there is none.
struct Picks {
    graph_name: Option<String>,
    /// First edge (one hop).
    first: Option<E>,
    /// Two chained edges (two hops).
    chain: Option<(E, E)>,
    /// An edge whose two ends are the same vertex table (friends of
    /// friends, cycles, paths).
    self_edge: Option<E>,
}

impl Picks {
    fn from(graph: Option<&PropertyGraph>) -> Self {
        let Some(g) = graph else {
            return Self {
                graph_name: None,
                first: None,
                chain: None,
                self_edge: None,
            };
        };
        let vertex = |alias: &str| -> Option<V> {
            let v = g.vertex(alias)?;
            let label = v.labels.first().map_or(v.alias.clone(), |l| l.name.clone());
            let key = v.key.first().cloned().unwrap_or_else(|| "id".to_string());
            let props = g.properties_of_label(&label);
            let prop = props
                .iter()
                .map(|p| p.name.as_str())
                .find(|p| {
                    ["name", "title", "label", "code"]
                        .iter()
                        .any(|n| name_eq(n, p))
                })
                .unwrap_or(&key)
                .to_string();
            Some(V {
                label,
                table: v.table.display(),
                key,
                prop,
            })
        };
        let edges: Vec<E> = g
            .edge_tables
            .iter()
            .filter_map(|e| {
                let c = e.connections.first()?;
                let src = vertex(&c.source.vertex)?;
                let dst = vertex(&c.destination.vertex)?;
                Some(E {
                    label: e.labels.first().map_or(e.alias.clone(), |l| l.name.clone()),
                    table: e.table.display(),
                    src_col: c.source.edge_columns.first().cloned().unwrap_or_default(),
                    dst_col: c
                        .destination
                        .edge_columns
                        .first()
                        .cloned()
                        .unwrap_or_default(),
                    src,
                    dst,
                })
            })
            .collect();
        let self_edge = edges.iter().find(|e| e.src.table == e.dst.table).cloned();
        let chain = edges
            .iter()
            .find_map(|a| {
                edges
                    .iter()
                    .find(|b| b.src.table == a.dst.table && b.table != a.table)
                    .map(|b| (a.clone(), b.clone()))
            })
            .or_else(|| self_edge.clone().map(|e| (e.clone(), e)));
        Self {
            graph_name: Some(g.name.clone()),
            first: edges.first().cloned(),
            chain,
            self_edge,
        }
    }
}

/// Tab-stop numbering: the graph name is always `$1`.
struct Stops {
    next: u32,
}

impl Stops {
    fn new() -> Self {
        Self { next: 2 }
    }

    fn stop(&mut self, default: &str) -> String {
        let n = self.next;
        self.next += 1;
        format!("${{{n}:{}}}", escape(default))
    }
}

fn escape(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('$', "\\$")
        .replace('}', "\\}")
}

/// Labels for the vertex/edge slots of one shape: either fixed (from the
/// graph) or numbered placeholders resolved after rendering.
struct Slots {
    /// (placeholder token, replacement text) in render order.
    subs: Vec<(String, String)>,
}

impl Slots {
    fn new() -> Self {
        Self { subs: Vec::new() }
    }

    /// A label for the pattern: the real name, or a placeholder token that
    /// becomes a tab stop after rendering.
    fn label(&mut self, fixed: Option<&str>, default: &str, stops: &mut Stops) -> String {
        if let Some(f) = fixed {
            return f.to_string();
        }
        // Reuse the stop for a repeated default (`Person` twice).
        if let Some((tok, _)) = self
            .subs
            .iter()
            .find(|(_, r)| r.ends_with(&format!(":{default}}}")))
        {
            return tok.clone();
        }
        let tok = format!("zzslot{}zz", self.subs.len());
        self.subs.push((tok.clone(), stops.stop(default)));
        tok
    }

    fn apply(&self, text: &str) -> String {
        let mut out = text.to_string();
        for (tok, rep) in &self.subs {
            out = out.replace(tok, rep);
        }
        out
    }
}

/// A snippet shape: the SQL/PGQ pattern, the `(variable, property)` pairs
/// it returns, and its filter conditions.
type Shape<'a> = (String, Vec<(&'a str, String)>, Vec<String>);

/// Render a SQL/PGQ pattern written with plain labels into `syntax`.
fn render(pgq: &str, syntax: PatternSyntax) -> String {
    let parse = parse_pgq_pattern(pgq);
    debug_assert!(parse.is_ok(), "{pgq}: {:?}", parse.errors);
    render_pattern(&parse.pattern, syntax).text
}

fn native_body(kind: SnippetKind, target: SnippetTarget, p: &Picks) -> String {
    let mut stops = Stops::new();
    let mut slots = Slots::new();
    let graph = escape(p.graph_name.as_deref().unwrap_or("graph"));
    let graph_stop = format!("${{1:{graph}}}");
    // Choose the edges for the shape.
    let (e1, e2) = match kind {
        SnippetKind::OneHop => (p.first.clone(), None),
        SnippetKind::TwoHop => match &p.chain {
            Some((a, b)) => (Some(a.clone()), Some(b.clone())),
            None => (None, None),
        },
        _ => (p.self_edge.clone(), p.self_edge.clone()),
    };
    let a = slots.label(
        e1.as_ref().map(|e| e.src.label.as_str()),
        "Person",
        &mut stops,
    );
    let el1 = slots.label(e1.as_ref().map(|e| e.label.as_str()), "Knows", &mut stops);
    let b = slots.label(
        e1.as_ref().map(|e| e.dst.label.as_str()),
        "Person",
        &mut stops,
    );
    let (el2, c) = match kind {
        SnippetKind::TwoHop => {
            let el2 = slots.label(e2.as_ref().map(|e| e.label.as_str()), "Knows", &mut stops);
            let c = slots.label(
                e2.as_ref().map(|e| e.dst.label.as_str()),
                "Person",
                &mut stops,
            );
            (el2, c)
        }
        _ => (el1.clone(), b.clone()),
    };
    let key_a = e1.as_ref().map_or("id".to_string(), |e| e.src.key.clone());
    let prop_a = e1
        .as_ref()
        .map_or("name".to_string(), |e| e.src.prop.clone());
    let prop_b = e1
        .as_ref()
        .map_or("name".to_string(), |e| e.dst.prop.clone());
    let prop_c = e2.as_ref().map_or(prop_b.clone(), |e| e.dst.prop.clone());
    // (pattern in SQL/PGQ, variables returned, filter as (var, column, value))
    let (pattern, vars, conditions): Shape<'_> = match kind {
        SnippetKind::OneHop => (
            format!("(a IS {a})-[IS {el1}]->(b IS {b})"),
            vec![("a", prop_a.clone()), ("b", prop_b.clone())],
            vec![],
        ),
        SnippetKind::TwoHop => (
            format!("(a IS {a})-[IS {el1}]->(b IS {b})-[IS {el2}]->(c IS {c})"),
            vec![
                ("a", prop_a.clone()),
                ("b", prop_b.clone()),
                ("c", prop_c.clone()),
            ],
            vec![],
        ),
        SnippetKind::FriendsOfFriends => (
            format!("(me IS {a})-[IS {el1}]->(friend IS {a})-[IS {el1}]->(fof IS {a})"),
            vec![("fof", prop_a.clone()), ("friend", prop_a.clone())],
            vec![
                format!("me.{key_a} = {}", stops.stop("1")),
                format!("fof.{key_a} <> me.{key_a}"),
            ],
        ),
        SnippetKind::Cycle => (
            format!("(a IS {a})-[IS {el1}]->(b IS {a})-[IS {el1}]->(c IS {a})-[IS {el1}]->(a)"),
            vec![
                ("a", prop_a.clone()),
                ("b", prop_a.clone()),
                ("c", prop_a.clone()),
            ],
            // Each triangle once, not once per rotation.
            vec![
                format!("a.{key_a} < b.{key_a}"),
                format!("a.{key_a} < c.{key_a}"),
            ],
        ),
        SnippetKind::PathXToY => (
            format!("(x IS {a})-[IS {el1}]->{{1,6}}(y IS {a})"),
            vec![("x", prop_a.clone()), ("y", prop_a.clone())],
            vec![
                format!("x.{key_a} = {}", stops.stop("1")),
                format!("y.{key_a} = {}", stops.stop("2")),
            ],
        ),
    };
    let body = match target {
        SnippetTarget::SqlPgq => {
            let prefix = if kind == SnippetKind::PathXToY {
                "ANY SHORTEST "
            } else {
                ""
            };
            let pat = render(&pattern, PatternSyntax::SqlPgq);
            let mut s =
                format!("SELECT *\nFROM GRAPH_TABLE ({graph_stop}\n    MATCH {prefix}{pat}\n");
            if !conditions.is_empty() {
                s.push_str(&format!("    WHERE {}\n", conditions.join(" AND ")));
            }
            let cols: Vec<String> = vars
                .iter()
                .map(|(v, prop)| format!("{v}.{prop} AS {v}_{prop}"))
                .collect();
            s.push_str(&format!("    COLUMNS ({})\n) AS g$0;", cols.join(", ")));
            s
        }
        SnippetTarget::AgeCypher | SnippetTarget::Cypher | SnippetTarget::FalkorDb => {
            let pat = render(&pattern, PatternSyntax::Cypher);
            let (pat, ret) = if kind == SnippetKind::PathXToY {
                // Cypher has no `{1,6}` on an edge: shortestPath + *1..6.
                (
                    format!("p = shortestPath({pat})"),
                    "p, length(p) AS hops".to_string(),
                )
            } else {
                let ret: Vec<String> = vars.iter().map(|(v, prop)| format!("{v}.{prop}")).collect();
                (pat, ret.join(", "))
            };
            let mut q = format!("MATCH {pat}");
            if !conditions.is_empty() {
                q.push_str(&format!(" WHERE {}", conditions.join(" AND ")));
            }
            if kind == SnippetKind::FriendsOfFriends {
                q.push_str(" RETURN DISTINCT ");
            } else {
                q.push_str(" RETURN ");
            }
            q.push_str(&ret);
            match target {
                SnippetTarget::AgeCypher => {
                    let cols: Vec<String> = ret_columns(&ret)
                        .into_iter()
                        .map(|c| format!("{c} agtype"))
                        .collect();
                    format!(
                        "SELECT *\nFROM cypher('{graph_stop}', \\$\\$\n    {}\n\\$\\$) AS ({})$0;",
                        q.replace(" WHERE ", "\n    WHERE ")
                            .replace(" RETURN ", "\n    RETURN "),
                        cols.join(", ")
                    )
                }
                SnippetTarget::FalkorDb => {
                    format!("GRAPH.QUERY {graph_stop} \"{}\"$0", q.replace('"', "'"))
                }
                _ => format!(
                    "{}$0;",
                    q.replace(" WHERE ", "\nWHERE ")
                        .replace(" RETURN ", "\nRETURN ")
                ),
            }
        }
        SnippetTarget::SqlServer => sqlserver_body(kind, &pattern, &vars, &conditions),
        SnippetTarget::RecursiveCte(_) => unreachable!("handled by cte_body"),
    };
    slots.apply(&body)
}

/// Column names of a Cypher RETURN list (`a.name` → `name`, `x AS y` → `y`).
fn ret_columns(ret: &str) -> Vec<String> {
    ret.split(',')
        .map(|part| {
            let part = part.trim();
            if let Some((_, alias)) = part.rsplit_once(" AS ") {
                return alias.trim().to_string();
            }
            part.replace('.', "_")
        })
        .collect()
}

/// SQL Server: labels are tables named in FROM, the pattern uses aliases.
fn sqlserver_body(
    kind: SnippetKind,
    pgq: &str,
    vars: &[(&str, String)],
    conditions: &[String],
) -> String {
    // Collect (alias, label) pairs from the SQL/PGQ text, naming the
    // anonymous edges so SQL Server can reference them.
    let parse = parse_pgq_pattern(pgq);
    let mut pattern = parse.pattern;
    let mut from: Vec<(String, String)> = Vec::new();
    let mut edge_no = 0;
    for path in &mut pattern.paths {
        for el in &mut path.elements {
            let filler = match el {
                sqlly_lang::graph::pattern::PathElement::Vertex(v) => &mut v.filler,
                sqlly_lang::graph::pattern::PathElement::Edge(e) => {
                    if e.filler.variable.is_none() {
                        edge_no += 1;
                        e.filler.variable = Some(sqlly_lang::graph::pattern::Ident::new(&format!(
                            "e{edge_no}"
                        )));
                    }
                    &mut e.filler
                }
                sqlly_lang::graph::pattern::PathElement::Group(_) => continue,
            };
            let var = filler
                .variable
                .as_ref()
                .map(|v| v.name.clone())
                .unwrap_or_default();
            if let Some(label) = filler.label_expr().and_then(|l| l.single()) {
                let label = label.to_string();
                if !from.iter().any(|(a, _)| a == &var) {
                    from.push((var, label));
                }
            }
        }
    }
    let from_list: Vec<String> = from
        .iter()
        .map(|(alias, table)| format!("{table} AS {alias}"))
        .collect();
    let select: Vec<String> = vars.iter().map(|(v, prop)| format!("{v}.{prop}")).collect();
    if kind == SnippetKind::PathXToY {
        // SHORTEST_PATH needs FOR PATH tables; the last node of the path is
        // filtered outside, through LAST_VALUE over the path.
        let vertex = from.first().map_or("Person".to_string(), |f| f.1.clone());
        let edge = from.get(1).map_or("Knows".to_string(), |f| f.1.clone());
        let prop = vars.first().map_or("name", |v| v.1.as_str());
        let start = conditions.first().cloned().unwrap_or_default();
        let target = conditions
            .get(1)
            .map(|c| c.replacen("y.", "q.last_", 1))
            .unwrap_or_default();
        let key = start
            .strip_prefix("x.")
            .and_then(|r| r.split_once(' '))
            .map_or("id", |(k, _)| k);
        return format!(
            "SELECT *\nFROM (\n    SELECT x.{prop} AS first_{prop},\n           STRING_AGG(y.{prop}, ' -> ') WITHIN GROUP (GRAPH PATH) AS path,\n           COUNT(y.{key}) WITHIN GROUP (GRAPH PATH) AS hops,\n           LAST_VALUE(y.{key}) WITHIN GROUP (GRAPH PATH) AS last_{key}\n    FROM {vertex} AS x, {edge} FOR PATH AS e, {vertex} FOR PATH AS y\n    WHERE MATCH(SHORTEST_PATH(x(-(e)->y){{1,6}}))\n      AND {start}\n) AS q\nWHERE {target}$0;"
        );
    }
    let rendered = render_pattern(&pattern, PatternSyntax::SqlServerMatch).text;
    let mut s = format!(
        "SELECT {}\nFROM {}\nWHERE MATCH({rendered})",
        select.join(", "),
        from_list.join(", ")
    );
    for c in conditions {
        s.push_str(&format!("\n  AND {c}"));
    }
    s.push_str("$0;");
    s
}

/// Joins / recursive CTE over the edge tables. Needs a graph with edge
/// columns (SQL/PGQ graphs have them); `None` otherwise.
fn cte_body(kind: SnippetKind, dialect: Dialect, p: &Picks) -> Option<String> {
    let usable = |e: &E| !e.src_col.is_empty() && !e.dst_col.is_empty();
    let mut stops = Stops::new();
    let recursive = match dialect {
        Dialect::SqlServer | Dialect::Oracle => "",
        _ => "RECURSIVE ",
    };
    let body = match kind {
        SnippetKind::OneHop => {
            let e = p.first.as_ref().filter(|e| usable(e))?;
            format!(
                "SELECT a.{ap}, b.{bp}\nFROM {at} a\nJOIN {et} e ON e.{sc} = a.{ak}\nJOIN {bt} b ON b.{bk} = e.{dc}$0;",
                ap = e.src.prop,
                bp = e.dst.prop,
                at = e.src.table,
                et = e.table,
                sc = e.src_col,
                ak = e.src.key,
                bt = e.dst.table,
                bk = e.dst.key,
                dc = e.dst_col
            )
        }
        SnippetKind::TwoHop => {
            let (e1, e2) = p.chain.as_ref().filter(|(a, b)| usable(a) && usable(b))?;
            format!(
                "SELECT a.{ap}, b.{bp}, c.{cp}\nFROM {at} a\nJOIN {e1t} e1 ON e1.{e1s} = a.{ak}\nJOIN {bt} b ON b.{bk} = e1.{e1d}\nJOIN {e2t} e2 ON e2.{e2s} = b.{bk}\nJOIN {ct} c ON c.{ck} = e2.{e2d}$0;",
                ap = e1.src.prop,
                bp = e1.dst.prop,
                cp = e2.dst.prop,
                at = e1.src.table,
                e1t = e1.table,
                e1s = e1.src_col,
                ak = e1.src.key,
                bt = e1.dst.table,
                bk = e1.dst.key,
                e1d = e1.dst_col,
                e2t = e2.table,
                e2s = e2.src_col,
                ct = e2.dst.table,
                ck = e2.dst.key,
                e2d = e2.dst_col
            )
        }
        SnippetKind::FriendsOfFriends => {
            let e = p.self_edge.as_ref().filter(|e| usable(e))?;
            format!(
                "SELECT DISTINCT fof.{prop}\nFROM {et} k1\nJOIN {et} k2 ON k2.{sc} = k1.{dc}\nJOIN {vt} fof ON fof.{key} = k2.{dc}\nWHERE k1.{sc} = {me}\n  AND k2.{dc} <> k1.{sc}$0;",
                prop = e.src.prop,
                et = e.table,
                sc = e.src_col,
                dc = e.dst_col,
                vt = e.src.table,
                key = e.src.key,
                me = stops.stop("1")
            )
        }
        SnippetKind::Cycle => {
            let e = p.self_edge.as_ref().filter(|e| usable(e))?;
            format!(
                "SELECT k1.{sc} AS a, k2.{sc} AS b, k3.{sc} AS c\nFROM {et} k1\nJOIN {et} k2 ON k2.{sc} = k1.{dc}\nJOIN {et} k3 ON k3.{sc} = k2.{dc} AND k3.{dc} = k1.{sc}\nWHERE k1.{sc} < k2.{sc} AND k1.{sc} < k3.{sc}$0;",
                sc = e.src_col,
                dc = e.dst_col,
                et = e.table
            )
        }
        SnippetKind::PathXToY => {
            let e = p.self_edge.as_ref().filter(|e| usable(e))?;
            let start = stops.stop("1");
            let target = stops.stop("2");
            let max = stops.stop("6");
            format!(
                "WITH {recursive}walk (node_id, hops) AS (\n    SELECT e.{dc}, 1 FROM {et} e WHERE e.{sc} = {start}\n    UNION ALL\n    SELECT e.{dc}, w.hops + 1\n    FROM walk w\n    JOIN {et} e ON e.{sc} = w.node_id\n    WHERE w.hops < {max}\n)\nSELECT MIN(hops) AS shortest_hops\nFROM walk\nWHERE node_id = {target}$0;",
                dc = e.dst_col,
                sc = e.src_col,
                et = e.table
            )
        }
    };
    Some(body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::sites::{Host, find_graph_sites};
    use sqlly_lang::graph::model::sample_social_graph;

    /// Render a snippet body the way the app does (defaults in, markers
    /// out) for parse checks.
    fn strip(body: &str) -> String {
        let b = body.as_bytes();
        let mut out = String::new();
        let mut i = 0;
        while i < b.len() {
            match b[i] {
                b'\\' if i + 1 < b.len() => {
                    out.push(b[i + 1] as char);
                    i += 2;
                }
                b'$' if b.get(i + 1) == Some(&b'{') => {
                    let close = body[i..].find('}').map(|k| i + k).unwrap();
                    let inner = &body[i + 2..close];
                    out.push_str(inner.split_once(':').map_or("", |(_, d)| d));
                    i = close + 1;
                }
                b'$' if b.get(i + 1).is_some_and(|c| c.is_ascii_digit()) => i += 2,
                c => {
                    out.push(c as char);
                    i += 1;
                }
            }
        }
        out
    }

    #[test]
    fn every_native_snippet_parses_cleanly() {
        let g = sample_social_graph();
        for graph in [Some(&g), None] {
            for (target, host) in [
                (SnippetTarget::SqlPgq, Host::Sql(Dialect::Postgres)),
                (SnippetTarget::AgeCypher, Host::Sql(Dialect::Postgres)),
                (SnippetTarget::Cypher, Host::Sql(Dialect::Postgres)),
                (SnippetTarget::FalkorDb, Host::Commands),
                (SnippetTarget::SqlServer, Host::Sql(Dialect::SqlServer)),
            ] {
                let snippets = graph_snippets(target, graph);
                assert_eq!(snippets.len(), 5);
                for s in snippets {
                    let text = strip(&s.body);
                    assert!(!text.contains("zzslot"), "{text}");
                    let sites = find_graph_sites(&text, host);
                    assert_eq!(sites.len(), 1, "{target:?} {:?}:\n{text}", s.kind);
                    for p in &sites[0].patterns {
                        assert!(
                            p.parse.is_ok(),
                            "{target:?} {:?}:\n{text}\n{:?}",
                            s.kind,
                            p.parse.errors
                        );
                    }
                    let diags = crate::graph::diagnostics::grammar_diagnostics(&text, host, None);
                    assert!(
                        diags.is_empty(),
                        "{target:?} {:?}:\n{text}\n{diags:?}",
                        s.kind
                    );
                    if graph.is_some() && target != SnippetTarget::SqlServer {
                        let lint = crate::graph::lint::lint(
                            &text,
                            host,
                            std::slice::from_ref(&g),
                            Default::default(),
                        );
                        assert!(
                            lint.iter().all(|d| d.key != "graph.lint.impossible_edge"
                                && d.key != "graph.lint.unknown_vertex_label"
                                && d.key != "graph.lint.unknown_edge_label"
                                && d.key != "graph.lint.unused_variable"),
                            "{target:?} {:?}:\n{text}\n{lint:?}",
                            s.kind
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn model_fills_labels_and_placeholders_fill_gaps() {
        let g = sample_social_graph();
        let one = &graph_snippets(SnippetTarget::SqlPgq, Some(&g))[0];
        assert_eq!(one.prefix, "graph-one-hop");
        assert!(
            one.body
                .contains("MATCH (a IS Person)-[IS Knows]->(b IS Person)"),
            "{}",
            one.body
        );
        assert!(
            one.body
                .starts_with("SELECT *\nFROM GRAPH_TABLE (${1:social}")
        );
        let two = &graph_snippets(SnippetTarget::SqlPgq, Some(&g))[1];
        assert!(
            two.body
                .contains("(a IS Person)-[IS Knows]->(b IS Person)-[IS WorksAt]->(c IS Company)"),
            "{}",
            two.body
        );
        let bare = &graph_snippets(SnippetTarget::SqlPgq, None)[0];
        assert!(
            bare.body
                .contains("(a IS ${2:Person})-[IS ${3:Knows}]->(b IS ${2:Person})"),
            "{}",
            bare.body
        );
        let age = &graph_snippets(SnippetTarget::AgeCypher, Some(&g))[4];
        assert_eq!(age.prefix, "graph-path-age");
        assert!(
            age.body
                .contains("shortestPath((x:Person)-[:Knows*1..6]->(y:Person))"),
            "{}",
            age.body
        );
        assert!(age.body.contains("\\$\\$"));
    }

    #[test]
    fn cte_snippets_need_edge_columns() {
        let g = sample_social_graph();
        let pg = graph_snippets(SnippetTarget::RecursiveCte(Dialect::Postgres), Some(&g));
        assert_eq!(pg.len(), 5);
        let path = pg.iter().find(|s| s.kind == SnippetKind::PathXToY).unwrap();
        assert!(path.body.starts_with("WITH RECURSIVE walk"));
        assert!(
            path.body
                .contains("JOIN knows e ON e.person_id = w.node_id"),
            "{}",
            path.body
        );
        let ms = graph_snippets(SnippetTarget::RecursiveCte(Dialect::SqlServer), Some(&g));
        assert!(
            ms.iter()
                .find(|s| s.kind == SnippetKind::PathXToY)
                .unwrap()
                .body
                .starts_with("WITH walk")
        );
        assert!(graph_snippets(SnippetTarget::RecursiveCte(Dialect::MySql), None).is_empty());
        for s in pg {
            let text = strip(&s.body);
            assert!(!text.contains('$'), "{text}");
        }
    }

    #[test]
    fn targets_per_dialect() {
        assert_eq!(targets_for(None), vec![SnippetTarget::FalkorDb]);
        assert!(targets_for(Some(Dialect::Postgres)).contains(&SnippetTarget::AgeCypher));
        assert_eq!(
            targets_for(Some(Dialect::MySql)),
            vec![SnippetTarget::RecursiveCte(Dialect::MySql)]
        );
    }
}
